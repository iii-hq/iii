// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! One project: a compose file, the children it started, and the state that
//! outlives them.
//!
//! A project owns everything scoped to one `worker-compose.yaml` — its
//! namespace, its supervision, its durable record. What it does not own is the
//! engine connection: one daemon serves many projects over a single socket, so
//! the client is shared and every project addresses its own namespace through
//! it.
//!
//! It owns three things that must not drift apart — the processes it started,
//! the durable record of them, and what the engine believes. Every mutation
//! goes through [`Project`] so the state file is written on the same path that
//! changed the processes.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    process::ExitStatus,
    sync::Arc,
    time::Duration,
};

use tokio::{
    sync::{Mutex, RwLock},
    time::Instant,
};

pub(crate) mod edit;

use crate::report;
use crate::{
    config::{ComposeFile, RestartConfig},
    engine::EngineClient,
    error::{ComposeError, Result},
    lifecycle::{self, Children, LifecycleCtx, OpResult, OpStatus},
    logs::{LogCursor, LogStore, LogStream, LogsOutcome},
    process::Supervised,
    restart,
    state::{ChildStatus, DaemonState, Reconciliation, StateStore, reconcile},
};

pub struct Project {
    /// Current parsed compose file. Mutations replace it in place so an add
    /// can reconcile new declarations without dropping supervision of the
    /// workers that are already running.
    file: RwLock<ComposeFile>,
    file_path: PathBuf,
    compose_namespace: String,
    /// Namespace the containers register in. Resolved from the file, and
    /// unrelated to `id` — the id addresses the project, the namespace
    /// addresses its workers.
    pub project_namespace: String,
    pub engine_url: String,
    /// Shared with every other project on this daemon: one socket, many
    /// projects.
    engine: Arc<EngineClient>,
    post_runs: crate::hooks::PostRunSupervisor,
    logs: LogStore,
    store: StateStore,
    /// `DaemonState::sandbox_token`, copied out so a lifecycle call needs no
    /// state lock to read it.
    sandbox_token: String,
    /// The VMs a 0.26 daemon left running, by container, each stopped when its container next
    /// starts (spec 7.3, step 2).
    legacy_vms: std::sync::Mutex<BTreeMap<String, crate::state::VmRecord>>,
    inner: Mutex<Inner>,
    shutdown: crate::shutdown::ShutdownController,
}

/// One declaration snapshot shared by build admission and execution.
pub(crate) struct BuildPlan {
    file: ComposeFile,
    targets: Vec<String>,
}

impl BuildPlan {
    fn new(file: ComposeFile, worker: Option<&str>) -> Result<Self> {
        let targets = match worker {
            Some(key) if !file.containers.contains_key(key) => {
                return Err(ComposeError::UnknownContainer {
                    container: key.to_string(),
                });
            }
            Some(key) => vec![key.to_string()],
            None => file
                .start_order()?
                .into_iter()
                .filter(|key| file.containers[key].scripts.build.is_some())
                .collect(),
        };
        Ok(Self { file, targets })
    }

    fn builds_vm(&self) -> bool {
        self.targets.iter().any(|key| {
            self.file.containers[key]
                .scripts
                .build_command()
                .is_some_and(crate::sandbox::is_sandbox_build)
        })
    }

    pub(crate) fn scope(&self) -> std::collections::BTreeSet<String> {
        let mut scope = std::collections::BTreeSet::new();
        for key in &self.targets {
            scope.extend(crate::dag::dependency_closure(&self.file, key));
        }
        if self.builds_vm()
            && let Ok(Some(adapter)) =
                crate::sandbox::adapter_key(&self.file, crate::sandbox::adapter_name(&self.file))
        {
            scope.extend(crate::dag::dependency_closure(&self.file, &adapter));
        }
        scope
    }
}

/// How often the supervisor checks whether a ready child is still alive.
/// Fast enough that a crash is reported while the operator is still watching,
/// slow enough that an idle project costs nothing.
const SUPERVISION_INTERVAL: Duration = Duration::from_millis(250);

/// Where one container is in its restart budget.
#[derive(Debug, Clone, Copy, Default)]
struct RestartAttempts {
    /// Attempts already spent in this run of failures.
    spent: u32,
    /// When the next attempt becomes due, and `None` when none is owed — the
    /// container came back, or an operator took it over. The supervision tick
    /// is what makes an attempt due, so the backoff never blocks the loop.
    ///
    /// A container that is not owed an attempt still keeps its `spent` count.
    /// Clearing it on every recovery would refill the budget for a worker that
    /// comes back for a second each time, which is the busy loop wearing a
    /// slower coat. Only [`Project::refill_budget_if_it_held`] clears it.
    due: Option<Instant>,
}

/// Identifies one supervisor claim. Operator operations invalidate the active
/// claim before they change the same container.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RestartLease(u64);

#[derive(Debug, Clone, Copy)]
enum RestartCause {
    UnexpectedExit,
    RetryDue,
}

/// In-memory restart state for one daemon run.
///
/// Deliberately not in [`DaemonState`], so not on disk. An attempt count
/// describes one supervisor's patience with one crash loop, and a daemon that
/// restarts re-reconciles from scratch: carrying the old count over would let
/// a project come back with its budget already spent.
#[derive(Debug, Default)]
struct RestartBookkeeping {
    /// Containers whose name a copy that took this one over has: left as they are.
    replaced: std::collections::BTreeSet<String>,
    attempts: BTreeMap<String, RestartAttempts>,
    leases: BTreeMap<String, RestartLease>,
    next_lease: u64,
}

impl RestartBookkeeping {
    fn claim(&mut self, key: &str) -> Option<RestartLease> {
        if self.leases.contains_key(key) {
            return None;
        }
        self.next_lease = self.next_lease.wrapping_add(1);
        let lease = RestartLease(self.next_lease);
        self.leases.insert(key.to_string(), lease);
        Some(lease)
    }

    fn is_current(&self, key: &str, lease: RestartLease) -> bool {
        self.leases
            .get(key)
            .is_some_and(|current| *current == lease)
    }

    fn release(&mut self, key: &str, lease: RestartLease) {
        if self.is_current(key, lease) {
            self.leases.remove(key);
        }
    }

    /// Transfers control from the supervisor to an operator operation without
    /// refilling the crash-loop budget.
    fn operator_took_control(&mut self, target: Option<&str>) {
        match target {
            Some(key) => {
                self.replaced.remove(key);
                self.leases.remove(key);
                if let Some(attempt) = self.attempts.get_mut(key) {
                    attempt.due = None;
                }
            }
            None => {
                self.replaced.clear();
                self.leases.clear();
                for attempt in self.attempts.values_mut() {
                    attempt.due = None;
                }
            }
        }
    }

    fn remove(&mut self, key: &str) {
        self.attempts.remove(key);
        self.leases.remove(key);
    }
}

/// The parts that change together. One lock: a caller must never see the
/// children and the records disagree.
struct Inner {
    children: Children,
    state: DaemonState,
    restarts: RestartBookkeeping,
    /// The workers that an update took out of the file and that run until its rebuilds succeed.
    dropped: std::collections::BTreeSet<String>,
}

/// The `up` that [`Project::reconcile_locked`] runs after its restarts.
enum UpAfter<'a> {
    /// Of every declared worker except those an unconfirmed sealed stop holds, and `skip`.
    Except {
        operation_id: String,
        skip: Vec<String>,
    },
    /// Of `target` and what it depends on, or of every declared worker, as a `compose::up` of
    /// them: without a worker whose restart failed, nor one that an unconfirmed sealed stop of
    /// this edit holds. A VM this edit stopped for its adapter starts whatever `target` is, and
    /// so does one of `stopped`.
    Skipping {
        operation_id: String,
        target: Option<&'a str>,
        stopped: Vec<String>,
    },
}

/// What [`Project::reconcile_locked`] did.
struct Reconciled {
    restarted: Vec<OpResult>,
    up: OpResult,
    interrupted: bool,
}

/// One result of the parts of an operation, in their order. A worker in several parts keeps its
/// first place; a later part describes it unless that part only found it running.
fn merge_results(operation_id: String, parts: Vec<OpResult>) -> OpResult {
    let mut containers: indexmap::IndexMap<String, lifecycle::ContainerResult> =
        indexmap::IndexMap::new();
    let mut status = OpStatus::Ok;
    let mut changed = false;
    let mut primary_error = None;
    for part in parts {
        if part.status == OpStatus::Failed {
            status = OpStatus::Failed;
            if primary_error.is_none() {
                primary_error = part.primary_error;
            }
        }
        changed |= part.changed;
        for result in part.containers {
            let found_running =
                !result.changed && result.error.is_none() && result.state == ChildStatus::Ready;
            match containers.get_mut(&result.container) {
                Some(_) if found_running => {}
                Some(entry) => {
                    // A stop that is done stays a change, also when the start after it fails.
                    let changed = entry.changed || result.changed;
                    *entry = lifecycle::ContainerResult { changed, ..result };
                }
                None => {
                    containers.insert(result.container.clone(), result);
                }
            }
        }
    }
    OpResult {
        operation_id,
        status,
        changed,
        containers: containers.into_values().collect(),
        primary_error,
    }
}

/// The VMs of `vms`, which ended with their adapter, that `skip` keeps down: their entry left the
/// file by hand, and a VM boots only from an entry. Not those of `failed`, which are named already.
fn ended_op(
    operation_id: &str,
    vms: &[String],
    skip: &[String],
    failed: &[(String, crate::error::ComposeError)],
) -> Option<OpResult> {
    let ended: Vec<&String> = vms
        .iter()
        .filter(|vm| skip.contains(vm) && !failed.iter().any(|(key, _)| key == *vm))
        .collect();
    (!ended.is_empty()).then(|| stopped_op(format!("{operation_id}-stop-ended"), &ended))
}

/// The result of `stopped`, which an operation stopped and does not say otherwise.
fn stopped_op(operation_id: String, stopped: &[&String]) -> OpResult {
    let stopped = stopped.iter().map(|key| lifecycle::ContainerResult {
        container: (*key).clone(),
        state: ChildStatus::Stopped,
        changed: true,
        error: None,
    });
    OpResult {
        operation_id,
        status: OpStatus::Ok,
        changed: true,
        containers: stopped.collect(),
        primary_error: None,
    }
}

impl Project {
    /// Loads a project, adopts whatever survived a previous run, and returns
    /// it ready to be operated.
    ///
    /// `project_namespace` is already resolved by the daemon so an explicit
    /// CLI namespace cannot be lost while the project is opened.
    pub async fn open(
        daemon_namespace: &str,
        project_namespace: String,
        file: ComposeFile,
        engine: Arc<EngineClient>,
        engine_url: String,
    ) -> Result<Arc<Self>> {
        Self::open_with_shutdown(
            daemon_namespace,
            project_namespace,
            file,
            engine,
            engine_url,
            crate::shutdown::ShutdownController::default(),
        )
        .await
    }

    pub(crate) async fn open_with_shutdown(
        daemon_namespace: &str,
        project_namespace: String,
        file: ComposeFile,
        engine: Arc<EngineClient>,
        engine_url: String,
        shutdown: crate::shutdown::ShutdownController,
    ) -> Result<Arc<Self>> {
        let store = StateStore::for_project(daemon_namespace, &file.path)?;
        let file_path = file.path.clone();

        let recovered = store.load()?;
        if let Some(state) = &recovered {
            // Two compose files in one directory must not adopt each other's
            // children when they use the same namespace.
            state.check_binding(&file.path)?;
        }
        let mut state =
            recovered.unwrap_or_else(|| DaemonState::new(&file.path, &project_namespace));
        state.namespace = project_namespace.clone();
        // Saved by `reconcile_recovered` below, so a restart reuses it.
        let sandbox_token = state
            .sandbox_token
            .get_or_insert_with(|| uuid::Uuid::new_v4().simple().to_string())
            .clone();
        let log_dir = store.dir().join("logs");
        let logs = LogStore::open(log_dir.clone())
            .map_err(|source| ComposeError::Io {
                path: log_dir,
                source,
            })?
            .with_cli_namespace(project_namespace.as_str());

        let project = Arc::new(Self {
            file: RwLock::new(file),
            file_path,
            compose_namespace: daemon_namespace.to_string(),
            project_namespace,
            engine_url,
            engine,
            shutdown,
            post_runs: crate::hooks::PostRunSupervisor::default(),
            logs,
            store,
            sandbox_token,
            legacy_vms: std::sync::Mutex::new(BTreeMap::new()),
            inner: Mutex::new(Inner {
                children: BTreeMap::new(),
                state,
                restarts: RestartBookkeeping::default(),
                dropped: Default::default(),
            }),
        });

        project.reconcile_recovered().await;
        Ok(project)
    }

    /// Canonical path that identifies this project. The path never changes
    /// when the parsed declaration is refreshed.
    pub fn file_path(&self) -> &Path {
        &self.file_path
    }

    /// The file as held in memory.
    #[cfg(test)]
    pub(crate) async fn held_file(&self) -> ComposeFile {
        self.file.read().await.clone()
    }

    /// The `engine:` section of the file as held in memory.
    pub(crate) async fn held_engine(&self) -> Option<crate::config::EngineSpec> {
        self.file.read().await.engine.clone()
    }

    /// Commits the package lock and refreshes the metadata used by future starts.
    /// Existing declarations and running child supervision stay unchanged.
    /// Cancellation while waiting for the metadata lock leaves disk untouched;
    /// after it is acquired, persistence and attachment have no cancellation point.
    /// The declarations of `rewritten`, the containers the explicit VM mode was just written for
    /// (spec 7.3) and the adapter it added or updated, are taken whole from `resolved`. Another
    /// container keeps the version that it holds: a new one comes with a restart.
    pub(crate) async fn commit_prepared_packages(
        &self,
        resolved: &ComposeFile,
        prepared: &crate::lockfile::PreparedLock,
        rewritten: &[String],
    ) -> Result<()> {
        let mut current = self.file.write().await;
        // Built aside and swapped in, so a dependency cycle leaves both the lock and
        // the held file as they were.
        let mut next = current.clone();
        for key in rewritten {
            if let Some(container) = resolved.containers.get(key) {
                next.containers.insert(key.clone(), container.clone());
            }
        }
        // `up` may just have written the adapter into an already loaded project.
        if let Some(key) =
            crate::sandbox::adapter_key(resolved, crate::sandbox::adapter_name(resolved))?
            && !next.containers.contains_key(&key)
        {
            next.containers
                .insert(key.clone(), resolved.containers[&key].clone());
        }
        for (key, container) in &mut next.containers {
            let Some(source) = resolved.containers.get(key) else {
                continue;
            };
            let platform = crate::vm_binary::platform(source);
            let same = match (&container.resolved_package, &source.resolved_package) {
                (Some(held), Some(new)) => crate::registry::same_release(held, new, platform),
                (held, _) => held.is_none(),
            };
            if source.worker == container.worker && source.version == container.version && same {
                container.resolved_package = source.resolved_package.clone();
            }
        }
        crate::dag::validate_dependencies(&next)?;
        prepared.write_if_changed()?;
        *current = next;
        Ok(())
    }

    /// Adopts the selector and lock result `updated` declares for each of
    /// `keys`, without touching what runs.
    ///
    /// An update that changes no package content and no topology writes the
    /// file and the lock but restarts nothing, so nothing re-reads the file.
    /// Without this the held declaration keeps the selector the update
    /// replaced, and `compose::status` reports it until the next restart.
    /// Only a declaration whose source did not change is refreshed.
    pub(crate) async fn adopt_updated_selectors<'a>(
        &self,
        updated: &ComposeFile,
        keys: impl IntoIterator<Item = &'a String>,
    ) {
        let mut current = self.file.write().await;
        for key in keys {
            let (Some(container), Some(source)) =
                (current.containers.get_mut(key), updated.containers.get(key))
            else {
                continue;
            };
            if source.worker == container.worker {
                container.version = source.version.clone();
                container.resolved_package = source.resolved_package.clone();
            }
        }
    }

    /// Takes `fx.trust.authors` of `declared`, the compose file read again, for a start of `key`:
    /// each later start gives the ceiling of this trust. Nothing when `key` is not held, as the
    /// start then fails.
    pub(crate) async fn adopt_trusted_authors(&self, declared: &ComposeFile, key: &str) {
        let mut file = self.file.write().await;
        if file.containers.contains_key(key) {
            file.fx.trusted_authors = declared.fx.trusted_authors.clone();
        }
    }

    /// iii fx: the running workers that keep an older trust than the held file gives.
    pub(crate) async fn with_outdated_trust(&self) -> Vec<String> {
        outdated_trust(&*self.inner.lock().await, &*self.file.read().await)
    }

    /// Re-checks every ready container against the engine after the connection
    /// came back.
    ///
    /// Children get their own `startup_timeout` to reappear: their SDKs
    /// reconnect with backoff, so a container missing one second after the
    /// daemon reconnects says nothing. One that never comes back is failed and
    /// cascaded, exactly like a container that exited — from the project's side
    /// the two are the same outage.
    pub(crate) async fn reconcile_after_reconnect(&self) {
        let shutdown = self.shutdown.signal();
        if shutdown.requested() || self.engine.is_taken_over() {
            return;
        }
        daemon_line(
            &self.project_namespace,
            "engine connection restored; re-checking the project",
            Tone::Plain,
        );

        let running: Vec<(String, Duration, lifecycle::ChildIdentity)> = {
            let Some(inner) = shutdown.run(self.inner.lock()).await else {
                return;
            };
            let Some(file) = shutdown.run(self.file.read()).await else {
                return;
            };
            inner
                .children
                .iter()
                .filter(|(_, child)| {
                    matches!(
                        child.poll(),
                        crate::process::Outcome::Running | crate::process::Outcome::Unknown
                    )
                })
                .map(|(key, child)| {
                    let budget = file
                        .containers
                        .get(key)
                        .map(|container| container.startup_timeout)
                        .unwrap_or(SUPERVISION_INTERVAL);
                    (key.clone(), budget, child.identity())
                })
                .collect()
        };

        for (key, budget, identity) in running {
            // A worker that the `down` of an earlier one took with it is not lost: its record
            // stays as that stop wrote it. Nor is one that the operator started again.
            match shutdown.run(self.inner.lock()).await {
                Some(inner) if Self::same_child(&inner, &key, &identity) => {}
                Some(_) => continue,
                None => return,
            }
            match self.wait_for_reregistration(&key, budget).await {
                Some(Reregistered::Yes) => continue,
                Some(Reregistered::No) => {}
                // Its next return is another reconnect, and every container is checked then.
                Some(Reregistered::EngineAway) | None => return,
            }
            if shutdown.requested() {
                return;
            }

            // The stop and the failure are one change under one lock: a `compose::status`
            // between them would read a clean stop.
            let mut inner = self.inner.lock().await;
            // Stopped during the wait, by the `down` of what it depends on or by the operator, or
            // started again by the operator.
            if !Self::same_child(&inner, &key, &identity) {
                continue;
            }
            daemon_line(
                &self.project_namespace,
                &format!("{key} did not register again after the reconnect"),
                Tone::Warn,
            );
            self.stop_with_dependents(
                &mut inner,
                &key,
                format!("reconnect:{key}"),
                &format!("stopped because {key} failed"),
            )
            .await;
            let cancelled = shutdown.requested();
            // iii fx: an error of the `down` that no retry changes stays, such as a sealed stop
            // it did not confirm, which holds the worker until the adapter says the run ended.
            if !cancelled
                && let Some(entry) = inner.state.containers.get_mut(&key)
                && !lifecycle::holds_permanent_error(Some(entry))
            {
                entry.status = ChildStatus::Failed;
                entry.last_error =
                    Some("did not register again after the engine reconnect".to_string());
            }
            let snapshot = inner.state.clone();
            drop(inner);
            let _ = self.store.save(&snapshot);
            if cancelled {
                return;
            }
        }
    }

    /// Whether the child of `key` is still the one of `identity`.
    fn same_child(inner: &Inner, key: &str, identity: &lifecycle::ChildIdentity) -> bool {
        inner
            .children
            .get(key)
            .is_some_and(|child| child.identity() == *identity)
    }

    /// Polls the engine until `key` is registered again, the budget runs out, or
    /// the engine goes away again: a worker is not judged by an engine that is
    /// not there. Never holds the lock across the wait — `up` and `status` have to
    /// stay answerable while a reconnect settles.
    pub(crate) async fn wait_for_reregistration(
        &self,
        key: &str,
        budget: Duration,
    ) -> Option<Reregistered> {
        // None is intentional shutdown, not a registration failure. Do not
        // cascade down or persist a failure record after cancellation.
        self.shutdown
            .signal()
            .run(async {
                let deadline = tokio::time::Instant::now() + budget;
                loop {
                    match self
                        .engine
                        .is_registered_now(&self.project_namespace, key)
                        .await
                    {
                        Some(true) => return Reregistered::Yes,
                        Some(false) => {}
                        None => return Reregistered::EngineAway,
                    }
                    if tokio::time::Instant::now() >= deadline {
                        return Reregistered::No;
                    }
                    tokio::time::sleep(SUPERVISION_INTERVAL).await;
                }
            })
            .await
    }

    /// Reacts to children that ended without anybody asking them to.
    ///
    /// `up` and `down` hold the lock for their whole run, so this only ever
    /// observes the gaps between operations — a deliberate stop removes the
    /// child from the map before signalling it, and is never seen here.
    pub(crate) async fn reap_unexpected_exits(&self) {
        crate::report::in_project_scope(&self.file_path, self.reap_scoped()).await
    }

    async fn reap_scoped(&self) {
        type Dead = (
            String,
            ExitStatus,
            Option<crate::fx::seal::checks::Refusal>,
            lifecycle::ChildIdentity,
        );
        let mut dead: Vec<Dead> = {
            let inner = self.inner.lock().await;
            inner
                .children
                .iter()
                .filter_map(|(key, child)| match child.poll() {
                    crate::process::Outcome::Exited(status) => {
                        Some((key.clone(), status, child.seal_failure(), child.identity()))
                    }
                    // An adapter that does not answer says nothing about its VM.
                    crate::process::Outcome::Running | crate::process::Outcome::Unknown => None,
                })
                .collect()
        };
        // Dependencies first, as `up` starts them: a dependency restarts or cascades before what
        // depends on it, and its cascade records why a dependent that died with it exited.
        if let Ok(order) = crate::dag::topo_order(&*self.file.read().await) {
            dead.sort_by_key(|(key, ..)| order.iter().position(|k| k == key));
        }

        for (key, status, seal_failure, identity) in dead {
            // The cascade of an earlier one stopped it, or the operator started it again.
            if !Self::same_child(&*self.inner.lock().await, &key, &identity) {
                continue;
            }
            // iii fx: a sealed run is never taken over, so its failure is always this daemon's.
            if seal_failure.is_none() && self.left_to_successor(&key).await {
                continue;
            }
            let (clean_exit, reason) = Self::exit_reason(status, seal_failure.as_ref());
            // iii fx: a sealed run whose stop the adapter did not confirm is never started again by
            // a restart policy.
            let restartable = seal_failure
                .as_ref()
                .is_none_or(|failure| !crate::fx::seal::checks::PERMANENT.contains(&failure.code));
            daemon_line(
                &self.project_namespace,
                &format!("{key} {reason}"),
                if clean_exit { Tone::Plain } else { Tone::Warn },
            );

            // A container that asked to be restarted gets the first attempt
            // immediately: its dependents stay up, and the exit only cascades
            // once the budget below is spent.
            if restartable
                && self
                    .restart_config(&key)
                    .await
                    .wants_restart(status.code().unwrap_or(-1))
            {
                if let Some(lease) = self.claim_restart(&key, RestartCause::UnexpectedExit).await {
                    self.run_restart_attempt(&key, lease, RestartCause::UnexpectedExit)
                        .await;
                }
                continue;
            }

            // The check and the cascade are under one lock: an operator restart that started it
            // again since the check above runs before it or after it, never between.
            let mut inner = self.inner.lock().await;
            if !Self::same_child(&inner, &key, &identity) {
                continue;
            }
            if clean_exit {
                self.cascade_stop_locked(&mut inner, &key).await;
            } else {
                self.cascade_failure_locked(&mut inner, &key, reason).await;
            }
            let snapshot = inner.state.clone();
            drop(inner);
            let _ = self.store.save(&snapshot);
        }
    }

    /// Whether a child that exited with `status` ended cleanly, and why it ended. iii fx: a sealed
    /// run gives the code and reason of its end.
    fn exit_reason(
        status: ExitStatus,
        seal_failure: Option<&crate::fx::seal::checks::Refusal>,
    ) -> (bool, String) {
        let clean = status.success() && seal_failure.is_none();
        let reason = match seal_failure {
            Some(failure) => format!("ended: {}: {}", failure.code, failure.reason),
            None if clean => format!("exited successfully ({status})"),
            None => format!("exited unexpectedly ({status})"),
        };
        (clean, reason)
    }

    /// Takes the attempts that came due since the last tick.
    ///
    /// The waiting happens here rather than in [`Self::run_restart_attempt`] so
    /// a backoff never blocks the supervision loop, and so a project whose
    /// worker is in a crash loop does not stop the daemon noticing anything
    /// else. The tick interval is the granularity of the backoff.
    pub(crate) async fn drive_restarts(&self) {
        crate::report::in_project_scope(&self.file_path, self.drive_restarts_scoped()).await
    }

    /// Whether `key` is no longer this daemon's to restart or report: in a copy taken over, its
    /// name is the other copy's. Also while the engine does not say, until it does.
    async fn left_to_successor(&self, key: &str) -> bool {
        if self.inner.lock().await.restarts.replaced.contains(key) {
            return true;
        }
        // Refused this daemon's name: it can no longer tell, nor start anything.
        if self.engine.fatal_error().is_some() {
            return true;
        }
        let mut held = self
            .engine
            .successor_holds(
                crate::daemon::DAEMON_WORKER_NAME,
                &self.project_namespace,
                key,
            )
            .await;
        // A take-over moves the daemon's name last: a worker's may have gone before.
        if held == Some(false)
            && self
                .engine
                .name_was_handed_on(&self.project_namespace, key)
                .await
        {
            held = Some(true);
        }
        if held == Some(true) {
            let mut inner = self.inner.lock().await;
            inner.restarts.operator_took_control(Some(key));
            inner.restarts.replaced.insert(key.to_string());
        }
        held != Some(false)
    }

    /// Stops the containers whose names a later copy of this project had taken, and no other.
    pub(crate) async fn stop_taken(&self) {
        let containers: Vec<String> = self.file.read().await.containers.keys().cloned().collect();
        for key in containers.iter().rev() {
            if self.engine.was_taken(&self.project_namespace, key) {
                self.down_alone(key, "retired".to_string()).await;
            }
        }
    }

    async fn drive_restarts_scoped(&self) {
        let now = Instant::now();
        let due: Vec<String> = {
            let inner = self.inner.lock().await;
            inner
                .restarts
                .attempts
                .iter()
                .filter(|(_, attempt)| attempt.due.is_some_and(|due| due <= now))
                .map(|(key, _)| key.clone())
                .collect()
        };

        for key in due {
            if self.left_to_successor(&key).await {
                continue;
            }
            if let Some(lease) = self.claim_restart(&key, RestartCause::RetryDue).await {
                self.run_restart_attempt(&key, lease, RestartCause::RetryDue)
                    .await;
            }
        }
    }

    /// Claims the right to restart under the same lock used by operator
    /// operations. The attempt is not spent until the claim is checked again
    /// immediately before the bounce.
    async fn claim_restart(&self, key: &str, cause: RestartCause) -> Option<RestartLease> {
        let mut inner = self.inner.lock().await;
        if !Self::restart_is_eligible(&inner, key, cause, Instant::now()) {
            if matches!(cause, RestartCause::RetryDue)
                && !inner
                    .state
                    .containers
                    .get(key)
                    .is_some_and(|record| record.status == ChildStatus::Restarting)
                && let Some(attempt) = inner.restarts.attempts.get_mut(key)
            {
                attempt.due = None;
            }
            return None;
        }
        inner.restarts.claim(key)
    }

    fn restart_is_eligible(inner: &Inner, key: &str, cause: RestartCause, now: Instant) -> bool {
        match cause {
            RestartCause::UnexpectedExit => inner
                .children
                .get(key)
                .is_some_and(|child| matches!(child.poll(), crate::process::Outcome::Exited(_))),
            RestartCause::RetryDue => {
                inner
                    .state
                    .containers
                    .get(key)
                    .is_some_and(|record| record.status == ChildStatus::Restarting)
                    && inner
                        .restarts
                        .attempts
                        .get(key)
                        .is_some_and(|attempt| attempt.due.is_some_and(|due| due <= now))
            }
        }
    }

    /// One attempt: the same stop-then-start that `compose::restart` performs,
    /// so a supervised restart and an operator's restart are the same act and
    /// cannot drift apart. It also means the attempt inherits the rule that a
    /// restart touches one container and not a graph, which is what keeps the
    /// dependents up while this one is gone.
    async fn run_restart_attempt(&self, key: &str, lease: RestartLease, cause: RestartCause) {
        let restart_config = self.restart_config(key).await;
        let Some(mut inner) = self.shutdown.signal().run(self.inner.lock()).await else {
            return;
        };
        if self.shutdown.signal().requested() {
            inner.restarts.release(key, lease);
            return;
        }
        if !inner.restarts.is_current(key, lease)
            || !Self::restart_is_eligible(&inner, key, cause, Instant::now())
        {
            inner.restarts.release(key, lease);
            return;
        }

        if matches!(cause, RestartCause::UnexpectedExit)
            && inner
                .state
                .containers
                .get(key)
                .map_or(Duration::ZERO, |record| {
                    Duration::from_secs(seconds_since(record.started_at))
                })
                >= restart_config.window
        {
            inner.restarts.attempts.remove(key);
        }

        let spent = {
            let attempt = inner.restarts.attempts.entry(key.to_string()).or_default();
            if attempt.spent >= restart_config.max_attempts {
                None
            } else {
                attempt.spent += 1;
                Some(attempt.spent)
            }
        };
        let Some(spent) = spent else {
            inner.restarts.release(key, lease);
            self.report_gave_up(key, restart_config.max_attempts).await;
            // Under the lock of the check above: an operator restart that waits on it runs before
            // the give-up or after it, never between.
            let reason = Self::exhausted_reason(restart_config.max_attempts);
            self.cascade_failure_locked(&mut inner, key, reason).await;
            let snapshot = inner.state.clone();
            drop(inner);
            let _ = self.store.save(&snapshot);
            return;
        };

        daemon_line(
            &self.project_namespace,
            &format!(
                "restarting {key} (attempt {spent} of {})",
                restart_config.max_attempts
            ),
            Tone::Warn,
        );

        // Written before the start so a `compose::status` racing the attempt
        // says `restarting` rather than the `failed` this is trying to undo.
        if let Some(entry) = inner.state.containers.get_mut(key) {
            entry.status = ChildStatus::Restarting;
        }
        let restarting = inner.state.clone();
        let _ = self.store.save(&restarting);

        let result = self
            .restart_one_locked(
                &mut inner,
                key,
                format!("supervisor:{key}"),
                Some((spent, restart_config.max_attempts)),
                None,
            )
            .await;
        let ready = result
            .containers
            .iter()
            .any(|result| result.container == key && result.state == ChildStatus::Ready);
        // iii fx: a sealed start refused for a reason no retry changes, an unconfirmed stop
        // among them, gets no next attempt.
        let permanent = result
            .containers
            .iter()
            .filter(|result| result.container == key)
            .find_map(|result| result.error.clone())
            .filter(|error| crate::fx::seal::checks::PERMANENT.contains(&error.code.as_str()));
        inner.restarts.release(key, lease);
        if self.shutdown.signal().requested() {
            let snapshot = inner.state.clone();
            drop(inner);
            let _ = self.store.save(&snapshot);
            return;
        }
        if ready {
            // The record is already `Ready` and nothing more is owed. The spent
            // count survives, so a worker that comes back for a moment each
            // time still runs out of attempts.
            if let Some(attempt) = inner.restarts.attempts.get_mut(key) {
                attempt.due = None;
            }
            let snapshot = inner.state.clone();
            drop(inner);
            let _ = self.store.save(&snapshot);
            return;
        }

        // Only wait if there is something to wait for. Backing off after the
        // last attempt would hold the container in `restarting` for a wait
        // nobody is going to use, and delay the operator's answer by it.
        let next_retry = match inner.restarts.attempts.get_mut(key) {
            Some(attempt) if permanent.is_none() && attempt.spent < restart_config.max_attempts => {
                let delay = restart::backoff(&restart_config, attempt.spent);
                attempt.due = Some(Instant::now() + delay);
                Some((attempt.spent + 1, delay))
            }
            _ => None,
        };

        if next_retry.is_some()
            && let Some(entry) = inner.state.containers.get_mut(key)
        {
            entry.status = ChildStatus::Restarting;
        }
        // Emit while holding the existing project lock: down cancels retries
        // under this same lock and must not be followed by a stale waiting row.
        if let Some((next_attempt, delay)) = next_retry {
            crate::report::retry_waiting(key, next_attempt, restart_config.max_attempts, delay);
        }
        // The cascade runs under the lock of the attempt: a `compose::status` between them would
        // read the attempt's failure, then a clean stop, before the reason it gave up.
        match (next_retry, permanent) {
            (Some(_), _) => {}
            (None, Some(error)) => {
                self.cascade_failure_locked(&mut inner, key, error.message)
                    .await;
            }
            (None, None) => {
                self.report_gave_up(key, restart_config.max_attempts).await;
                self.cascade_failure_locked(
                    &mut inner,
                    key,
                    Self::exhausted_reason(restart_config.max_attempts),
                )
                .await;
            }
        }
        let snapshot = inner.state.clone();
        drop(inner);
        let _ = self.store.save(&snapshot);
    }

    /// Fails the container and takes its transitive dependents with it, under the held lock: what
    /// compose did for every unexpected exit before there was a policy, and what it still does
    /// once one has run out of attempts. The stop and the failure are one change: a
    /// `compose::status` between them would read a clean stop of a container that failed.
    async fn cascade_failure_locked(&self, inner: &mut Inner, key: &str, reason: String) {
        inner.restarts.remove(key);
        self.stop_with_dependents(
            inner,
            key,
            format!("supervisor:{key}"),
            &format!("stopped because {key} failed"),
        )
        .await;

        // After the cascade, so `down` marking everything Stopped does not
        // erase why this one went.
        if let Some(entry) = inner.state.containers.get_mut(key) {
            // iii fx: the error of a sealed stop that the cascade's `down` left (a stop the
            // adapter did not confirm, or a run whose final evidence was not delivered) stays.
            if !lifecycle::holds_permanent_error(Some(entry)) {
                entry.last_error = Some(reason);
            }
            entry.status = ChildStatus::Failed;
        }
    }

    /// Records a successful exit that its policy does not restart as stopped, under the held lock.
    async fn cascade_stop_locked(&self, inner: &mut Inner, key: &str) {
        inner.restarts.remove(key);
        self.stop_with_dependents(
            inner,
            key,
            format!("supervisor:{key}"),
            &format!("stopped because {key} stopped"),
        )
        .await;
        if let Some(entry) = inner.state.containers.get_mut(key) {
            entry.status = ChildStatus::Stopped;
            entry.last_error = None;
        }
    }

    /// The supervisor's `down` of `key` and its dependents, under the held lock. A dependent that
    /// failed stays `failed`: the stop of what it depends on does not turn its failure into a clean
    /// stop. One that had already failed keeps its error, and one that exited unsuccessfully and is
    /// not reaped yet gets the reason of its own exit. One that ran, or waited for a retry, shows
    /// `stopped` with `stopped_because` as its error.
    async fn stop_with_dependents(
        &self,
        inner: &mut Inner,
        key: &str,
        operation_id: String,
        stopped_because: &str,
    ) {
        // Cascade through the same path a targeted `down` takes: it stops
        // the dependents first and ends on the dead container itself, which
        // fires its `post_run` and drops it from the map. Leaving dependents
        // running would leave them talking to something that is gone.
        let file = self.file.read().await;
        let dependents = crate::dag::transitive_dependents(&file, key);
        drop(file);
        if !dependents.is_empty() {
            daemon_line(
                &self.project_namespace,
                &format!("stopping what depended on {key}: {}", dependents.join(", ")),
                Tone::Warn,
            );
        }
        /// What a dependent shows after the stop.
        enum Then {
            /// `failed`, with the reason of its own exit if it is not reaped yet.
            Failed(Option<String>),
            /// `stopped`, because of `key`.
            Stopped,
        }
        let then: Vec<(String, Then)> = dependents
            .into_iter()
            .filter_map(|dependent| {
                let then = match inner.children.get(&dependent) {
                    Some(child) => match child.poll() {
                        crate::process::Outcome::Exited(status) => {
                            let (clean, reason) =
                                Self::exit_reason(status, child.seal_failure().as_ref());
                            (!clean).then_some(Then::Failed(Some(reason)))?
                        }
                        crate::process::Outcome::Running | crate::process::Outcome::Unknown => {
                            Then::Stopped
                        }
                    },
                    None => match inner.state.containers.get(&dependent)?.status {
                        ChildStatus::Failed => Then::Failed(None),
                        ChildStatus::Restarting => Then::Stopped,
                        ChildStatus::Starting | ChildStatus::Ready | ChildStatus::Stopped => {
                            return None;
                        }
                    },
                };
                Some((dependent, then))
            })
            .collect();
        self.down_locked(inner, Some(key), false, operation_id)
            .await;
        for (dependent, then) in then {
            let Some(record) = inner.state.containers.get_mut(&dependent) else {
                continue;
            };
            match then {
                Then::Failed(reason) => {
                    if let Some(reason) = reason
                        && !lifecycle::holds_permanent_error(Some(record))
                    {
                        record.last_error = Some(reason);
                    }
                    record.status = ChildStatus::Failed;
                }
                // A stop that failed keeps its error.
                Then::Stopped if record.status == ChildStatus::Stopped => {
                    record.last_error = Some(stopped_because.to_string());
                }
                Then::Stopped => {}
            }
        }
    }

    /// This container's declared answer to exiting after it was ready. A
    /// container the file no longer declares gets `no`, matching `is_required`:
    /// the rule that stops is the one to fall back on.
    async fn restart_config(&self, key: &str) -> RestartConfig {
        self.file
            .read()
            .await
            .containers
            .get(key)
            .map(|container| container.restart.clone())
            .unwrap_or_default()
    }

    fn exhausted_reason(max_attempts: u32) -> String {
        format!("did not stay up after {max_attempts} restart attempts")
    }

    async fn report_gave_up(&self, key: &str, max_attempts: u32) {
        daemon_line(
            &self.project_namespace,
            &format!("{key} {}: giving up", Self::exhausted_reason(max_attempts)),
            Tone::Warn,
        );
    }

    /// Fatal registration rejection, if the engine refused this daemon —
    /// another daemon already holds this `--id`.
    pub fn fatal_error(&self) -> Option<iii_sdk::Error> {
        self.engine.fatal_error()
    }

    pub fn engine(&self) -> &EngineClient {
        &self.engine
    }

    /// Classifies every recorded child from the previous run.
    ///
    /// A survivor is adopted back into `children`, not merely reported. The
    /// handle is gone with the daemon that spawned it, so the adopted process
    /// is polled rather than waited on — but it lands in the same map as every
    /// other child, which is what `down` walks. Leaving it out was a silent
    /// leak: `stop_one` returns early on a key it does not hold, so teardown
    /// reported success over a process that kept running and kept its name.
    ///
    /// Survivors are adopted only from a compose process that is still alive:
    /// this one, reopening the project in place, or another that is about to
    /// refuse this one (see [`Project::abandon`]). A survivor of a compose that
    /// is gone was left behind by a crash, and keeping it would keep whatever
    /// configuration it started with; it is stopped and started fresh instead.
    async fn reconcile_recovered(&self) {
        let mut inner = self.inner.lock().await;
        let owner_alive = inner
            .state
            .owner
            .as_ref()
            .is_some_and(crate::state::Owner::is_alive);
        // This process: it reopens the project in place, and its children are its own.
        let owner_is_this = owner_alive
            && inner
                .state
                .owner
                .as_ref()
                .is_some_and(|owner| owner.pid == std::process::id());
        // (container, process, whether the file now seals it)
        let mut left_behind: Vec<(String, Supervised, bool)> = Vec::new();
        // iii fx: a sealed worker runs only behind its seal, never as a host process.
        let sealed: std::collections::BTreeSet<String> = self
            .file
            .read()
            .await
            .containers
            .iter()
            .filter(|(_, container)| container.fx.sealed)
            .map(|(key, _)| key.clone())
            .collect();
        let recorded: Vec<(String, crate::state::ChildRecord)> = inner
            .state
            .containers
            .iter()
            .map(|(key, record)| (key.clone(), record.clone()))
            .collect();

        for (key, record) in recorded {
            // A VM a 0.26 daemon left running, which its container has not stopped yet: the
            // record this daemon marked stopped, or failed when that stop failed, still names
            // it. It stays due to be stopped (spec 7.3, step 2), unless its owner is gone and
            // the adapter's lifeline took it.
            if let Some(vm) = record
                .vm
                .clone()
                .filter(|_| reconcile(&record) == Reconciliation::Stopped)
            {
                if owner_alive {
                    self.legacy_vms
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .insert(key.clone(), vm);
                } else if let Some(entry) = inner.state.containers.get_mut(&key) {
                    entry.vm = None;
                }
                continue;
            }
            // Only its adapter can answer for a VM that the record says may
            // still run.
            let vm = record
                .vm
                .clone()
                .filter(|_| reconcile(&record) != Reconciliation::Stopped);
            let verdict = match &vm {
                Some(vm) => crate::sandbox::vm_reconciliation(
                    owner_alive,
                    crate::sandbox::worker_status(self.engine.client(), vm, &self.sandbox_token)
                        .await,
                ),
                None => reconcile(&record),
            };
            match (verdict, record.pid, &record.birth, vm) {
                // Compose boots no VM any more: one a 0.26 daemon left running is stopped when
                // its container next starts (spec 7.3, step 2), until then it is not supervised.
                (Reconciliation::Adopt, .., Some(vm)) => {
                    daemon_line(
                        &self.project_namespace,
                        &format!(
                            "{key}: VM {} instance {}, started by Compose 0.26, still runs; it is \
                             stopped when {key} next starts",
                            vm.vm_id, vm.instance
                        ),
                        Tone::Warn,
                    );
                    self.legacy_vms
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .insert(key.clone(), vm);
                    if let Some(entry) = inner.state.containers.get_mut(&key) {
                        entry.status = ChildStatus::Stopped;
                    }
                }
                // The adapter's lifeline took it with the compose that is gone.
                (Reconciliation::Stopped, .., Some(_)) => {
                    if let Some(entry) = inner.state.containers.get_mut(&key) {
                        entry.status = ChildStatus::Stopped;
                        entry.vm = None;
                    }
                }
                (Reconciliation::Adopt, Some(pid), Some(birth), None) => {
                    match Supervised::adopt(pid, birth) {
                        Some(child) if !owner_alive => {
                            left_behind.push((key.clone(), child, sealed.contains(&key)));
                        }
                        // iii fx: it runs without the seal the file now asks for. This process
                        // stops its own. Another live compose's child is not this load's: the
                        // engine refuses this load, so the child and its record stay as they are.
                        Some(child) if sealed.contains(&key) => {
                            if owner_is_this {
                                left_behind.push((key.clone(), child, true));
                            } else {
                                daemon_line(
                                    &self.project_namespace,
                                    &format!(
                                        "{key} (pid {pid}) runs without a seal under another \
                                         compose; left to it"
                                    ),
                                    Tone::Warn,
                                );
                            }
                        }
                        Some(child) => {
                            daemon_line(
                                &self.project_namespace,
                                &format!("{key} survived (pid {pid}), adopted"),
                                Tone::Plain,
                            );
                            inner.children.insert(key.clone(), child.into());
                        }
                        // `reconcile` verified the identity a moment ago, so this
                        // means the process exited in between. Record it as gone
                        // rather than claiming an adoption that did not happen.
                        None => {
                            daemon_line(
                                &self.project_namespace,
                                &format!("{key} exited while it was being adopted"),
                                Tone::Warn,
                            );
                            if let Some(entry) = inner.state.containers.get_mut(&key) {
                                entry.status = ChildStatus::Failed;
                                entry.last_error =
                                    Some("exited while it was being adopted".to_string());
                            }
                        }
                    }
                }
                // Stopped by this daemon, or failed with its last_error saved:
                // the expected state after `down` or a failure, not an anomaly
                // worth a line.
                (Reconciliation::Stopped, ..) => {}
                (Reconciliation::Unverifiable, Some(pid), ..) => {
                    // Never signalled: the pid is alive but unproven.
                    daemon_line(
                        &self.project_namespace,
                        &format!(
                            "{key}: pid {pid} is alive but is not provably ours; left running \
                             for manual cleanup"
                        ),
                        Tone::Warn,
                    );
                    if let Some(entry) = inner.state.containers.get_mut(&key) {
                        entry.status = ChildStatus::Failed;
                        entry.last_error = Some(format!("pid {pid} could not be verified"));
                    }
                }
                // iii fx: a sealed run is never adopted, and no stop of it was confirmed: it may
                // still run. It holds the worker until its exact boot is known to have ended.
                (
                    Reconciliation::Gone | Reconciliation::Adopt | Reconciliation::Unverifiable,
                    ..,
                ) if record.sealed_run.as_ref().is_some_and(|boot| {
                    // A process ends with its Compose; Compose itself sees to one that did not.
                    owner_alive || !crate::fx::seal::native::end_left(self.store.dir(), &boot.vm_id)
                }) =>
                {
                    let error = format!(
                        "{}: the daemon stopped without confirming the end of the sealed run; it \
                         is not started again until the adapter says that it ended",
                        crate::fx::seal::checks::STOP_UNCONFIRMED
                    );
                    daemon_line(
                        &self.project_namespace,
                        &format!("{key}: {error}"),
                        Tone::Warn,
                    );
                    if let Some(entry) = inner.state.containers.get_mut(&key) {
                        entry.status = ChildStatus::Failed;
                        entry.last_error = Some(error);
                    }
                }
                // The rest is gone: a process that is not running, or a VM its
                // adapter says has exited or no longer knows.
                (
                    Reconciliation::Gone | Reconciliation::Adopt | Reconciliation::Unverifiable,
                    ..,
                ) => {
                    daemon_line(
                        &self.project_namespace,
                        &format!("{key} exited while the daemon was away"),
                        Tone::Warn,
                    );
                    if let Some(entry) = inner.state.containers.get_mut(&key) {
                        entry.status = ChildStatus::Failed;
                        entry.last_error = Some("exited while the daemon was away".to_string());
                        entry.vm = None;
                        entry.sealed_run = None;
                    }
                }
            }
        }

        if !left_behind.is_empty() {
            let file = self.file.read().await;
            futures::future::join_all(
                left_behind
                    .iter()
                    .map(|(key, child, _)| child.stop(crate::sandbox::stop_grace(&file, key))),
            )
            .await;
            drop(file);
            for (key, child, sealed) in &left_behind {
                let why = if *sealed {
                    "runs without a seal, and the file now has fx.sealed: true; stopped it, and \
                     its next start is sealed"
                } else {
                    "outlived the compose that started it; stopped it"
                };
                daemon_line(
                    &self.project_namespace,
                    &format!("{key} (pid {}) {why}", child.pid),
                    Tone::Warn,
                );
                if let Some(entry) = inner.state.containers.get_mut(key) {
                    entry.status = ChildStatus::Stopped;
                }
            }
        }
        if !owner_alive {
            inner.state.owner = Some(crate::state::Owner::current());
        }
        // Another live compose owns the project, and the engine refuses this load: its state
        // stays that compose's to write.
        if owner_alive && !owner_is_this {
            return;
        }

        let state = inner.state.clone();
        drop(inner);
        let _ = self.store.save(&state);
    }

    /// Everything this project owns on disk: its durable record, the
    /// configuration it was handed, and each container's output.
    ///
    /// Reported by `compose::status`, including when the operator relocates
    /// state with `III_COMPOSE_STATE_DIR`.
    pub fn state_dir(&self) -> &Path {
        self.store.dir()
    }

    /// Installed packages live at the root, not inside a daemon or a project:
    /// the same `state 0.21.4` serves every project on this machine, and
    /// deriving this by walking up from the state directory would silently
    /// re-scope it the next time that layout gains a level.
    fn package_cache(&self) -> PathBuf {
        StateStore::package_cache().unwrap_or_else(|_| self.store.dir().join("packages"))
    }

    pub async fn up(&self, target: Option<&str>, operation_id: String) -> OpResult {
        self.up_until_shutdown(target, operation_id.clone(), self.shutdown.signal())
            .await
            .unwrap_or_else(|| lifecycle::cancelled_op(operation_id))
    }

    /// [`Self::up`] after `down`. iii fx: a worker whose sealed stop `down` did not confirm may
    /// still run, so neither it nor what starts after it starts, and the `up` fails.
    pub(crate) async fn up_after_down(
        &self,
        target: Option<&str>,
        down: &OpResult,
        operation_id: String,
    ) -> OpResult {
        let targets: Vec<String> = {
            let file = self.file.read().await;
            let held = lifecycle::held_by_unconfirmed_stops(&file, &down.containers);
            if held.is_empty() {
                drop(file);
                return self.up(target, operation_id).await;
            }
            match target {
                Some(target) => vec![target.to_string()],
                None => file.containers.keys().cloned().collect(),
            }
            .into_iter()
            .filter(|key| !held.contains(key))
            .collect()
        };
        let mut up = self
            .up_targets_until_shutdown(&targets, operation_id.clone(), self.shutdown.signal())
            .await
            .unwrap_or_else(|| lifecycle::cancelled_op(operation_id));
        up.status = OpStatus::Failed;
        if up.primary_error.is_none() {
            up.primary_error = down.primary_error.clone();
        }
        up
    }

    pub(crate) async fn up_until_shutdown(
        &self,
        target: Option<&str>,
        operation_id: String,
        shutdown: crate::shutdown::ShutdownSignal,
    ) -> Option<OpResult> {
        self.up_planned_until_shutdown(
            target.as_ref().map(std::slice::from_ref),
            operation_id,
            shutdown,
            None,
        )
        .await
    }

    /// `up` of the whole project beside another copy of it on the same engine, taking its
    /// workers over.
    pub(crate) async fn take_over_until_shutdown(
        &self,
        operation_id: String,
        shutdown: crate::shutdown::ShutdownSignal,
        leave_running: &std::collections::BTreeSet<String>,
    ) -> Option<OpResult> {
        self.up_planned_until_shutdown(None, operation_id, shutdown, Some(leave_running))
            .await
    }

    /// Starts `targets` with the containers they depend on, in one plan: see
    /// [`lifecycle::up_targets_until_shutdown`].
    pub(crate) async fn up_targets_until_shutdown(
        &self,
        targets: &[String],
        operation_id: String,
        shutdown: crate::shutdown::ShutdownSignal,
    ) -> Option<OpResult> {
        let targets: Vec<&str> = targets.iter().map(String::as_str).collect();
        self.up_planned_until_shutdown(Some(&targets), operation_id, shutdown, None)
            .await
    }

    /// `up` of `targets` and what they depend on, or of the whole graph.
    async fn up_planned_until_shutdown(
        &self,
        targets: Option<&[&str]>,
        operation_id: String,
        shutdown: crate::shutdown::ShutdownSignal,
        take_over: Option<&std::collections::BTreeSet<String>>,
    ) -> Option<OpResult> {
        let shutdown = shutdown.or(self.shutdown.signal());
        let package_cache = self.package_cache();
        let empty_env_diagnostics = crate::config::EmptyEnvDiagnostics::default();
        let mut inner = match shutdown.run(self.inner.lock()).await {
            Some(inner) => inner,
            None => {
                report::empty_env_warnings(&empty_env_diagnostics.snapshot());
                return None;
            }
        };
        match targets {
            Some(targets) => {
                for target in targets {
                    inner.restarts.operator_took_control(Some(target));
                }
            }
            None => inner.restarts.operator_took_control(None),
        }
        let Inner {
            children, state, ..
        } = &mut *inner;
        let file = match shutdown.run(self.file.read()).await {
            Some(file) => file,
            None => {
                drop(inner);
                report::empty_env_warnings(&empty_env_diagnostics.snapshot());
                return None;
            }
        };

        let ctx = LifecycleCtx {
            shutdown: &self.shutdown,
            file: &file,
            engine: &self.engine,
            post_runs: &self.post_runs,
            compose_namespace: &self.compose_namespace,
            project_namespace: &self.project_namespace,
            engine_url: &self.engine_url,
            logs: &self.logs,
            package_cache: &package_cache,
            state_dir: self.store.dir(),
            sandbox_token: &self.sandbox_token,
            empty_env_diagnostics: &empty_env_diagnostics,
            legacy_vms: &self.legacy_vms,
            take_over,
        };

        let result = match targets {
            Some(targets) => {
                lifecycle::up_targets_until_shutdown(
                    &ctx,
                    children,
                    &mut state.containers,
                    targets,
                    operation_id,
                    shutdown,
                )
                .await
            }
            None => {
                lifecycle::up_until_shutdown(
                    &ctx,
                    children,
                    &mut state.containers,
                    None,
                    operation_id,
                    shutdown,
                )
                .await
            }
        };

        let snapshot = state.clone();
        drop(inner);
        let _ = self.store.save(&snapshot);
        report::empty_env_warnings(&empty_env_diagnostics.snapshot());
        result
    }

    /// Applies a compose-file edit without dropping supervision of unchanged
    /// containers. Existing containers whose declarations changed are
    /// restarted in place; then the normal idempotent `up` path starts only
    /// declarations that are not already running.
    pub async fn reconcile_file(
        &self,
        mut file: ComposeFile,
        restart: &[String],
        operation_id: String,
    ) -> (Vec<OpResult>, OpResult, bool) {
        let mut inner = self.inner.lock().await;
        inner.restarts.operator_took_control(None);
        let operation = crate::operation::active(&operation_id);
        let signal = self.shutdown.signal();
        let shutdown = match operation.as_ref() {
            Some(operation) => signal.or(crate::shutdown::ShutdownSignal::from_receiver(
                operation.cancellation(),
            )),
            None => signal,
        };
        self.leave_alone(&mut inner, &mut file, restart).await;
        let up = UpAfter::Except {
            operation_id: format!("{operation_id}-up"),
            skip: self.keep_undeclared(&mut file, &[]).await,
        };
        let reconciled =
            Box::pin(self.reconcile_locked(&mut inner, file, restart, up, &operation_id, shutdown))
                .await;
        let snapshot = inner.state.clone();
        drop(inner);
        let _ = self.store.save(&snapshot);
        (reconciled.restarted, reconciled.up, reconciled.interrupted)
    }

    /// The running workers that a call which reads `file` and restarts `restart` leaves alone:
    /// nothing of theirs changes before a restart. Their files in `.iii/workers/`, their entry in
    /// `.packages.json`, and their declaration here stay as they are, together. One that runs what
    /// `file` says is one of them only when `.packages.json` lost its entry: else its files follow
    /// the lock, as after a failed update that a person took back. A VM that goes down with a
    /// restarted adapter is not.
    pub(crate) async fn left_alone(
        &self,
        file: &ComposeFile,
        restart: &[String],
    ) -> std::collections::BTreeSet<String> {
        let inner = self.inner.lock().await;
        self.left_alone_locked(&inner, file, restart).await
    }

    async fn left_alone_locked(
        &self,
        inner: &Inner,
        file: &ComposeFile,
        restart: &[String],
    ) -> std::collections::BTreeSet<String> {
        let vms = self.vms_hosted_by_any(inner, restart).await;
        let held = self.file.read().await;
        // One that a 0.26 daemon started has no declaration that can start again.
        let startable = |key: &String| {
            let container = held.containers.get(key);
            !container.is_some_and(|held_one| crate::sandbox::migration_due(&held, held_one))
        };
        let packages = crate::registry::read_project_packages(&file.base_dir);
        let packages = packages.ok().flatten().unwrap_or_default().containers;
        let left = |key: &&String| match file.containers.get(*key) {
            None => true,
            Some(after) => {
                let same = started(&inner.state, key).is_some_and(|ran| edit::same(ran, after));
                !(same && packages.contains_key(*key)) && !vms.contains(key) && startable(key)
            }
        };
        let running = inner.children.keys().filter(|key| runs(inner, key));
        let running = running.filter(|key| !restart.contains(key));
        running.filter(left).cloned().collect()
    }

    /// Makes `file`, which a call that restarts `restart` read, the one to hold after it: those of
    /// [`Self::left_alone`] that run something else keep their declaration. A dependency that left
    /// the file leaves those workers too. The engine that runs keeps its section.
    async fn leave_alone(&self, inner: &mut Inner, file: &mut ComposeFile, restart: &[String]) {
        // Declared again: if it leaves the file once more, that is another edit.
        inner
            .dropped
            .retain(|key| !file.containers.contains_key(key));
        let left = self.left_alone_locked(inner, file, restart).await;
        let held = self.file.read().await;
        file.engine.clone_from(&held.engine);
        for key in &left {
            if let (Some(container), Some(held)) =
                (file.containers.get_mut(key), held.containers.get(key))
                && !started(&inner.state, key).is_some_and(|ran| edit::same(ran, container))
            {
                let start_after = std::mem::take(&mut container.start_after);
                *container = held.clone();
                container.start_after = start_after;
            }
        }
    }

    /// Holds `file`, for a call that restarts nothing and starts workers that do not run.
    pub(crate) async fn hold(&self, mut file: ComposeFile) {
        let mut inner = self.inner.lock().await;
        self.leave_alone(&mut inner, &mut file, &[]).await;
        self.keep_undeclared(&mut file, &[]).await;
        *self.file.write().await = file;
    }

    /// Holds what `file` declares for each of `keys` that runs, with the trust of `file`: its files
    /// in `.iii/workers/` are the new ones already, and a rebuild that did not finish keeps it from
    /// its restart. Its new dependencies come with that restart.
    pub(crate) async fn hold_unbuilt(&self, file: &ComposeFile, keys: &[String]) {
        let inner = self.inner.lock().await;
        let mut held = self.file.write().await;
        let ComposeFile { containers, fx, .. } = &mut *held;
        for key in keys.iter().filter(|key| runs(&inner, key)) {
            if let (Some(held), Some(container)) =
                (containers.get_mut(key), file.containers.get(key))
            {
                let start_after = std::mem::take(&mut held.start_after);
                *held = container.clone();
                held.start_after = start_after;
                fx.trusted_authors.clone_from(&file.fx.trusted_authors);
            }
        }
    }

    /// An update took `keys` out of the file: they end once its rebuilds succeed, in this call or
    /// in a retry of it. One that a person took out waits for the next `compose::up`.
    pub(crate) async fn drop_after_rebuilds(&self, keys: impl IntoIterator<Item = String>) {
        self.inner.lock().await.dropped.extend(keys);
    }

    /// What is left of [`Self::drop_after_rebuilds`] and `file` does not declare, dependents first.
    /// One that a worker which stays was started after waits for the next `compose::up` too.
    pub(crate) async fn dropped(&self, file: &ComposeFile) -> Vec<String> {
        let inner = self.inner.lock().await;
        let held = self.file.read().await;
        let ends = |key: &&String| {
            held.containers.contains_key(*key) && !file.containers.contains_key(*key)
        };
        let mut ending: std::collections::BTreeSet<&str> = inner
            .dropped
            .iter()
            .filter(ends)
            .map(String::as_str)
            .collect();
        let needed = |ending: &std::collections::BTreeSet<&str>| {
            let staying = inner.children.keys().filter(|key| runs(&inner, key));
            let staying = staying.filter(|key| !ending.contains(key.as_str()));
            let mut needs = staying
                .filter_map(|key| started(&inner.state, key))
                .flat_map(|ran| &ran.start_after);
            needs.find(|need| ending.contains(need.as_str()))
        };
        while let Some(need) = needed(&ending) {
            ending.remove(need.as_str());
        }
        crate::daemon::removal_order(&held, &ending).unwrap_or_default()
    }

    /// Refuses a restart of `key` whose declaration here cannot start any more, before it stops.
    pub(crate) async fn check_held(&self, key: &str) -> Result<()> {
        let file = self.file.read().await;
        match file.containers.get(key) {
            Some(container) => crate::manifest::check_start(&file, key, container),
            None => Ok(()),
        }
    }

    /// The containers of the file this project holds.
    pub(crate) async fn held_keys(&self) -> std::collections::BTreeSet<String> {
        self.file.read().await.containers.keys().cloned().collect()
    }

    /// Puts into `file`, which a `compose::add` or a `compose::remove` of `removed` makes the held
    /// one, each worker that a person took out of the file on disk, so that the next `compose::up`
    /// removes it. Returns them: that call must not start them.
    async fn keep_undeclared(&self, file: &mut ComposeFile, removed: &[String]) -> Vec<String> {
        let held = self.file.read().await;
        let kept: Vec<String> = held
            .containers
            .keys()
            .filter(|key| !file.containers.contains_key(*key) && !removed.contains(key))
            .cloned()
            .collect();
        for key in &kept {
            let mut container = held.containers[key].clone();
            container
                .start_after
                .retain(|need| file.containers.contains_key(need) || kept.contains(need));
            file.containers.insert(key.clone(), container);
        }
        kept
    }

    /// `compose::up` of the project as `declared`, the compose file read again: the edit since
    /// the file this project holds is applied first, then `target` and what it depends on start,
    /// or every declared worker. The file is validated whole before this call.
    ///
    /// A worker the file no longer declares is removed as `compose::remove` removes it, against
    /// its old declaration; its VM keeps its data. A worker whose declaration changed restarts,
    /// dependencies first. Then `declared` is the file this project holds, and the `up` starts
    /// what does not run, new workers included, except a worker whose restart here failed. A
    /// worker that did not change keeps running untouched.
    ///
    /// With a `target`, only the changed workers it starts restart; another changed worker keeps
    /// running its previous declaration until an `up` that starts it. `held_back` are changed
    /// workers whose rebuild failed (`unbuilt`): they keep running too.
    pub(crate) async fn up_declared_until_shutdown(
        &self,
        mut declared: ComposeFile,
        target: Option<&str>,
        held_back: &std::collections::BTreeSet<String>,
        unbuilt: Vec<OpResult>,
        operation_id: String,
        shutdown: crate::shutdown::ShutdownSignal,
    ) -> Option<OpResult> {
        // Refused as an `up` of an unknown target is, before the edit stops anything.
        if let Some(target) = target
            && !declared.containers.contains_key(target)
        {
            let error = crate::error::ComposeError::UnknownContainer {
                container: target.to_string(),
            };
            return Some(lifecycle::failed_op(operation_id, Some(target), &error));
        }
        let shutdown = shutdown.or(self.shutdown.signal());
        let mut inner = shutdown.run(self.inner.lock()).await?;
        let mut edit = self.edit_locked(&inner, &declared, target).await;
        edit.restart.retain(|key| !held_back.contains(key));
        self.leave_alone(&mut inner, &mut declared, &edit.touched())
            .await;
        if edit.is_empty() {
            // Nothing a running worker runs changed: what only the file holds, such as
            // `stop_timeout`, applies from now on, and a worker that does not run starts from it.
            *self.file.write().await = declared;
            drop(inner);
            let up = self
                .up_until_shutdown(target, operation_id.clone(), shutdown)
                .await?;
            if unbuilt.is_empty() {
                return Some(up);
            }
            return Some(merge_results(
                operation_id,
                unbuilt.into_iter().chain([up]).collect(),
            ));
        }
        match target {
            None => inner.restarts.operator_took_control(None),
            Some(target) => {
                let mut touched: std::collections::BTreeSet<String> =
                    edit.restart.iter().chain(&edit.removed).cloned().collect();
                touched.extend(self.vms_hosted_by_any(&inner, &edit.restart).await);
                touched.extend(self.vms_hosted_by_any(&inner, &edit.removed).await);
                touched.insert(target.to_string());
                for key in &touched {
                    inner.restarts.operator_took_control(Some(key));
                }
            }
        }
        // Boxed, as the stops and starts of several workers make a deep future.
        let (mut results, stopped) =
            Box::pin(self.remove_undeclared_locked(&mut inner, &edit.removed, &operation_id)).await;
        let up = UpAfter::Skipping {
            operation_id: operation_id.clone(),
            target,
            stopped,
        };
        let reconciled = Box::pin(self.reconcile_locked(
            &mut inner,
            declared,
            &edit.restart,
            up,
            &operation_id,
            shutdown,
        ))
        .await;
        let snapshot = inner.state.clone();
        drop(inner);
        let _ = self.store.save(&snapshot);
        if reconciled.interrupted {
            return None;
        }
        results.splice(0..0, unbuilt);
        results.extend(reconciled.restarted);
        results.push(reconciled.up);
        Some(merge_results(operation_id, results))
    }

    /// The edit a `compose::up` of `target` applies to this project as `declared`, before any
    /// rebuild of it: see [`Self::up_declared_until_shutdown`].
    pub(crate) async fn pending_edit(
        &self,
        declared: &ComposeFile,
        target: Option<&str>,
        shutdown: &crate::shutdown::ShutdownSignal,
    ) -> Option<edit::Edit> {
        let inner = shutdown
            .clone()
            .or(self.shutdown.signal())
            .run(self.inner.lock())
            .await?;
        Some(self.edit_locked(&inner, declared, target).await)
    }

    /// The workers that run here from another declaration than `file` gives them.
    pub(crate) async fn outdated(&self, file: &ComposeFile) -> Vec<String> {
        let inner = self.inner.lock().await;
        self.edit_locked(&inner, file, None).await.restart
    }

    /// The edit to `declared` for an `up` of `target`.
    async fn edit_locked(
        &self,
        inner: &Inner,
        declared: &ComposeFile,
        target: Option<&str>,
    ) -> edit::Edit {
        let held = self.file.read().await;
        // A worker with no known declaration that this load adopted from another live compose is
        // that compose's to restart.
        let owner = inner.state.owner.as_ref();
        let theirs = owner.is_some_and(crate::state::Owner::is_another_alive);
        let running = inner
            .children
            .keys()
            .filter(|key| runs(inner, key))
            .map(|key| (key.clone(), started(&inner.state, key).cloned()))
            .filter(|(_, started)| started.is_some() || !theirs)
            .collect();
        // iii fx: whichever call read the file first, a trust that is gone ends here.
        let outdated_trust = outdated_trust(inner, declared).into_iter().collect();
        let mut edit = edit::Edit::of(&held, declared, &outdated_trust, &running);
        edit.within(declared, target);
        edit
    }

    /// Removes `removed`, which the file no longer declares, against the file this project
    /// still holds: dependents first, as `compose::remove` removes a worker, keeping the data of
    /// its VM. The VMs of a removed adapter stop first, and are returned: the `up` after the edit
    /// starts them.
    async fn remove_undeclared_locked(
        &self,
        inner: &mut Inner,
        removed: &[String],
        operation_id: &str,
    ) -> (Vec<OpResult>, Vec<String>) {
        if removed.is_empty() {
            return (Vec::new(), Vec::new());
        }
        let package_cache = self.package_cache();
        let empty_env_diagnostics = crate::config::EmptyEnvDiagnostics::default();
        let vms: Vec<String> = self
            .vms_hosted_by_any(inner, removed)
            .await
            .into_iter()
            .filter(|vm| !removed.contains(vm))
            .collect();
        let Inner {
            children,
            state,
            restarts,
            ..
        } = inner;
        let file = self.file.read().await;
        let ctx = LifecycleCtx {
            shutdown: &self.shutdown,
            file: &file,
            engine: &self.engine,
            post_runs: &self.post_runs,
            compose_namespace: &self.compose_namespace,
            project_namespace: &self.project_namespace,
            engine_url: &self.engine_url,
            logs: &self.logs,
            package_cache: &package_cache,
            state_dir: self.store.dir(),
            sandbox_token: &self.sandbox_token,
            empty_env_diagnostics: &empty_env_diagnostics,
            legacy_vms: &self.legacy_vms,
            take_over: None,
        };
        let mut failed_stops = Vec::new();
        for vm in vms.iter().rev() {
            if let Some(error) =
                lifecycle::stop_for_up(&ctx, children, &mut state.containers, vm).await
            {
                failed_stops.push((vm.clone(), error));
            }
        }
        let mut stopped = Vec::with_capacity(removed.len() + 1);
        stopped.extend(lifecycle::unconfirmed_stops_op(
            format!("{operation_id}-stop-vms"),
            &failed_stops,
        ));
        for (index, key) in removed.iter().enumerate() {
            stopped.push(
                lifecycle::remove_one(
                    &ctx,
                    children,
                    &mut state.containers,
                    key,
                    format!("{operation_id}-remove-{index}"),
                    false,
                )
                .await,
            );
            restarts.remove(key);
        }
        drop(file);
        report::empty_env_warnings(&empty_env_diagnostics.snapshot());
        (stopped, vms)
    }

    /// Makes `file` the file this project holds, restarts `restart` in dependency order, then
    /// runs the `up` that `after` says. The caller holds `inner` and saves the state.
    async fn reconcile_locked(
        &self,
        inner: &mut Inner,
        file: ComposeFile,
        restart: &[String],
        after: UpAfter<'_>,
        operation_id: &str,
        shutdown: crate::shutdown::ShutdownSignal,
    ) -> Reconciled {
        let package_cache = self.package_cache();
        let empty_env_diagnostics = crate::config::EmptyEnvDiagnostics::default();
        let (declared, mut held) = {
            let mut current = self.file.write().await;
            let declared: std::collections::BTreeSet<String> =
                current.containers.keys().cloned().collect();
            (declared, std::mem::replace(&mut *current, file))
        };
        let vms = self.vms_hosted_by_any(inner, restart).await;
        let Inner {
            children, state, ..
        } = inner;
        // An earlier call can hold a declaration that the worker did not start from yet.
        for key in restart.iter().filter(|key| child_runs(children, key)) {
            if let Some(started) = started(state, key).cloned() {
                held.containers.insert(key.clone(), started);
            }
        }
        // A worker that the edit moves out of its own VM: the start of its new declaration does
        // not look for that VM, which still holds its name. Stopped against the declaration it
        // ran.
        let mut failed_stops = Vec::new();
        let leaving: Vec<&String> = {
            let file = self.file.read().await;
            restart
                .iter()
                .filter(|key| {
                    crate::sandbox::runs_own_vm(&held, key)
                        && !crate::sandbox::runs_own_vm(&file, key)
                })
                .collect()
        };
        if !leaving.is_empty() {
            let ctx = LifecycleCtx {
                shutdown: &self.shutdown,
                file: &held,
                engine: &self.engine,
                post_runs: &self.post_runs,
                compose_namespace: &self.compose_namespace,
                project_namespace: &self.project_namespace,
                engine_url: &self.engine_url,
                logs: &self.logs,
                package_cache: &package_cache,
                state_dir: self.store.dir(),
                sandbox_token: &self.sandbox_token,
                empty_env_diagnostics: &empty_env_diagnostics,
                legacy_vms: &self.legacy_vms,
                take_over: None,
            };
            for key in leaving {
                if let Some(error) =
                    lifecycle::stop_leaving_vm(&ctx, children, &mut state.containers, key).await
                {
                    failed_stops.push((key.clone(), error));
                }
            }
        }
        drop(held);
        let file = self.file.read().await;
        let ctx = LifecycleCtx {
            shutdown: &self.shutdown,
            file: &file,
            engine: &self.engine,
            post_runs: &self.post_runs,
            compose_namespace: &self.compose_namespace,
            project_namespace: &self.project_namespace,
            engine_url: &self.engine_url,
            logs: &self.logs,
            package_cache: &package_cache,
            state_dir: self.store.dir(),
            sandbox_token: &self.sandbox_token,
            empty_env_diagnostics: &empty_env_diagnostics,
            legacy_vms: &self.legacy_vms,
            take_over: None,
        };

        // A worker that needs one this edit adds, or a VM whose adapter does not run, cannot
        // restart before it: it stops here, and the `up` below starts both in their order. One
        // whose dependency ran before and failed or ended restarts as ever. Nor when one of them
        // may still run after a stop nobody confirmed: the holds below decide about those.
        let adapter = crate::sandbox::adapter_key(&file, crate::sandbox::adapter_name(&file))
            .ok()
            .flatten();
        let late: Vec<&String> = restart
            .iter()
            // Cancelled: each keeps running its previous declaration.
            .filter(|key| !shutdown.requested() && !vms.contains(key))
            .filter(|key| {
                let mut needs = crate::dag::dependency_closure(&file, key);
                needs.remove(*key);
                let unconfirmed =
                    |key| lifecycle::holds_unconfirmed_stop(state.containers.get(key));
                !unconfirmed(*key)
                    && !needs.iter().any(unconfirmed)
                    && needs.iter().any(|need| {
                        !child_runs(children, need)
                            && (!state.containers.contains_key(need)
                                || adapter.as_ref() == Some(need))
                    })
            })
            .collect();
        // A VM ends with its adapter, so one being restarted stops them first, and the `up` below
        // boots them on its replacement. This one lock keeps the reaper from seeing them gone.
        let mut interrupted = false;
        let mut stopped_late = Vec::with_capacity(late.len());
        for vm in vms.iter().chain(late.iter().copied()).rev() {
            let stop = if late.contains(&vm) {
                // Cancelled during the stop of another one: this one keeps running its previous
                // declaration.
                if shutdown.requested() {
                    interrupted = true;
                    continue;
                }
                // `compose::add` restarts also a worker that does not run.
                if children.contains_key(vm) {
                    stopped_late.push(vm);
                }
                lifecycle::stop_edited_for_up(&ctx, children, &mut state.containers, vm).await
            } else {
                lifecycle::stop_for_up(&ctx, children, &mut state.containers, vm).await
            };
            if let Some(error) = stop {
                failed_stops.push((vm.clone(), error));
            }
        }
        // Until its restart puts another record in its place: cancelled before that, the next add
        // or update finishes it.
        for key in restart {
            if let Some(record) = state.containers.get_mut(key) {
                record.update_pending = true;
            }
        }
        let mut restarted = Vec::with_capacity(restart.len() + 2);
        // Said even when the `up` below never reaches them, as after the failure of what they need.
        if !stopped_late.is_empty() {
            let operation_id = format!("{operation_id}-stop-edited");
            restarted.push(stopped_op(operation_id, &stopped_late));
        }
        if let UpAfter::Except { skip, .. } = &after {
            restarted.extend(ended_op(operation_id, &vms, skip, &failed_stops));
        }
        restarted.extend(lifecycle::unconfirmed_stops_op(
            format!("{operation_id}-stop-vms"),
            &failed_stops,
        ));
        // iii fx: a sealed worker whose stop the adapter did not confirm may still run. This edit
        // starts no new run of it, nor of what starts after it: held before each restart.
        let mut fresh = lifecycle::held_by_unconfirmed_stops(
            &file,
            restarted.iter().flat_map(|result| &result.containers),
        );
        // A hold from an earlier operation too. One of a key this edit restarts is not: that
        // restart settles it first, as a dependency restarts before its dependents. Nor one of a
        // key this edit adds: the `up` below settles it first.
        let mut earlier = std::collections::BTreeSet::new();
        for (key, record) in &state.containers {
            if lifecycle::holds_unconfirmed_stop(Some(record)) && !restart.contains(key) {
                if declared.contains(key) {
                    earlier.insert(key.clone());
                }
                earlier.extend(crate::dag::transitive_dependents(&file, key));
            }
        }
        // Dependencies first: a dependent's restart waits until its dependency's stop is known.
        let rank: BTreeMap<String, usize> = crate::dag::topo_order(&file)
            .unwrap_or_default()
            .into_iter()
            .enumerate()
            .map(|(rank, key)| (key, rank))
            .collect();
        let mut keys: Vec<&String> = restart
            .iter()
            .filter(|key| !vms.contains(key) && !late.contains(key))
            .collect();
        keys.sort_by_key(|key| rank.get(*key).copied().unwrap_or(usize::MAX));
        for key in keys {
            if interrupted {
                break;
            }
            let restart_operation_id = format!("{operation_id}-restart-{key}");
            let result = if fresh.contains(key) || earlier.contains(key) {
                Some(
                    lifecycle::stop_held(
                        &ctx,
                        children,
                        &mut state.containers,
                        key,
                        restart_operation_id,
                    )
                    .await,
                )
            } else {
                lifecycle::restart_one_until_shutdown(
                    &ctx,
                    children,
                    &mut state.containers,
                    key,
                    restart_operation_id,
                    shutdown.clone(),
                )
                .await
            };
            let Some(result) = result else {
                // Interrupted before its stop: it still runs its previous declaration.
                interrupted = true;
                break;
            };
            fresh.extend(lifecycle::held_by_unconfirmed_stops(
                &file,
                &result.containers,
            ));
            restarted.push(result);
        }
        let up = match after {
            UpAfter::Except { operation_id, .. } if interrupted => {
                lifecycle::cancelled_op(operation_id)
            }
            UpAfter::Skipping { operation_id, .. } if interrupted => {
                lifecycle::cancelled_op(operation_id)
            }
            UpAfter::Except { operation_id, skip } => {
                let held = fresh.union(&earlier).cloned().chain(skip).collect();
                let result = lifecycle::up_except_until_shutdown(
                    &ctx,
                    children,
                    &mut state.containers,
                    &held,
                    operation_id.clone(),
                    shutdown,
                )
                .await;
                interrupted = result.is_none();
                result.unwrap_or_else(|| lifecycle::cancelled_op(operation_id))
            }
            UpAfter::Skipping {
                operation_id,
                target,
                stopped,
            } => {
                // A worker whose restart failed stays failed: this `up` does not start it again.
                // One that is required fails the call, so what starts after it does not start, as
                // after the required failure of any `up`. A hold from an earlier operation is not
                // skipped: as any `up`, this one asks the adapter whether that run ended before it
                // starts the worker.
                let mut skip = fresh;
                for result in &restarted {
                    for container in &result.containers {
                        // One that only stopped above starts now, whatever its stop said: `fresh`
                        // holds those that may still run.
                        if container.state != ChildStatus::Failed
                            || !restart.contains(&container.container)
                            || late.contains(&&container.container)
                        {
                            continue;
                        }
                        skip.insert(container.container.clone());
                        if result.status == OpStatus::Failed {
                            skip.extend(crate::dag::transitive_dependents(
                                &file,
                                &container.container,
                            ));
                        }
                    }
                }
                let targets: Option<Vec<&str>> = target.map(|target| {
                    std::iter::once(target)
                        .chain(vms.iter().chain(&stopped).map(String::as_str))
                        .chain(late.iter().map(|key| key.as_str()))
                        .filter(|key| file.containers.contains_key(*key))
                        .collect()
                });
                let result = lifecycle::up_skipping_until_shutdown(
                    &ctx,
                    children,
                    &mut state.containers,
                    targets.as_deref(),
                    &skip,
                    operation_id.clone(),
                    shutdown,
                )
                .await;
                interrupted = result.is_none();
                result.unwrap_or_else(|| lifecycle::cancelled_op(operation_id))
            }
        };

        drop(file);
        report::empty_env_warnings(&empty_env_diagnostics.snapshot());
        Reconciled {
            restarted,
            up,
            interrupted,
        }
    }

    /// Applies removals without dropping supervision of surviving containers.
    ///
    /// Removed workers are stopped against the old declaration so their cleanup
    /// hooks and environments are still available. The validated new declaration
    /// then replaces the held file, and normal idempotent `up` starts only
    /// anything that was already missing.
    pub async fn reconcile_removals(
        &self,
        mut file: ComposeFile,
        removed: &[String],
        operation_id: String,
        prune: bool,
    ) -> (Vec<OpResult>, OpResult) {
        let package_cache = self.package_cache();
        let empty_env_diagnostics = crate::config::EmptyEnvDiagnostics::default();
        let mut inner = self.inner.lock().await;
        inner.restarts.operator_took_control(None);
        let vms = self.vms_hosted_by_any(&inner, removed).await;
        self.leave_alone(&mut inner, &mut file, removed).await;
        let skip = self.keep_undeclared(&mut file, removed).await;
        let Inner {
            children,
            state,
            restarts,
            ..
        } = &mut *inner;

        let stopped = {
            let current = self.file.read().await;
            let ctx = LifecycleCtx {
                shutdown: &self.shutdown,
                file: &current,
                engine: &self.engine,
                post_runs: &self.post_runs,
                compose_namespace: &self.compose_namespace,
                project_namespace: &self.project_namespace,
                engine_url: &self.engine_url,
                logs: &self.logs,
                package_cache: &package_cache,
                state_dir: self.store.dir(),
                sandbox_token: &self.sandbox_token,
                empty_env_diagnostics: &empty_env_diagnostics,
                legacy_vms: &self.legacy_vms,
                take_over: None,
            };
            // Removing an adapter that a VM still needs generates it again: as in
            // `reconcile_file`, its VMs stop first and the `up` below boots them on it.
            let mut failed_stops = Vec::new();
            for vm in vms.iter().rev().filter(|vm| !removed.contains(vm)) {
                if let Some(error) =
                    lifecycle::stop_for_up(&ctx, children, &mut state.containers, vm).await
                {
                    failed_stops.push((vm.clone(), error));
                }
            }
            let mut stopped = Vec::with_capacity(removed.len() + 2);
            stopped.extend(ended_op(&operation_id, &vms, &skip, &failed_stops));
            stopped.extend(lifecycle::unconfirmed_stops_op(
                format!("{operation_id}-stop-vms"),
                &failed_stops,
            ));
            for (index, worker) in removed.iter().enumerate() {
                stopped.push(
                    lifecycle::remove_one(
                        &ctx,
                        children,
                        &mut state.containers,
                        worker,
                        format!("{operation_id}-remove-{index}"),
                        prune,
                    )
                    .await,
                );
                restarts.remove(worker);
            }
            stopped
        };

        {
            let mut current = self.file.write().await;
            *current = file;
        }
        let file = self.file.read().await;
        let ctx = LifecycleCtx {
            shutdown: &self.shutdown,
            file: &file,
            engine: &self.engine,
            post_runs: &self.post_runs,
            compose_namespace: &self.compose_namespace,
            project_namespace: &self.project_namespace,
            engine_url: &self.engine_url,
            logs: &self.logs,
            package_cache: &package_cache,
            state_dir: self.store.dir(),
            sandbox_token: &self.sandbox_token,
            empty_env_diagnostics: &empty_env_diagnostics,
            legacy_vms: &self.legacy_vms,
            take_over: None,
        };
        // iii fx: as in `reconcile_file`, no new run of a worker whose sealed stop was not
        // confirmed, nor of what starts after it.
        let mut held = lifecycle::held_by_unconfirmed_stops(
            &file,
            stopped.iter().flat_map(|result| &result.containers),
        );
        held.extend(skip);
        let up_operation_id = format!("{operation_id}-up");
        let up = lifecycle::up_except_until_shutdown(
            &ctx,
            children,
            &mut state.containers,
            &held,
            up_operation_id.clone(),
            self.shutdown.signal(),
        )
        .await
        .unwrap_or_else(|| lifecycle::cancelled_op(up_operation_id));

        let snapshot = state.clone();
        drop(file);
        drop(inner);
        let _ = self.store.save(&snapshot);
        report::empty_env_warnings(&empty_env_diagnostics.snapshot());
        (stopped, up)
    }

    /// Bounces one container. See [`lifecycle::restart_one`] for why this does
    /// not take the container's graph with it.
    ///
    /// The sandbox adapter is the exception: its VMs end with it, so restarting
    /// it is the operator's act on them too. They follow it under this one lock,
    /// so the reaper never sees them gone and their restart budget pays nothing,
    /// whether the adapter comes back or they fail with it.
    pub async fn restart_one(&self, key: &str, operation_id: String) -> OpResult {
        self.restart_one_with_signal(key, operation_id, None).await
    }

    /// Restarts preparation's replaced adapter, draining owned children on cancellation.
    pub(crate) async fn restart_one_until_shutdown(
        &self,
        key: &str,
        operation_id: String,
        shutdown: crate::shutdown::ShutdownSignal,
    ) -> OpResult {
        self.restart_one_with_signal(key, operation_id, Some(shutdown))
            .await
    }

    async fn restart_one_with_signal(
        &self,
        key: &str,
        operation_id: String,
        shutdown: Option<crate::shutdown::ShutdownSignal>,
    ) -> OpResult {
        let mut inner = match &shutdown {
            Some(signal) => match signal.run(self.inner.lock()).await {
                Some(inner) => inner,
                None => return lifecycle::cancelled_op(operation_id),
            },
            None => self.inner.lock().await,
        };
        let vms = self.vms_hosted_by(&inner, key).await;
        inner.restarts.operator_took_control(Some(key));
        for vm in &vms {
            inner.restarts.operator_took_control(Some(vm));
        }
        let running = inner
            .state
            .containers
            .get(key)
            .map(|record| (record.pid, record.update_pending));
        // One under a shutdown signal is part of a start, which applies an edit of the adapter:
        // cancelled before it begins, that edit is still to do.
        if shutdown.is_some()
            && let Some(record) = inner.state.containers.get_mut(key)
        {
            record.update_pending = true;
        }
        let mut result = self
            .restart_one_locked(
                &mut inner,
                key,
                operation_id.clone(),
                None,
                shutdown.clone(),
            )
            .await;

        let up = result
            .containers
            .iter()
            .find(|it| it.container == key && it.state == ChildStatus::Ready);
        // One whose replacement failed runs as it was, and its VMs with it.
        let ready = up.is_some_and(|it| it.changed);
        // A restart somebody asked for leaves no edit undone when it fails.
        if !ready
            && shutdown.is_none()
            && let Some((pid, pending)) = running
            && let Some(record) = inner.state.containers.get_mut(key)
            && record.pid == pid
        {
            record.update_pending = pending;
        }
        if ready {
            // iii fx: what starts after a VM whose sealed stop was not confirmed only stops.
            let mut held = std::collections::BTreeSet::new();
            for vm in &vms {
                let bounced = if held.contains(vm) {
                    self.stop_held_locked(&mut inner, vm, operation_id.clone())
                        .await
                } else {
                    self.restart_one_locked(
                        &mut inner,
                        vm,
                        operation_id.clone(),
                        None,
                        shutdown.clone(),
                    )
                    .await
                };
                held.extend(lifecycle::held_by_unconfirmed_stops(
                    &*self.file.read().await,
                    &bounced.containers,
                ));
                result.changed |= bounced.changed;
                result.containers.extend(bounced.containers);
                if bounced.status == OpStatus::Failed {
                    result.status = OpStatus::Failed;
                    result.primary_error = result.primary_error.or(bounced.primary_error);
                }
            }
        } else if !vms.is_empty()
            && !self.shutdown.signal().requested()
            // Cancelled before its stop, the adapter still runs, and its VMs with it.
            && !runs(&inner, key)
        {
            daemon_line(
                &self.project_namespace,
                &format!(
                    "{key} did not come back, so these were not restarted: {}",
                    vms.join(", ")
                ),
                Tone::Warn,
            );
            self.fail_vms_of_lost_adapter(&mut inner, key, &vms, &mut result)
                .await;
        }

        let snapshot = inner.state.clone();
        drop(inner);
        let _ = self.store.save(&snapshot);
        result
    }
}

/// iii fx: the workers of `inner` that run with another ceiling than `file` gives them.
fn outdated_trust(inner: &Inner, file: &ComposeFile) -> Vec<String> {
    let records = inner.state.containers.iter();
    records
        .filter(|(key, record)| {
            runs(inner, key) && crate::fx::trust::is_outdated(file, key, record)
        })
        .map(|(key, _)| key.clone())
        .collect()
}

/// The declaration that running container `key` started from. `None` for an adopted one.
fn started<'a>(state: &'a DaemonState, key: &str) -> Option<&'a crate::config::Container> {
    state.containers.get(key)?.started.as_deref()
}

/// Whether container `key` has a process that has not exited.
fn runs(inner: &Inner, key: &str) -> bool {
    child_runs(&inner.children, key)
}

/// [`runs`], for a caller that holds only the children.
fn child_runs(children: &Children, key: &str) -> bool {
    children
        .get(key)
        .is_some_and(|child| !matches!(child.poll(), crate::process::Outcome::Exited(_)))
}

impl Project {
    async fn fail_vms_of_lost_adapter(
        &self,
        inner: &mut Inner,
        adapter: &str,
        vms: &[String],
        result: &mut OpResult,
    ) {
        let package_cache = self.package_cache();
        let empty_env_diagnostics = crate::config::EmptyEnvDiagnostics::default();
        let Inner {
            children, state, ..
        } = inner;
        let file = self.file.read().await;
        let ctx = LifecycleCtx {
            shutdown: &self.shutdown,
            file: &file,
            engine: &self.engine,
            post_runs: &self.post_runs,
            compose_namespace: &self.compose_namespace,
            project_namespace: &self.project_namespace,
            engine_url: &self.engine_url,
            logs: &self.logs,
            package_cache: &package_cache,
            state_dir: self.store.dir(),
            sandbox_token: &self.sandbox_token,
            empty_env_diagnostics: &empty_env_diagnostics,
            legacy_vms: &self.legacy_vms,
            take_over: None,
        };
        lifecycle::fail_vms_of_lost_adapter(
            &ctx,
            children,
            &mut state.containers,
            adapter,
            vms,
            result,
        )
        .await;
    }

    /// [`Self::vms_hosted_by`] whichever of `keys` is the adapter.
    async fn vms_hosted_by_any(&self, inner: &Inner, keys: &[String]) -> Vec<String> {
        let mut vms = Vec::new();
        for key in keys {
            vms.extend(self.vms_hosted_by(inner, key).await);
        }
        vms
    }

    /// The VMs running under `key`, dependencies first; none unless `key` is
    /// this project's adapter.
    async fn vms_hosted_by(&self, inner: &Inner, key: &str) -> Vec<String> {
        let file = self.file.read().await;
        let adapter = crate::sandbox::adapter_name(&file);
        if !crate::sandbox::adapter_key(&file, adapter)
            .is_ok_and(|found| found.as_deref() == Some(key))
        {
            return Vec::new();
        }
        file.start_order()
            .unwrap_or_default()
            .into_iter()
            .filter(|vm| {
                inner.children.contains_key(vm)
                    && started(&inner.state, vm)
                        .or(file.containers.get(vm))
                        .is_some_and(crate::sandbox::runs_in_vm)
            })
            .collect()
    }

    async fn restart_one_locked(
        &self,
        inner: &mut Inner,
        key: &str,
        operation_id: String,
        supervised_attempt: Option<(u32, u32)>,
        shutdown: Option<crate::shutdown::ShutdownSignal>,
    ) -> OpResult {
        let package_cache = self.package_cache();
        let empty_env_diagnostics = crate::config::EmptyEnvDiagnostics::default();
        let Inner {
            children, state, ..
        } = inner;
        let file = self.file.read().await;
        let ctx = LifecycleCtx {
            shutdown: &self.shutdown,
            file: &file,
            engine: &self.engine,
            post_runs: &self.post_runs,
            compose_namespace: &self.compose_namespace,
            project_namespace: &self.project_namespace,
            engine_url: &self.engine_url,
            logs: &self.logs,
            package_cache: &package_cache,
            state_dir: self.store.dir(),
            sandbox_token: &self.sandbox_token,
            empty_env_diagnostics: &empty_env_diagnostics,
            legacy_vms: &self.legacy_vms,
            take_over: None,
        };

        let result = if let Some(shutdown) = shutdown {
            lifecycle::restart_prepared_until_shutdown(
                &ctx,
                children,
                &mut state.containers,
                key,
                operation_id.clone(),
                shutdown,
            )
            .await
            .unwrap_or_else(|| lifecycle::cancelled_op(operation_id))
        } else if let Some((attempt, total_attempts)) = supervised_attempt {
            lifecycle::restart_one_supervised(
                &ctx,
                children,
                &mut state.containers,
                key,
                operation_id,
                attempt,
                total_attempts,
            )
            .await
        } else {
            lifecycle::restart_one(&ctx, children, &mut state.containers, key, operation_id).await
        };
        report::empty_env_warnings(&empty_env_diagnostics.snapshot());
        result
    }

    /// [`lifecycle::stop_held`] under the held lock.
    async fn stop_held_locked(
        &self,
        inner: &mut Inner,
        key: &str,
        operation_id: String,
    ) -> OpResult {
        let package_cache = self.package_cache();
        let empty_env_diagnostics = crate::config::EmptyEnvDiagnostics::default();
        let Inner {
            children, state, ..
        } = inner;
        let file = self.file.read().await;
        let ctx = LifecycleCtx {
            shutdown: &self.shutdown,
            file: &file,
            engine: &self.engine,
            post_runs: &self.post_runs,
            compose_namespace: &self.compose_namespace,
            project_namespace: &self.project_namespace,
            engine_url: &self.engine_url,
            logs: &self.logs,
            package_cache: &package_cache,
            state_dir: self.store.dir(),
            sandbox_token: &self.sandbox_token,
            empty_env_diagnostics: &empty_env_diagnostics,
            legacy_vms: &self.legacy_vms,
            take_over: None,
        };
        lifecycle::stop_held(&ctx, children, &mut state.containers, key, operation_id).await
    }

    /// Whether container `key` runs here from another declaration than the one this project holds.
    pub(crate) async fn runs_outdated(&self, key: &str) -> bool {
        let held = self.file.read().await.clone();
        self.outdated(&held).await.iter().any(|other| other == key)
    }

    /// The containers that run here now.
    pub(crate) async fn running(&self) -> std::collections::BTreeSet<String> {
        let inner = self.inner.lock().await;
        let running = inner.children.keys().filter(|key| runs(&inner, key));
        running.cloned().collect()
    }

    /// Whether container `key` runs here now.
    pub(crate) async fn is_running(&self, key: &str) -> bool {
        self.inner
            .lock()
            .await
            .children
            .get(key)
            .is_some_and(|child| !matches!(child.poll(), crate::process::Outcome::Exited(_)))
    }

    /// `compose::build` (spec 7.4): runs the `scripts.build` of `worker`, or of every container
    /// that declares one, in start order, and restarts nothing. The adapter starts first when a
    /// VM build needs it and the project is down. `cancel` stops the build that runs and skips the
    /// rest. A container whose `scripts.build` is `""` or absent is `skipped`.
    #[cfg(test)]
    pub(crate) async fn build(
        &self,
        worker: Option<&str>,
        operation_id: &str,
        cancel: &crate::shutdown::ShutdownSignal,
    ) -> Result<lifecycle::BuildRun> {
        self.build_prepared(self.build_plan(worker).await?, operation_id, cancel)
            .await
    }

    pub(crate) async fn build_plan(&self, worker: Option<&str>) -> Result<BuildPlan> {
        BuildPlan::new(self.file.read().await.clone(), worker)
    }

    /// Executes exactly the snapshot registered with the daemon's build gate.
    pub(crate) async fn build_prepared(
        &self,
        plan: BuildPlan,
        operation_id: &str,
        cancel: &crate::shutdown::ShutdownSignal,
    ) -> Result<lifecycle::BuildRun> {
        let vm_build = plan.builds_vm();
        let BuildPlan { file, targets } = plan;
        let operation = crate::operation::active(operation_id);
        let adapter = crate::sandbox::adapter_name(&file);
        let adapter_key = crate::sandbox::adapter_key(&file, adapter).ok().flatten();
        // Whether the adapter runs takes the project, which another operation can hold through a
        // slow first build: the build's cancel reaches this wait too, and a cancelled build ends.
        let adapter_down = match adapter_key.as_deref().filter(|_| vm_build) {
            Some(key) => {
                let shutdown = cancel.clone().or(self.shutdown.signal());
                match shutdown.run(self.is_running(key)).await {
                    Some(running) => !running,
                    None => {
                        return Ok(lifecycle::BuildRun {
                            results: Vec::new(),
                            cancelled: true,
                        });
                    }
                }
            }
            None => false,
        };
        if adapter_down && let Some(adapter_key) = adapter_key {
            if let Some(operation) = &operation {
                operation
                    .emit(
                        Some(&adapter_key),
                        "starting",
                        "starting the sandbox adapter",
                    )
                    .await;
            }
            // The build's cancel reaches the adapter's start too: a cancelled build waits for no
            // adapter, and builds nothing.
            let started = self
                .start_build_adapter(
                    &file,
                    &adapter_key,
                    format!("{operation_id}-adapter"),
                    cancel.clone(),
                )
                .await;
            match started {
                None => {
                    return Ok(lifecycle::BuildRun {
                        results: Vec::new(),
                        cancelled: true,
                    });
                }
                Some(started) if started.status == OpStatus::Failed => daemon_line(
                    &self.project_namespace,
                    &format!("{adapter_key} did not start, so the VM builds will fail"),
                    Tone::Warn,
                ),
                Some(_) => {}
            }
        }

        let package_cache = self.package_cache();
        let empty_env_diagnostics = crate::config::EmptyEnvDiagnostics::default();
        let ctx = LifecycleCtx {
            shutdown: &self.shutdown,
            file: &file,
            engine: &self.engine,
            post_runs: &self.post_runs,
            compose_namespace: &self.compose_namespace,
            project_namespace: &self.project_namespace,
            engine_url: &self.engine_url,
            logs: &self.logs,
            package_cache: &package_cache,
            state_dir: self.store.dir(),
            sandbox_token: &self.sandbox_token,
            empty_env_diagnostics: &empty_env_diagnostics,
            legacy_vms: &self.legacy_vms,
            take_over: None,
        };
        let mut results = Vec::with_capacity(targets.len());
        for key in targets {
            if cancel.requested() {
                break;
            }
            let emit = |phase: &'static str, detail: String| {
                let (operation, key) = (operation.clone(), key.clone());
                async move {
                    if let Some(operation) = operation {
                        operation.emit(Some(&key), phase, detail).await;
                    }
                }
            };
            if file.containers[&key].scripts.build_command().is_none() {
                emit("skipped", "nothing to build".to_string()).await;
                results.push(lifecycle::BuildResult::skipped(&key));
                continue;
            }
            // Held to the end of the build: no start or rebuild of it builds beside this one.
            let Some(slot) = cancel.run(crate::build_step::slot(&file.path, &key)).await else {
                break;
            };
            if slot.stopping() {
                // Its remove is under way: it builds nothing.
                let error = crate::build_step::Outcome::stopped()
                    .into_error(&key)
                    .expect("a stopped build failed");
                emit("failed", error.to_string()).await;
                results.push(lifecycle::BuildResult::failed(
                    &key,
                    lifecycle::OpError::from(&error),
                ));
                continue;
            }
            emit("building", "running scripts.build".to_string()).await;
            // The build's lines reach the operation's subscribers as the log takes them, so a
            // caller prints them before the row that says how the build ended.
            let tap = operation.clone().map(|operation| {
                let key = key.clone();
                std::sync::Arc::new(move |line: &str| {
                    if let Some(line) = line.strip_prefix(crate::build_step::BUILD_LOG_PREFIX) {
                        operation.output(&key, line);
                    }
                }) as crate::logs::LineTap
            });
            let result = match lifecycle::build_one(&ctx, &key, cancel, tap).await {
                None => lifecycle::BuildResult::skipped(&key),
                Some(Err(error)) => {
                    lifecycle::BuildResult::failed(&key, lifecycle::OpError::from(&error))
                }
                Some(Ok(crate::build_step::Outcome::Cancelled)) => lifecycle::BuildResult::failed(
                    &key,
                    lifecycle::OpError::from(&ComposeError::OperationCancelled {
                        operation_id: operation_id.to_string(),
                    }),
                ),
                Some(Ok(crate::build_step::Outcome::Built { build_id })) => {
                    lifecycle::BuildResult::built(&key, build_id)
                }
                Some(Ok(crate::build_step::Outcome::Failed { code, message })) => {
                    lifecycle::BuildResult::failed(
                        &key,
                        lifecycle::OpError::from_parts(code, message),
                    )
                }
            };
            match &result.error {
                None => emit("built", "scripts.build finished".to_string()).await,
                Some(error) => emit("failed", format!("{}: {}", error.code, error.message)).await,
            }
            results.push(result);
        }
        // Asked after the builds: one whose process the stop killed may have ended as `failed`
        // before the cancellation was seen.
        Ok(lifecycle::BuildRun {
            results,
            cancelled: cancel.requested(),
        })
    }

    /// Adapter startup uses the build's snapshot too, not a later declaration edit.
    async fn start_build_adapter(
        &self,
        file: &ComposeFile,
        adapter: &str,
        operation_id: String,
        cancel: crate::shutdown::ShutdownSignal,
    ) -> Option<OpResult> {
        let shutdown = cancel.or(self.shutdown.signal());
        let mut inner = shutdown.run(self.inner.lock()).await?;
        inner.restarts.operator_took_control(Some(adapter));
        let package_cache = self.package_cache();
        let empty_env_diagnostics = crate::config::EmptyEnvDiagnostics::default();
        let Inner {
            children, state, ..
        } = &mut *inner;
        let ctx = LifecycleCtx {
            shutdown: &self.shutdown,
            file,
            engine: &self.engine,
            post_runs: &self.post_runs,
            compose_namespace: &self.compose_namespace,
            project_namespace: &self.project_namespace,
            engine_url: &self.engine_url,
            logs: &self.logs,
            package_cache: &package_cache,
            state_dir: self.store.dir(),
            sandbox_token: &self.sandbox_token,
            empty_env_diagnostics: &empty_env_diagnostics,
            legacy_vms: &self.legacy_vms,
            take_over: None,
        };
        let result = lifecycle::up_until_shutdown(
            &ctx,
            children,
            &mut state.containers,
            Some(adapter),
            operation_id,
            shutdown,
        )
        .await;
        let snapshot = state.clone();
        drop(inner);
        let _ = self.store.save(&snapshot);
        report::empty_env_warnings(&empty_env_diagnostics.snapshot());
        result
    }

    /// Spec 5.3: rebuilds each of `keys` that runs here and whose package `file` changed, while it
    /// keeps running on its old build, so the restart that follows only runs the new one. Those
    /// whose build failed go on running as they are, and are not to be restarted. Stops at the
    /// first sign of `cancel`, building nothing more.
    pub(crate) async fn rebuild_changed(
        &self,
        file: &ComposeFile,
        keys: &[String],
        operation_id: &str,
        cancel: &crate::shutdown::ShutdownSignal,
    ) -> lifecycle::Rebuilt {
        let operation = crate::operation::active(operation_id);
        let package_cache = self.package_cache();
        let empty_env_diagnostics = crate::config::EmptyEnvDiagnostics::default();
        let ctx = LifecycleCtx {
            shutdown: &self.shutdown,
            file,
            engine: &self.engine,
            post_runs: &self.post_runs,
            compose_namespace: &self.compose_namespace,
            project_namespace: &self.project_namespace,
            engine_url: &self.engine_url,
            logs: &self.logs,
            package_cache: &package_cache,
            state_dir: self.store.dir(),
            sandbox_token: &self.sandbox_token,
            empty_env_diagnostics: &empty_env_diagnostics,
            legacy_vms: &self.legacy_vms,
            take_over: None,
        };
        let mut rebuilt = lifecycle::Rebuilt::default();
        for key in keys {
            if cancel.requested() {
                rebuilt.cancelled = true;
                break;
            }
            let Some(container) = file.containers.get(key) else {
                continue;
            };
            if !self.is_running(key).await {
                continue;
            }
            // Held to the end of its build: one already running ends first, and leaves what is
            // still due. The wait gives way to a cancel.
            let Some(slot) = cancel.run(crate::build_step::slot(&file.path, key)).await else {
                rebuilt.cancelled = true;
                break;
            };
            if slot.stopping() {
                // Its remove is under way: it gives up before deciding anything.
                rebuilt.failed.push((
                    key.clone(),
                    crate::build_step::Outcome::stopped()
                        .into_error(key)
                        .expect("a stopped build failed"),
                ));
                continue;
            }
            let Some(reason @ crate::build_step::Reason::PackageChanged { .. }) =
                crate::build_step::due(&file.path, key, container).await
            else {
                continue;
            };
            let detail = reason.describe();
            report::daemon_line(&format!("{key}: {detail}"), false);
            self.logs
                .sink(key)
                .write_line(crate::logs::LogStream::Stdout, &format!("{key}: {detail}"))
                .await;
            if let Some(operation) = &operation {
                operation.emit(Some(key), "building", detail).await;
            }
            let error = match Box::pin(lifecycle::build_one(&ctx, key, cancel, None)).await {
                None | Some(Ok(crate::build_step::Outcome::Built { .. })) => {
                    // Until it starts again, a retried add or update restarts it.
                    crate::build_step::mark_rebuilt(&file.path, key);
                    rebuilt.built.push(key.clone());
                    continue;
                }
                Some(Ok(crate::build_step::Outcome::Cancelled)) => {
                    rebuilt.cancelled = true;
                    break;
                }
                Some(Ok(failure)) => failure
                    .into_error(key)
                    .expect("a build that neither built nor was cancelled failed"),
                Some(Err(error)) => error,
            };
            if let Some(operation) = &operation {
                operation.emit(Some(key), "failed", error.to_string()).await;
            }
            rebuilt.failed.push((key.clone(), error));
        }
        rebuilt
    }

    /// The containers of `file` that run here on another build than their current one: one made
    /// from a package other than the one locked now (a rebuild an add or update left undone), or
    /// one an add or update rebuilt and did not restart, cancelled or failed
    /// ([`crate::build_step::rebuilt_unrestarted`]). So is one that still runs because its
    /// replacement failed ([`Self::kept_running`]). A retried add or update finishes them (spec
    /// 5.3). A build made by `compose::build` or `iii call sandbox::build` is not one: its restart is the
    /// user's (spec 3.3).
    ///
    /// A container that runs is one, and so is one that went down failing, which the operator did
    /// not stop: a VM its adapter's restart took along, whose build then failed, is started by
    /// the retry. One the operator stopped is left alone.
    pub(crate) async fn pending_rebuilds(&self, file: &ComposeFile) -> Vec<String> {
        let mut pending = Vec::new();
        for (key, container) in &file.containers {
            let reachable = self.is_running(key).await || self.went_down_failing(key).await;
            if reachable
                && (self.kept_running(key).await
                    || crate::build_step::rebuilt_unrestarted(&file.path, key)
                    || crate::build_step::package_changed(&file.path, key, container).await)
            {
                pending.push(key.clone());
            }
        }
        pending
    }

    /// Whether container `key` runs as it was because the replacement started beside it failed.
    async fn kept_running(&self, key: &str) -> bool {
        self.inner
            .lock()
            .await
            .state
            .containers
            .get(key)
            .is_some_and(|record| record.status == ChildStatus::Ready && record.update_pending)
    }

    /// Whether container `key` is recorded `Failed`: down, and not because the operator stopped
    /// it.
    async fn went_down_failing(&self, key: &str) -> bool {
        self.inner
            .lock()
            .await
            .state
            .containers
            .get(key)
            .is_some_and(|record| record.status == ChildStatus::Failed)
    }

    /// The VMs that go down with the adapters among `restart`: a VM ends with its adapter.
    pub(crate) async fn vms_restarting_with(&self, restart: &[String]) -> Vec<String> {
        let inner = self.inner.lock().await;
        self.vms_hosted_by_any(&inner, restart).await
    }

    /// The containers a selective teardown actually stops, independent of disk edits.
    pub(crate) async fn down_scope(
        &self,
        target: &str,
    ) -> Result<std::collections::BTreeSet<String>> {
        let file = self.file.read().await;
        if !file.containers.contains_key(target) {
            return Err(ComposeError::UnknownContainer {
                container: target.to_string(),
            });
        }
        let mut scope: std::collections::BTreeSet<_> =
            crate::dag::transitive_dependents(&file, target)
                .into_iter()
                .collect();
        scope.insert(target.to_string());
        Ok(scope)
    }

    pub async fn down(&self, target: Option<&str>, operation_id: String) -> OpResult {
        self.stop_containers(target, false, operation_id).await
    }

    /// `down` of `key` that leaves the containers starting after it running.
    pub(crate) async fn down_alone(&self, key: &str, operation_id: String) -> OpResult {
        self.stop_containers(Some(key), true, operation_id).await
    }

    async fn stop_containers(
        &self,
        target: Option<&str>,
        alone: bool,
        operation_id: String,
    ) -> OpResult {
        let mut inner = self.inner.lock().await;
        let result = self
            .down_locked(&mut inner, target, alone, operation_id)
            .await;
        let snapshot = inner.state.clone();
        drop(inner);
        let _ = self.store.save(&snapshot);
        result
    }

    /// [`Self::stop_containers`] under the held lock. The caller saves the state, after any change
    /// that must come with the stop.
    async fn down_locked(
        &self,
        inner: &mut Inner,
        target: Option<&str>,
        alone: bool,
        operation_id: String,
    ) -> OpResult {
        let package_cache = self.package_cache();
        let empty_env_diagnostics = crate::config::EmptyEnvDiagnostics::default();
        inner.restarts.operator_took_control(target);
        let Inner {
            children, state, ..
        } = inner;
        let file = self.file.read().await;

        let ctx = LifecycleCtx {
            shutdown: &self.shutdown,
            file: &file,
            engine: &self.engine,
            post_runs: &self.post_runs,
            compose_namespace: &self.compose_namespace,
            project_namespace: &self.project_namespace,
            engine_url: &self.engine_url,
            logs: &self.logs,
            package_cache: &package_cache,
            state_dir: self.store.dir(),
            sandbox_token: &self.sandbox_token,
            empty_env_diagnostics: &empty_env_diagnostics,
            legacy_vms: &self.legacy_vms,
            take_over: None,
        };

        let records = &mut state.containers;
        lifecycle::down(&ctx, children, records, target, alone, operation_id).await
    }

    /// Current state of every declared container, for `compose::status`.
    ///
    /// Waits for lifecycle changes instead of presenting persisted state as a
    /// current snapshot. Shutdown cancels acquisition with `OPERATION_CANCELLED`;
    /// callers can also bound the future with their existing request deadline.
    pub async fn status(&self) -> Result<Vec<ContainerStatus>> {
        let shutdown = self.shutdown.signal();
        let cancelled = || ComposeError::OperationCancelled {
            operation_id: "status".to_string(),
        };
        // Match up/reconcile: taking file first would block a reconciler that
        // owns inner and needs file.write(). Never fall back to the state store.
        let inner = shutdown
            .run(self.inner.lock())
            .await
            .ok_or_else(cancelled)?;
        let file = shutdown.run(self.file.read()).await.ok_or_else(cancelled)?;
        let statuses = file
            .containers
            .iter()
            .map(|(key, container)| {
                let record = inner.state.containers.get(key);
                let live = inner.children.get(key).filter(|child| {
                    matches!(
                        child.poll(),
                        crate::process::Outcome::Running | crate::process::Outcome::Unknown
                    )
                });
                let running = live.is_some();
                let state = match (running, record.map(|record| record.status)) {
                    (true, _) => ChildStatus::Ready,
                    (false, Some(status)) => status,
                    (false, None) => ChildStatus::Stopped,
                };
                // It can run another version than the held one, as after a build that failed.
                let ran = started(&inner.state, key).filter(|_| running);
                ContainerStatus {
                    container: key.clone(),
                    state,
                    version: ran.unwrap_or(container).version_label(),
                    requested: container.requested().map(str::to_owned),
                    pid: record.filter(|_| running).and_then(|record| record.pid),
                    owned: inner.children.contains_key(key),
                    log_path: self.logs.path(key),
                    last_error: record.and_then(|record| record.last_error.clone()),
                    boundary: live.and_then(|child| child.boundary()),
                    vm_unavailable: live.and_then(|child| child.vm_unavailable()),
                    seal_left_out: live.map(|child| child.seal_left_out()).unwrap_or_default(),
                    seal_left_out_more: live.map_or(0, |child| child.seal_left_out_more()),
                    sealed_run: record.and_then(|record| record.last_sealed_run.clone()),
                }
            })
            .collect();
        // Only synchronous, non-waiting child polls and owned copies above.
        // No guard escapes into the caller's JSON serialization or network work.
        drop(file);
        drop(inner);
        Ok(statuses)
    }

    /// Holds the project as a lifecycle operation does (an `up` holds it to its end), until the
    /// returned guard drops.
    #[cfg(test)]
    pub(crate) async fn hold_as_lifecycle(&self) -> impl Drop + '_ {
        self.inner.lock().await
    }

    /// Reads retained stdout and stderr without exposing arbitrary host paths.
    pub async fn logs(
        &self,
        container: Option<&str>,
        cursors: BTreeMap<String, LogCursor>,
        tail: usize,
        stream: Option<LogStream>,
        wait_ms: u64,
    ) -> Result<LogsOutcome> {
        let file = self.file.read().await;
        let containers = match container {
            Some(container) if file.containers.contains_key(container) => {
                vec![container.to_string()]
            }
            Some(container) => {
                return Err(ComposeError::UnknownContainer {
                    container: container.to_string(),
                });
            }
            None => file.containers.keys().cloned().collect(),
        };
        drop(file);

        self.logs
            .query(
                containers,
                cursors,
                tail,
                stream,
                Duration::from_millis(wait_ms.min(crate::logs::MAX_WAIT_MS)),
            )
            .await
            .map_err(|source| ComposeError::Io {
                path: self.logs.dir().to_path_buf(),
                source,
            })
    }

    /// Where every retained log ends now, by container, declared or not.
    pub async fn log_ends(&self) -> Result<BTreeMap<String, LogCursor>> {
        self.logs.ends().await.map_err(|source| ComposeError::Io {
            path: self.logs.dir().to_path_buf(),
            source,
        })
    }

    /// Leaves without touching what was not started here.
    ///
    /// Used when the engine refuses this identity: another daemon already holds
    /// this `--id`, which means the recorded children are *its* children. This
    /// process adopted them a moment ago on the assumption it was the owner, so
    /// it must hand them back — stopping them here would take down a healthy
    /// project on the way out of a failed start. The state file is left alone
    /// for the same reason.
    pub async fn abandon(&self) {
        let mut inner = self.inner.lock().await;
        let spawned: Vec<String> = inner
            .children
            .iter()
            .filter(|(_, child)| !child.is_adopted())
            .map(|(key, _)| key.clone())
            .collect();

        // Anything this process spawned is its own mess to clean up; anything
        // it adopted is dropped, which for an adopted handle signals nothing.
        for key in spawned {
            if let Some(child) = inner.children.remove(&key) {
                let grace = crate::sandbox::stop_grace(&*self.file.read().await, &key);
                child.stop(grace).await;
            }
        }
        inner.children.clear();
        drop(inner);

        self.post_runs.shutdown().await;
        self.engine.shutdown().await;
    }

    /// Intentional shutdown: stop every local child, then clear the state.
    /// A daemon that exits on purpose leaves nothing behind to reconcile.
    ///
    /// iii fx: but a sealed stop the adapter did not confirm. Its record stays, so the next open
    /// holds that worker until the adapter says that the run ended.
    pub async fn shutdown(&self) {
        self.shutdown.cancel();
        let operation_id = "shutdown".to_string();
        self.down(None, operation_id).await;
        self.post_runs.shutdown().await;
        let mut kept = self.inner.lock().await.state.clone();
        kept.containers
            .retain(|_, record| lifecycle::holds_unconfirmed_stop(Some(record)));
        let _ = if kept.containers.is_empty() {
            self.store.clear()
        } else {
            self.store.save(&kept)
        };
        self.engine.shutdown().await;
    }
}

#[derive(Debug, Clone, serde::Serialize, schemars::JsonSchema, PartialEq, Eq)]
pub struct ContainerStatus {
    pub container: String,
    pub state: ChildStatus,
    /// Locked package version, or `local` for a `path://` worker. A worker that
    /// runs has the version that it runs. Absent for a package that does not
    /// run while the lock holds no result for its current selector.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// Registry selector of a `package://` worker as the project declares it
    /// in `worker-compose.yaml`: a tag such as `latest`, a semver range, or an
    /// exact version. `compose::update worker=<name>` resolves it again.
    /// Absent for a `path://` worker.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub requested: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    /// Whether this daemon owns the process (started it and can stop it).
    pub owned: bool,
    /// Rotating stdout and stderr file on the daemon host.
    pub log_path: PathBuf,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    /// iii fx: the boundary of a live sealed run, `vm` or `jail`, as the adapter's receipt
    /// states. Absent for an unsealed worker, and when no sealed run is live.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub boundary: Option<iii_sandbox_contract::SealBoundary>,
    /// iii fx: with `boundary: jail`, why the run is not in a VM: the adapter's reason
    /// (`seal_vm_unavailable` of its `adapter::info`, asked after the run became ready), or a note
    /// that it gave none. Absent until that answer, with `boundary: vm`, and when `boundary` is
    /// absent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vm_unavailable: Option<String>,
    /// iii fx: the places of `interface.json` that the seal of a live sealed run leaves out, each
    /// with its reason and what opens it. Absent when there is none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub seal_left_out: Vec<crate::fx::seal::LeftOut>,
    /// iii fx: how many more places that seal leaves out: `seal_left_out` has at most 100. Absent
    /// when it has them all.
    #[serde(default, skip_serializing_if = "crate::fx::seal::is_zero")]
    pub seal_left_out_more: usize,
    /// iii fx: the run of the worker's last sealed start that became ready (its `sealed run ready`
    /// line), `{vm_id, instance, seal_id}` as the adapter's receipt names it: the `run` of
    /// `worker::seal-events`. Present while the run is live, and after it ended or failed to
    /// register, until another run of the worker becomes ready. Absent when the record of the
    /// worker names no such run (`ChildRecord::last_sealed_run`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sealed_run: Option<iii_sandbox_contract::SealRun>,
}

/// How long ago a `started_at` was, in seconds. Saturating, so a clock that
/// went backwards reads as "just now" rather than as a very old container.
fn seconds_since(unix_secs: u64) -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|now| now.as_secs().saturating_sub(unix_secs))
        .unwrap_or_default()
}

/// Severity of a project log line. Amber means "look at this", not "it broke".
enum Tone {
    Plain,
    Warn,
}

/// What became of a container's registration after a reconnect.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Reregistered {
    Yes,
    No,
    /// The engine went away again before it said.
    EngineAway,
}

/// The daemon runs in the foreground; its log is stderr, like its children's.
/// The `[compose:<id>]` prefix is dimmed so a project's own output stays the
/// thing that stands out.
fn daemon_line(id: &str, message: &str, tone: Tone) {
    use colored::Colorize;
    let prefix = format!("[compose:{id}]").dimmed();
    match tone {
        Tone::Plain => crate::report::line(&format!("{prefix} {message}")),
        Tone::Warn => crate::report::line(&format!("{prefix} {}", message.yellow())),
    }
}

#[cfg(all(test, unix))]
mod reconnect_shutdown_tests {
    use super::*;

    /// A project whose one container, `worker`, runs and has `budget` to register again with the
    /// engine at `url`, and its process.
    async fn running(url: &str, budget: &str) -> (tempfile::TempDir, Arc<Project>, u32) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("worker-compose.yaml");
        std::fs::write(&path,
            format!("startup_timeout: {budget}\nstop_timeout: 100ms\ncontainers:\n  worker:\n    worker: path://.\n    scripts: {{ run: sleep 60 }}\n")).unwrap();
        let engine = Arc::new(EngineClient::connect(url, "compose", "reconnect-test"));
        let project = Project::open(
            &format!("reconnect-{}", uuid::Uuid::new_v4()),
            "default".into(),
            ComposeFile::load(&path).unwrap(),
            engine,
            url.into(),
        )
        .await
        .unwrap();
        let mut command = tokio::process::Command::new("sleep");
        command.arg("60");
        let child = crate::process::spawn_supervised(command).unwrap();
        let pid = child.pid;
        {
            let mut inner = project.inner.lock().await;
            inner.state.containers.insert(
                "worker".into(),
                crate::state::ChildRecord::from_supervised(&child, ChildStatus::Ready),
            );
            inner.children.insert("worker".into(), child.into());
            project.store.save(&inner.state).unwrap();
        }
        (dir, project, pid)
    }

    /// The engine went away again while the containers were checked: none is given up for it, since
    /// its next return checks them again.
    #[tokio::test]
    async fn a_worker_is_not_given_up_while_the_engine_is_away() {
        let (_dir, project, pid) = running("ws://127.0.0.1:1/ws", "200ms").await;
        project.reconcile_after_reconnect().await;
        assert!(crate::process::is_running(pid), "it was stopped");
        assert_eq!(
            project
                .wait_for_reregistration("worker", Duration::from_secs(60))
                .await,
            Some(Reregistered::EngineAway)
        );
        project.shutdown().await;
    }

    #[tokio::test]
    async fn shutdown_interrupts_reconnect_wait_without_recreating_state() {
        // An engine that is there and lists no worker.
        let (url, _called) = crate::sandbox::tests::fake_engine_url(|function, _| match function {
            "engine::workers::list" => {
                crate::sandbox::tests::answered(serde_json::json!({ "workers": [] }))
            }
            _ => crate::sandbox::tests::not_found(),
        })
        .await;
        let (_dir, project, pid) = running(&url, "60s").await;
        while !project.engine.is_connected() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let mut reconnect = Box::pin(project.reconcile_after_reconnect());
        assert!(futures::poll!(reconnect.as_mut()).is_pending());
        tokio::time::timeout(Duration::from_secs(2), async {
            tokio::join!(reconnect, project.shutdown());
        })
        .await
        .expect("shutdown must not wait for the 60-second reconnect budget");
        assert!(!crate::process::is_running(pid));
        assert!(!project.store.path().exists());
        assert_eq!(
            project
                .wait_for_reregistration("worker", Duration::from_secs(60))
                .await,
            None
        );
    }
}

#[cfg(all(test, unix))]
mod sealed_tests {
    use super::*;

    /// iii fx: a process child that survived from before the file said `fx.sealed: true` runs
    /// without the seal. It is never adopted: it is stopped, and the next start is sealed.
    #[tokio::test]
    async fn a_surviving_unsealed_child_is_stopped_once_the_file_seals_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("worker-compose.yaml");
        let entry = "stop_timeout: 100ms\ncontainers:\n  worker:\n    worker: path://.\n    scripts: { run: sleep 60 }\n";
        std::fs::write(&path, entry).unwrap();
        let namespace = format!("sealed-adoption-{}", uuid::Uuid::new_v4());
        let open = || async {
            Project::open(
                &namespace,
                "default".into(),
                ComposeFile::load(&path).unwrap(),
                Arc::new(EngineClient::connect(
                    "ws://127.0.0.1:1/ws",
                    "compose",
                    "sealed-adoption-test",
                )),
                "ws://127.0.0.1:1/ws".into(),
            )
            .await
            .unwrap()
        };

        let first = open().await;
        let mut command = tokio::process::Command::new("sleep");
        command.arg("60");
        let child = crate::process::spawn_supervised(command).unwrap();
        {
            let mut inner = first.inner.lock().await;
            inner.state.containers.insert(
                "worker".into(),
                crate::state::ChildRecord::from_supervised(&child, ChildStatus::Ready),
            );
            first.store.save(&inner.state).unwrap();
        }

        std::fs::write(
            &path,
            entry.replace(
                "    worker: path://.\n",
                "    worker: path://.\n    fx: {sealed: true}\n",
            ),
        )
        .unwrap();
        let second = open().await;
        let inner = second.inner.lock().await;
        assert!(!inner.children.contains_key("worker"), "adopted unsealed");
        assert_eq!(
            inner.state.containers["worker"].status,
            ChildStatus::Stopped
        );
        drop(inner);
        tokio::time::timeout(Duration::from_secs(5), child.wait())
            .await
            .expect("the unsealed child still runs");
    }

    /// iii fx: `worker` runs without effect sets, and a load adopts it. The file gives it effect sets before
    /// that load, or has no entry for it then and one with effect sets after: an `up` restarts it.
    #[tokio::test]
    async fn an_up_restarts_an_adopted_worker_that_the_file_gives_effect_sets() {
        for gone_at_load in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("worker-compose.yaml");
            let entry = "stop_timeout: 100ms\ncontainers:\n  worker: {worker: path://., scripts: {run: sleep 60}}\n";
            std::fs::write(&path, entry).unwrap();
            let namespace = format!("adoption-{}", uuid::Uuid::new_v4());
            let open = || async {
                let url = "ws://127.0.0.1:1/ws";
                Project::open(
                    &namespace,
                    "default".into(),
                    ComposeFile::load(&path).unwrap(),
                    Arc::new(EngineClient::connect(url, "compose", "adoption-test")),
                    url.into(),
                )
                .await
                .unwrap()
            };
            let first = open().await;
            let mut command = tokio::process::Command::new("sleep");
            command.arg("60");
            let child = crate::process::spawn_supervised(command).unwrap();
            {
                let mut record =
                    crate::state::ChildRecord::from_supervised(&child, ChildStatus::Ready);
                let declared = first.held_file().await.containers["worker"].clone();
                record.started = Some(Box::new(declared));
                let mut inner = first.inner.lock().await;
                inner.state.containers.insert("worker".into(), record);
                first.store.save(&inner.state).unwrap();
            }
            let allowed_effects =
                entry.replace("sleep 60}", "sleep 60}, fx: {allowed_effects: [read-only]}");
            let at_load = if gone_at_load {
                "containers:\n  other: {worker: path://.}\n"
            } else {
                &allowed_effects
            };
            std::fs::write(&path, at_load).unwrap();
            let second = open().await;
            assert!(second.running().await.contains("worker"), "not adopted");

            std::fs::write(&path, &allowed_effects).unwrap();
            let edited = ComposeFile::load(&path).unwrap();
            assert_eq!(
                second.outdated(&edited).await,
                ["worker"],
                "entry gone at the load: {gone_at_load}"
            );
            second.shutdown().await;
            // A shutdown stops only what the held file declares.
            child.stop(Duration::from_millis(100)).await;
        }
    }

    /// An edit of the `engine:` section does not reach the engine that runs: after a
    /// `compose::add`, the project still holds the first section, so the next call names the edit.
    #[tokio::test]
    async fn an_add_keeps_the_engine_section_of_the_running_engine() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("worker-compose.yaml");
        let file = |port: u16| {
            let text = format!(
                "engine: {{ url: 'ws://127.0.0.1:{port}/ws', workers: {{}} }}\ncontainers: {{}}\n"
            );
            ComposeFile::parse(&text, &path).unwrap()
        };
        let namespace = format!("engine-{}", uuid::Uuid::new_v4());
        let url = "ws://127.0.0.1:1/ws";
        let engine = Arc::new(EngineClient::connect(url, "compose", "engine-test"));
        let project = Project::open(&namespace, "default".into(), file(1), engine, url.into());
        let project = project.await.unwrap();
        project.reconcile_file(file(2), &[], "add".into()).await;
        assert_eq!(project.held_engine().await, file(1).engine);
        project.shutdown().await;
    }

    /// iii fx: a load of a project whose recorded owner is another live compose leaves that
    /// owner's child alone, even when the file now seals it: it is not this load's to stop, and
    /// the engine refuses this load.
    #[tokio::test]
    async fn a_load_that_does_not_own_the_project_never_stops_a_child_the_file_seals() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("worker-compose.yaml");
        std::fs::write(
            &path,
            "stop_timeout: 100ms\ncontainers:\n  worker:\n    worker: path://.\n    \
             fx: {sealed: true}\n    scripts: { run: sleep 60 }\n",
        )
        .unwrap();
        let namespace = format!("sealed-owner-{}", uuid::Uuid::new_v4());
        let file = ComposeFile::load(&path).unwrap();
        let store = StateStore::for_project(&namespace, &file.path).unwrap();
        // The incumbent compose, and the unsealed child it runs.
        let mut command = tokio::process::Command::new("sleep");
        command.arg("60");
        let owner = crate::process::spawn_supervised(command).unwrap();
        let mut command = tokio::process::Command::new("sleep");
        command.arg("60");
        let child = crate::process::spawn_supervised(command).unwrap();
        let mut state = DaemonState::new(&file.path, "default");
        state.owner = Some(crate::state::Owner {
            pid: owner.pid,
            birth: crate::process::birth_identity(owner.pid),
        });
        state.containers.insert(
            "worker".into(),
            crate::state::ChildRecord::from_supervised(&child, ChildStatus::Ready),
        );
        store.save(&state).unwrap();

        let project = Project::open(
            &namespace,
            "default".into(),
            file,
            Arc::new(EngineClient::connect(
                "ws://127.0.0.1:1/ws",
                "compose",
                "sealed-owner-test",
            )),
            "ws://127.0.0.1:1/ws".into(),
        )
        .await
        .unwrap();
        project.abandon().await;

        assert!(
            matches!(child.poll(), crate::process::Outcome::Running),
            "this load stopped the incumbent's child"
        );
        let saved = store.load().unwrap().unwrap();
        assert_eq!(saved.containers["worker"].status, ChildStatus::Ready);
        child.stop(Duration::from_millis(100)).await;
        owner.stop(Duration::from_millis(100)).await;
    }

    /// An `up` of the unchanged file by a load that adopted the worker of another live compose
    /// leaves that worker running. Once that compose is gone, an `up` restarts it.
    #[tokio::test]
    async fn an_up_leaves_the_worker_of_another_live_compose_running() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("worker-compose.yaml");
        std::fs::write(
            &path,
            "stop_timeout: 100ms\nstartup_timeout: 1s\ncontainers:\n  worker:\n    \
             worker: path://.\n    scripts: { run: sleep 60 }\n",
        )
        .unwrap();
        let namespace = format!("other-owner-{}", uuid::Uuid::new_v4());
        let file = ComposeFile::load(&path).unwrap();
        let store = StateStore::for_project(&namespace, &file.path).unwrap();
        let spawn = || {
            let mut command = tokio::process::Command::new("sleep");
            command.arg("60");
            crate::process::spawn_supervised(command).unwrap()
        };
        let (owner, child) = (spawn(), spawn());
        let mut state = DaemonState::new(&file.path, "default");
        state.owner = Some(crate::state::Owner {
            pid: owner.pid,
            birth: crate::process::birth_identity(owner.pid),
        });
        state.containers.insert(
            "worker".into(),
            crate::state::ChildRecord::from_supervised(&child, ChildStatus::Ready),
        );
        store.save(&state).unwrap();
        let url = "ws://127.0.0.1:1/ws";
        let project = Project::open(
            &namespace,
            "default".into(),
            file.clone(),
            Arc::new(EngineClient::connect(url, "compose", "other-owner-test")),
            url.into(),
        )
        .await
        .unwrap();
        let up = project
            .up_declared_until_shutdown(
                file.clone(),
                None,
                &Default::default(),
                Vec::new(),
                "up".into(),
                project.shutdown.signal(),
            )
            .await
            .unwrap();
        let runs = matches!(child.poll(), crate::process::Outcome::Running);
        owner.stop(Duration::from_millis(100)).await;
        let outdated = project.outdated(&file).await;
        project.abandon().await;
        child.stop(Duration::from_millis(100)).await;
        assert!(runs, "the up stopped the worker of the live owner: {up:?}");
        assert!(!up.changed, "{up:?}");
        assert_eq!(outdated, ["worker"], "after the end of its owner");
    }

    /// A load of a project that another live compose owns writes nothing to its state, which
    /// that compose may write at any time.
    #[tokio::test]
    async fn a_load_that_does_not_own_the_project_never_writes_its_state() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("worker-compose.yaml");
        std::fs::write(
            &path,
            "stop_timeout: 100ms\ncontainers:\n  worker:\n    worker: path://.\n    \
             scripts: { run: sleep 60 }\n",
        )
        .unwrap();
        let namespace = format!("non-owner-{}", uuid::Uuid::new_v4());
        let file = ComposeFile::load(&path).unwrap();
        let store = StateStore::for_project(&namespace, &file.path).unwrap();
        let mut command = tokio::process::Command::new("sleep");
        command.arg("60");
        let owner = crate::process::spawn_supervised(command).unwrap();
        // A child that is gone: a load that wrote would record it as failed.
        let gone = crate::process::spawn_supervised(tokio::process::Command::new("true")).unwrap();
        gone.wait().await;
        let mut state = DaemonState::new(&file.path, "default");
        state.owner = Some(crate::state::Owner {
            pid: owner.pid,
            birth: crate::process::birth_identity(owner.pid),
        });
        state.containers.insert(
            "worker".into(),
            crate::state::ChildRecord::from_supervised(&gone, ChildStatus::Ready),
        );
        store.save(&state).unwrap();
        let before = std::fs::read(store.path()).unwrap();

        let project = Project::open(
            &namespace,
            "default".into(),
            file,
            Arc::new(EngineClient::connect(
                "ws://127.0.0.1:1/ws",
                "compose",
                "non-owner-test",
            )),
            "ws://127.0.0.1:1/ws".into(),
        )
        .await
        .unwrap();
        project.abandon().await;

        assert_eq!(std::fs::read(store.path()).unwrap(), before);
        owner.stop(Duration::from_millis(100)).await;
        let _ = store.clear();
    }

    /// iii fx: a shutdown keeps the record of a sealed stop the adapter did not confirm and
    /// clears the rest. The project opened again still holds that worker: its `up` asks the
    /// adapter about the exact boot first, and fails while it gets no answer.
    #[tokio::test]
    async fn a_shutdown_keeps_an_unconfirmed_sealed_stop_for_the_next_open() {
        use crate::fx::seal::run::tests::{Fake, refused, started};
        use crate::sandbox::tests::{answered, fake_engine_url, not_found};
        let (url, mut called) = fake_engine_url(|function, _| match function {
            "engine::workers::list" => answered(serde_json::json!({ "workers": [] })),
            _ => not_found(),
        })
        .await;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("worker-compose.yaml");
        std::fs::write(
            &path,
            "stop_timeout: 100ms\ncontainers:\n  api: {worker: path://./api, fx: {sealed: true}}\n  \
             web: {worker: path://./web, fx: {sealed: true}}\n",
        )
        .unwrap();
        let namespace = format!("sealed-shutdown-{}", uuid::Uuid::new_v4());
        let open = || async {
            let engine = Arc::new(EngineClient::connect(&url, "compose", "sealed"));
            while !engine.is_connected() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            Project::open(
                &namespace,
                "shop".into(),
                ComposeFile::load(&path).unwrap(),
                engine,
                url.clone(),
            )
            .await
            .unwrap()
        };
        let boot = crate::state::VmRecord {
            adapter: "sandbox-libkrun".into(),
            namespace: "shop".into(),
            vm_id: "vm-1".into(),
            instance: 1,
        };

        let project = open().await;
        let unconfirmed_stop = Fake::with(|name, _, _| {
            (name == iii_sandbox_contract::WORKER_STOP).then(|| refused("S500", false).unwrap())
        });
        {
            let mut inner = project.inner.lock().await;
            for (key, fake) in [("api", Fake::new()), ("web", unconfirmed_stop)] {
                let child = crate::lifecycle::Child::Sealed(started(&fake).await);
                let mut record = crate::state::ChildRecord::from_child(&child, ChildStatus::Ready);
                record.sealed_run = Some(boot.clone());
                inner.state.containers.insert(key.into(), record);
                inner.children.insert(key.into(), child);
            }
        }
        project.shutdown().await;

        let reopened = open().await;
        {
            let inner = reopened.inner.lock().await;
            assert!(
                !inner.state.containers.contains_key("api"),
                "a confirmed stop is kept"
            );
            let web = &inner.state.containers["web"];
            assert_eq!(web.status, ChildStatus::Failed);
            assert_eq!(web.sealed_run, Some(boot));
        }
        while called.try_recv().is_ok() {}
        let up = reopened.up(Some("web"), "up".into()).await;
        let unconfirmed = crate::fx::seal::checks::STOP_UNCONFIRMED;
        assert_eq!(up.status, OpStatus::Failed, "{up:?}");
        assert_eq!(up.primary_error.as_ref().unwrap().code, unconfirmed);
        let mut asked = Vec::new();
        while let Ok((function, data)) = called.try_recv() {
            asked.push((function, data));
        }
        assert!(
            asked.iter().any(|(function, data)| {
                function == "sandbox-libkrun::worker::stop" && data["vm_id"] == "vm-1"
            }),
            "{asked:?}"
        );
    }

    /// iii fx: a sealed run that a daemon crash left behind may still run. The next load holds
    /// its worker with `FX_SEAL_STOP_UNCONFIRMED` and keeps its exact boot, and a start goes on
    /// only once the adapter says that this boot ended.
    #[tokio::test]
    async fn a_sealed_record_left_by_a_daemon_crash_is_held_until_its_boot_ends() {
        use crate::sandbox::tests::{answered, fake_engine_url, not_found, refused};
        use std::sync::atomic::{AtomicBool, Ordering};
        let ended = Arc::new(AtomicBool::new(false));
        let says_ended = ended.clone();
        let (url, _called) = fake_engine_url(move |function, data| match function {
            "engine::workers::list" => answered(serde_json::json!({ "workers": [] })),
            "sandbox-libkrun::worker::stop" | "sandbox-libkrun::worker::status"
                if data["vm_id"] == "vm-1" && says_ended.load(Ordering::SeqCst) =>
            {
                refused(iii_sandbox_contract::SandboxErrorCode::S504, 0)
            }
            _ => not_found(),
        })
        .await;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("worker-compose.yaml");
        std::fs::write(
            &path,
            "stop_timeout: 100ms\ncontainers:\n  api: {worker: path://./api, fx: {sealed: true}}\n",
        )
        .unwrap();
        let namespace = format!("sealed-crash-{}", uuid::Uuid::new_v4());
        let file = ComposeFile::load(&path).unwrap();
        let boot = crate::state::VmRecord {
            adapter: "sandbox-libkrun".into(),
            namespace: "shop".into(),
            vm_id: "vm-1".into(),
            instance: 1,
        };
        // The record of a live sealed run, and no live owner: the daemon crashed.
        let mut state = DaemonState::new(&file.path, "shop");
        state.containers.insert(
            "api".into(),
            crate::state::ChildRecord {
                pid: None,
                birth: None,
                vm: None,
                status: ChildStatus::Ready,
                started_at: 0,
                last_error: None,
                sealed_run: Some(boot.clone()),
                last_sealed_run: None,
                ceiling: None,
                started: None,
                update_pending: false,
            },
        );
        StateStore::for_project(&namespace, &file.path)
            .unwrap()
            .save(&state)
            .unwrap();
        let engine = Arc::new(EngineClient::connect(&url, "compose", "sealed"));
        tokio::time::timeout(Duration::from_secs(10), async {
            while !engine.is_connected() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the fake engine connects");
        let project = Project::open(&namespace, "shop".into(), file, engine, url)
            .await
            .unwrap();
        {
            let inner = project.inner.lock().await;
            let record = &inner.state.containers["api"];
            assert_eq!(record.status, ChildStatus::Failed);
            assert!(
                lifecycle::holds_unconfirmed_stop(Some(record)),
                "{record:?}"
            );
            assert_eq!(record.sealed_run, Some(boot));
        }

        let up = project.up(Some("api"), "up-1".into()).await;
        assert_eq!(
            up.primary_error.as_ref().unwrap().code,
            crate::fx::seal::checks::STOP_UNCONFIRMED,
            "{up:?}"
        );

        // The boot ended: the start goes on, to its own refusal (no managed engine here).
        ended.store(true, Ordering::SeqCst);
        let up = project.up(Some("api"), "up-2".into()).await;
        assert_eq!(
            up.containers[0].error.as_ref().unwrap().code,
            crate::fx::seal::checks::NEEDS_MANAGED_ENGINE,
            "{up:?}"
        );
    }

    /// A project of one sealed worker `api` with `extra` in its entry, on a fake engine that
    /// holds no worker name and that Compose does not manage, with `api` a sealed run of `fake`.
    async fn sealed_project(
        extra: &str,
        fake: &Arc<crate::fx::seal::run::tests::Fake>,
    ) -> (tempfile::TempDir, Arc<Project>) {
        sealed_project_with(extra, "", fake).await
    }

    /// A worker in a VM: without the scripts it would run as a process, which needs no adapter.
    const IN_VM: &str = ", restart: always, start_after: [sandbox-libkrun], scripts: \
         {build: iii call sandbox::build worker=api, run: iii call sandbox::start worker=api}";
    const ADAPTER: &str =
        "  sandbox-libkrun: {worker: package://sandbox-libkrun, version: 0.5.0}\n";

    /// [`sealed_project`] with `more` after `api`: entries, none of them started, or a key of the
    /// file.
    async fn sealed_project_with(
        extra: &str,
        more: &str,
        fake: &Arc<crate::fx::seal::run::tests::Fake>,
    ) -> (tempfile::TempDir, Arc<Project>) {
        use crate::sandbox::tests::{answered, fake_engine_url, not_found};
        let (url, _called) = fake_engine_url(|function, _| match function {
            "engine::workers::list" => answered(serde_json::json!({ "workers": [] })),
            _ => not_found(),
        })
        .await;
        let engine = Arc::new(EngineClient::connect(&url, "compose", "sealed"));
        while !engine.is_connected() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("worker-compose.yaml");
        std::fs::write(
            &path,
            format!(
                "stop_timeout: 100ms\ncontainers:\n  api: {{worker: path://./api, fx: {{sealed: true}}{extra}}}\n{more}"
            ),
        )
        .unwrap();
        let project = Project::open(
            &format!("sealed-{}", uuid::Uuid::new_v4()),
            "shop".into(),
            ComposeFile::load(&path).unwrap(),
            engine,
            url,
        )
        .await
        .unwrap();
        let child =
            crate::lifecycle::Child::Sealed(crate::fx::seal::run::tests::started(fake).await);
        let mut record = crate::state::ChildRecord::from_child(&child, ChildStatus::Ready);
        let declared = project.held_file().await.containers["api"].clone();
        record.started = Some(Box::new(declared));
        let mut inner = project.inner.lock().await;
        inner.state.containers.insert("api".into(), record);
        inner.children.insert("api".into(), child);
        drop(inner);
        (dir, project)
    }

    /// iii fx: a supervised restart refused for a reason no retry changes (here, an engine that
    /// Compose does not manage) is not tried again: the container fails at once.
    #[tokio::test]
    async fn a_permanent_sealed_refusal_is_not_retried_by_the_supervisor() {
        use crate::fx::seal::run::tests::Fake;
        for (own, file) in [(", restart: always", ""), ("", "restart_default: always\n")] {
            let fake = Fake::new();
            let (_dir, project) = sealed_project_with(own, file, &fake).await;
            end_sealed_run(&project).await;
            project.reap_unexpected_exits().await;
            let inner = project.inner.lock().await;
            let record = &inner.state.containers["api"];
            assert_eq!(record.status, ChildStatus::Failed, "{record:?}");
            assert!(
                record.last_error.as_deref().is_some_and(
                    |error| error.contains(crate::fx::seal::checks::NEEDS_MANAGED_ENGINE)
                ),
                "{record:?}"
            );
            assert!(
                inner
                    .restarts
                    .attempts
                    .get("api")
                    .is_none_or(|attempt| attempt.due.is_none()),
                "a retry is due"
            );
        }
    }

    /// iii fx: a sealed boot that may still run stays held while the supervisor waits for the
    /// next attempt, and after an attempt that the adapter does not answer: `down` then fails.
    #[tokio::test]
    async fn a_boot_that_may_still_run_is_held_during_a_backoff_and_a_retry() {
        use crate::fx::seal::checks::{ADAPTER_UNAVAILABLE, START_REFUSED, STOP_UNCONFIRMED};
        use crate::fx::seal::run::tests::Fake;
        for retried in [false, true] {
            let fake = Fake::new();
            let (dir, project) = sealed_project_with(IN_VM, ADAPTER, &fake).await;
            // Compose manages this engine, and no adapter answers on it.
            project
                .engine
                .set_seal_control(crate::managed_engine::SealControl::for_tests(dir.path()));
            {
                // As the attempt before left it: the adapter did not answer its sealed start.
                let mut inner = project.inner.lock().await;
                inner.children.remove("api");
                let record = inner.state.containers.get_mut("api").unwrap();
                record.status = ChildStatus::Restarting;
                record.last_error = Some(format!(
                    "container 'api': sealed start: {START_REFUSED}: no answer; \
                     {STOP_UNCONFIRMED}: the boot may still run"
                ));
                let attempt = inner.restarts.attempts.entry("api".into()).or_default();
                attempt.spent = 1;
                attempt.due = Some(Instant::now());
            }
            if retried {
                project.drive_restarts().await;
                let inner = project.inner.lock().await;
                let record = &inner.state.containers["api"];
                assert_eq!(record.status, ChildStatus::Restarting, "{record:?}");
                let error = record.last_error.as_deref().unwrap();
                assert!(error.contains(ADAPTER_UNAVAILABLE), "{error}");
                assert_eq!(inner.restarts.attempts["api"].spent, 2);
                assert!(
                    lifecycle::holds_unconfirmed_stop(Some(record)),
                    "{record:?}"
                );
            }

            let down = project.down(None, "down".into()).await;

            assert_eq!(down.status, OpStatus::Failed, "retried {retried}: {down:?}");
            let error = down.primary_error.as_ref().unwrap();
            assert_eq!(error.code, STOP_UNCONFIRMED, "{down:?}");
            let inner = project.inner.lock().await;
            let record = &inner.state.containers["api"];
            assert_eq!(record.status, ChildStatus::Failed, "{record:?}");
        }
    }

    /// iii fx: an adapter that does not answer `adapter::info`, down or restarting after a crash,
    /// is no permanent refusal: the supervisor tries the start again.
    #[tokio::test]
    async fn an_unavailable_adapter_is_retried_by_the_supervisor() {
        use crate::fx::seal::run::tests::Fake;
        let fake = Fake::new();
        let (dir, project) = sealed_project_with(IN_VM, ADAPTER, &fake).await;
        // Compose manages this engine, and no adapter answers on it.
        project
            .engine
            .set_seal_control(crate::managed_engine::SealControl::for_tests(dir.path()));
        end_sealed_run(&project).await;
        project.reap_unexpected_exits().await;
        let inner = project.inner.lock().await;
        let record = &inner.state.containers["api"];
        assert_eq!(record.status, ChildStatus::Restarting, "{record:?}");
        assert!(
            record
                .last_error
                .as_deref()
                .is_some_and(|error| error.contains(crate::fx::seal::checks::ADAPTER_UNAVAILABLE)),
            "{record:?}"
        );
        assert!(
            inner
                .restarts
                .attempts
                .get("api")
                .is_some_and(|attempt| attempt.due.is_some()),
            "no retry is due"
        );
    }

    /// A sealed run whose workload exits by itself with code 3 once its second status comes.
    fn exits_by_itself() -> Arc<crate::fx::seal::run::tests::Fake> {
        exits_with(3)
    }

    /// A sealed run whose workload exits by itself with `code` once its second status comes.
    fn exits_with(code: i32) -> Arc<crate::fx::seal::run::tests::Fake> {
        crate::fx::seal::run::tests::Fake::with(move |name, payload, seen| {
            (name == iii_sandbox_contract::WORKER_STATUS && seen >= 1).then(|| {
                Ok(serde_json::json!({
                    "vm_id": payload["vm_id"], "instance": payload["instance"],
                    "state": "exited", "exit_code": code, "signal": null,
                    "started_at_ms": 1, "ended_at_ms": 2,
                }))
            })
        })
    }

    async fn until_ended(project: &Project) {
        until_key_ended(project, "api").await;
    }

    async fn until_key_ended(project: &Project, key: &str) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while !matches!(
            project.inner.lock().await.children[key].poll(),
            crate::process::Outcome::Exited(_)
        ) {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the run did not end"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// iii fx: a sealed workload that exits by itself with code 3, after its
    /// evidence reached the engine, fails with its own code and end, not `FX_SEAL_LOST`.
    #[tokio::test]
    async fn a_sealed_workload_that_exits_by_itself_shows_its_own_code() {
        let fake = exits_by_itself();
        let (_dir, project) = sealed_project("", &fake).await;
        until_ended(&project).await;
        project.reap_unexpected_exits().await;
        let inner = project.inner.lock().await;
        let record = &inner.state.containers["api"];
        assert_eq!(record.status, ChildStatus::Failed, "{record:?}");
        assert_eq!(
            record.last_error.as_deref(),
            Some("ended: FX_SEAL_WORKLOAD_EXITED: the sealed workload exited with code 3"),
            "{record:?}"
        );
    }

    /// iii fx: `restart: on-failure`, of the worker or of the file's `restart_default`, starts a
    /// sealed workload that exited by itself again, as any exit that is not 0. Here the new start
    /// finds no adapter, so a retry is due. The worker's own `restart: no` wins over the file's.
    #[tokio::test]
    async fn a_sealed_workload_that_exits_by_itself_is_restarted() {
        for (own, file, status) in [
            (", restart: on-failure", "", ChildStatus::Restarting),
            ("", "restart_default: on-failure\n", ChildStatus::Restarting),
            (
                ", restart: 'no'",
                "restart_default: on-failure\n",
                ChildStatus::Failed,
            ),
        ] {
            let fake = exits_by_itself();
            let (dir, project) = sealed_project_with(own, file, &fake).await;
            project
                .engine
                .set_seal_control(crate::managed_engine::SealControl::for_tests(dir.path()));
            until_ended(&project).await;
            project.reap_unexpected_exits().await;
            let inner = project.inner.lock().await;
            let record = &inner.state.containers["api"];
            assert_eq!(record.status, status, "{own} {file}: {record:?}");
            assert_eq!(
                inner
                    .restarts
                    .attempts
                    .get("api")
                    .is_some_and(|attempt| attempt.due.is_some()),
                status == ChildStatus::Restarting,
                "{own} {file}: a retry is due"
            );
        }
    }

    pub(super) type Seen = BTreeMap<String, Vec<(ChildStatus, Option<String>)>>;

    /// Each state and `last_error` of `keys` that `compose::status` shows while `work` runs,
    /// once per change. The reader asks again as soon as the lock is free.
    pub(super) async fn states_seen_during(
        project: &Arc<Project>,
        keys: &[&str],
        work: impl std::future::Future<Output = ()>,
    ) -> Seen {
        use std::sync::atomic::{AtomicBool, Ordering};
        let done = Arc::new(AtomicBool::new(false));
        let reader = iii_compose_base::task::spawn({
            let (project, done) = (project.clone(), done.clone());
            let keys: Vec<String> = keys.iter().map(|key| key.to_string()).collect();
            async move {
                let mut seen = Seen::new();
                loop {
                    let last = done.load(Ordering::SeqCst);
                    for status in project.status().await.unwrap() {
                        if keys.contains(&status.container) {
                            let states = seen.entry(status.container).or_default();
                            let now = (status.state, status.last_error);
                            if states.last() != Some(&now) {
                                states.push(now);
                            }
                        }
                    }
                    if last {
                        return seen;
                    }
                    tokio::task::yield_now().await;
                }
            }
        });
        tokio::task::yield_now().await;
        work.await;
        done.store(true, Ordering::SeqCst);
        reader.await.unwrap()
    }

    /// Whether the first final state in `states` is the last one seen: no `stopped` or `failed`
    /// that a later state or error replaces.
    pub(super) fn settles_once(states: &[(ChildStatus, Option<String>)]) -> bool {
        states
            .iter()
            .position(|(state, _)| matches!(state, ChildStatus::Stopped | ChildStatus::Failed))
            .is_some_and(|at| at + 1 == states.len())
    }

    /// A sealed workload that exits with code 3 shows `failed` with its code to
    /// every `compose::status` reader, never a clean `stopped` first. `web`, which starts after
    /// it, shows `stopped` once.
    #[tokio::test]
    async fn a_failed_workload_shows_no_clean_stop_before_its_failure() {
        let (_dir, project) = sealed_project_with("", WEB_AFTER_API, &exits_by_itself()).await;
        add_running_web(&project, &crate::fx::seal::run::tests::Fake::new()).await;
        until_ended(&project).await;
        let seen =
            states_seen_during(&project, &["api", "web"], project.reap_unexpected_exits()).await;
        assert!(settles_once(&seen["api"]), "{seen:?}");
        let ended = "ended: FX_SEAL_WORKLOAD_EXITED: the sealed workload exited with code 3";
        assert_eq!(
            seen["api"].last(),
            Some(&(ChildStatus::Failed, Some(ended.to_string()))),
            "{seen:?}"
        );
        assert!(settles_once(&seen["web"]), "{seen:?}");
        assert_eq!(
            seen["web"].last(),
            Some(&(
                ChildStatus::Stopped,
                Some("stopped because api failed".to_string())
            )),
            "{seen:?}"
        );
    }

    /// A worker that does not register again after a reconnect shows `failed` to every reader,
    /// never a clean `stopped` first.
    #[tokio::test]
    async fn a_worker_lost_in_a_reconnect_shows_no_clean_stop_before_its_failure() {
        let fake = crate::fx::seal::run::tests::Fake::new();
        let (_dir, project) = sealed_project(", startup_timeout: 50ms", &fake).await;
        let seen =
            states_seen_during(&project, &["api"], project.reconcile_after_reconnect()).await;
        assert!(settles_once(&seen["api"]), "{seen:?}");
        let lost = "did not register again after the engine reconnect";
        assert_eq!(
            seen["api"].last(),
            Some(&(ChildStatus::Failed, Some(lost.to_string()))),
            "{seen:?}"
        );
    }

    /// A supervisor that gives up after a refused restart shows one final state and error: not
    /// the error of the attempt, then a clean `stopped`, then the reason it gave up.
    #[tokio::test]
    async fn a_supervisor_that_gives_up_shows_one_final_state() {
        let fake = crate::fx::seal::run::tests::Fake::new();
        let (_dir, project) = sealed_project(", restart: always", &fake).await;
        end_sealed_run(&project).await;
        let seen = states_seen_during(&project, &["api"], project.reap_unexpected_exits()).await;
        assert!(settles_once(&seen["api"]), "{seen:?}");
        let (state, error) = seen["api"].last().unwrap();
        assert_eq!(*state, ChildStatus::Failed, "{seen:?}");
        assert!(
            error
                .as_deref()
                .is_some_and(|error| error.contains(crate::fx::seal::checks::NEEDS_MANAGED_ENGINE)),
            "{seen:?}"
        );
    }

    /// A dependent that exits in the same tick as what it depends on shows the reason of its own
    /// exit, once: the cascade of its dependency does not turn it into a clean stop, and its
    /// restart policy does not start it while that dependency fails.
    #[tokio::test]
    async fn a_dependent_that_exits_with_its_dependency_keeps_its_own_failure() {
        let web_restarts = "  web: {worker: path://./web, start_after: [api], fx: {sealed: true}, \
                            restart: always}\n";
        let (_dir, project) = sealed_project_with("", web_restarts, &exits_by_itself()).await;
        add_running_web(&project, &exits_by_itself()).await;
        until_key_ended(&project, "api").await;
        until_key_ended(&project, "web").await;
        let seen =
            states_seen_during(&project, &["api", "web"], project.reap_unexpected_exits()).await;
        let ended = "ended: FX_SEAL_WORKLOAD_EXITED: the sealed workload exited with code 3";
        for key in ["api", "web"] {
            assert!(settles_once(&seen[key]), "{seen:?}");
            assert_eq!(
                seen[key].last(),
                Some(&(ChildStatus::Failed, Some(ended.to_string()))),
                "{seen:?}"
            );
        }
        let inner = project.inner.lock().await;
        assert!(
            !inner.restarts.attempts.contains_key("web"),
            "web restarted"
        );
    }

    /// A dependent that had already failed, and no longer runs, stays `failed` with its own error
    /// when what it depends on fails.
    #[tokio::test]
    async fn a_failed_dependent_stays_failed_when_its_dependency_fails() {
        let (_dir, project) = sealed_project_with("", WEB_AFTER_API, &exits_by_itself()).await;
        project.inner.lock().await.state.containers.insert(
            "web".into(),
            crate::state::ChildRecord {
                pid: None,
                birth: None,
                vm: None,
                status: ChildStatus::Failed,
                started_at: 0,
                last_error: Some("did not stay up after 1 restart attempts".into()),
                sealed_run: None,
                last_sealed_run: None,
                ceiling: None,
                started: None,
                update_pending: false,
            },
        );
        until_ended(&project).await;
        let seen = states_seen_during(&project, &["web"], project.reap_unexpected_exits()).await;
        assert_eq!(
            seen["web"],
            [(
                ChildStatus::Failed,
                Some("did not stay up after 1 restart attempts".to_string())
            )],
            "{seen:?}"
        );
    }

    /// A dependent that the reconnect's `down` of what it depends on stopped shows `stopped`
    /// once: the reconnect does not fail it after.
    #[tokio::test]
    async fn a_reconnect_leaves_the_dependent_of_a_lost_worker_stopped() {
        use crate::fx::seal::run::tests::Fake;
        let (_dir, project) = sealed_project_with(
            ", startup_timeout: 50ms",
            "  web: {worker: path://./web, start_after: [api], fx: {sealed: true}, \
             startup_timeout: 50ms}\n",
            &Fake::new(),
        )
        .await;
        add_running_web(&project, &Fake::new()).await;
        let seen = states_seen_during(
            &project,
            &["api", "web"],
            project.reconcile_after_reconnect(),
        )
        .await;
        assert!(settles_once(&seen["api"]), "{seen:?}");
        assert!(settles_once(&seen["web"]), "{seen:?}");
        let lost = "did not register again after the engine reconnect";
        assert_eq!(
            seen["api"].last(),
            Some(&(ChildStatus::Failed, Some(lost.to_string()))),
            "{seen:?}"
        );
        assert_eq!(
            seen["web"].last(),
            Some(&(
                ChildStatus::Stopped,
                Some("stopped because api failed".to_string())
            )),
            "{seen:?}"
        );
    }

    /// A dependent that the cascade of a clean exit stops shows `stopped` once, with a reason.
    #[tokio::test]
    async fn a_clean_exit_stops_its_dependents_with_a_reason() {
        let (_dir, project) = sealed_project_with("", WEB_AFTER_API, &exits_with(0)).await;
        add_running_web(&project, &crate::fx::seal::run::tests::Fake::new()).await;
        until_ended(&project).await;
        let seen =
            states_seen_during(&project, &["api", "web"], project.reap_unexpected_exits()).await;
        assert_eq!(
            seen["api"].last(),
            Some(&(ChildStatus::Stopped, None)),
            "{seen:?}"
        );
        assert!(settles_once(&seen["web"]), "{seen:?}");
        assert_eq!(
            seen["web"].last(),
            Some(&(
                ChildStatus::Stopped,
                Some("stopped because api stopped".to_string())
            )),
            "{seen:?}"
        );
    }

    /// A worker that the operator starts again while a reconnect waits for it to register is
    /// not the one that was lost: the reconnect leaves the new run alone.
    #[tokio::test]
    async fn a_reconnect_leaves_a_worker_started_again_during_its_wait() {
        use crate::fx::seal::run::tests::{Fake, started};
        let (_dir, project) = sealed_project(", startup_timeout: 50ms", &Fake::new()).await;
        let again = Fake::new();
        let restarted = crate::lifecycle::Child::Sealed(started(&again).await);
        let identity = restarted.identity();
        let start_again = async {
            tokio::time::sleep(Duration::from_millis(20)).await;
            let mut inner = project.inner.lock().await;
            let record = crate::state::ChildRecord::from_child(&restarted, ChildStatus::Ready);
            inner.state.containers.insert("api".into(), record);
            inner.children.insert("api".into(), restarted);
        };
        tokio::join!(biased; project.reconcile_after_reconnect(), start_again);
        let inner = project.inner.lock().await;
        assert_eq!(inner.state.containers["api"].status, ChildStatus::Ready);
        assert_eq!(inner.children["api"].identity(), identity);
        assert_eq!(again.count(iii_sandbox_contract::WORKER_STOP), 0);
    }

    /// A worker that the operator starts again after the reap saw its run end, but before the
    /// cascade of that end, is not the run that ended: the cascade leaves the new run alone.
    #[tokio::test]
    async fn a_reap_leaves_a_worker_started_again_before_its_cascade() {
        use crate::fx::seal::run::tests::{Fake, started};
        let (_dir, project) = sealed_project("", &exits_by_itself()).await;
        until_ended(&project).await;
        let again = Fake::new();
        let restarted = crate::lifecycle::Child::Sealed(started(&again).await);
        let identity = restarted.identity();
        let held = project.inner.lock().await;
        let ended = held.children["api"].identity();
        let start_again = async {
            // The lock goes to its waiters in turn: the reap takes it for its list of ended runs,
            // then for its check of api. The operator start takes it next, before the cascade.
            let mut held = Some(held);
            for _ in 0..2 {
                drop(held.take());
                held = Some(project.inner.lock().await);
            }
            let mut inner = held.unwrap();
            assert_eq!(inner.children["api"].identity(), ended, "after the cascade");
            assert_eq!(inner.state.containers["api"].status, ChildStatus::Ready);
            let record = crate::state::ChildRecord::from_child(&restarted, ChildStatus::Ready);
            inner.state.containers.insert("api".into(), record);
            inner.children.insert("api".into(), restarted);
        };
        tokio::join!(biased; project.reap_unexpected_exits(), start_again);
        let inner = project.inner.lock().await;
        assert_eq!(inner.state.containers["api"].status, ChildStatus::Ready);
        assert_eq!(inner.children["api"].identity(), identity);
        assert_eq!(again.count(iii_sandbox_contract::WORKER_STOP), 0);
    }

    /// A worker that the operator starts again while the supervisor gives up on it is not the run
    /// that ended: the give-up leaves the new run alone.
    #[tokio::test]
    async fn a_give_up_leaves_a_worker_started_again_before_its_cascade() {
        use crate::fx::seal::run::tests::{Fake, started};
        let no_attempts = ", restart: {condition: always, max_attempts: 0}";
        let (_dir, project) = sealed_project(no_attempts, &exits_by_itself()).await;
        until_ended(&project).await;
        let again = Fake::new();
        let restarted = crate::lifecycle::Child::Sealed(started(&again).await);
        let identity = restarted.identity();
        let held = project.inner.lock().await;
        let start_again = async {
            // The lock goes to its waiters in turn: the reap takes it for its list of ended runs
            // and for its check of api, the supervisor for its claim and for its attempt. The
            // operator start takes it next: before the cascade of the give-up on the base, after
            // it here, where the attempt holds the lock to the end of the cascade.
            let mut held = Some(held);
            for _ in 0..4 {
                drop(held.take());
                held = Some(project.inner.lock().await);
            }
            let mut inner = held.unwrap();
            let record = crate::state::ChildRecord::from_child(&restarted, ChildStatus::Ready);
            inner.state.containers.insert("api".into(), record);
            inner.children.insert("api".into(), restarted);
        };
        tokio::join!(biased; project.reap_unexpected_exits(), start_again);
        let inner = project.inner.lock().await;
        assert_eq!(inner.state.containers["api"].status, ChildStatus::Ready);
        assert_eq!(inner.children["api"].identity(), identity);
        assert_eq!(again.count(iii_sandbox_contract::WORKER_STOP), 0);
    }

    /// iii fx: `compose::status` shows the boundary of a live sealed run, as its receipt states.
    /// An unsealed worker has none, and a sealed one has none once its run ended.
    #[tokio::test]
    async fn status_shows_the_boundary_of_a_live_sealed_run() {
        use crate::fx::seal::run::tests::Fake;
        let fake = Fake::new();
        let (_dir, project) =
            sealed_project_with("", "  web: {worker: path://./web}\n", &fake).await;
        let boundaries = |status: Vec<ContainerStatus>| {
            let json = serde_json::to_value(&status).unwrap();
            let shown: Vec<Option<serde_json::Value>> = json
                .as_array()
                .unwrap()
                .iter()
                .map(|entry| entry.get("boundary").cloned())
                .collect();
            let kept: Vec<_> = status.into_iter().map(|entry| entry.boundary).collect();
            (kept, shown)
        };
        let (kept, shown) = boundaries(project.status().await.unwrap());
        assert_eq!(kept, [Some(iii_sandbox_contract::SealBoundary::Jail), None]);
        assert_eq!(shown, [Some(serde_json::json!("jail")), None]);

        end_sealed_run(&project).await;
        let (kept, shown) = boundaries(project.status().await.unwrap());
        assert_eq!(kept, [None, None]);
        assert_eq!(shown, [None, None]);
    }

    /// iii fx: `compose::status` shows why a live sealed run in a jail is
    /// not in a VM, as the adapter said when the run became ready. An unsealed worker has none,
    /// and a sealed one has none once its run ended.
    #[tokio::test]
    async fn status_shows_why_a_sealed_run_in_a_jail_is_not_in_a_vm() {
        use crate::fx::seal::run::tests::Fake;
        const WHY: &str = "no sealed VMM syscall profile for this Linux ABI";
        let fake = Fake::with(|name, _, _| {
            (name == "adapter::info").then(|| {
                Ok(serde_json::json!({
                    "adapter": "sandbox-libkrun", "adapter_version": "0.6.0",
                    "contract": {"major": 1, "minor": 8},
                    "features": [iii_sandbox_contract::FEATURE_WORKER_SEAL],
                    "seal_vm_unavailable": WHY,
                }))
            })
        });
        let (_dir, project) =
            sealed_project_with("", "  web: {worker: path://./web}\n", &fake).await;
        let shown = |status: Vec<ContainerStatus>| -> Vec<Option<serde_json::Value>> {
            serde_json::to_value(&status)
                .unwrap()
                .as_array()
                .unwrap()
                .iter()
                .map(|entry| entry.get("vm_unavailable").cloned())
                .collect()
        };
        // Compose asks the adapter beside the run, so the reason comes a moment after `ready`.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        let live = loop {
            let live = project.status().await.unwrap();
            if live[0].vm_unavailable.is_some() || tokio::time::Instant::now() > deadline {
                break live;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        assert_eq!(
            live[0].boundary,
            Some(iii_sandbox_contract::SealBoundary::Jail)
        );
        assert_eq!(shown(live), [Some(serde_json::json!(WHY)), None]);

        end_sealed_run(&project).await;
        assert_eq!(shown(project.status().await.unwrap()), [None, None]);
    }

    /// iii fx: `compose::status` shows the places that the seal of a live run leaves out. A worker
    /// with none has no such field, nor has one whose run ended.
    #[tokio::test]
    async fn status_shows_the_places_that_a_live_seal_leaves_out() {
        use crate::fx::seal::run::tests::{Fake, started_with_a_place_left_out};
        let fake = Fake::new();
        let (_dir, project) =
            sealed_project_with("", "  web: {worker: path://./web}\n", &fake).await;
        let shown = |status: Vec<ContainerStatus>| -> Vec<Option<serde_json::Value>> {
            serde_json::to_value(&status)
                .unwrap()
                .as_array()
                .unwrap()
                .iter()
                .map(|entry| entry.get("seal_left_out").cloned())
                .collect()
        };
        assert_eq!(shown(project.status().await.unwrap()), [None, None]);
        end_sealed_run(&project).await;
        let child = crate::lifecycle::Child::Sealed(started_with_a_place_left_out(&fake).await);
        project
            .inner
            .lock()
            .await
            .children
            .insert("api".into(), child);
        let left_out = serde_json::json!([{
            "effect": "api:Cache", "functions": ["api::f"], "key": {"config": "adapter.redis_url"},
            "host": "localhost", "port": 6379, "reason": "why", "to_open": "set it",
        }]);
        assert_eq!(
            shown(project.status().await.unwrap()),
            [Some(left_out), None]
        );

        end_sealed_run(&project).await;
        assert_eq!(shown(project.status().await.unwrap()), [None, None]);
    }

    /// iii fx: `compose::status` shows the run of a sealed worker, `{vm_id, instance, seal_id}` as
    /// the receipt names it, while the run is live and after a confirmed stop, when the adapter
    /// still answers the run's final page of `worker::seal-events`. An unsealed worker has none.
    #[tokio::test]
    async fn status_shows_the_run_of_a_sealed_worker_live_and_after_its_stop() {
        use crate::fx::seal::run::tests::Fake;
        let fake = Fake::new();
        let (_dir, project) =
            sealed_project_with("", "  web: {worker: path://./web}\n", &fake).await;
        let runs = |status: &[ContainerStatus]| -> Vec<Option<serde_json::Value>> {
            serde_json::to_value(status)
                .unwrap()
                .as_array()
                .unwrap()
                .iter()
                .map(|entry| entry.get("sealed_run").cloned())
                .collect()
        };
        let seal_id = match &project.inner.lock().await.children["api"] {
            crate::lifecycle::Child::Sealed(run) => run.run().seal_id.clone(),
            crate::lifecycle::Child::Process(_) => unreachable!(),
        };
        let run = serde_json::json!({"vm_id": "vm-1", "instance": 1, "seal_id": seal_id});

        let live = project.status().await.unwrap();
        assert_eq!(runs(&live), [Some(run.clone()), None]);

        let down = project.down(Some("api"), "down".into()).await;
        assert_eq!(down.status, crate::lifecycle::OpStatus::Ok, "{down:?}");
        let stopped = project.status().await.unwrap();
        assert_eq!(stopped[0].state, ChildStatus::Stopped);
        assert_eq!(stopped[0].boundary, None);
        assert_eq!(runs(&stopped), [Some(run), None]);
    }

    /// Ends the sealed run of `api` with a confirmed stop, as a run that ends on its own: the
    /// restart policy applies.
    async fn end_sealed_run(project: &Project) {
        let inner = project.inner.lock().await;
        match &inner.children["api"] {
            crate::lifecycle::Child::Sealed(run) => {
                run.stop(iii_sandbox_contract::SealRevokeReason::Stop, Duration::ZERO)
                    .await
            }
            crate::lifecycle::Child::Process(_) => unreachable!(),
        }
    }

    /// iii fx: the `up` of a whole-project restart, after a `down` that did not confirm the stop
    /// of a sealed worker, starts neither it nor what starts after it. The rest starts, and the
    /// `up` fails.
    #[tokio::test]
    async fn an_up_after_an_unconfirmed_down_holds_the_worker_and_its_dependents() {
        use crate::fx::seal::run::tests::{Fake, refused};
        let fake = Fake::with(|name, _, _| {
            (name == iii_sandbox_contract::WORKER_STOP).then(|| refused("S500", false).unwrap())
        });
        let (_dir, project) = sealed_project_with(
            "",
            "  web: {worker: path://./web, start_after: [api], fx: {sealed: true}}\n  \
             other: {worker: path://./other, fx: {sealed: true}}\n",
            &fake,
        )
        .await;
        let unconfirmed = crate::fx::seal::checks::STOP_UNCONFIRMED;
        let down = project.down(None, "down".into()).await;
        assert_eq!(down.primary_error.as_ref().unwrap().code, unconfirmed);

        let up = project.up_after_down(None, &down, "up".into()).await;
        let attempted: Vec<&str> = up
            .containers
            .iter()
            .map(|result| result.container.as_str())
            .collect();
        assert_eq!(attempted, ["other"], "{up:?}");
        assert_eq!(up.status, OpStatus::Failed, "{up:?}");
        assert_eq!(up.primary_error.as_ref().unwrap().code, unconfirmed);
        let inner = project.inner.lock().await;
        assert!(!inner.children.contains_key("api"));
        let record = &inner.state.containers["api"];
        assert_eq!(record.status, ChildStatus::Failed);
        assert!(
            record
                .last_error
                .as_deref()
                .is_some_and(|error| error.contains(unconfirmed)),
            "{record:?}"
        );
    }

    /// iii fx: a file edit restarts a sealed worker; when its stop is not confirmed, the `up`
    /// of the same edit does not start it either.
    #[tokio::test]
    async fn an_edit_whose_sealed_stop_is_not_confirmed_never_starts_the_new_run() {
        use crate::fx::seal::run::tests::{Fake, refused};
        let fake = Fake::with(|name, _, _| {
            (name == iii_sandbox_contract::WORKER_STOP).then(|| refused("S500", false).unwrap())
        });
        let (_dir, project) = sealed_project("", &fake).await;
        let file = project.held_file().await;
        let (restarted, up, _) = project
            .reconcile_file(file, &["api".to_string()], "edit".into())
            .await;
        let unconfirmed = crate::fx::seal::checks::STOP_UNCONFIRMED;
        assert_eq!(
            restarted[0].containers[0].error.as_ref().unwrap().code,
            unconfirmed
        );
        assert!(
            up.containers.iter().all(|result| result.container != "api"
                || result
                    .error
                    .as_ref()
                    .is_some_and(|error| error.code == unconfirmed)),
            "{up:?}"
        );
        let inner = project.inner.lock().await;
        assert!(!inner.children.contains_key("api"));
        let record = &inner.state.containers["api"];
        assert_eq!(record.status, ChildStatus::Failed);
        assert!(
            record
                .last_error
                .as_deref()
                .is_some_and(|error| error.contains(unconfirmed)),
            "{record:?}"
        );
    }

    /// iii fx: a sealed worker that does not register again after a reconnect is stopped. When
    /// the adapter does not confirm that stop, its record keeps `FX_SEAL_STOP_UNCONFIRMED`, so
    /// the next start settles it first.
    #[tokio::test]
    async fn a_reconnect_that_cannot_stop_a_sealed_run_keeps_its_unconfirmed_stop() {
        use crate::fx::seal::run::tests::{Fake, refused};
        let fake = Fake::with(|name, _, _| {
            (name == iii_sandbox_contract::WORKER_STOP).then(|| refused("S500", false).unwrap())
        });
        let (_dir, project) = sealed_project(", startup_timeout: 50ms", &fake).await;
        project.reconcile_after_reconnect().await;
        let inner = project.inner.lock().await;
        assert!(!inner.children.contains_key("api"));
        let record = &inner.state.containers["api"];
        assert_eq!(record.status, ChildStatus::Failed);
        assert!(
            lifecycle::holds_unconfirmed_stop(Some(record)),
            "{record:?}"
        );
    }

    /// `compose::up` of a file that changes a sealed worker revokes its live
    /// run as reconfigured, stops it, and starts a new sealed run from the new declaration, with
    /// every check of a start: here the engine is not Compose's, so the new start is refused,
    /// the worker stays failed, and, as it is required, the `up` fails. The same `up` does not
    /// start it again. A sealed worker that did not change keeps its run.
    #[tokio::test]
    async fn an_up_of_a_changed_sealed_worker_ends_its_run_and_starts_a_new_one() {
        use crate::fx::seal::checks::NEEDS_MANAGED_ENGINE;
        use crate::fx::seal::run::tests::{Fake, revoke_reasons};
        let api = Fake::new();
        let (dir, project) = sealed_project_with(
            ", required: true",
            "  web: {worker: path://./web, fx: {sealed: true}}\n",
            &api,
        )
        .await;
        let web = Fake::new();
        add_running_web(&project, &web).await;
        let path = dir.path().join("worker-compose.yaml");
        std::fs::write(
            &path,
            "stop_timeout: 100ms\ncontainers:\n  api: {worker: path://./api, fx: {sealed: true}, \
             required: true, environment: {LABEL: v2}}\n  web: {worker: path://./web, fx: {sealed: true}}\n",
        )
        .unwrap();
        let declared = ComposeFile::load(&path).unwrap();
        let up = project
            .up_declared_until_shutdown(
                declared,
                None,
                &Default::default(),
                Vec::new(),
                "up".into(),
                project.shutdown.signal(),
            )
            .await
            .unwrap();

        assert_eq!(revoke_reasons(&api), [serde_json::json!("reconfigure")]);
        assert_eq!(up.status, OpStatus::Failed, "{up:?}");
        assert_eq!(
            up.primary_error.as_ref().map(|error| error.code.as_str()),
            Some(NEEDS_MANAGED_ENGINE),
            "{up:?}"
        );
        let entries: Vec<_> = up
            .containers
            .iter()
            .filter(|result| result.container == "api")
            .collect();
        assert_eq!(entries.len(), 1, "{up:?}");
        assert_eq!(entries[0].state, ChildStatus::Failed);
        assert_eq!(web.count(iii_sandbox_contract::WORKER_STOP), 0);
        assert!(revoke_reasons(&web).is_empty());
        let inner = project.inner.lock().await;
        assert!(inner.children.contains_key("web"), "web stopped");
        assert!(
            !inner.children.contains_key("api"),
            "the old run of api still runs"
        );
        assert_eq!(inner.state.containers["api"].status, ChildStatus::Failed);
        drop(inner);
        assert_eq!(
            project.held_file().await.containers["api"].environment["LABEL"],
            "v2"
        );
    }

    /// iii fx: an edit of a sealed worker, one that keeps the seal and one that takes it away, then
    /// a `compose::add` of another worker: the add leaves the live run alone, and the next
    /// `compose::up` revokes it as reconfigured.
    #[tokio::test]
    async fn an_up_ends_the_run_of_a_sealed_worker_edited_before_an_add() {
        use crate::fx::seal::run::tests::{Fake, revoke_reasons};
        for edited in [
            "fx: {sealed: true}, environment: {LABEL: v2}",
            "scripts: {run: exit 3}, restart: 'no'",
        ] {
            let api = Fake::new();
            let (dir, project) = sealed_project_with("", "", &api).await;
            let path = dir.path().join("worker-compose.yaml");
            let text = format!(
                "stop_timeout: 100ms\ncontainers:\n  api: {{worker: path://./api, {edited}}}\n"
            );
            std::fs::write(&path, text).unwrap();
            let declared = ComposeFile::load(&path).unwrap();
            let (_, up, _) = project
                .reconcile_file(declared.clone(), &[], "add".into())
                .await;
            assert_eq!(up.status, OpStatus::Ok, "{up:?}");
            assert_eq!(api.count(iii_sandbox_contract::WORKER_STOP), 0, "{edited}");

            project
                .up_declared_until_shutdown(
                    declared,
                    None,
                    &Default::default(),
                    Vec::new(),
                    "up".into(),
                    project.shutdown.signal(),
                )
                .await
                .unwrap();
            assert_eq!(
                revoke_reasons(&api),
                [serde_json::json!("reconfigure")],
                "{edited}"
            );
            assert!(!project.inner.lock().await.children.contains_key("api"));
        }
    }

    /// iii fx: a reconnect keeps any error of its stop that no retry changes, such as final
    /// evidence the engine did not take: the generic reconnect error does not replace it.
    #[tokio::test]
    async fn a_reconnect_keeps_the_permanent_error_of_its_sealed_stop() {
        let fake = crate::fx::seal::run::tests::final_page_fails(false, "FX_SEAL_GAP");
        let (_dir, project) = sealed_project(", startup_timeout: 50ms", &fake).await;
        project.reconcile_after_reconnect().await;
        let inner = project.inner.lock().await;
        let record = &inner.state.containers["api"];
        assert_eq!(record.status, ChildStatus::Failed);
        assert!(
            record
                .last_error
                .as_deref()
                .is_some_and(|error| error.contains(crate::fx::seal::checks::EVIDENCE_UNDELIVERED)),
            "{record:?}"
        );
    }

    /// `web`, which starts after the sealed worker `api`, as a live sealed run of `fake`.
    async fn add_running_web(project: &Project, fake: &Arc<crate::fx::seal::run::tests::Fake>) {
        let child =
            crate::lifecycle::Child::Sealed(crate::fx::seal::run::tests::started(fake).await);
        let mut record = crate::state::ChildRecord::from_child(&child, ChildStatus::Ready);
        let declared = project.held_file().await.containers["web"].clone();
        record.started = Some(Box::new(declared));
        let mut inner = project.inner.lock().await;
        inner.state.containers.insert("web".into(), record);
        inner.children.insert("web".into(), child);
    }

    const WEB_AFTER_API: &str =
        "  web: {worker: path://./web, start_after: [api], fx: {sealed: true}}\n";

    /// Whether `web` was stopped and held, not restarted: a restart of it would fail here, on
    /// an engine Compose does not manage.
    fn web_held(restarted: &[OpResult]) -> bool {
        let web: Vec<_> = restarted
            .iter()
            .flat_map(|result| &result.containers)
            .filter(|result| result.container == "web")
            .collect();
        !web.is_empty()
            && web
                .iter()
                .all(|result| result.state == ChildStatus::Stopped && result.error.is_none())
    }

    /// iii fx: an edit restarts a dependency before what starts after it, whatever the order of
    /// its list: a sealed dependency whose stop is not confirmed holds its dependent.
    #[tokio::test]
    async fn an_edit_holds_a_dependent_listed_before_its_unconfirmed_sealed_dependency() {
        use crate::fx::seal::run::tests::{Fake, refused};
        let fake = Fake::with(|name, _, _| {
            (name == iii_sandbox_contract::WORKER_STOP).then(|| refused("S500", false).unwrap())
        });
        let (_dir, project) = sealed_project_with("", WEB_AFTER_API, &fake).await;
        let web = Fake::new();
        add_running_web(&project, &web).await;
        let file = project.held_file().await;
        let (restarted, up, _) = project
            .reconcile_file(file, &["web".to_string(), "api".to_string()], "edit".into())
            .await;
        let order: Vec<&str> = restarted
            .iter()
            .flat_map(|result| &result.containers)
            .map(|result| result.container.as_str())
            .collect();
        assert_eq!(order, ["api", "web"], "{restarted:?}");
        assert!(web_held(&restarted), "{restarted:?}");
        assert!(
            up.containers.iter().all(|result| result.container != "web"),
            "{up:?}"
        );
        assert_eq!(web.count(iii_sandbox_contract::WORKER_STOP), 1);
        assert!(!project.inner.lock().await.children.contains_key("web"));
    }

    /// iii fx: a supervisor that gives up after a sealed start the adapter did not answer keeps
    /// the hold of that boot: the cascade's `down` cannot confirm its end, and the reason it
    /// gives up does not take the hold's place.
    #[tokio::test]
    async fn a_supervisor_that_gives_up_keeps_the_hold_of_its_last_sealed_attempt() {
        use crate::fx::seal::run::tests::Fake;
        let (_dir, project) = sealed_project_with("", "", &Fake::new()).await;
        {
            let mut inner = project.inner.lock().await;
            inner.children.remove("api");
            let record = inner.state.containers.get_mut("api").unwrap();
            record.status = ChildStatus::Failed;
            record.last_error = Some(format!(
                "{}: no answer; {}: the boot may still run",
                crate::fx::seal::checks::START_REFUSED,
                crate::fx::seal::checks::STOP_UNCONFIRMED
            ));
        }
        let mut inner = project.inner.lock().await;
        project
            .cascade_failure_locked(&mut inner, "api", Project::exhausted_reason(1))
            .await;
        let record = inner.state.containers.get("api");
        assert!(lifecycle::holds_unconfirmed_stop(record), "{record:?}");
    }

    /// iii fx: a sealed stop not confirmed by an earlier operation holds what starts after it in
    /// an edit too.
    #[tokio::test]
    async fn an_edit_holds_a_dependent_of_an_earlier_unconfirmed_sealed_stop() {
        use crate::fx::seal::run::tests::Fake;
        let (_dir, project) = sealed_project_with("", WEB_AFTER_API, &Fake::new()).await;
        {
            let mut inner = project.inner.lock().await;
            inner.children.remove("api");
            let record = inner.state.containers.get_mut("api").unwrap();
            record.status = ChildStatus::Failed;
            record.last_error = Some(format!(
                "{}: the adapter did not confirm the stop",
                crate::fx::seal::checks::STOP_UNCONFIRMED
            ));
        }
        let web = Fake::new();
        add_running_web(&project, &web).await;
        let file = project.held_file().await;
        let (restarted, up, _) = project
            .reconcile_file(file, &["web".to_string()], "edit".into())
            .await;
        assert!(web_held(&restarted), "{restarted:?}");
        assert!(
            up.containers.iter().all(|result| result.container != "web"),
            "{up:?}"
        );
        assert!(!project.inner.lock().await.children.contains_key("web"));
    }

    /// A fake adapter that never confirms a stop.
    fn refusing_stops() -> Arc<crate::fx::seal::run::tests::Fake> {
        use crate::fx::seal::run::tests::{Fake, refused};
        Fake::with(|name, _, _| {
            (name == iii_sandbox_contract::WORKER_STOP).then(|| refused("S500", false).unwrap())
        })
    }

    fn stop_unconfirmed(result: &crate::lifecycle::ContainerResult) -> bool {
        result.state == ChildStatus::Failed
            && result
                .error
                .as_ref()
                .is_some_and(|error| error.code == crate::fx::seal::checks::STOP_UNCONFIRMED)
    }

    /// iii fx: a held worker whose own sealed stop is not confirmed either is settled, as `down`
    /// does, and is not reported stopped.
    #[tokio::test]
    async fn an_edit_settles_the_own_unconfirmed_stop_of_a_held_worker() {
        let (_dir, project) = sealed_project_with("", WEB_AFTER_API, &refusing_stops()).await;
        add_running_web(&project, &refusing_stops()).await;
        let down = project.down(None, "down".into()).await;
        assert_eq!(down.status, crate::lifecycle::OpStatus::Failed, "{down:?}");
        let file = project.held_file().await;
        let (restarted, _, _) = project
            .reconcile_file(file, &["web".to_string()], "edit".into())
            .await;
        let web: Vec<_> = restarted
            .iter()
            .flat_map(|result| &result.containers)
            .filter(|result| result.container == "web")
            .collect();
        assert!(
            !web.is_empty() && web.iter().all(|result| stop_unconfirmed(result)),
            "{restarted:?}"
        );
        let inner = project.inner.lock().await;
        assert!(lifecycle::holds_unconfirmed_stop(
            inner.state.containers.get("web")
        ));
    }

    /// iii fx: a worker declared again while its record holds an unconfirmed sealed stop is
    /// settled by the edit's `up`, which reports it, and is not skipped without a word.
    #[tokio::test]
    async fn an_edit_that_declares_a_held_worker_again_settles_its_stop() {
        let (_dir, project) = sealed_project(", startup_timeout: 50ms", &refusing_stops()).await;
        let down = project.down(None, "down".into()).await;
        assert_eq!(down.status, crate::lifecycle::OpStatus::Failed, "{down:?}");
        let file = project.held_file().await;
        project.file.write().await.containers.shift_remove("api");
        let (_, up, _) = project.reconcile_file(file, &[], "add".into()).await;
        assert!(
            up.containers
                .iter()
                .any(|result| result.container == "api" && stop_unconfirmed(result)),
            "{up:?}"
        );
        let inner = project.inner.lock().await;
        assert!(lifecycle::holds_unconfirmed_stop(
            inner.state.containers.get("api")
        ));
    }
}

#[cfg(test)]
mod sandbox_token_tests {
    use super::*;

    #[tokio::test]
    async fn the_sandbox_token_is_minted_once_and_survives_a_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("worker-compose.yaml");
        std::fs::write(
            &path,
            "containers:\n  worker:\n    worker: path://.\n    scripts: { run: sleep 60 }\n",
        )
        .unwrap();
        let namespace = format!("token-{}", uuid::Uuid::new_v4());
        let open = || async {
            Project::open(
                &namespace,
                "default".into(),
                ComposeFile::load(&path).unwrap(),
                Arc::new(EngineClient::connect(
                    "ws://127.0.0.1:1/ws",
                    "compose",
                    "token-test",
                )),
                "ws://127.0.0.1:1/ws".into(),
            )
            .await
            .unwrap()
        };

        let first = open().await;
        assert_eq!(first.sandbox_token.len(), 32);
        let saved = first.store.load().unwrap().unwrap();
        assert_eq!(saved.sandbox_token.as_deref(), Some(&*first.sandbox_token));
        assert_eq!(open().await.sandbox_token, first.sandbox_token);
    }
}

#[cfg(test)]
mod merge_results_tests {
    use super::*;

    /// A worker that stopped and then did not start is a change, with the later state and error.
    #[test]
    fn a_failed_start_after_a_stop_is_still_a_change() {
        let part = |state, changed, status| OpResult {
            operation_id: "part".into(),
            status,
            changed,
            containers: vec![lifecycle::ContainerResult {
                container: "a".into(),
                state,
                changed,
                error: None,
            }],
            primary_error: None,
        };
        let stopped = part(ChildStatus::Stopped, true, OpStatus::Ok);
        let failed = part(ChildStatus::Failed, false, OpStatus::Failed);
        let merged = merge_results("up".into(), vec![stopped, failed]);
        assert_eq!(merged.containers.len(), 1);
        assert_eq!(merged.containers[0].state, ChildStatus::Failed);
        assert!(merged.containers[0].changed && merged.changed);
    }
}

#[cfg(test)]
mod restart_backoff_tests {
    use super::{RestartAttempts, RestartBookkeeping};

    #[test]
    fn operator_control_invalidates_a_supervisor_lease() {
        let mut restarts = RestartBookkeeping::default();
        let lease = restarts.claim("api").expect("claim restart");

        restarts.operator_took_control(Some("api"));

        assert!(!restarts.is_current("api", lease));
    }

    #[test]
    fn operator_control_pauses_retries_without_refilling_the_budget() {
        let mut restarts = RestartBookkeeping::default();
        restarts.attempts.insert(
            "api".to_string(),
            RestartAttempts {
                spent: 3,
                due: Some(tokio::time::Instant::now()),
            },
        );

        restarts.operator_took_control(Some("api"));

        let attempt = restarts.attempts["api"];
        assert_eq!((attempt.spent, attempt.due), (3, None));
    }

    #[test]
    fn removing_a_container_forgets_its_restart_bookkeeping() {
        let mut restarts = RestartBookkeeping::default();
        restarts.attempts.insert(
            "api".to_string(),
            RestartAttempts {
                spent: 3,
                due: Some(tokio::time::Instant::now()),
            },
        );
        let lease = restarts.claim("api").expect("claim restart");

        restarts.remove("api");

        assert_eq!(
            (
                restarts.attempts.contains_key("api"),
                restarts.is_current("api", lease),
            ),
            (false, false)
        );
    }
}

#[cfg(all(test, unix))]
mod adapter_restart_tests {
    use iii_sandbox_contract::{SandboxErrorCode, State};
    use serde_json::json;

    use super::*;
    use crate::{
        daemon::MutationOutcome,
        sandbox::tests::{answered, fake_engine_url, manifest, not_found, refused, status},
    };

    /// Writes its pid for the stand-in engine, which calls it registered while
    /// that pid lives. A `fail` file beside it makes its next start fail.
    const RUN: &str = "test -e fail && exit 1\necho $$ > pid\nexec sleep 60\n";

    /// What `iii` is to `vm` and `web`: `sandbox build` writes the `build.json` the real one
    /// would, and `sandbox run` notes its start in `../started`, then runs [`RUN`] in the worker's
    /// directory, standing for the VM. `../refuse` fails it as the command fails itself, and an
    /// `exit_on_boot` file makes it exit before it registers.
    pub(super) fn fake_iii() -> String {
        format!(
            "#!/bin/sh\n\
             if [ \"$2\" = sandbox::build ]; then\n\
             mkdir -p \"$III_BUILD_DIR\" && printf '{{\"schema\":1,\"container\":\"%s\",\"source\":{{\"kind\":\"path\",\"dir\":\"./%s\"}},\"command\":\"iii call sandbox::build\",\"dependency_files\":{{}},\"image\":{{\"file\":\"image.erofs\",\"build_id\":\"sha256:1\",\"base_image\":{{\"declared\":null,\"reference\":\"python\",\"digest\":null}},\"adapter\":{{\"name\":\"sandbox-libkrun\",\"version\":\"0.4.0\"}},\"contract\":{{\"major\":1,\"minor\":3}}}},\"built_at\":\"2026-11-10T00:00:00Z\"}}' \"$III_WORKER_NAME\" \"$III_WORKER_NAME\" > \"$III_BUILD_DIR/build.json\" && printf sha256:1 > \"$III_BUILD_DIR/image.id\"\n\
             exit 0\n\
             fi\n\
             test -e ../refuse && exit 125\n\
             test -e exit_on_boot && exit 1\n\
             echo \"$III_WORKER_NAME\" >> ../started\n\
             {RUN}"
        )
    }

    struct Fixture {
        dir: tempfile::TempDir,
        project: Arc<Project>,
    }

    fn alive(dir: &Path, worker: &str) -> Option<u32> {
        std::fs::read_to_string(dir.join(worker).join("pid"))
            .ok()?
            .trim()
            .parse()
            .ok()
            .filter(|pid| crate::process::is_running(*pid))
    }

    /// `sb` is the adapter of `vm` and `web`, which run their VMs through `iii call sandbox::start`, the
    /// latter declared first but started after the former, beside the plain worker `api`. All of
    /// them are up.
    async fn fixture(policy: &str) -> Fixture {
        fixture_with(policy, "").await
    }

    /// [`fixture`], with `adapter` in the declaration of `sb`. No handover completes.
    async fn fixture_with(policy: &str, adapter: &str) -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        for (worker, text) in [
            ("sb", "name: sandbox-libkrun\nscripts: {start: sh run.sh}\n"),
            ("api", "scripts: {start: sh run.sh}\n"),
            (
                "vm",
                "runtime: {base_image: python}\nscripts: {start: run}\n",
            ),
            (
                "web",
                "runtime: {base_image: python}\nscripts: {start: run}\n",
            ),
        ] {
            manifest(dir.path(), worker, text);
            std::fs::write(dir.path().join(worker).join("run.sh"), RUN).unwrap();
        }
        let bin = dir.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        std::fs::write(bin.join("iii"), fake_iii()).unwrap();
        std::fs::set_permissions(
            bin.join("iii"),
            std::os::unix::fs::PermissionsExt::from_mode(0o755),
        )
        .unwrap();
        let vm = format!(
            "environment: {{PATH: '{}:/usr/bin:/bin'}}, scripts: {{build: iii call sandbox::build, run: \
             iii call sandbox::start}}{policy}",
            bin.display()
        );
        let path = dir.path().join("worker-compose.yaml");
        std::fs::write(
            &path,
            format!(
                "startup_timeout: 5s\nstop_timeout: 100ms\ncontainers:\n  \
                 web: {{worker: path://./web, start_after: [vm, sb], {vm}}}\n  \
                 vm: {{worker: path://./vm, start_after: [sb], {vm}}}\n  \
                 sb: {{worker: path://./sb{adapter}}}\n  \
                 api: {{worker: path://./api}}\n"
            ),
        )
        .unwrap();

        let root = dir.path().to_path_buf();
        let (url, _called) = fake_engine_url(move |function, data| match function {
            "engine::workers::info" => answered(json!({ "worker": {} })),
            "engine::workers::handover" if data["action"] == "complete" => {
                json!({ "error": { "code": "HANDOVER_TIMEOUT", "message": "no" } })
            }
            "engine::workers::handover" => answered(json!({ "handover_id": "one" })),
            "engine::workers::list" => {
                let workers = ["sb", "api", "vm", "web"]
                    .into_iter()
                    .filter(|worker| alive(&root, worker).is_some())
                    .map(|worker| json!({ "name": worker, "namespace": "shop" }))
                    .collect::<Vec<_>>();
                answered(json!({ "workers": workers }))
            }
            "engine::functions::list" => answered(json!({ "functions": [] })),
            "configuration::get" => {
                json!({ "error": { "code": "NOT_FOUND", "message": "none" } })
            }
            "configuration::migration-capabilities" => {
                answered(json!({ "source_priority_archive_revision": 1 }))
            }
            "configuration::migrate" => answered(json!({ "action": "missing" })),
            _ => not_found(),
        })
        .await;

        let engine = Arc::new(EngineClient::connect(&url, "t", "shop"));
        while !engine.is_connected() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let project = Project::open(
            &format!("adapter-restart-{}", uuid::Uuid::new_v4()),
            "shop".into(),
            ComposeFile::load(&path).unwrap(),
            engine,
            url,
        )
        .await
        .unwrap();
        let up = project.up(None, "up".into()).await;
        assert_eq!(up.status, OpStatus::Ok, "{up:?}");
        let _ = std::fs::remove_file(dir.path().join("started"));
        Fixture { dir, project }
    }

    impl Fixture {
        /// A supervision tick past a restart, which is what would count a VM container as
        /// crashed.
        async fn supervise(&self) {
            tokio::time::sleep(Duration::from_millis(1300)).await;
            self.project.reap_unexpected_exits().await;
        }

        async fn state_of(&self, key: &str) -> ChildStatus {
            self.project
                .status()
                .await
                .unwrap()
                .into_iter()
                .find(|status| status.container == key)
                .unwrap()
                .state
        }

        async fn last_error_of(&self, key: &str) -> String {
            self.project
                .status()
                .await
                .unwrap()
                .into_iter()
                .find(|status| status.container == key)
                .unwrap()
                .last_error
                .unwrap_or_default()
        }

        fn fail_adapter_starts(&self) {
            std::fs::write(self.dir.path().join("sb").join("fail"), "").unwrap();
        }

        async fn spent(&self) -> Vec<String> {
            let inner = self.project.inner.lock().await;
            inner.restarts.attempts.keys().cloned().collect()
        }

        /// The VM containers whose `iii call sandbox::start` started since the fixture was up.
        /// `compose::up` of the file on disk.
        async fn up_again(&self) -> OpResult {
            self.project
                .up_declared_until_shutdown(
                    self.file(),
                    None,
                    &Default::default(),
                    Vec::new(),
                    "up".into(),
                    self.project.shutdown.signal(),
                )
                .await
                .unwrap()
        }

        fn started(&self) -> Vec<String> {
            std::fs::read_to_string(self.dir.path().join("started"))
                .unwrap_or_default()
                .lines()
                .map(str::to_string)
                .collect()
        }

        fn alive(&self, worker: &str) -> Option<u32> {
            alive(self.dir.path(), worker)
        }

        /// iii fx: `vm` becomes a sealed run whose stop the adapter does not confirm.
        async fn seal_vm_with_unconfirmed_stop(&self) {
            use crate::fx::seal::run::tests::{Fake, refused, started};
            let fake = Fake::with(|name, _, _| {
                (name == iii_sandbox_contract::WORKER_STOP).then(|| refused("S500", false).unwrap())
            });
            let sealed = crate::lifecycle::Child::Sealed(started(&fake).await);
            let mut inner = self.project.inner.lock().await;
            let process = inner.children.insert("vm".into(), sealed).unwrap();
            drop(inner);
            process.stop(Duration::from_millis(100)).await;
        }

        /// iii fx: `vm` is failed with an unconfirmed sealed stop, and neither it nor `web`,
        /// which starts after it, started again.
        async fn assert_vm_held(&self) {
            let unconfirmed = crate::fx::seal::checks::STOP_UNCONFIRMED;
            assert_eq!(self.state_of("vm").await, ChildStatus::Failed);
            let error = self.last_error_of("vm").await;
            assert!(error.contains(unconfirmed), "{error}");
            assert_eq!(self.started(), Vec::<String>::new());
            let inner = self.project.inner.lock().await;
            assert!(!inner.children.contains_key("vm"));
            assert!(!inner.children.contains_key("web"));
        }

        /// The file again, as an edit hands it over.
        fn file(&self) -> ComposeFile {
            ComposeFile::load(self.dir.path().join("worker-compose.yaml")).unwrap()
        }
    }

    fn containers(result: &OpResult) -> Vec<&str> {
        result
            .containers
            .iter()
            .map(|result| result.container.as_str())
            .collect()
    }

    /// The reply `compose::restart` gives for `result`.
    fn reply(result: &OpResult, worker: &str) -> serde_json::Value {
        serde_json::to_value(MutationOutcome::from_operations(
            result.status,
            result.changed,
            Some(worker),
            None,
            None,
            std::iter::once(result),
        ))
        .unwrap()
    }

    /// The library check runs before each build and each start of a VM: once npm reads the
    /// library of `vm` in its `target/`, which its copy leaves out, its build and its start fail
    /// with what to do, and nothing boots.
    #[tokio::test]
    async fn a_vm_whose_library_went_bad_fails_its_build_and_its_start() {
        let fixture = fixture("").await;
        let dir = fixture.dir.path();
        std::fs::write(
            dir.join("vm/iii.worker.yaml"),
            "language: javascript\nruntime: {base_image: python}\nscripts: {start: run}\n",
        )
        .unwrap();
        std::fs::create_dir_all(dir.join("vm/target/clients/javascript")).unwrap();
        std::os::unix::fs::symlink("vm/target/clients", dir.join("worker-clients")).unwrap();
        let why = "the library of the project reads through `target` of the folder of `vm`";

        let signal = crate::shutdown::ShutdownController::default();
        let run = fixture
            .project
            .build(Some("vm"), "build", &signal.signal())
            .await
            .unwrap();
        let vm = run.results.iter().find(|result| result.worker == "vm");
        let error = vm.and_then(|result| result.error.as_ref());
        assert!(
            error.is_some_and(|error| error.message.contains(why)),
            "{:?}",
            run.results
        );

        let result = fixture.project.restart_one("vm", "restart".into()).await;
        let reply = serde_json::to_string(&result).unwrap();
        assert_eq!(result.containers[0].state, ChildStatus::Failed, "{reply}");
        assert!(reply.contains(why), "{reply}");
        assert_eq!(fixture.started(), Vec::<String>::new());
        fixture.project.shutdown().await;
    }

    /// An edit of the adapter that fails to start is left for the next add or update to finish.
    #[tokio::test]
    async fn a_failed_adapter_update_is_still_pending() {
        let fixture =
            fixture_with("", ", restart: {condition: on-failure, order: start-first}").await;
        fixture.fail_adapter_starts();
        let controller = crate::shutdown::ShutdownController::default();
        let result = fixture
            .project
            .restart_one_until_shutdown("sb", "sb-update".into(), controller.signal())
            .await;
        let pending = fixture.project.pending_rebuilds(&fixture.file()).await;
        fixture.project.shutdown().await;
        assert_eq!(result.status, OpStatus::Failed, "{result:?}");
        assert_eq!(pending, ["sb"]);
    }

    /// The replacement of a `start-first` adapter failed: the running one stays, with its VMs.
    #[tokio::test]
    async fn an_adapter_that_was_not_replaced_keeps_its_vms() {
        let fixture =
            fixture_with("", ", restart: {condition: on-failure, order: start-first}").await;
        // Its replacement ends before it writes the pid file, which stays the running one's.
        fixture.fail_adapter_starts();
        let running = || ["sb", "vm", "web"].map(|worker| fixture.alive(worker));
        let before = running();
        let result = fixture.project.restart_one("sb", "restart".into()).await;
        let after = running();
        fixture.project.shutdown().await;
        assert_eq!(result.status, OpStatus::Failed, "{result:?}");
        assert!(before.iter().all(Option::is_some));
        assert_eq!(before, after);
    }

    #[tokio::test]
    async fn restarting_the_adapter_brings_its_vms_back_and_spends_no_budget() {
        let fixture = fixture("").await;
        let before = fixture.alive("sb");

        let result = fixture.project.restart_one("sb", "restart".into()).await;
        fixture.supervise().await;

        assert_eq!(fixture.state_of("vm").await, ChildStatus::Ready);
        assert_eq!(fixture.state_of("web").await, ChildStatus::Ready);
        assert_ne!(fixture.alive("sb"), before);
        assert_eq!(fixture.spent().await, Vec::<String>::new());
        assert_eq!(fixture.started(), ["vm", "web"], "dependencies first");
        assert_eq!(result.status, OpStatus::Ok, "{result:?}");
        assert_eq!(containers(&result), ["sb", "vm", "web"]);
        assert_eq!(
            reply(&result, "sb")["affected_workers"],
            json!(["vm", "web"])
        );
        fixture.project.shutdown().await;
    }

    #[tokio::test]
    async fn adapter_restarts_never_give_up_on_a_vm_that_always_restarts() {
        let fixture = fixture(", restart: always").await;

        for _ in 0..6 {
            let result = fixture.project.restart_one("sb", "restart".into()).await;
            assert_eq!(result.status, OpStatus::Ok, "{result:?}");
            fixture.supervise().await;
        }

        assert_eq!(fixture.state_of("vm").await, ChildStatus::Ready);
        assert_eq!(fixture.state_of("web").await, ChildStatus::Ready);
        assert_eq!(fixture.spent().await, Vec::<String>::new());
        fixture.project.shutdown().await;
    }

    /// Only the adapter's restart reaches beyond the container it names.
    #[tokio::test]
    async fn any_other_restart_touches_only_the_container_it_names() {
        let fixture = fixture("").await;
        let (adapter, web) = (fixture.alive("sb"), fixture.alive("web"));

        let api = fixture.alive("api");
        let result = fixture.project.restart_one("api", "restart".into()).await;
        assert_eq!(containers(&result), ["api"]);
        assert_ne!(fixture.alive("api"), api);
        assert_eq!(fixture.started(), Vec::<String>::new());

        let api = fixture.alive("api");
        let result = fixture.project.restart_one("vm", "restart".into()).await;
        assert_eq!(containers(&result), ["vm"]);
        assert_eq!(fixture.started(), ["vm"]);
        assert_eq!(reply(&result, "vm").get("affected_workers"), None);

        assert_eq!(fixture.alive("api"), api);
        assert_eq!(fixture.alive("sb"), adapter);
        assert_eq!(fixture.alive("web"), web);
        fixture.project.shutdown().await;
    }

    #[tokio::test]
    async fn an_adapter_that_does_not_come_back_fails_its_vms_unattempted() {
        let fixture = fixture("").await;
        fixture.fail_adapter_starts();

        let result = fixture.project.restart_one("sb", "restart".into()).await;

        assert_eq!(containers(&result), ["sb", "vm", "web"]);
        let reply = reply(&result, "sb");
        assert_eq!(reply["status"], "ok");
        assert_eq!(reply["affected_workers"], json!(["vm", "web"]));
        assert_eq!(reply["not_required_failures"], json!(["sb", "vm", "web"]));
        assert_eq!(fixture.state_of("sb").await, ChildStatus::Failed);
        for vm in ["vm", "web"] {
            assert_eq!(fixture.state_of(vm).await, ChildStatus::Failed);
            assert!(fixture.last_error_of(vm).await.contains("adapter 'sb'"));
        }
        assert_eq!(fixture.started(), Vec::<String>::new());
        fixture.project.shutdown().await;
    }

    /// Left in `children`, they were `already running` to this `up` and a crash
    /// to the supervision tick after it.
    #[tokio::test]
    async fn the_up_after_a_failed_adapter_restart_boots_its_vms_and_spends_no_budget() {
        for policy in ["", ", restart: always"] {
            let fixture = fixture(policy).await;
            fixture.fail_adapter_starts();
            fixture.project.restart_one("sb", "restart".into()).await;
            std::fs::remove_file(fixture.dir.path().join("sb").join("fail")).unwrap();

            let up = fixture.project.up(None, "up".into()).await;
            fixture.supervise().await;

            assert_eq!(up.status, OpStatus::Ok, "{up:?}");
            assert_eq!(fixture.started(), ["vm", "web"], "dependencies first");
            assert_eq!(fixture.state_of("vm").await, ChildStatus::Ready);
            assert_eq!(fixture.state_of("web").await, ChildStatus::Ready);
            assert_eq!(fixture.last_error_of("vm").await, "");
            assert_eq!(fixture.spent().await, Vec::<String>::new());
            fixture.project.shutdown().await;
        }
    }

    #[tokio::test]
    async fn a_required_vm_fails_the_restart_of_an_adapter_that_did_not_come_back() {
        let fixture = fixture(", required: true").await;
        fixture.fail_adapter_starts();

        let result = fixture.project.restart_one("sb", "restart".into()).await;

        assert_eq!(result.status, OpStatus::Failed, "{result:?}");
        let reply = reply(&result, "sb");
        assert_eq!(reply["affected_workers"], json!(["vm", "web"]));
        let message = reply["error"]["message"].as_str().unwrap();
        assert!(
            message.contains("'vm'") && message.contains("'sb'"),
            "{reply}"
        );
        fixture.project.shutdown().await;
    }

    /// The daemon going down is not the adapter failing: its VMs stop with the rest.
    #[tokio::test]
    async fn a_restart_cancelled_by_shutdown_does_not_fail_the_vms() {
        let fixture = fixture("").await;
        // Public status must refuse after cancellation. Inspect the lifecycle's
        // actual records and owned handles instead, never persisted fallback.
        let snapshot = |inner: &Inner| {
            (
                inner.state.containers.clone(),
                inner
                    .children
                    .iter()
                    .map(|(key, child)| {
                        let crate::lifecycle::Child::Process(child) = child else {
                            unreachable!("no sealed run here")
                        };
                        (key.clone(), (child.pid, child.birth.clone(), child.poll()))
                    })
                    .collect::<BTreeMap<_, _>>(),
            )
        };
        let (records_before, children_before) = {
            let inner = fixture.project.inner.lock().await;
            snapshot(&inner)
        };
        fixture.project.shutdown.cancel();

        let result = fixture.project.restart_one("sb", "restart".into()).await;
        let status = fixture.project.status().await;
        let (records_after, children_after) = {
            let inner = fixture.project.inner.lock().await;
            snapshot(&inner)
        };
        let started = fixture.started();

        // Teardown before assertions so a regression does not strand the
        // fixture's processes. None of the snapshots keeps a guard across it.
        fixture.project.shutdown().await;
        let (records_stopped, children_stopped) = {
            let inner = fixture.project.inner.lock().await;
            snapshot(&inner)
        };
        assert!(matches!(
            status,
            Err(ComposeError::OperationCancelled { operation_id }) if operation_id == "status"
        ));
        assert_eq!(containers(&result), ["*"]);
        assert_eq!(result.status, OpStatus::Failed);
        assert!(!result.changed);
        assert_eq!(
            result.containers[0].error.as_ref().unwrap().code,
            "OPERATION_CANCELLED"
        );
        assert_eq!(records_after, records_before);
        assert_eq!(children_after, children_before);
        for vm in ["vm", "web"] {
            assert_eq!(records_after[vm].status, ChildStatus::Ready);
            assert_eq!(records_after[vm].last_error, None);
            assert_eq!(records_after[vm].pid, Some(children_after[vm].0));
            assert_eq!(children_after[vm].2, crate::process::Outcome::Running);
        }
        assert!(started.is_empty(), "cancelled restart must not start a VM");
        assert!(children_stopped.is_empty());
        for key in records_after.keys() {
            assert_eq!(records_stopped[key].status, ChildStatus::Stopped);
            assert_eq!(fixture.alive(key), None, "{key} must stop with the project");
        }
    }

    #[tokio::test]
    async fn a_required_vm_that_does_not_come_back_fails_the_restart_that_took_it() {
        let fixture = fixture(", required: true").await;
        std::fs::write(fixture.dir.path().join("refuse"), "").unwrap();

        let result = fixture.project.restart_one("sb", "restart".into()).await;

        assert_eq!(result.status, OpStatus::Failed, "{result:?}");
        let reply = reply(&result, "sb");
        assert_eq!(reply["affected_workers"], json!(["vm", "web"]));
        assert_eq!(reply["error"]["code"], "CHILD_EXITED_BEFORE_REGISTRATION");
        assert!(fixture.alive("sb").is_some());
        assert_eq!(fixture.state_of("vm").await, ChildStatus::Failed);
        fixture.project.shutdown().await;
    }

    /// The adapter is `worker` and every VM is in `affected_workers`, so only
    /// the error can say which one this was.
    #[tokio::test]
    async fn a_vm_that_exits_before_registering_is_named_by_the_error() {
        let fixture = fixture(", required: true").await;
        std::fs::write(fixture.dir.path().join("web").join("exit_on_boot"), "").unwrap();

        let result = fixture.project.restart_one("sb", "restart".into()).await;

        let reply = reply(&result, "sb");
        assert_eq!(reply["status"], "failed", "{reply}");
        assert_eq!(reply["error"]["code"], "CHILD_EXITED_BEFORE_REGISTRATION");
        assert_eq!(
            reply["error"]["message"],
            "container 'web' exited with 1 before it registered"
        );
        fixture.project.shutdown().await;
    }

    /// `compose::add` restarts a changed adapter through the same list as any
    /// other container, a VM listed before it included.
    #[tokio::test]
    async fn an_edit_that_restarts_the_adapter_takes_its_vms_along() {
        let fixture = fixture(", restart: always").await;
        let before = fixture.alive("sb");

        let (restarted, up, interrupted) = fixture
            .project
            .reconcile_file(fixture.file(), &["web".into(), "sb".into()], "add".into())
            .await;
        fixture.supervise().await;

        assert!(!interrupted);
        assert_eq!(up.status, OpStatus::Ok, "{up:?}");
        assert_ne!(fixture.alive("sb"), before);
        assert_eq!(fixture.state_of("vm").await, ChildStatus::Ready);
        assert_eq!(fixture.state_of("web").await, ChildStatus::Ready);
        assert_eq!(fixture.spent().await, Vec::<String>::new());
        assert_eq!(fixture.started(), ["vm", "web"], "dependencies first");
        assert_eq!(restarted.len(), 1, "{restarted:?}");
        fixture.project.shutdown().await;
    }

    /// A VM edited before a `compose::add` that restarts its adapter: the VM ends with the adapter
    /// and boots from the edited file, so the next `compose::up` does not restart it.
    #[tokio::test]
    async fn an_add_that_restarts_the_adapter_applies_the_edit_of_its_vm() {
        let fixture = fixture("").await;
        let path = fixture.dir.path().join("worker-compose.yaml");
        let text = std::fs::read_to_string(&path).unwrap().replace(
            "vm: {worker: path://./vm, start_after: [sb], ",
            "vm: {worker: path://./vm, start_after: [sb], startup_timeout: 6s, ",
        );
        std::fs::write(&path, text).unwrap();
        fixture
            .project
            .reconcile_file(fixture.file(), &["sb".into()], "add".into())
            .await;
        assert_eq!(fixture.started(), ["vm", "web"]);
        let up = fixture.up_again().await;
        assert!(!up.changed, "{up:?}");
        assert_eq!(fixture.started(), ["vm", "web"], "a VM restarted");
        fixture.project.shutdown().await;
    }

    /// Whether `results` say that `key` stopped.
    fn names_stopped(results: &[OpResult], key: &str) -> bool {
        let mut results = results.iter().flat_map(|result| &result.containers);
        results.any(|result| {
            result.container == key && result.changed && result.state == ChildStatus::Stopped
        })
    }

    /// A VM whose entry left the file by hand, then a `compose::add` that restarts the adapter: the
    /// VM ends with the adapter, as it has no entry to boot from, and the answer names it.
    #[tokio::test]
    async fn an_add_that_restarts_the_adapter_names_the_vm_with_no_entry_that_ends_with_it() {
        let fixture = fixture("").await;
        let path = fixture.dir.path().join("worker-compose.yaml");
        let text = std::fs::read_to_string(&path).unwrap();
        let text: String = text
            .lines()
            .filter(|line| !line.starts_with("  web:"))
            .map(|line| format!("{line}\n"))
            .collect();
        std::fs::write(&path, text).unwrap();
        let (restarted, up, _) = fixture
            .project
            .reconcile_file(fixture.file(), &["sb".into()], "add".into())
            .await;
        assert_eq!(up.status, OpStatus::Ok, "{up:?}");
        assert_eq!(fixture.started(), ["vm"]);
        assert_eq!(fixture.alive("web"), None);
        assert!(names_stopped(&restarted, "web"), "{restarted:?}");
        let up = fixture.up_again().await;
        assert_eq!(up.status, OpStatus::Ok, "{up:?}");
        fixture.project.shutdown().await;
    }

    /// An edit moves a host worker into a VM, then a `compose::add` restarts the adapter: the
    /// worker is no VM yet and keeps running, and the next `compose::up` moves it, once.
    #[tokio::test]
    async fn an_add_that_restarts_the_adapter_leaves_a_worker_that_an_edit_moves_into_a_vm() {
        let fixture = fixture("").await;
        let host = fixture.alive("api");
        let path = fixture.dir.path().join("worker-compose.yaml");
        let text = std::fs::read_to_string(&path).unwrap();
        let vm = text.lines().find(|line| line.starts_with("  vm:")).unwrap();
        let api = vm.replace("  vm:", "  api:").replace("./vm", "./api");
        let text = text.replace("  api: {worker: path://./api}", &api);
        std::fs::write(&path, text).unwrap();
        fixture
            .project
            .reconcile_file(fixture.file(), &["sb".into()], "add".into())
            .await;
        assert_eq!(fixture.started(), ["vm", "web"]);
        assert_eq!(fixture.alive("api"), host);
        let up = fixture.up_again().await;
        assert_eq!(up.status, OpStatus::Ok, "{up:?}");
        assert_eq!(fixture.started(), ["vm", "web", "api"]);
        let up = fixture.up_again().await;
        assert!(!up.changed, "{up:?}");
        fixture.project.shutdown().await;
    }

    /// The adapter leaves with a `compose::remove`, and no worker of the file needs one: a VM whose
    /// entry left the file by hand ends with it, and the answer names it.
    #[tokio::test]
    async fn a_remove_of_the_adapter_names_the_vm_with_no_entry_that_ends_with_it() {
        let fixture = fixture("").await;
        let api = "containers:\n  api: {worker: path://./api}\n";
        let path = fixture.dir.path().join("worker-compose.yaml");
        std::fs::write(&path, api).unwrap();
        let (stopped, up) = fixture
            .project
            .reconcile_removals(fixture.file(), &["sb".into()], "remove".into(), false)
            .await;
        assert_eq!(up.status, OpStatus::Ok, "{up:?}");
        assert_eq!(fixture.started(), Vec::<String>::new());
        for vm in ["vm", "web"] {
            assert_eq!(fixture.alive(vm), None);
            assert!(names_stopped(&stopped, vm), "{vm}: {stopped:?}");
        }
        fixture.project.shutdown().await;
    }

    /// A `compose::up` of the adapter whose declaration changed restarts it, and boots its
    /// VMs again on it, though they start after it. The worker that did not change keeps running.
    #[tokio::test]
    async fn an_up_of_one_container_that_restarts_the_adapter_boots_its_vms_again() {
        let fixture = fixture(", restart: always").await;
        let (sb, api) = (fixture.alive("sb"), fixture.alive("api"));
        let path = fixture.dir.path().join("worker-compose.yaml");
        let text = std::fs::read_to_string(&path).unwrap().replace(
            "sb: {worker: path://./sb}",
            "sb: {worker: path://./sb, environment: {EDIT: '1'}}",
        );
        std::fs::write(&path, text).unwrap();
        let up = fixture
            .project
            .up_declared_until_shutdown(
                ComposeFile::load(&path).unwrap(),
                Some("sb"),
                &Default::default(),
                Vec::new(),
                "up".into(),
                fixture.project.shutdown.signal(),
            )
            .await
            .unwrap();
        fixture.supervise().await;

        assert_eq!(up.status, OpStatus::Ok, "{up:?}");
        assert_ne!(fixture.alive("sb"), sb, "the adapter did not restart");
        assert_eq!(fixture.alive("api"), api, "api restarted");
        assert_eq!(fixture.state_of("vm").await, ChildStatus::Ready);
        assert_eq!(fixture.state_of("web").await, ChildStatus::Ready);
        assert_eq!(fixture.started(), ["vm", "web"], "dependencies first");
        fixture.project.shutdown().await;
    }

    /// iii fx: an edit that restarts the adapter does not start again a VM whose sealed stop was
    /// not confirmed, nor what starts after it; the edit reports the failure.
    #[tokio::test]
    async fn an_adapter_edit_holds_a_vm_whose_sealed_stop_is_not_confirmed() {
        let fixture = fixture("").await;
        fixture.seal_vm_with_unconfirmed_stop().await;

        let (restarted, _up, interrupted) = fixture
            .project
            .reconcile_file(fixture.file(), &["sb".into()], "add".into())
            .await;

        assert!(!interrupted);
        assert!(
            restarted
                .iter()
                .flat_map(|result| &result.containers)
                .any(|result| {
                    result.container == "vm"
                        && result.error.as_ref().is_some_and(|error| {
                            error.code == crate::fx::seal::checks::STOP_UNCONFIRMED
                        })
                }),
            "{restarted:?}"
        );
        fixture.assert_vm_held().await;
        fixture.project.shutdown().await;
    }

    /// iii fx: the remove of an adapter its VMs still need does not start again a VM whose
    /// sealed stop was not confirmed, nor what starts after it; the remove fails.
    #[tokio::test]
    async fn an_adapter_remove_holds_a_vm_whose_sealed_stop_is_not_confirmed() {
        let fixture = fixture("").await;
        fixture.seal_vm_with_unconfirmed_stop().await;

        let (stopped, _up) = fixture
            .project
            .reconcile_removals(fixture.file(), &["sb".into()], "remove".into(), false)
            .await;

        assert!(
            stopped
                .iter()
                .any(|result| result.status == OpStatus::Failed),
            "{stopped:?}"
        );
        fixture.assert_vm_held().await;
        fixture.project.shutdown().await;
    }

    /// iii fx: the restart of the adapter bounces its VMs in start order. After a VM whose sealed
    /// stop was not confirmed, it does not start again what starts after that VM.
    #[tokio::test]
    async fn an_adapter_restart_holds_what_starts_after_a_vm_whose_sealed_stop_is_not_confirmed() {
        let fixture = fixture("").await;
        fixture.seal_vm_with_unconfirmed_stop().await;

        let result = fixture.project.restart_one("sb", "restart".into()).await;

        assert_eq!(result.status, OpStatus::Failed, "{result:?}");
        fixture.assert_vm_held().await;
        fixture.project.shutdown().await;
    }

    /// iii fx: an edit that restarts the adapter and a worker that starts after one of its VMs
    /// does not start that worker again when the sealed stop of the VM was not confirmed.
    #[tokio::test]
    async fn an_adapter_edit_holds_a_restarted_dependent_of_an_unconfirmed_sealed_vm() {
        let fixture = fixture("").await;
        fixture.seal_vm_with_unconfirmed_stop().await;
        let path = fixture.dir.path().join("worker-compose.yaml");
        let text = std::fs::read_to_string(&path).unwrap().replace(
            "api: {worker: path://./api}",
            "api: {worker: path://./api, start_after: [vm]}",
        );
        std::fs::write(&path, text).unwrap();

        let (_restarted, _up, interrupted) = fixture
            .project
            .reconcile_file(fixture.file(), &["sb".into(), "api".into()], "edit".into())
            .await;

        assert!(!interrupted);
        fixture.assert_vm_held().await;
        let inner = fixture.project.inner.lock().await;
        assert!(!inner.children.contains_key("api"), "api started again");
        drop(inner);
        fixture.project.shutdown().await;
    }

    /// iii fx: an adapter that does not come back leaves a VM whose sealed stop was not confirmed
    /// failed with that code, not with the adapter's absence.
    #[tokio::test]
    async fn a_lost_adapter_keeps_an_unconfirmed_sealed_stop_of_its_vm() {
        let fixture = fixture("").await;
        fixture.seal_vm_with_unconfirmed_stop().await;
        fixture.fail_adapter_starts();

        let result = fixture.project.restart_one("sb", "restart".into()).await;

        let vm = result
            .containers
            .iter()
            .find(|result| result.container == "vm")
            .unwrap();
        assert_eq!(
            vm.error.as_ref().unwrap().code,
            crate::fx::seal::checks::STOP_UNCONFIRMED,
            "{result:?}"
        );
        fixture.assert_vm_held().await;
        assert!(fixture.last_error_of("web").await.contains("adapter 'sb'"));
        fixture.project.shutdown().await;
    }

    /// `compose::remove` of an adapter a VM still needs generates it again.
    #[tokio::test]
    async fn removing_an_adapter_its_vms_still_need_takes_them_along() {
        let fixture = fixture(", restart: always").await;
        let (api, before) = (fixture.alive("api"), fixture.alive("sb"));

        let (stopped, up) = fixture
            .project
            .reconcile_removals(fixture.file(), &["sb".into()], "remove".into(), false)
            .await;
        fixture.supervise().await;

        assert_eq!(up.status, OpStatus::Ok, "{up:?}");
        assert_eq!(stopped.len(), 1, "{stopped:?}");
        assert_ne!(fixture.alive("sb"), before);
        assert_eq!(fixture.alive("api"), api);
        assert_eq!(fixture.state_of("vm").await, ChildStatus::Ready);
        assert_eq!(fixture.state_of("web").await, ChildStatus::Ready);
        assert_eq!(fixture.started(), ["vm", "web"], "dependencies first");
        assert_eq!(fixture.spent().await, Vec::<String>::new());
        fixture.project.shutdown().await;
    }

    /// What the stand-in adapter and engine hold for `own`'s VM.
    #[derive(Default)]
    struct OwnVm {
        /// What `worker::status` says of instance 1; `None` is no such VM (S504).
        state: Option<State>,
        /// A worker named `own` is connected, with or without a command running.
        name_held: bool,
        /// Each `worker::stop` it answered.
        stops: Vec<serde_json::Value>,
    }

    /// `sb` beside `own`, a container that runs its own VM with `policy`, neither started.
    async fn own_vm_project(
        policy: &str,
    ) -> (
        tempfile::TempDir,
        Arc<Project>,
        Arc<std::sync::Mutex<OwnVm>>,
    ) {
        let dir = tempfile::tempdir().unwrap();
        manifest(
            dir.path(),
            "sb",
            "name: sandbox-libkrun\nscripts: {start: sh run.sh}\n",
        );
        std::fs::write(dir.path().join("sb/run.sh"), RUN).unwrap();
        manifest(
            dir.path(),
            "own",
            "runtime: {base_image: python}\nscripts: {start: run}\n",
        );
        let bin = dir.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        std::fs::write(bin.join("iii"), fake_iii()).unwrap();
        std::fs::set_permissions(
            bin.join("iii"),
            std::os::unix::fs::PermissionsExt::from_mode(0o755),
        )
        .unwrap();
        let path = dir.path().join("worker-compose.yaml");
        std::fs::write(
            &path,
            format!(
                "startup_timeout: 5s\nstop_timeout: 100ms\ncontainers:\n  \
                 sb: {{worker: path://./sb}}\n  \
                 own:\n    worker: path://./own\n    start_after: [sb]\n    {policy}\n    \
                 environment: {{PATH: '{}:/usr/bin:/bin'}}\n    \
                 scripts: {{build: iii call sandbox::build, run: iii call sandbox::start}}\n",
                bin.display()
            ),
        )
        .unwrap();

        let vm = Arc::new(std::sync::Mutex::new(OwnVm::default()));
        let (held, root) = (vm.clone(), dir.path().to_path_buf());
        let (url, _called) = fake_engine_url(move |function, payload| match function {
            "engine::workers::list" => {
                let name_held = held.lock().unwrap().name_held;
                let workers = ["sb", "own"]
                    .into_iter()
                    .filter(|worker| {
                        alive(&root, worker).is_some() || (*worker == "own" && name_held)
                    })
                    .map(|worker| json!({ "name": worker, "namespace": "shop" }))
                    .collect::<Vec<_>>();
                answered(json!({ "workers": workers }))
            }
            "engine::functions::list" => answered(json!({ "functions": [] })),
            "sandbox-libkrun::worker::status" => {
                match (&held.lock().unwrap().state, payload["instance"].as_u64()) {
                    (None, _) => refused(SandboxErrorCode::S504, 0),
                    (Some(state), Some(1)) => answered(status(state.clone(), None, None)),
                    (Some(_), _) => refused(SandboxErrorCode::S503, 1),
                }
            }
            "sandbox-libkrun::worker::stop" => {
                let mut vm = held.lock().unwrap();
                vm.stops.push(payload.clone());
                vm.state = Some(State::Stopped);
                vm.name_held = false;
                answered(status(State::Stopped, None, Some(15)))
            }
            "configuration::get" => {
                json!({ "error": { "code": "NOT_FOUND", "message": "none" } })
            }
            "configuration::migration-capabilities" => {
                answered(json!({ "source_priority_archive_revision": 1 }))
            }
            "configuration::migrate" => answered(json!({ "action": "missing" })),
            _ => not_found(),
        })
        .await;
        let engine = Arc::new(EngineClient::connect(&url, "t", "shop"));
        while !engine.is_connected() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let project = Project::open(
            &format!("own-vm-{}", uuid::Uuid::new_v4()),
            "shop".into(),
            ComposeFile::load(&path).unwrap(),
            engine,
            url,
        )
        .await
        .unwrap();
        (dir, project, vm)
    }

    /// SIGKILLs `own`'s `iii call sandbox::start` as its VM runs on under the worker's name, and
    /// lets the supervisor see it. Returns the command's pid.
    async fn kill_own_vm_command(
        dir: &Path,
        project: &Project,
        vm: &std::sync::Mutex<OwnVm>,
    ) -> u32 {
        {
            let mut vm = vm.lock().unwrap();
            vm.state = Some(State::Running);
            vm.name_held = true;
        }
        // The command writes its own pid once it has started: wait for a live one rather
        // than race a slow start (a killed command's file reads as none). It is not the
        // pid the supervisor runs where `sh -c` stays the command's parent (dash).
        let pid = own_command_pid(dir).await;
        nix::sys::signal::kill(
            nix::unistd::Pid::from_raw(pid as i32),
            nix::sys::signal::Signal::SIGKILL,
        )
        .unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;
        project.reap_unexpected_exits().await;
        pid
    }

    /// The pid `own`'s running command wrote, once it has written one.
    async fn own_command_pid(dir: &Path) -> u32 {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(pid) = alive(dir, "own") {
                return pid;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "own's command never wrote its pid"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    async fn own_status(project: &Project) -> ContainerStatus {
        project
            .status()
            .await
            .unwrap()
            .into_iter()
            .find(|status| status.container == "own")
            .unwrap()
    }

    /// Up, ready, on a command of its own: the one a crash took is `killed`.
    async fn assert_own_vm_came_back(project: &Project, killed: u32) {
        let own = own_status(project).await;
        assert_eq!(own.state, ChildStatus::Ready, "{:?}", own.last_error);
        assert_eq!(own.last_error, None);
        assert_ne!(own.pid, Some(killed));
        assert!(crate::process::is_running(own.pid.unwrap()));
    }

    /// Its VM lives on under its name, so there is no release to wait out and nothing to
    /// stop: the next command reattaches. Each crash costs one attempt, however many come.
    #[tokio::test]
    async fn a_killed_iii_sandbox_run_costs_one_attempt_and_comes_back_on_its_vm() {
        for policy in ["restart: always", "restart: on-failure"] {
            let (dir, project, vm) = own_vm_project(policy).await;
            let up = project.up(None, "up".into()).await;
            assert_eq!(up.status, OpStatus::Ok, "{up:?}");

            for crash in 1..=2 {
                let killed = kill_own_vm_command(dir.path(), &project, &vm).await;

                assert_own_vm_came_back(&project, killed).await;
                assert_eq!(
                    project.inner.lock().await.restarts.attempts["own"].spent,
                    crash
                );
                // The pid the next crash kills, written once the command has started.
                own_command_pid(dir.path()).await;
            }
            assert_eq!(vm.lock().unwrap().stops, Vec::<serde_json::Value>::new());
            project.shutdown().await;
        }
    }

    /// With no policy to run the command again, an operator's `up` does, as long as the
    /// lease has not taken the VM.
    #[tokio::test]
    async fn an_up_after_a_killed_iii_sandbox_run_comes_back_on_its_vm() {
        let (dir, project, vm) = own_vm_project("").await;
        let up = project.up(None, "up".into()).await;
        assert_eq!(up.status, OpStatus::Ok, "{up:?}");
        let killed = kill_own_vm_command(dir.path(), &project, &vm).await;
        assert_eq!(own_status(&project).await.state, ChildStatus::Failed);

        let up = project.up(None, "up".into()).await;

        assert_eq!(
            reply(&up, "own")["not_required_failures"],
            json!(null),
            "{up:?}"
        );
        assert_own_vm_came_back(&project, killed).await;
        assert_eq!(vm.lock().unwrap().stops, Vec::<serde_json::Value>::new());
        project.shutdown().await;
    }

    /// iii fx: the VM keeps the trust of its boot. Once the file gives another, neither the policy
    /// nor an `up` reattaches: the VM boots anew, so the record shows the trust of its guest.
    #[tokio::test]
    async fn a_killed_iii_sandbox_run_with_an_older_trust_boots_its_vm_anew() {
        for policy in ["restart: always", ""] {
            let (dir, project, vm) = own_vm_project(policy).await;
            let up = project.up(None, "up".into()).await;
            assert_eq!(up.status, OpStatus::Ok, "{up:?}");
            let older = Some("self-declared".to_string());
            let mut inner = project.inner.lock().await;
            inner.state.containers.get_mut("own").unwrap().ceiling = older;
            drop(inner);

            let killed = kill_own_vm_command(dir.path(), &project, &vm).await;
            if policy.is_empty() {
                let up = project.up(None, "up".into()).await;
                assert_eq!(up.status, OpStatus::Ok, "{up:?}");
            }

            assert_own_vm_came_back(&project, killed).await;
            assert_eq!(vm.lock().unwrap().stops.len(), 1, "{policy:?}");
            let record = project.inner.lock().await.state.containers["own"].clone();
            assert_eq!(record.ceiling.as_deref(), Some("confirmed"));
            project.shutdown().await;
        }
    }

    /// A VM edited before a `compose::add`, whose command then ends: its policy comes back on its
    /// VM, from the declaration that it ran, and the `up` that applies the edit boots a new one.
    #[tokio::test]
    async fn a_killed_iii_sandbox_run_of_an_edited_vm_boots_its_vm_anew_with_the_edit() {
        for policy in ["restart: always", ""] {
            let (dir, project, vm) = own_vm_project(policy).await;
            let up = project.up(None, "up".into()).await;
            assert_eq!(up.status, OpStatus::Ok, "{up:?}");
            let mut edited = project.held_file().await;
            let own = edited.containers.get_mut("own").unwrap();
            own.environment.insert("LABEL".into(), "v2".into());
            let (_, up, _) = project
                .reconcile_file(edited.clone(), &[], "add".into())
                .await;
            assert!(!up.changed, "{up:?}");

            let killed = kill_own_vm_command(dir.path(), &project, &vm).await;
            if !policy.is_empty() {
                assert_own_vm_came_back(&project, killed).await;
                assert_eq!(vm.lock().unwrap().stops.len(), 0);
            }
            let up = project
                .up_declared_until_shutdown(
                    edited,
                    None,
                    &Default::default(),
                    Vec::new(),
                    "up".into(),
                    project.shutdown.signal(),
                )
                .await
                .unwrap();
            assert_eq!(up.status, OpStatus::Ok, "{up:?}");
            assert_own_vm_came_back(&project, killed).await;
            assert_eq!(vm.lock().unwrap().stops.len(), 1, "{policy:?}");
            project.shutdown().await;
        }
    }

    /// An edit moves a worker out of its VM before a `compose::add` of another worker: the next
    /// `up` stops the VM, which the file has no more, and starts the worker on the host.
    #[tokio::test]
    async fn an_up_after_an_add_stops_the_vm_that_an_edit_moved_a_worker_out_of() {
        let (dir, project, vm) = own_vm_project("").await;
        let up = project.up(None, "up".into()).await;
        assert_eq!(up.status, OpStatus::Ok, "{up:?}");
        {
            let mut vm = vm.lock().unwrap();
            vm.state = Some(State::Running);
            vm.name_held = true;
        }
        manifest(dir.path(), "own", "scripts: {start: run}\n");
        let mut edited = project.held_file().await;
        let own = edited.containers.get_mut("own").unwrap();
        own.scripts.build = None;
        own.scripts.run = Some("exec sh ../sb/run.sh".into());
        let (_, add, _) = project
            .reconcile_file(edited.clone(), &[], "add".into())
            .await;
        assert!(!add.changed, "{add:?}");

        let up = project
            .up_declared_until_shutdown(
                edited,
                None,
                &Default::default(),
                Vec::new(),
                "up".into(),
                project.shutdown.signal(),
            )
            .await
            .unwrap();
        assert_eq!(up.status, OpStatus::Ok, "{up:?}");
        assert_eq!(vm.lock().unwrap().stops.len(), 1, "{up:?}");
        let own = own_status(&project).await;
        assert_eq!(own.state, ChildStatus::Ready, "{:?}", own.last_error);
        project.shutdown().await;
    }

    /// A restart someone asked for, after an edit say, boots the VM anew even though the
    /// command that ran it is already gone.
    #[tokio::test]
    async fn a_restart_asked_for_after_a_killed_iii_sandbox_run_stops_its_vm() {
        let (dir, project, vm) = own_vm_project("").await;
        let up = project.up(None, "up".into()).await;
        assert_eq!(up.status, OpStatus::Ok, "{up:?}");
        let killed = kill_own_vm_command(dir.path(), &project, &vm).await;

        let restart = project.restart_one("own", "restart".into()).await;

        assert_eq!(restart.status, OpStatus::Ok, "{restart:?}");
        assert_own_vm_came_back(&project, killed).await;
        let stops = std::mem::take(&mut vm.lock().unwrap().stops);
        assert_eq!(stops.len(), 1, "{stops:?}");
        assert_eq!(stops[0]["instance"], 1);
        assert_eq!(stops[0]["auth"], json!(project.sandbox_token));
        project.shutdown().await;
    }

    /// Its VM runs on under the name until the lease ends it, so `down` then `up` would
    /// reattach to the old source and environment.
    #[tokio::test]
    async fn a_down_after_a_killed_iii_sandbox_run_stops_its_vm() {
        let (dir, project, vm) = own_vm_project("").await;
        let up = project.up(None, "up".into()).await;
        assert_eq!(up.status, OpStatus::Ok, "{up:?}");
        kill_own_vm_command(dir.path(), &project, &vm).await;

        let down = project.down(Some("own"), "down".into()).await;

        assert!(down.changed, "{down:?}");
        let stops = std::mem::take(&mut vm.lock().unwrap().stops);
        assert_eq!(stops.len(), 1, "{stops:?}");
        assert_eq!(own_status(&project).await.state, ChildStatus::Stopped);
        project.shutdown().await;
    }

    /// A name held with no VM of ours running, or none that could hold it yet, is a stranger's.
    #[tokio::test]
    async fn a_name_held_while_the_vm_does_not_run_is_still_refused() {
        for state in [
            None,
            Some(State::Preparing),
            Some(State::Exited),
            Some(State::Stopped),
        ] {
            let (dir, project, vm) = own_vm_project("").await;
            {
                let mut vm = vm.lock().unwrap();
                vm.state = state.clone();
                vm.name_held = true;
            }

            let up = project.up(None, "up".into()).await;

            let own = up
                .containers
                .iter()
                .find(|result| result.container == "own")
                .unwrap();
            assert_eq!(own.state, ChildStatus::Failed, "{state:?}");
            let error = own.error.as_ref().unwrap();
            assert_eq!(error.code, "CONTAINER_NAME_TAKEN", "{state:?}");
            assert_eq!(alive(dir.path(), "own"), None);
            project.shutdown().await;
        }
    }

    /// A build can outlast `startup_timeout`, which starts with the process, so its first build
    /// is over before the process starts (spec 5.2), and a restart only runs it (spec 3.3).
    #[tokio::test]
    async fn a_container_that_runs_its_own_vm_is_built_before_its_process_starts() {
        let (dir, project, _) = own_vm_project("").await;
        let build = dir.path().join(".iii/build/own/build.json");

        let up = project.up(None, "up".into()).await;

        assert_eq!(up.status, OpStatus::Ok, "{up:?}");
        assert!(alive(dir.path(), "own").is_some());
        let built = std::fs::metadata(&build).unwrap().modified().unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.path().join(".iii/build/.gitignore")).unwrap(),
            "*\n"
        );

        let restart = project.restart_one("own", "restart".into()).await;
        assert_eq!(restart.status, OpStatus::Ok, "{restart:?}");
        assert_eq!(
            std::fs::metadata(&build).unwrap().modified().unwrap(),
            built
        );
        project.shutdown().await;
    }

    /// Its VM ended with the adapter, but its `iii call sandbox::start` may not have.
    #[tokio::test]
    async fn a_process_running_its_own_vm_is_stopped_when_the_adapter_does_not_come_back() {
        let (dir, project, _) = own_vm_project("").await;
        let up = project.up(None, "up".into()).await;
        assert_eq!(up.status, OpStatus::Ok, "{up:?}");
        std::fs::write(dir.path().join("sb").join("fail"), "").unwrap();

        let result = project.restart_one("sb", "restart".into()).await;

        assert_eq!(alive(dir.path(), "own"), None);
        assert_eq!(containers(&result), ["sb", "own"]);
        let status = project.status().await.unwrap();
        let own = status.iter().find(|status| status.container == "own");
        assert_eq!(own.unwrap().state, ChildStatus::Failed);
        project.shutdown().await;
    }

    /// A restart cancelled before it stopped the adapter leaves the adapter running, and its
    /// VMs with it: none is stopped or marked failed.
    #[tokio::test]
    async fn a_restart_cancelled_before_the_adapter_stops_leaves_its_vms_alone() {
        let (dir, project, _) = own_vm_project("").await;
        let up = project.up(None, "up".into()).await;
        assert_eq!(up.status, OpStatus::Ok, "{up:?}");
        let (sb, own) = (
            own_command_pid_of(dir.path(), "sb").await,
            own_command_pid(dir.path()).await,
        );

        // The file held, the restart waits in `vms_hosted_by` until it is cancelled.
        let held = project.file.write().await;
        let controller = crate::shutdown::ShutdownController::default();
        let restart = tokio::spawn({
            let (project, signal) = (project.clone(), controller.signal());
            async move {
                project
                    .restart_one_until_shutdown("sb", "restart".into(), signal)
                    .await
            }
        });
        tokio::time::sleep(Duration::from_millis(200)).await;
        controller.cancel();
        drop(held);
        let result = restart.await.unwrap();

        assert_eq!(
            result
                .primary_error
                .as_ref()
                .map(|error| error.code.as_str()),
            Some("OPERATION_CANCELLED"),
            "{result:?}"
        );
        assert_eq!(alive(dir.path(), "sb"), Some(sb));
        assert_eq!(alive(dir.path(), "own"), Some(own));
        let own = own_status(&project).await;
        assert_eq!(own.state, ChildStatus::Ready, "{:?}", own.last_error);
        project.shutdown().await;
    }

    /// The pid `worker`'s running process wrote, once it has written one.
    async fn own_command_pid_of(dir: &Path, worker: &str) -> u32 {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(pid) = alive(dir, worker) {
                return pid;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "{worker} never wrote its pid"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// `status: ok` means every required worker is up, so the reply names the
    /// rest, as it does for a VM restarted by name.
    #[tokio::test]
    async fn a_vm_that_is_not_required_and_does_not_come_back_is_named_in_the_reply() {
        let fixture = fixture("").await;
        std::fs::write(fixture.dir.path().join("refuse"), "").unwrap();

        let result = fixture.project.restart_one("sb", "restart".into()).await;

        assert_eq!(result.status, OpStatus::Ok, "{result:?}");
        let reply = reply(&result, "sb");
        assert_eq!(reply["affected_workers"], json!(["vm", "web"]));
        assert_eq!(reply["not_required_failures"], json!(["vm", "web"]));
        assert_eq!(fixture.state_of("vm").await, ChildStatus::Failed);
        fixture.project.shutdown().await;
    }

    /// `sb` beside `own`, declared with `fields`, `iii` being `script`.
    fn write_small_project(dir: &Path, fields: &str, script: &str) -> PathBuf {
        manifest(
            dir,
            "sb",
            "name: sandbox-libkrun\nscripts: {start: sh run.sh}\n",
        );
        std::fs::write(dir.join("sb/run.sh"), RUN).unwrap();
        manifest(
            dir,
            "own",
            "runtime: {base_image: python}\nscripts: {start: run}\n",
        );
        let bin = dir.join("bin");
        std::fs::create_dir(&bin).unwrap();
        std::fs::write(bin.join("iii"), script).unwrap();
        std::fs::set_permissions(
            bin.join("iii"),
            std::os::unix::fs::PermissionsExt::from_mode(0o755),
        )
        .unwrap();
        let path = dir.join("worker-compose.yaml");
        std::fs::write(
            &path,
            format!(
                "startup_timeout: 5s\nstop_timeout: 100ms\ncontainers:\n  sb: {{worker: path://./sb}}\n  \
                 own:\n    worker: path://./own\n    environment: {{PATH: '{}:/usr/bin:/bin'}}\n    {fields}\n",
                bin.display()
            ),
        )
        .unwrap();
        path
    }

    /// The project at `path`, opened by daemon `daemon` on a stand-in engine that asks
    /// `answer` first: what `sb` and `own` hold of the worker list while their pids live, and the
    /// configuration calls, are answered when it does not.
    async fn open_small_project(
        path: &Path,
        daemon: &str,
        answer: impl Fn(&str, &serde_json::Value) -> Option<serde_json::Value> + Send + Sync + 'static,
    ) -> Arc<Project> {
        let root = path.parent().unwrap().to_path_buf();
        let (url, _called) = fake_engine_url(move |function, payload| {
            if let Some(answer) = answer(function, payload) {
                return answer;
            }
            match function {
                "engine::workers::list" => {
                    let workers = ["sb", "own"]
                        .into_iter()
                        .filter(|worker| alive(&root, worker).is_some())
                        .map(|worker| json!({ "name": worker, "namespace": "shop" }))
                        .collect::<Vec<_>>();
                    answered(json!({ "workers": workers }))
                }
                "engine::functions::list" => answered(json!({ "functions": [] })),
                "configuration::get" => {
                    json!({ "error": { "code": "NOT_FOUND", "message": "none" } })
                }
                "configuration::migration-capabilities" => {
                    answered(json!({ "source_priority_archive_revision": 1 }))
                }
                "configuration::migrate" => answered(json!({ "action": "missing" })),
                _ => not_found(),
            }
        })
        .await;
        let engine = Arc::new(EngineClient::connect(&url, "t", "shop"));
        while !engine.is_connected() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        Project::open(
            daemon,
            "shop".into(),
            ComposeFile::load(path).unwrap(),
            engine,
            url,
        )
        .await
        .unwrap()
    }

    const EXPLICIT: &str = "start_after: [sb]\n    scripts: {build: iii call sandbox::build, run: iii call sandbox::start}";

    /// iii fx: each start compares the `source` of the `interface.json` of a `path://` worker
    /// with its files. `warn` (the default) starts it with a warning, `refuse` does not start it
    /// (`INTERFACE_STALE`), `ignore` starts it and says nothing. The entry's `fx.stale` wins over
    /// the file's, and the next start compares again.
    #[tokio::test]
    async fn a_stale_interface_warns_refuses_or_is_ignored_at_start() {
        for (top, entry, ready, warned) in [
            ("", "", true, true),
            ("fx: {stale: warn}\n", ", fx: {stale: refuse}", false, false),
            (
                "fx: {stale: refuse}\n",
                ", fx: {stale: ignore}",
                true,
                false,
            ),
        ] {
            let dir = tempfile::tempdir().unwrap();
            manifest(dir.path(), "own", "scripts: {start: sh run.sh}\n");
            std::fs::write(dir.path().join("own/run.sh"), RUN).unwrap();
            let interface = dir.path().join("own/interface.json");
            std::fs::write(
                &interface,
                r#"{"worker": "own", "source": {"iii.worker.yaml": "sha256:00"}, "build": {}, "functions": []}"#,
            )
            .unwrap();
            let path = dir.path().join("worker-compose.yaml");
            std::fs::write(
                &path,
                format!(
                    "startup_timeout: 5s\nstop_timeout: 100ms\n{top}containers:\n  own: {{worker: path://./own{entry}}}\n"
                ),
            )
            .unwrap();
            let project = open_small_project(
                &path,
                &format!("fx-stale-{}", uuid::Uuid::new_v4()),
                |_, _| None,
            )
            .await;

            let (up, lines) =
                crate::report::capture_daemon_lines(project.up(None, "up".into())).await;
            let case = format!("{top}{entry}: {up:?} {lines:?}");
            assert_eq!(up.status, OpStatus::Ok, "{case}");
            assert_eq!(alive(dir.path(), "own").is_some(), ready, "{case}");
            let warnings = lines
                .iter()
                .filter(|line| line.contains("own/interface.json is older than its source"))
                .count();
            assert_eq!(warnings, usize::from(warned), "{case}");
            let error = up.containers[0]
                .error
                .as_ref()
                .map(|error| error.code.as_str());
            assert_eq!(error, (!ready).then_some("INTERFACE_STALE"), "{case}");

            if !ready {
                // `iii call fx::check` writes it again: the next start compares again and starts.
                let folder = dir.path().join("own").canonicalize().unwrap();
                let (source, _) = crate::fx::source::source_of(&folder).unwrap();
                let source: serde_json::Map<String, serde_json::Value> = source
                    .iter()
                    .map(|(file, hash)| (file.clone(), hash.as_str().unwrap().into()))
                    .collect();
                std::fs::write(
                    &interface,
                    json!({"worker": "own", "source": source, "build": {}, "functions": []})
                        .to_string(),
                )
                .unwrap();
                let up = project.up(None, "up".into()).await;
                assert_eq!(up.status, OpStatus::Ok, "{up:?}");
                assert!(alive(dir.path(), "own").is_some(), "{up:?}");
            }
            project.shutdown().await;
        }
    }

    /// Spec 7.3, step 2: the VM a 0.26 daemon left running holds the worker's name. Once the
    /// adapter is up it is stopped, before the first build, its record is dropped, and its data
    /// stays: nothing calls `worker::destroy`.
    #[tokio::test]
    async fn a_vm_a_026_daemon_left_running_is_stopped_before_the_first_build() {
        stops_the_026_vm_before_the_first_build(ChildStatus::Ready).await;
    }

    /// The same VM, in a project reopened before its container started: the record this daemon
    /// marked stopped, or failed when a start could not stop the VM, still names it.
    #[tokio::test]
    async fn a_reopened_project_still_stops_the_026_vm_it_had_not_stopped() {
        for recorded in [ChildStatus::Stopped, ChildStatus::Failed] {
            stops_the_026_vm_before_the_first_build(recorded).await;
        }
    }

    async fn stops_the_026_vm_before_the_first_build(recorded: ChildStatus) {
        let dir = tempfile::tempdir().unwrap();
        let path = write_small_project(dir.path(), EXPLICIT, &fake_iii());
        let daemon = format!("legacy-vm-{}", uuid::Uuid::new_v4());
        let file = ComposeFile::load(&path).unwrap();
        let store = StateStore::for_project(&daemon, &file.path).unwrap();
        let mut state = DaemonState::new(&file.path, "shop");
        state.owner = Some(crate::state::Owner::current());
        state.containers.insert(
            "own".into(),
            crate::state::ChildRecord {
                pid: None,
                birth: None,
                vm: Some(crate::state::VmRecord {
                    adapter: "sandbox-libkrun".into(),
                    namespace: "shop".into(),
                    vm_id: "v026".into(),
                    instance: 4,
                }),
                status: recorded,
                started_at: 0,
                last_error: None,
                sealed_run: None,
                last_sealed_run: None,
                ceiling: None,
                started: None,
                update_pending: false,
            },
        );
        store.save(&state).unwrap();

        let legacy = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let calls = Arc::new(std::sync::Mutex::new(Vec::<(String, bool)>::new()));
        let (running, called, build) = (
            legacy.clone(),
            calls.clone(),
            dir.path().join(".iii/build/own/build.json"),
        );
        let project = open_small_project(&path, &daemon, move |function, payload| {
            let live = running.load(std::sync::atomic::Ordering::SeqCst);
            match function {
                // The 0.26 guest holds the name while its VM runs.
                "engine::workers::list" if live => Some(answered(
                    json!({ "workers": [{ "name": "own", "namespace": "shop" }] }),
                )),
                "sandbox-libkrun::worker::status"
                    if live && payload["vm_id"] == "v026" && payload["instance"] == 4 =>
                {
                    Some(answered(status(State::Running, None, None)))
                }
                "sandbox-libkrun::worker::stop" | "sandbox-libkrun::worker::destroy" => {
                    called
                        .lock()
                        .unwrap()
                        .push((function.to_string(), build.exists()));
                    running.store(false, std::sync::atomic::Ordering::SeqCst);
                    Some(answered(status(State::Stopped, None, Some(15))))
                }
                "sandbox-libkrun::worker::status" => Some(refused(SandboxErrorCode::S504, 0)),
                _ => None,
            }
        })
        .await;

        let up = project.up(None, "up".into()).await;

        assert_eq!(up.status, OpStatus::Ok, "{recorded:?}: {up:?}");
        assert_eq!(
            *calls.lock().unwrap(),
            [("sandbox-libkrun::worker::stop".to_string(), false)],
            "{recorded:?}"
        );
        assert!(dir.path().join(".iii/build/own/build.json").exists());
        assert!(alive(dir.path(), "own").is_some());
        assert_eq!(store.load().unwrap().unwrap().containers["own"].vm, None);
        project.shutdown().await;
    }

    /// Spec 5.2: a failed first build fails the start with `BUILD_FAILED`, carrying the build's
    /// own code; `build: ""` starts at once, with no build.
    #[tokio::test]
    async fn a_failed_first_build_fails_the_start_with_build_failed() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_small_project(
            dir.path(),
            "scripts: {build: 'echo no; exit 3', run: sh ../sb/run.sh}",
            &fake_iii(),
        );
        let project = open_small_project(
            &path,
            &format!("build-failed-{}", uuid::Uuid::new_v4()),
            |_, _| None,
        )
        .await;

        let up = project.up(Some("own"), "up".into()).await;

        let own = &up.containers[0];
        assert_eq!(own.state, ChildStatus::Failed, "{up:?}");
        let error = own.error.clone().unwrap();
        assert_eq!(error.code, "BUILD_FAILED");
        let cause = error.cause.unwrap();
        assert_eq!(
            (cause.code.as_str(), cause.message.as_str()),
            ("EXIT_3", "no")
        );
        project.shutdown().await;

        let dir = tempfile::tempdir().unwrap();
        let path = write_small_project(
            dir.path(),
            "scripts: {build: '', run: sh ../sb/run.sh}",
            &fake_iii(),
        );
        let project = open_small_project(
            &path,
            &format!("no-build-{}", uuid::Uuid::new_v4()),
            |_, _| None,
        )
        .await;
        let up = project.up(Some("own"), "up".into()).await;
        assert_eq!(up.status, OpStatus::Ok, "{up:?}");
        assert!(!dir.path().join(".iii/build").exists());
        project.shutdown().await;
    }

    /// Spec 7.4: `compose::build` starts the adapter of a project that is down, builds, and
    /// starts nothing else.
    #[tokio::test]
    async fn compose_build_starts_the_adapter_and_runs_nothing() {
        let fixture = fixture("").await;
        fixture.project.down(None, "down".into()).await;
        assert!(fixture.alive("sb").is_none());
        std::fs::remove_dir_all(fixture.dir.path().join(".iii/build")).unwrap();
        let controller = crate::shutdown::ShutdownController::default();

        let results = fixture
            .project
            .build(None, "build", &controller.signal())
            .await
            .unwrap()
            .results;

        let built: Vec<_> = results
            .iter()
            .map(|result| (result.worker.as_str(), result.status))
            .collect();
        assert_eq!(
            built,
            [
                ("vm", lifecycle::BuildStatus::Built),
                ("web", lifecycle::BuildStatus::Built)
            ]
        );
        assert!(fixture.alive("sb").is_some());
        assert_eq!(fixture.alive("vm"), None);
        assert_eq!(fixture.started(), Vec::<String>::new());
        assert!(fixture.dir.path().join(".iii/build/vm/build.json").exists());
        fixture.project.shutdown().await;
    }

    /// The cancel of `compose::build` reaches the start of the adapter it waits for: the build
    /// ends at once, cancelled, and builds nothing.
    #[tokio::test]
    async fn a_cancelled_compose_build_stops_waiting_for_the_adapter() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_small_project(dir.path(), EXPLICIT, &fake_iii());
        // No worker ever registers: the adapter's start would wait out its 5 s timeout.
        let project = open_small_project(
            &path,
            &format!("build-cancel-{}", uuid::Uuid::new_v4()),
            |function, _| {
                (function == "engine::workers::list").then(|| answered(json!({ "workers": [] })))
            },
        )
        .await;
        let controller = crate::shutdown::ShutdownController::default();
        let signal = controller.signal();
        let began = std::time::Instant::now();
        let (run, ()) = tokio::join!(project.build(None, "build", &signal), async {
            tokio::time::sleep(Duration::from_millis(300)).await;
            controller.cancel();
        });

        let run = run.unwrap();
        assert!(run.cancelled);
        assert!(run.results.is_empty(), "{:?}", run.results);
        assert!(
            began.elapsed() < Duration::from_secs(4),
            "{:?}",
            began.elapsed()
        );
        assert!(!dir.path().join(".iii/build/own").exists());
        project.shutdown().await;
    }

    /// The cancel of `compose::build` reaches its check whether the adapter runs too: another
    /// operation that holds the project, such as the slow first build of an `up`, does not keep a
    /// cancelled VM build, and the `compose::down` that waits for it, waiting.
    #[tokio::test]
    async fn a_cancelled_compose_build_does_not_wait_for_the_project_to_check_its_adapter() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_small_project(dir.path(), EXPLICIT, &fake_iii());
        let project = open_small_project(
            &path,
            &format!("build-held-{}", uuid::Uuid::new_v4()),
            |function, _| {
                (function == "engine::workers::list").then(|| answered(json!({ "workers": [] })))
            },
        )
        .await;
        let held = project.inner.lock().await;
        let controller = crate::shutdown::ShutdownController::default();
        let signal = controller.signal();
        let (run, ()) = tokio::join!(
            tokio::time::timeout(
                Duration::from_secs(5),
                project.build(None, "build", &signal)
            ),
            async {
                tokio::time::sleep(Duration::from_millis(300)).await;
                controller.cancel();
            }
        );
        drop(held);

        let run = run
            .expect("the cancelled build waited for the project")
            .unwrap();
        assert!(run.cancelled);
        assert!(run.results.is_empty(), "{:?}", run.results);
        project.shutdown().await;
    }

    /// A container that went down failing with a rebuild left to finish, such as a VM its
    /// adapter's restart took along and whose build then failed, is pending for a retried add or
    /// update, which starts it. One the operator stopped is left alone.
    #[tokio::test]
    async fn a_failed_container_with_a_rebuild_to_finish_is_pending() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_small_project(
            dir.path(),
            "scripts: {build: 'true', run: sh ../sb/run.sh}",
            &fake_iii(),
        );
        let project = open_small_project(
            &path,
            &format!("pending-{}", uuid::Uuid::new_v4()),
            |_, _| None,
        )
        .await;
        let file = ComposeFile::load(&path).unwrap();
        crate::build_step::mark_rebuilt(&file.path, "own");
        for (status, pending) in [(ChildStatus::Failed, true), (ChildStatus::Stopped, false)] {
            project.inner.lock().await.state.containers.insert(
                "own".to_string(),
                crate::state::ChildRecord {
                    pid: None,
                    birth: None,
                    vm: None,
                    status,
                    started_at: 0,
                    last_error: None,
                    sealed_run: None,
                    last_sealed_run: None,
                    ceiling: None,
                    started: None,
                    update_pending: false,
                },
            );
            assert_eq!(
                project
                    .pending_rebuilds(&file)
                    .await
                    .contains(&"own".to_string()),
                pending,
                "{status:?}"
            );
        }

        // A `compose::down` of a failed container with nothing left to stop is the operator's
        // stop all the same: the retry leaves it down.
        project.inner.lock().await.state.containers.insert(
            "own".to_string(),
            crate::state::ChildRecord {
                pid: None,
                birth: None,
                vm: None,
                status: ChildStatus::Failed,
                started_at: 0,
                last_error: None,
                sealed_run: None,
                last_sealed_run: None,
                ceiling: None,
                started: None,
                update_pending: false,
            },
        );
        let down = project.down(Some("own"), "down".into()).await;
        assert_eq!(down.status, OpStatus::Ok, "{down:?}");
        assert!(
            !project
                .pending_rebuilds(&file)
                .await
                .contains(&"own".to_string()),
            "a stopped container is not pending"
        );
        project.shutdown().await;
    }

    /// `compose::remove` keeps a VM's data unless asked to prune it (spec 8.2): its destroy
    /// carries `prune` only then, and keeping the data asks the adapter for `worker.prune` first.
    #[tokio::test]
    async fn remove_sends_prune_only_when_asked() {
        for prune in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let path = write_small_project(dir.path(), EXPLICIT, &fake_iii());
            let calls = Arc::new(std::sync::Mutex::new(Vec::<(String, Option<bool>)>::new()));
            let called = calls.clone();
            let project = open_small_project(
                &path,
                &format!("remove-prune-{}", uuid::Uuid::new_v4()),
                move |function, payload| {
                    let answer = match function {
                        "sandbox-libkrun::adapter::info" => answered(json!({
                            "adapter": "sandbox-libkrun",
                            "adapter_version": "0.5.0",
                            "contract": { "major": 1, "minor": 4 },
                            "features": ["worker.prune"],
                        })),
                        "sandbox-libkrun::worker::destroy" => {
                            answered(json!({ "destroyed": true }))
                        }
                        "sandbox-libkrun::worker::status" | "sandbox-libkrun::worker::stop" => {
                            return Some(refused(SandboxErrorCode::S504, 0));
                        }
                        _ => return None,
                    };
                    let suffix = function.trim_start_matches("sandbox-libkrun::").to_string();
                    let prune = payload.get("prune").and_then(serde_json::Value::as_bool);
                    called.lock().unwrap().push((suffix, prune));
                    Some(answer)
                },
            )
            .await;
            let up = project.up(None, "up".into()).await;
            assert_eq!(up.status, OpStatus::Ok, "{up:?}");
            calls.lock().unwrap().clear();

            let next = ComposeFile::parse(
                "startup_timeout: 5s\nstop_timeout: 100ms\ncontainers:\n  sb: {worker: path://./sb}\n",
                &path,
            )
            .unwrap();
            let (removed, _) = project
                .reconcile_removals(next, &["own".into()], "remove".into(), prune)
                .await;
            assert_eq!(removed[0].status, OpStatus::Ok, "{removed:?}");
            let expected: Vec<(String, Option<bool>)> = if prune {
                vec![("worker::destroy".into(), Some(true))]
            } else {
                vec![
                    ("adapter::info".into(), None),
                    ("worker::destroy".into(), None),
                ]
            };
            assert_eq!(*calls.lock().unwrap(), expected, "prune {prune}");
            project.shutdown().await;
        }
    }

    /// The adapter refuses to destroy the state of a build that runs (S509): `remove` stops the
    /// build first, then destroys, asking again while the adapter aborts it.
    #[tokio::test]
    async fn remove_stops_a_running_build_before_it_destroys_the_vm() {
        let dir = tempfile::tempdir().unwrap();
        let script = fake_iii().replacen(
            "if [ \"$2\" = sandbox::build ]; then\n",
            "if [ \"$2\" = sandbox::build ]; then\ntest -e ../slow && echo $$ > ../build.pid && exec sleep 30\n",
            1,
        );
        let path = write_small_project(dir.path(), EXPLICIT, &script);
        let pid_file = dir.path().join("build.pid");
        let destroys = Arc::new(std::sync::Mutex::new(Vec::<bool>::new()));
        let (called, pid) = (destroys.clone(), pid_file.clone());
        let project = open_small_project(
            &path,
            &format!("remove-build-{}", uuid::Uuid::new_v4()),
            move |function, _| match function {
                "sandbox-libkrun::worker::destroy" => {
                    let building = std::fs::read_to_string(&pid)
                        .ok()
                        .and_then(|pid| pid.trim().parse().ok())
                        .is_some_and(crate::process::is_running);
                    let mut called = called.lock().unwrap();
                    called.push(building);
                    Some(if building || called.len() == 1 {
                        refused(SandboxErrorCode::S509, 0)
                    } else {
                        answered(json!({ "destroyed": true }))
                    })
                }
                "sandbox-libkrun::worker::status" | "sandbox-libkrun::worker::stop" => {
                    Some(refused(SandboxErrorCode::S504, 0))
                }
                _ => None,
            },
        )
        .await;
        let up = project.up(None, "up".into()).await;
        assert_eq!(up.status, OpStatus::Ok, "{up:?}");
        std::fs::write(dir.path().join("slow"), "").unwrap();
        let controller = crate::shutdown::ShutdownController::default();
        let building = tokio::spawn({
            let (project, signal) = (project.clone(), controller.signal());
            async move { project.build(Some("own"), "build", &signal).await }
        });
        // The build writes its pid, or ends before it does: bounded either way.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        while !pid_file.exists() {
            if building.is_finished() || tokio::time::Instant::now() >= deadline {
                controller.cancel();
                let ended = tokio::time::timeout(Duration::from_secs(10), building).await;
                project.shutdown().await;
                panic!("the build never wrote its pid: {ended:?}");
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        let next = ComposeFile::parse(
            "startup_timeout: 5s\nstop_timeout: 100ms\ncontainers:\n  sb: {worker: path://./sb}\n",
            &path,
        )
        .unwrap();
        let (removed, _) = project
            .reconcile_removals(next, &["own".into()], "remove".into(), true)
            .await;

        assert_eq!(removed[0].status, OpStatus::Ok, "{removed:?}");
        assert_eq!(*destroys.lock().unwrap(), [false, false]);
        let results = building.await.unwrap().unwrap().results;
        assert_eq!(results[0].status, lifecycle::BuildStatus::Failed);
        assert_eq!(results[0].error.as_ref().unwrap().code, "BUILD_STOPPED");
        assert!(!dir.path().join(".iii/build/own").exists());
        project.shutdown().await;
    }

    /// Spec 5.3: a container whose package changed is rebuilt while its old build runs, then
    /// its restart runs the new build and builds nothing; a rebuild that fails leaves it running
    /// and is `BUILD_FAILED`.
    #[tokio::test]
    async fn a_changed_package_is_rebuilt_while_the_old_build_runs() {
        use crate::build_record;

        let dir = tempfile::tempdir().unwrap();
        let path = write_small_project(
            dir.path(),
            "scripts: {build: 'touch ../building; i=0; while [ ! -e ../release ] && [ $i -lt 600 ]; do sleep 0.05; i=$((i+1)); done; rm ../building', run: sh ../sb/run.sh}",
            &fake_iii(),
        );
        let project = open_small_project(
            &path,
            &format!("rebuild-{}", uuid::Uuid::new_v4()),
            |_, _| None,
        )
        .await;
        // The first build, at `up`, runs released.
        let release = dir.path().join("release");
        std::fs::write(&release, "").unwrap();
        let up = project.up(Some("own"), "up".into()).await;
        assert_eq!(up.status, OpStatus::Ok, "{up:?}");
        std::fs::remove_file(&release).unwrap();
        let running = alive(dir.path(), "own").unwrap();
        let build = dir.path().join(".iii/build/own");
        let built = build_record::read(&build).unwrap().unwrap();
        let moved = |record: &crate::build_record::BuildRecord| {
            let mut moved = record.clone();
            moved.source = crate::build_record::BuildSource::Path {
                dir: "./old".into(),
            };
            build_record::write(&build, &moved).unwrap();
        };
        moved(&built);
        let file = ComposeFile::load(&path).unwrap();
        let marker = dir.path().join("building");
        let own = ["own".to_string()];

        let controller = crate::shutdown::ShutdownController::default();
        let signal = controller.signal();
        let rebuild = crate::report::capture_daemon_lines(
            project.rebuild_changed(&file, &own, "update", &signal),
        );
        tokio::pin!(rebuild);
        // The script writes `building`, then waits for the test's `release`, at most 30 s. A rebuild
        // that ends without the marker, or a marker that never comes, fails the test instead of
        // leaving it waiting.
        let seen = tokio::time::timeout(Duration::from_secs(30), async {
            tokio::select! {
                biased;
                () = async {
                    while !marker.exists() {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                } => Ok(alive(dir.path(), "own")),
                (rebuilt, _) = &mut rebuild => Err(rebuilt),
            }
        })
        .await;
        let during = match seen {
            // The script waits for `release`: the old process is checked while it builds.
            Ok(Ok(during)) => {
                std::fs::write(&release, "").unwrap();
                during
            }
            Ok(Err(rebuilt)) => {
                project.shutdown().await;
                panic!("the rebuild ended without running its script: {rebuilt:?}");
            }
            Err(_) => {
                project.shutdown().await;
                panic!("the rebuild's script never wrote {}", marker.display());
            }
        };
        let (rebuilt, lines) = rebuild.await;

        assert!(rebuilt.failed.is_empty(), "{rebuilt:?}");
        assert_eq!(rebuilt.built, own);
        assert_eq!(
            during,
            Some(running),
            "the old build stopped during the rebuild"
        );
        assert_eq!(lines, ["own: package changed (./old -> ./own); rebuilding"]);
        assert_eq!(
            build_record::read(&build).unwrap().unwrap().source,
            built.source
        );
        let (restart, lines) =
            crate::report::capture_daemon_lines(project.restart_one("own", "restart".into())).await;
        assert_eq!(restart.status, OpStatus::Ok, "{restart:?}");
        assert!(
            !lines
                .iter()
                .any(|line| line.contains("rebuilding") || line.contains("no build yet")),
            "{lines:?}"
        );

        // A failed rebuild: still running on the build it had.
        let running = alive(dir.path(), "own").unwrap();
        moved(&build_record::read(&build).unwrap().unwrap());
        std::fs::write(
            &path,
            std::fs::read_to_string(&path).unwrap().replace(
                "touch ../building; i=0; while [ ! -e ../release ] && [ $i -lt 600 ]; do sleep 0.05; i=$((i+1)); done; rm ../building",
                "echo nope; exit 4",
            ),
        )
        .unwrap();
        let failing = ComposeFile::load(&path).unwrap();
        let failed = project
            .rebuild_changed(&failing, &own, "update", &signal)
            .await
            .failed;
        assert_eq!(failed.len(), 1, "{failed:?}");
        assert_eq!(failed[0].1.code(), "BUILD_FAILED");
        assert_eq!(alive(dir.path(), "own"), Some(running));

        // A remove under way: the rebuild gives up before it decides anything.
        let stopping = crate::build_step::stop(&path, "own").await;
        let failed = project
            .rebuild_changed(&failing, &own, "update", &signal)
            .await
            .failed;
        assert!(
            matches!(
                &failed[..],
                [(key, crate::error::ComposeError::BuildFailed { code, .. })]
                    if key == "own" && code == "BUILD_STOPPED"
            ),
            "{failed:?}"
        );
        drop(stopping);
        project.shutdown().await;
    }

    /// The VMs that go down with a restarting adapter: what an add cannot keep on its old build.
    #[tokio::test]
    async fn the_vms_of_a_restarting_adapter_restart_with_it() {
        let fixture = fixture("").await;
        let mut vms = fixture.project.vms_restarting_with(&["sb".into()]).await;
        vms.sort();
        assert_eq!(vms, ["vm", "web"]);
        assert!(
            fixture
                .project
                .vms_restarting_with(&["api".into(), "vm".into()])
                .await
                .is_empty()
        );
        fixture.project.shutdown().await;
    }

    /// A cancel stops a rebuild at once and builds nothing more: the container keeps running on
    /// its old build, and the caller restarts nothing.
    #[tokio::test]
    async fn a_cancelled_rebuild_stops_and_builds_nothing_more() {
        use crate::build_record;

        let dir = tempfile::tempdir().unwrap();
        let path = write_small_project(
            dir.path(),
            "scripts: {build: 'test -e ../slow && touch ../building && sleep 30; true', run: sh ../sb/run.sh}",
            &fake_iii(),
        );
        let project = open_small_project(
            &path,
            &format!("cancel-rebuild-{}", uuid::Uuid::new_v4()),
            |_, _| None,
        )
        .await;
        let up = project.up(Some("own"), "up".into()).await;
        assert_eq!(up.status, OpStatus::Ok, "{up:?}");
        let running = alive(dir.path(), "own").unwrap();
        let build = dir.path().join(".iii/build/own");
        let mut moved = build_record::read(&build).unwrap().unwrap();
        moved.source = crate::build_record::BuildSource::Path {
            dir: "./old".into(),
        };
        build_record::write(&build, &moved).unwrap();
        std::fs::write(dir.path().join("slow"), "").unwrap();
        let file = ComposeFile::load(&path).unwrap();
        let own = ["own".to_string()];

        let controller = crate::shutdown::ShutdownController::default();
        let signal = controller.signal();
        let marker = dir.path().join("building");
        let began = std::time::Instant::now();
        let (rebuilt, started) = tokio::join!(
            project.rebuild_changed(&file, &own, "update", &signal),
            async {
                // Cancelled whether the script started or not, so a rebuild that never starts it
                // ends too, and is reported below.
                let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
                while !marker.exists() && tokio::time::Instant::now() < deadline {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                controller.cancel();
                marker.exists()
            }
        );
        if !started {
            project.shutdown().await;
            panic!("the rebuild never started its script: {rebuilt:?}");
        }

        assert!(rebuilt.cancelled, "{rebuilt:?}");
        assert!(
            rebuilt.built.is_empty() && rebuilt.failed.is_empty(),
            "{rebuilt:?}"
        );
        assert!(
            began.elapsed() < Duration::from_secs(20),
            "{:?}",
            began.elapsed()
        );
        assert_eq!(alive(dir.path(), "own"), Some(running));
        assert_eq!(build_record::read(&build).unwrap().unwrap(), moved);

        // Asked once cancelled, it builds nothing at all.
        std::fs::remove_file(&marker).unwrap();
        let rebuilt = project
            .rebuild_changed(&file, &own, "update", &signal)
            .await;
        assert!(rebuilt.cancelled, "{rebuilt:?}");
        assert!(!marker.exists());
        project.shutdown().await;
    }
}

#[cfg(test)]
mod status_tests;

#[cfg(test)]
mod effect_sets_tests;
