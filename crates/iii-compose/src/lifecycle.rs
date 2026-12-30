// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! `up` and `down`.
//!
//! Three rules shape everything here:
//!
//! 1. **A container is up only when the engine has seen it.** Spawning is not
//!    starting: readiness is the child appearing under `(namespace, container)`
//!    in the engine, which is the same fact its dependents rely on.
//! 2. **Rollback undoes this operation, not the world.** A failed `up` stops
//!    what it started, in reverse order, and leaves containers that were
//!    already running untouched.
//! 3. **Teardown follows the graph backwards.** Dependents stop before the
//!    things they depend on, so nothing is talking to a worker that just went
//!    away. Removal is the explicit exception: its validated new graph first
//!    drops those edges, then only the deleted container stops.

use std::{
    collections::{BTreeMap, BTreeSet},
    time::{Duration, Instant},
};

use futures::StreamExt;
use serde::Serialize;

use crate::{
    config::{ComposeFile, Container, RestartOrder, RestartPolicy},
    configuration::merge,
    dag,
    engine::{Cancelled, EngineClient, Handover, PeerCopy, Replacement},
    error::{ComposeError, Result},
    hooks,
    logs::LogStore,
    manifest::StartSpec,
    process::{Outcome, Supervised, spawn_supervised_piped},
    report, restart,
    spawn::{SpawnCtx, resolve_working_dir, spawn_plan},
    state::{ChildRecord, ChildStatus},
};

/// Outcome of one `up` or `down`. The shape is the JSON that `compose::*`
/// returns, so it is a contract: fields are added, never repurposed.
#[derive(Debug, Clone, Serialize, schemars::JsonSchema, PartialEq, Eq)]
pub struct OpResult {
    pub operation_id: String,
    pub status: OpStatus,
    /// False when the operation was a no-op — every requested container was
    /// already in the desired state.
    pub changed: bool,
    pub containers: Vec<ContainerResult>,
    #[serde(skip)]
    #[schemars(skip)]
    pub(crate) primary_error: Option<OpError>,
}

#[derive(Debug, Clone, Copy, Serialize, schemars::JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum OpStatus {
    Ok,
    Failed,
}

#[derive(Debug, Clone, Serialize, schemars::JsonSchema, PartialEq, Eq)]
pub struct ContainerResult {
    pub container: String,
    pub state: ChildStatus,
    pub changed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<OpError>,
}

#[derive(Debug, Clone, Serialize, schemars::JsonSchema, PartialEq, Eq)]
pub struct OpError {
    pub code: String,
    pub message: String,
    /// What a `BUILD_FAILED` carries: the build's own error.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cause: Option<OpErrorCause>,
}

/// The error under a `BUILD_FAILED`: the build's own code and message (spec 4.1).
#[derive(Debug, Clone, Serialize, schemars::JsonSchema, PartialEq, Eq)]
pub struct OpErrorCause {
    pub code: String,
    pub message: String,
}

impl From<&ComposeError> for OpError {
    fn from(error: &ComposeError) -> Self {
        let cause = match error {
            ComposeError::BuildFailed { code, message, .. }
            | ComposeError::PackageRebuildFailed { code, message, .. } => Some(OpErrorCause {
                code: code.clone(),
                message: message.clone(),
            }),
            _ => None,
        };
        Self {
            code: error.code().to_string(),
            message: error.to_string(),
            cause,
        }
    }
}

impl OpError {
    /// An error that is not a [`ComposeError`], such as a build's own.
    pub(crate) fn from_parts(code: String, message: String) -> Self {
        Self {
            code,
            message,
            cause: None,
        }
    }
}

/// How one container's build ended in `compose::build` (spec 7.4).
#[derive(Debug, Clone, Copy, Serialize, schemars::JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum BuildStatus {
    Built,
    Failed,
    /// No `scripts.build`, or `""`: nothing to build.
    Skipped,
}

/// What one `compose::build` did: a result per container it reached, and whether a
/// `compose::cancel` or a `down` stopped it, which makes the operation `cancelled` whatever its
/// results say (a build its stop killed shows as `failed`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuildRun {
    pub results: Vec<BuildResult>,
    pub cancelled: bool,
}

/// What [`Project::rebuild_changed`](crate::project::Project::rebuild_changed) did.
#[derive(Debug, Default)]
pub(crate) struct Rebuilt {
    /// Rebuilt for their new package: their restart runs it.
    pub built: Vec<String>,
    /// Whose rebuild failed: they keep running on their old build.
    pub failed: Vec<(String, ComposeError)>,
    /// The operation was cancelled, and nothing more was built.
    pub cancelled: bool,
}

/// One container's entry in the `results` of a finished `compose::build`.
#[derive(Debug, Clone, Serialize, schemars::JsonSchema, PartialEq, Eq)]
pub struct BuildResult {
    pub worker: String,
    pub status: BuildStatus,
    /// The image a VM build wrote.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub build_id: Option<String>,
    /// The build's own `{ code, message }` (spec 4.1).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<OpError>,
}

impl BuildResult {
    pub(crate) fn built(worker: &str, build_id: Option<String>) -> Self {
        Self {
            worker: worker.to_string(),
            status: BuildStatus::Built,
            build_id,
            error: None,
        }
    }

    pub(crate) fn failed(worker: &str, error: OpError) -> Self {
        Self {
            worker: worker.to_string(),
            status: BuildStatus::Failed,
            build_id: None,
            error: Some(error),
        }
    }

    pub(crate) fn skipped(worker: &str) -> Self {
        Self {
            worker: worker.to_string(),
            status: BuildStatus::Skipped,
            build_id: None,
            error: None,
        }
    }
}

pub(crate) fn cancelled_op(operation_id: String) -> OpResult {
    let error = ComposeError::OperationCancelled {
        operation_id: operation_id.clone(),
    };
    failed_op(operation_id, None, &error)
}

/// Everything `up`/`down` need that is not the compose file itself.
pub struct LifecycleCtx<'a> {
    pub(crate) shutdown: &'a crate::shutdown::ShutdownController,
    pub file: &'a ComposeFile,
    pub engine: &'a EngineClient,
    pub post_runs: &'a hooks::PostRunSupervisor,
    /// Namespace of the compose daemon that owns this project. Children use
    /// it for explicit per-call routing to `compose::*`.
    pub compose_namespace: &'a str,
    /// Namespace the *children* register in — not the daemon's own.
    pub project_namespace: &'a str,
    pub engine_url: &'a str,
    /// Where installed packages live, shared across projects on this machine.
    pub package_cache: &'a std::path::Path,
    /// Persistent, bounded stdout and stderr for every project worker.
    pub logs: &'a LogStore,
    /// This project's state directory: with the container key, it names a
    /// VM's state at its adapter (`sandbox::state_key`).
    pub state_dir: &'a std::path::Path,
    /// This project's `DaemonState::sandbox_token`: what the adapter container
    /// is started with and what a call to its `worker::*` functions carries.
    pub sandbox_token: &'a str,
    pub(crate) empty_env_diagnostics: &'a crate::config::EmptyEnvDiagnostics,
    /// The VMs a 0.26 daemon left running, by container: each is stopped when its container
    /// next starts (spec 7.3, step 2).
    pub(crate) legacy_vms: &'a std::sync::Mutex<BTreeMap<String, crate::state::VmRecord>>,
    /// `--up --take-over`: the workers another copy of this project runs are replaced, all of
    /// them or none. Holds the containers `--leave-running` names.
    pub(crate) take_over: Option<&'a BTreeSet<String>>,
}

impl LifecycleCtx<'_> {
    /// The VM a 0.26 daemon left running for container `key`, if one is still to be stopped.
    pub(crate) fn legacy_vm(&self, key: &str) -> Option<crate::state::VmRecord> {
        self.legacy_vms
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(key)
            .cloned()
    }

    /// Forgets the VM [`Self::legacy_vm`] named, once it is stopped.
    pub(crate) fn forget_legacy_vm(&self, key: &str) {
        self.legacy_vms
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(key);
    }
}

/// What one container's start produced: which one, how long it took, and
/// whether it came up.
enum StartAttempt {
    Ready {
        record: ChildRecord,
        child: Box<Child>,
        recovery: Option<RetryRecovery>,
    },
    Failed(ComposeError),
    Interrupted,
}

struct RetryRecovery {
    attempt: u32,
    total_attempts: u32,
    elapsed: Duration,
}

/// A start beside the process that holds the container's name, under an open handover.
#[derive(Clone, Copy)]
enum Beside<'a> {
    None,
    /// Ready is having taken the name over.
    Complete(&'a Handover),
    /// Ready is having registered all it will, still waiting for the name.
    Ready(&'a Handover),
}

/// What a `--take-over` has to move, and to put back when it gives up.
#[derive(Default)]
struct TakeOver {
    /// Containers started beside the worker that holds their name, with the handover's id.
    held: BTreeMap<String, Handover>,
    /// Each container's configuration as the running copy had it: the two share the entries.
    configured: BTreeMap<String, Option<(String, serde_yaml::Value)>>,
    /// The running copy when this one began, if it said.
    peers: Option<PeerCopy>,
    /// It was asked then, and gave no answer.
    silent: bool,
}

impl TakeOver {
    async fn read(ctx: &LifecycleCtx<'_>, order: &[String]) -> Result<Self> {
        let mut configured = BTreeMap::new();
        for key in order {
            configured.insert(key.clone(), active_config(ctx, key).await?);
        }
        Ok(Self {
            held: BTreeMap::new(),
            configured,
            peers: None,
            silent: false,
        })
    }

    /// Ends every handover, so nothing of the other copy moves.
    async fn cancel(&self, ctx: &LifecycleCtx<'_>) {
        for handover in self.held.values() {
            ctx.engine.cancel_handover(&handover.id).await;
        }
    }

    /// Puts back the configuration the other copy had for `key`.
    async fn restore(&self, ctx: &LifecycleCtx<'_>, key: &str) {
        let configured = self.configured.get(key).cloned().flatten();
        // A failure is said on the console.
        let _ = restore_config(ctx, key, configured).await;
    }
}

enum StartFailure {
    Failed(ComposeError),
    Interrupted,
}

impl From<ComposeError> for StartFailure {
    fn from(error: ComposeError) -> Self {
        Self::Failed(error)
    }
}

/// One supervised container: a local process group. A VM container is one too: the
/// `iii call sandbox::start` that boots its VM (spec 7.6).
pub type Child = Supervised;

/// Containers currently supervised by this daemon, keyed by container id.
pub type Children = BTreeMap<String, Child>;

/// Starts `target` (or the whole graph) in dependency order.
///
/// Containers already running are left alone and reported `changed: false`, so
/// a repeated `up` is a no-op.
pub async fn up(
    ctx: &LifecycleCtx<'_>,
    children: &mut Children,
    records: &mut BTreeMap<String, ChildRecord>,
    target: Option<&str>,
    operation_id: String,
) -> OpResult {
    up_inner(
        ctx,
        children,
        records,
        target.as_ref().map(std::slice::from_ref),
        operation_id.clone(),
        Some(ctx.shutdown.signal()),
    )
    .await
    .unwrap_or_else(|| cancelled_op(operation_id))
}

/// Starts the foreground project's graph, rolling back this operation when an
/// OS shutdown signal arrives.
pub(crate) async fn up_until_shutdown(
    ctx: &LifecycleCtx<'_>,
    children: &mut Children,
    records: &mut BTreeMap<String, ChildRecord>,
    target: Option<&str>,
    operation_id: String,
    shutdown: crate::shutdown::ShutdownSignal,
) -> Option<OpResult> {
    up_inner(
        ctx,
        children,
        records,
        target.as_ref().map(std::slice::from_ref),
        operation_id,
        Some(shutdown.or(ctx.shutdown.signal())),
    )
    .await
}

/// [`up_until_shutdown`] of several targets at once: one plan of `targets` and the containers
/// they depend on, so a required failure stops the starts not yet begun and rolls back what this
/// operation started, as a cancel does, whichever target it came from.
pub(crate) async fn up_targets_until_shutdown(
    ctx: &LifecycleCtx<'_>,
    children: &mut Children,
    records: &mut BTreeMap<String, ChildRecord>,
    targets: &[&str],
    operation_id: String,
    shutdown: crate::shutdown::ShutdownSignal,
) -> Option<OpResult> {
    up_inner(
        ctx,
        children,
        records,
        Some(targets),
        operation_id,
        Some(shutdown.or(ctx.shutdown.signal())),
    )
    .await
}

async fn up_inner(
    ctx: &LifecycleCtx<'_>,
    children: &mut Children,
    records: &mut BTreeMap<String, ChildRecord>,
    targets: Option<&[&str]>,
    operation_id: String,
    shutdown: Option<crate::shutdown::ShutdownSignal>,
) -> Option<OpResult> {
    report::in_project_scope(
        &ctx.file.path,
        up_scoped(ctx, children, records, targets, operation_id, shutdown),
    )
    .await
}

async fn up_scoped(
    ctx: &LifecycleCtx<'_>,
    children: &mut Children,
    records: &mut BTreeMap<String, ChildRecord>,
    targets: Option<&[&str]>,
    operation_id: String,
    shutdown: Option<crate::shutdown::ShutdownSignal>,
) -> Option<OpResult> {
    let began = Instant::now();
    let order = match plan_target_set(ctx.file, targets) {
        Ok(order) => order,
        Err(error) => {
            report::summary_failed("up", error.code(), began.elapsed());
            let target = match targets {
                Some([target]) => Some(*target),
                _ => None,
            };
            return Some(failed_op(operation_id, target, &error));
        }
    };

    let mut results: Vec<ContainerResult> = Vec::new();
    // Only what *this* operation started may be rolled back.
    let mut started: Vec<String> = Vec::new();
    // Containers that failed and said their failure does not fail the
    // operation. Named so the closing line reports the partial project.
    let mut not_required_failures = Vec::new();
    let max_parallel_workers = crate::parallelism::max_parallel_workers();
    let take_over = if ctx.take_over.is_some() {
        TakeOver::read(ctx, &order).await
    } else {
        Ok(TakeOver::default())
    };
    let mut take_over = match take_over {
        Ok(take_over) => take_over,
        // Nothing has started: what could not be read could not be put back.
        Err(error) => {
            report::daemon_line(&format!("{}: {error}", error.code()), true);
            report::summary_failed("up", error.code(), began.elapsed());
            return Some(OpResult {
                operation_id,
                status: OpStatus::Failed,
                changed: false,
                containers: results,
                primary_error: Some(OpError::from(&error)),
            });
        }
    };
    if ctx.take_over.is_some() && ctx.engine.holds_handover() {
        match ctx.engine.peer_copy(ctx.project_namespace, ctx.file).await {
            Ok(peers) => take_over.peers = Some(peers),
            Err(unanswered) => take_over.silent = unanswered.silent,
        }
    }
    // No handover of the daemon's name, and no other has been opened yet: there is no daemon
    // here to take over, so nothing of the project should be running.
    if ctx.take_over.is_some()
        && !ctx.engine.holds_handover()
        && let Some(error) = without_daemon(ctx, &order).await
    {
        report::daemon_line(&format!("{}: {error}", error.code()), true);
        report::summary_failed("up", error.code(), began.elapsed());
        return Some(OpResult {
            operation_id,
            status: OpStatus::Failed,
            changed: false,
            containers: results,
            primary_error: Some(OpError::from(&error)),
        });
    }
    // While nothing has moved, losing the engine ends the take-over, once a handover is open
    // (the daemon watches from the moment it connects).
    let shutdown = match shutdown {
        Some(shutdown) if ctx.take_over.is_some() => Some(shutdown.or(ctx.engine.lost_signal())),
        None if ctx.take_over.is_some() => Some(ctx.engine.lost_signal()),
        shutdown => shutdown,
    };

    // Everything this operation will touch, drawn before any of it moves, so an
    // operator sees the shape rather than a line at a time.
    let versions = version_labels(ctx.file, order.iter().map(String::as_str));
    if targets.is_none() {
        report::plan_full_labeled(&dag::outline(ctx.file, &order), &versions);
    } else {
        report::plan_labeled(&dag::outline(ctx.file, &order), &versions);
    }
    if let Some(operation) = crate::operation::active(&operation_id) {
        let outline = dag::outline(ctx.file, &order);
        operation.plan(outline.len()).await;
        for (key, depth) in &outline {
            operation
                .emit_tree(key, *depth, "waiting for dependencies")
                .await;
        }
    }

    // Grouped rather than listed: only a declared dependency has to wait, and
    // in a project of fourteen where one worker calls the other thirteen, the
    // thirteen have nothing to wait for.
    for wave in dag::waves(ctx.file, &order) {
        if shutdown.as_ref().is_some_and(|signal| signal.requested()) {
            report::plan_done();
            rollback(
                ctx,
                children,
                records,
                &started,
                &take_over,
                &mut results,
                &operation_id,
            )
            .await;
            return engine_lost(ctx, operation_id, results, began);
        }

        let mut starting: Vec<String> = Vec::new();
        for key in &wave {
            if is_running(children, key) {
                report::unchanged(key, "already running");
                if let Some(operation) = crate::operation::active(&operation_id) {
                    operation.emit(Some(key), "ready", "already running").await;
                    operation.completed_one().await;
                }
                results.push(ContainerResult {
                    container: key.clone(),
                    state: ChildStatus::Ready,
                    changed: false,
                    error: None,
                });
                continue;
            }
            report::starting(key, "starting");
            if let Some(operation) = crate::operation::active(&operation_id) {
                operation
                    .emit(Some(key), "starting", "starting worker")
                    .await;
            }
            starting.push(key.clone());
        }
        // Bounded: a wave may hold every container in the file, and each one
        // can be a download, a process, or a VM. An operator's machine should
        // not have to survive all of them at once.
        let mut outcomes = futures::stream::iter(starting.into_iter().map(|key| {
            let shutdown = shutdown.clone();
            let start_operation_id = operation_id.clone();
            async move {
                let began = Instant::now();
                let (outcome, handover) = if ctx.take_over.is_some() {
                    start_beside(ctx, &key, shutdown, &start_operation_id).await
                } else {
                    let operation = Some(start_operation_id.as_str());
                    let outcome =
                        start_one_with_retries(ctx, &key, shutdown, operation, Beside::None);
                    (outcome.await, None)
                };
                (key, began.elapsed(), outcome, handover)
            }
        }))
        .buffer_unordered(max_parallel_workers);

        // Adopt and publish each worker as soon as it settles. We still drain
        // the already-launched wave before rollback so no child is orphaned.
        let mut failure: Option<(String, ComposeError)> = None;
        let mut interrupted = false;
        // What is up already does not wait for the rest of the wave to be stopped.
        let mut killed = ctx.take_over.is_none();
        loop {
            let next = tokio::select! {
                biased;
                () = lost(ctx.engine), if !killed => {
                    for key in &started {
                        if let Some(child) = children.get(key) {
                            child.stop(std::time::Duration::ZERO).await;
                        }
                    }
                    killed = true;
                    continue;
                }
                next = outcomes.next() => next,
            };
            let Some((key, took, outcome, handover)) = next else {
                break;
            };
            let key = &key;
            let beside = handover.is_some();
            if let Some(handover) = handover {
                if matches!(outcome, StartAttempt::Failed(_)) {
                    // Its name stays where it is, whatever becomes of the others.
                    ctx.engine.cancel_handover(&handover.id).await;
                    take_over.restore(ctx, key).await;
                } else {
                    take_over.held.insert(key.clone(), handover);
                }
            }
            match outcome {
                StartAttempt::Ready {
                    record,
                    child,
                    recovery,
                } => {
                    if let Some(recovery) = recovery {
                        report::retry_recovered(
                            key,
                            recovery.attempt,
                            recovery.total_attempts,
                            recovery.elapsed,
                        );
                    } else if beside {
                        report::starting(key, "ready to take over");
                    } else {
                        report::ready(key, took);
                    }
                    if ctx.engine.is_lost() {
                        child.stop(std::time::Duration::ZERO).await;
                    }
                    records.insert(key.clone(), record);
                    children.insert(key.clone(), *child);
                    started.push(key.clone());
                    if let Some(operation) = crate::operation::active(&operation_id) {
                        let detail = if beside {
                            "ready to take over"
                        } else {
                            "registered with engine"
                        };
                        operation.emit(Some(key), "ready", detail).await;
                        operation.completed_one().await;
                    }
                    results.push(ContainerResult {
                        container: key.clone(),
                        state: ChildStatus::Ready,
                        changed: true,
                        error: None,
                    });
                }
                StartAttempt::Failed(error) => {
                    report::failed(
                        key,
                        error.code(),
                        &strip_container_prefix(&error.to_string(), key),
                    );
                    record_start_failure(ctx, records, key, &error);
                    results.push(ContainerResult {
                        container: key.clone(),
                        state: ChildStatus::Failed,
                        changed: false,
                        error: Some(OpError::from(&error)),
                    });
                    if let Some(operation) = crate::operation::active(&operation_id) {
                        operation.emit(Some(key), "failed", error.to_string()).await;
                    }
                    if is_required(ctx.file, key) {
                        if failure.is_none() {
                            failure = Some((key.clone(), error));
                        }
                    } else {
                        // The plan counted it, so the progress has to account
                        // for it however it settled.
                        if let Some(operation) = crate::operation::active(&operation_id) {
                            operation.completed_one().await;
                        }
                        not_required_failures.push(key.clone());
                    }
                }
                StartAttempt::Interrupted => interrupted = true,
            }
        }
        drop(outcomes);

        if interrupted {
            report::plan_done();
            rollback(
                ctx,
                children,
                records,
                &started,
                &take_over,
                &mut results,
                &operation_id,
            )
            .await;
            return engine_lost(ctx, operation_id, results, began);
        }

        if let Some((_, error)) = failure {
            report::plan_done();
            rollback(
                ctx,
                children,
                records,
                &started,
                &take_over,
                &mut results,
                &operation_id,
            )
            .await;
            report::summary_failed("up", error.code(), began.elapsed());
            return Some(OpResult {
                operation_id,
                status: OpStatus::Failed,
                changed: !started.is_empty(),
                containers: results,
                primary_error: Some(OpError::from(&error)),
            });
        }
    }

    // The project as the running copy names it: its own compose file.
    let mut peer_file = None;
    if ctx.take_over.is_some() {
        // On the heap: this function's own state is near what a test thread's stack holds.
        let verdict = Box::pin(before_moving(
            ctx,
            children,
            records,
            &started,
            &mut take_over,
            &mut results,
            &mut peer_file,
            &mut not_required_failures,
            shutdown.clone(),
            &operation_id,
        ))
        .await;
        // The watch ends here, past the last look: nothing drops the connection from now on.
        ctx.engine.disarm_watch();
        let lost =
            ctx.engine.is_lost() || (ctx.engine.holds_handover() && !ctx.engine.is_connected());
        if lost {
            ctx.engine.drop_lost().await;
        }
        // Lost or asked to stop, whatever the checks said.
        let stop = lost || shutdown.as_ref().is_some_and(|signal| signal.requested());
        let verdict = verdict.filter(|_| !stop);
        if !matches!(verdict, Some(None)) {
            if let Some(Some((key, error))) = &verdict {
                report::failed(key, error.code(), &error.to_string());
                if let Some(result) = results.iter_mut().find(|result| &result.container == key) {
                    result.error = Some(OpError::from(error));
                }
            }
            report::plan_done();
            rollback(
                ctx,
                children,
                records,
                &started,
                &take_over,
                &mut results,
                &operation_id,
            )
            .await;
            let Some(Some((_, error))) = verdict else {
                return engine_lost(ctx, operation_id, results, began);
            };
            report::summary_failed("up", error.code(), began.elapsed());
            return Some(OpResult {
                operation_id,
                status: OpStatus::Failed,
                changed: !started.is_empty(),
                containers: results,
                primary_error: Some(OpError::from(&error)),
            });
        }
    }

    let left = if take_over.held.is_empty() {
        Vec::new()
    } else {
        let (results, retire) = (&mut results, Retire::new(ctx, peer_file));
        complete_take_over(ctx, children, records, &order, &take_over, results, retire).await
    };

    // Declaration order, whatever order they finished in: the JSON is a
    // contract, and a caller diffing two runs should not see the machine's
    // scheduling.
    results.sort_by_key(|result| {
        ctx.file
            .containers
            .get_index_of(&result.container)
            .unwrap_or(usize::MAX)
    });

    report::plan_done();
    let changed = results.iter().filter(|result| result.changed).count();
    if !not_required_failures.is_empty() {
        report::not_required_failed(&not_required_failures);
    }
    let incomplete = (!left.is_empty()).then(|| ComposeError::TakeOverIncomplete {
        containers: left.join(", "),
    });
    match &incomplete {
        Some(error) => {
            report::daemon_line(&format!("{}: {error}", error.code()), true);
            report::summary_failed("up", error.code(), began.elapsed());
        }
        None => report::summary_ok("up", changed, results.len(), began.elapsed()),
    }
    Some(OpResult {
        operation_id,
        status: if incomplete.is_some() {
            OpStatus::Failed
        } else {
            OpStatus::Ok
        },
        changed: changed > 0,
        containers: results,
        primary_error: incomplete.as_ref().map(OpError::from),
    })
}

/// All of a take-over between the new workers' start and the first name to move: compares the two
/// copies, gives up on the workers that are not `required` and not ready, and takes one last look
/// at the rest. Answers why nothing may move, if anything; `None` when `shutdown` cut it short.
#[allow(clippy::too_many_arguments)]
async fn before_moving(
    ctx: &LifecycleCtx<'_>,
    children: &mut Children,
    records: &mut BTreeMap<String, ChildRecord>,
    started: &[String],
    take_over: &mut TakeOver,
    results: &mut [ContainerResult],
    peer_file: &mut Option<String>,
    not_required_failures: &mut Vec<String>,
    shutdown: Option<crate::shutdown::ShutdownSignal>,
    operation_id: &str,
) -> Option<Option<(String, ComposeError)>> {
    let mut not_ready = Vec::new();
    let conflicts = conflicts(ctx, children, started, take_over, peer_file, &mut not_ready);
    let conflict = match shutdown.clone() {
        Some(signal) => signal.run(conflicts).await?,
        None => conflicts.await,
    };
    if conflict.is_some() {
        return Some(conflict);
    }
    if !not_ready.is_empty() {
        not_required_failures.extend(not_ready.iter().map(|(key, _)| key.clone()));
        leave_with_the_running_copy(
            ctx,
            children,
            records,
            take_over,
            results,
            not_ready,
            operation_id,
        )
        .await;
    }
    if !ctx.engine.holds_handover() {
        return Some(None);
    }
    let look = last_look(ctx, children, started, take_over);
    match shutdown {
        Some(signal) => signal.run(look).await,
        None => Some(look.await),
    }
}

/// The last look before the first name moves, after everything that can take long: the first
/// `required` worker of the new copy, held or not, that is no longer alive and ready.
async fn last_look(
    ctx: &LifecycleCtx<'_>,
    children: &Children,
    started: &[String],
    take_over: &TakeOver,
) -> Option<(String, ComposeError)> {
    for key in started.iter().filter(|key| is_required(ctx.file, key)) {
        let Some(child) = children.get(key) else {
            continue;
        };
        let (wait, logs) = (ctx.file.stop_timeout, ctx.logs.dir());
        let ready = match take_over.held.get(key) {
            Some(handover) => ctx
                .engine
                .handover_ready(&handover.id, key, child, wait, logs)
                .await
                .map(drop),
            None => {
                ctx.engine
                    .still_ready(ctx.project_namespace, key, child, wait, logs)
                    .await
            }
        };
        if let Err(error) = ready {
            return Some((key.clone(), error));
        }
    }
    None
}

/// Gives up on each worker of the new copy that is `not_ready`, and not `required`: its name stays
/// where it is, as that of one that never got ready does.
async fn leave_with_the_running_copy(
    ctx: &LifecycleCtx<'_>,
    children: &mut Children,
    records: &mut BTreeMap<String, ChildRecord>,
    take_over: &mut TakeOver,
    results: &mut [ContainerResult],
    not_ready: Vec<(String, ComposeError)>,
    operation_id: &str,
) {
    for (key, error) in not_ready {
        stop_one(ctx, children, records, &key).await;
        if let Some(handover) = take_over.held.remove(&key) {
            ctx.engine.cancel_handover(&handover.id).await;
        }
        take_over.restore(ctx, &key).await;
        report::failed(
            &key,
            error.code(),
            &strip_container_prefix(&error.to_string(), &key),
        );
        record_start_failure(ctx, records, &key, &error);
        emit(operation_id, &key, "failed", &error.to_string()).await;
        if let Some(result) = results.iter_mut().find(|result| result.container == key) {
            result.state = ChildStatus::Failed;
            result.changed = false;
            result.error = Some(OpError::from(&error));
        }
    }
}

/// Why a take-over with no daemon to take over cannot go on: workers of the project are running.
async fn without_daemon(ctx: &LifecycleCtx<'_>, order: &[String]) -> Option<ComposeError> {
    let mut running = Vec::new();
    for key in order {
        if ctx
            .engine
            .is_registered(ctx.project_namespace, key)
            .await
            .unwrap_or(false)
        {
            running.push(key.as_str());
        }
    }
    if running.is_empty() {
        return None;
    }
    let mut daemons = ctx
        .engine
        .registered_namespaces(crate::daemon::DAEMON_WORKER_NAME)
        .await
        .unwrap_or_default();
    daemons.retain(|namespace| namespace != ctx.compose_namespace);
    Some(ComposeError::TakeOverNoDaemon {
        containers: running.join(", "),
        namespace: ctx.project_namespace.to_string(),
        daemon_namespace: ctx.compose_namespace.to_string(),
        others: match daemons.is_empty() {
            true => String::new(),
            false => format!(" (compose daemons answer in: {})", daemons.join(", ")),
        },
    })
}

/// Returns when the watch has found the engine lost.
async fn lost(engine: &EngineClient) {
    let mut signal = engine.lost_signal();
    signal.wait().await;
}

/// How long the running copy is away before it counts as stopped.
const RUNNING_COPY_AWAY: std::time::Duration = std::time::Duration::from_secs(10);

/// How long a rollback waits for an engine that is away.
const ROLLBACK_WAITS: std::time::Duration = std::time::Duration::from_secs(15);

/// How long a worker started under a new name is given to have its registrations answered.
const REGISTRATIONS_SETTLE: std::time::Duration = std::time::Duration::from_secs(1);

/// Why nothing may move: a `required` worker of the new copy that is no longer ready, or the first
/// function one registers that another worker of the running copy serves, since a name is what
/// moves and such a function would be left with neither. The others that are not ready, whatever
/// the reason, go to `not_ready`: moving a name to one would leave it unserved.
async fn conflicts(
    ctx: &LifecycleCtx<'_>,
    children: &Children,
    started: &[String],
    take_over: &TakeOver,
    peer_file: &mut Option<String>,
    not_ready: &mut Vec<(String, ComposeError)>,
) -> Option<(String, ComposeError)> {
    // Nothing to take over, nothing to compare with.
    if !ctx.engine.holds_handover() {
        return None;
    }
    let peers = match peers(ctx, started, take_over).await {
        Ok(peers) => {
            *peer_file = peers.file;
            peers.containers
        }
        Err(error) => {
            let key = started.first()?.clone();
            let error = ComposeError::TakeOverUnchecked {
                message: error.to_string(),
            };
            return Some((key, error));
        }
    };
    if started.iter().any(|key| !take_over.held.contains_key(key)) {
        tokio::time::sleep(REGISTRATIONS_SETTLE).await;
    }
    // What each worker was refused, and what each replacement registers.
    let mut ready = BTreeMap::new();
    for key in started {
        let replacement = match (take_over.held.get(key), children.get(key)) {
            (Some(handover), Some(child)) => {
                let ready = ctx.engine.handover_ready(
                    &handover.id,
                    key,
                    child,
                    ctx.file.stop_timeout,
                    ctx.logs.dir(),
                );
                match ready.await {
                    Ok(replacement) => replacement,
                    // It was ready, and died or lost its connection since: nothing has moved yet,
                    // so nothing does.
                    Err(error) if is_required(ctx.file, key) => {
                        return Some((key.clone(), error));
                    }
                    Err(error) => {
                        not_ready.push((key.clone(), error));
                        Replacement::default()
                    }
                }
            }
            _ => Replacement {
                contested: ctx
                    .engine
                    .refused_functions(ctx.project_namespace, key)
                    .await,
                ..Default::default()
            },
        };
        ready.insert(key, replacement);
    }
    for key in started {
        // What the running copy's worker was refused too.
        let already = match take_over.held.contains_key(key) {
            true => {
                ctx.engine
                    .refused_functions(ctx.project_namespace, key)
                    .await
            }
            false => Vec::new(),
        };
        let elsewhere = ready[key].contested.iter().find_map(|(function, owner)| {
            let owner = owner
                .as_ref()
                .filter(|owner| *owner != key && peers.contains(owner))?;
            // It changes nothing while the worker that serves it goes on registering it.
            if already.iter().any(|(refused, _)| refused == function)
                && ready
                    .get(owner)
                    .is_some_and(|owner| owner.functions.contains(function))
            {
                return None;
            }
            Some((function.clone(), owner.clone()))
        });
        if let Some((function, from)) = elsewhere {
            let error = ComposeError::FunctionChangesWorker {
                function,
                from,
                to: key.clone(),
            };
            return Some((key.clone(), error));
        }
    }
    None
}

/// The running copy. One that stopped meanwhile, as a worker that cannot be handed over asks for,
/// no longer says: then as it was when this copy began. It counts as stopped once it has been away
/// for longer than a reconnect takes, and is given its workers' time to stop.
async fn peers(
    ctx: &LifecycleCtx<'_>,
    started: &[String],
    take_over: &TakeOver,
) -> Result<PeerCopy> {
    let deadline = Instant::now() + ctx.file.stop_timeout + RUNNING_COPY_AWAY;
    let mut away_since = None;
    loop {
        let error = match ctx.engine.peer_copy(ctx.project_namespace, ctx.file).await {
            Ok(peers) => return Ok(peers),
            // Silent all along: a lost machine keeps its names for a minute and answers nothing in
            // it, and whoever started this copy can wait for the names instead.
            Err(unanswered) if unanswered.silent && take_over.silent => {
                return Err(*unanswered.error);
            }
            Err(unanswered) => *unanswered.error,
        };
        if running_copy_left(ctx, started, take_over).await {
            let since = *away_since.get_or_insert_with(Instant::now);
            if let Some(peers) = &take_over.peers
                && since.elapsed() >= RUNNING_COPY_AWAY
            {
                return Ok(peers.clone());
            }
        } else {
            away_since = None;
        }
        // One that is away by then is given the time to count as stopped.
        if Instant::now() >= deadline && (away_since.is_none() || take_over.peers.is_none()) {
            return Err(error);
        }
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    }
}

/// Whether the copy being taken over is gone: no daemon answers for it, and none of its workers is
/// there. One that was killed leaves its workers behind.
async fn running_copy_left(
    ctx: &LifecycleCtx<'_>,
    started: &[String],
    take_over: &TakeOver,
) -> bool {
    let gone = async |namespace: &str, name: &str| {
        matches!(ctx.engine.is_registered(namespace, name).await, Ok(false))
    };
    if !gone(ctx.compose_namespace, crate::daemon::DAEMON_WORKER_NAME).await {
        return false;
    }
    // A name this copy found free is its own worker's.
    let its = take_over.peers.iter().flat_map(|copy| &copy.containers);
    for key in its.filter(|key| take_over.held.contains_key(*key) || !started.contains(key)) {
        if !gone(ctx.project_namespace, key).await {
            return false;
        }
    }
    true
}

/// What an `up` whose start was cut short comes to: cancelled, or, in a take-over that lost the
/// engine, failed.
fn engine_lost(
    ctx: &LifecycleCtx<'_>,
    operation_id: String,
    results: Vec<ContainerResult>,
    began: Instant,
) -> Option<OpResult> {
    if !ctx.engine.is_lost() {
        return None;
    }
    let error = ComposeError::TakeOverEngineLost;
    report::daemon_line(&format!("{}: {error}", error.code()), true);
    report::summary_failed("up", error.code(), began.elapsed());
    Some(OpResult {
        operation_id,
        status: OpStatus::Failed,
        changed: false,
        containers: results,
        primary_error: Some(OpError::from(&error)),
    })
}

/// Whether this container's failure fails the operation. A container the file
/// no longer declares is treated as required: the strict rule is the one that
/// refuses rather than the one that carries on.
fn is_required(file: &ComposeFile, key: &str) -> bool {
    file.containers
        .get(key)
        .is_none_or(|container| container.required)
}

/// Drops a leading `container '<name>': ` from a message that is already being
/// printed under that container's name.
fn strip_container_prefix(message: &str, container: &str) -> String {
    let prefix = format!("container '{container}': ");
    message.strip_prefix(&prefix).unwrap_or(message).to_string()
}

/// A start that never registered leaves no child, so only its record keeps
/// `compose::status` from reading the failure as a stop.
fn record_start_failure(
    ctx: &LifecycleCtx<'_>,
    records: &mut BTreeMap<String, ChildRecord>,
    key: &str,
    error: &ComposeError,
) {
    let record = records
        .entry(key.to_string())
        .or_insert_with(|| ChildRecord {
            pid: None,
            birth: None,
            vm: None,
            status: ChildStatus::Failed,
            started_at: crate::state::now_unix(),
            last_error: None,
            update_pending: false,
        });
    record.status = ChildStatus::Failed;
    record.last_error = Some(error.to_string());
    // A 0.26 VM this start stopped is forgotten; one it could not stop is asked again next time.
    record.vm = ctx.legacy_vm(key);
}

/// Stops one container and starts it again, touching nothing else.
///
/// Deliberately narrower than `down` and `up` with a target, which take the
/// container's dependents and dependencies with them. Restarting a worker to
/// pick up an edit or a new version is a local act: the operator names one
/// container and expects one container to bounce, not a graph.
///
/// What that costs is real and left to the operator: a dependent holding a
/// connection to this worker sees it drop. Compose does not restart the
/// dependents to hide that, because deciding which of them can tolerate it is
/// not compose's to make.
///
/// The VMs of a sandbox adapter leave no such choice: they end with it. So an
/// operator's restart of the adapter goes on to them, in
/// [`Project::restart_one`](crate::project::Project::restart_one), and so does
/// an edit's, in [`Project::reconcile_file`](crate::project::Project::reconcile_file).
pub async fn restart_one(
    ctx: &LifecycleCtx<'_>,
    children: &mut Children,
    records: &mut BTreeMap<String, ChildRecord>,
    key: &str,
    operation_id: String,
) -> OpResult {
    restart_one_inner(
        ctx,
        children,
        records,
        key,
        operation_id.clone(),
        None,
        None,
        false,
    )
    .await
    .unwrap_or_else(|| cancelled_op(operation_id))
}

pub(crate) async fn restart_one_supervised(
    ctx: &LifecycleCtx<'_>,
    children: &mut Children,
    records: &mut BTreeMap<String, ChildRecord>,
    key: &str,
    operation_id: String,
    attempt: u32,
    total_attempts: u32,
) -> OpResult {
    restart_one_inner(
        ctx,
        children,
        records,
        key,
        operation_id.clone(),
        None,
        Some((attempt, total_attempts)),
        false,
    )
    .await
    .unwrap_or_else(|| cancelled_op(operation_id))
}

pub(crate) async fn restart_one_until_shutdown(
    ctx: &LifecycleCtx<'_>,
    children: &mut Children,
    records: &mut BTreeMap<String, ChildRecord>,
    key: &str,
    operation_id: String,
    shutdown: crate::shutdown::ShutdownSignal,
) -> Option<OpResult> {
    restart_one_inner(
        ctx,
        children,
        records,
        key,
        operation_id,
        Some(shutdown),
        None,
        false,
    )
    .await
}

/// Preparation cancellation targets stopped, unlike a committed operator restart.
pub(crate) async fn restart_prepared_until_shutdown(
    ctx: &LifecycleCtx<'_>,
    children: &mut Children,
    records: &mut BTreeMap<String, ChildRecord>,
    key: &str,
    operation_id: String,
    shutdown: crate::shutdown::ShutdownSignal,
) -> Option<OpResult> {
    restart_one_inner(
        ctx,
        children,
        records,
        key,
        operation_id,
        Some(shutdown),
        None,
        true,
    )
    .await
}

#[expect(
    clippy::too_many_arguments,
    reason = "Keep restart cancellation policy separate from lifecycle state and retry metadata"
)]
async fn restart_one_inner(
    ctx: &LifecycleCtx<'_>,
    children: &mut Children,
    records: &mut BTreeMap<String, ChildRecord>,
    key: &str,
    operation_id: String,
    shutdown: Option<crate::shutdown::ShutdownSignal>,
    retry: Option<(u32, u32)>,
    cancel_replacement: bool,
) -> Option<OpResult> {
    report::in_project_scope(
        &ctx.file.path,
        restart_one_scoped(
            ctx,
            children,
            records,
            key,
            operation_id,
            shutdown,
            retry,
            cancel_replacement,
        ),
    )
    .await
}

#[expect(
    clippy::too_many_arguments,
    reason = "Keep restart cancellation policy separate from lifecycle state and retry metadata"
)]
async fn restart_one_scoped(
    ctx: &LifecycleCtx<'_>,
    children: &mut Children,
    records: &mut BTreeMap<String, ChildRecord>,
    key: &str,
    operation_id: String,
    shutdown: Option<crate::shutdown::ShutdownSignal>,
    retry: Option<(u32, u32)>,
    cancel_replacement: bool,
) -> Option<OpResult> {
    let began = Instant::now();
    if !ctx.file.containers.contains_key(key) {
        let error = ComposeError::UnknownContainer {
            container: key.to_string(),
        };
        report::summary_failed("restart", error.code(), began.elapsed());
        return Some(failed_op(operation_id, Some(key), &error));
    }
    if ctx.shutdown.signal().requested()
        || shutdown.as_ref().is_some_and(|signal| signal.requested())
    {
        return None;
    }

    report::restarting(key);
    if let Some((attempt, total_attempts)) = retry {
        report::retry_starting(key, attempt, total_attempts);
    } else {
        report::plan_labeled(&[(key.to_string(), 0)], &version_labels(ctx.file, [key]));
    }
    if retry.is_none()
        && let Some(handover) = open_handover(ctx, children, key).await
    {
        let shutdown = match shutdown.clone().filter(|_| cancel_replacement) {
            Some(signal) => signal.or(ctx.shutdown.signal()),
            None => ctx.shutdown.signal(),
        };
        match replace_running(
            ctx,
            children,
            records,
            key,
            &operation_id,
            &handover,
            shutdown,
            began,
        )
        .await
        {
            Replaced::Done(result) => return Some(result),
            Replaced::Interrupted => return None,
            Replaced::Lost => {}
        }
    }
    emit(&operation_id, key, "stopping", "stopping").await;
    let stopped = stop_one(ctx, children, records, key).await;

    // The child is gone, but the engine learns that from a socket closing and
    // not from us. Starting into that window makes the replacement collide
    // with the corpse of its predecessor and fail CONTAINER_NAME_TAKEN, which
    // is the honest answer to the wrong question. `down` then `up` never saw
    // this because re-reading the project happened to take long enough.
    //
    // The VM of a dead `iii call sandbox::start` stays up under the name. A supervised
    // retry has no release to wait for, as its command reattaches; a restart
    // someone asked for, after an edit say, boots that VM anew.
    let released = async {
        if retry.is_none() {
            crate::sandbox::stop_own_vm(ctx, key).await;
        } else if crate::sandbox::own_vm_running(ctx, key).await.is_some() {
            return Ok(());
        }
        await_name_release(ctx, key).await
    };
    let replacement_shutdown = match shutdown.filter(|_| cancel_replacement) {
        Some(signal) => signal.or(ctx.shutdown.signal()),
        None => ctx.shutdown.signal(),
    };
    let Some(released) = replacement_shutdown.run(released).await else {
        report::plan_done();
        return None;
    };
    if let Err(error) = released {
        report::failed(key, error.code(), &error.to_string());
        report::plan_done();
        report::summary_failed("restart", error.code(), began.elapsed());
        return Some(failed_op(operation_id, Some(key), &error));
    }

    report::starting(key, "starting");
    emit(&operation_id, key, "starting", "starting worker").await;
    let started = Instant::now();
    // Public individual restarts finish their replacement. Preparation's explicit signal
    // instead drains the replacement, as daemon shutdown does, without dropping ownership.
    let outcome = start_one_attempt(
        ctx,
        key,
        Some(replacement_shutdown),
        Some(&operation_id),
        Beside::None,
    )
    .await;
    let took = started.elapsed();

    let result = match outcome {
        StartAttempt::Ready {
            record,
            child,
            recovery: _,
        } => {
            if let Some((attempt, total_attempts)) = retry {
                report::retry_recovered(key, attempt, total_attempts, took);
            } else {
                report::ready(key, took);
            }
            emit(&operation_id, key, "ready", "registered with engine").await;
            records.insert(key.to_string(), record);
            children.insert(key.to_string(), *child);
            ContainerResult {
                container: key.to_string(),
                state: ChildStatus::Ready,
                changed: true,
                error: None,
            }
        }
        StartAttempt::Failed(error) => {
            report::failed(
                key,
                error.code(),
                &strip_container_prefix(&error.to_string(), key),
            );
            emit(&operation_id, key, "failed", &error.to_string()).await;
            if retry.is_some() {
                // A supervisor attempt: it retries, or marks the container
                // Failed only after its dependents are down.
                if let Some(record) = records.get_mut(key) {
                    record.last_error = Some(error.to_string());
                }
            } else {
                record_start_failure(ctx, records, key, &error);
            }
            report::plan_done();
            let required = is_required(ctx.file, key);
            if required {
                report::summary_failed("restart", error.code(), began.elapsed());
            } else {
                report::not_required_failed(&[key.to_string()]);
                report::summary_ok("restart", 0, 1, began.elapsed());
            }
            let error = OpError::from(&error);
            let primary_error = required.then(|| error.clone());
            return Some(OpResult {
                operation_id,
                status: if required {
                    OpStatus::Failed
                } else {
                    OpStatus::Ok
                },
                changed: stopped,
                containers: vec![ContainerResult {
                    container: key.to_string(),
                    state: ChildStatus::Failed,
                    changed: stopped,
                    error: Some(error),
                }],
                primary_error,
            });
        }
        StartAttempt::Interrupted => {
            report::plan_done();
            return None;
        }
    };

    report::plan_done();
    report::summary_ok("restart", 1, 1, began.elapsed());
    Some(OpResult {
        operation_id,
        status: OpStatus::Ok,
        changed: true,
        containers: vec![result],
        primary_error: None,
    })
}

/// What starting a replacement beside a running container came to.
enum Replaced {
    /// It took over, or did not start and the running one was left as it was.
    Done(OpResult),
    /// The daemon is shutting down.
    Interrupted,
    /// It took the name and then failed. The container is to be stopped and started as any other.
    Lost,
}

/// Opens the handover of a container that restarts `start-first`. `None` when it restarts by
/// stopping first: it asked for that, it is not running, or it cannot run twice, which is said.
async fn open_handover(ctx: &LifecycleCtx<'_>, children: &Children, key: &str) -> Option<Handover> {
    let container = ctx.file.containers.get(key)?;
    if container.restart.order != RestartOrder::StartFirst || !is_running(children, key) {
        return None;
    }
    let refused = if crate::sandbox::runs_in_vm(container) {
        "it runs in a VM".to_string()
    } else {
        match open_with_token(ctx, key).await {
            Ok(handover) => return Some(handover),
            Err(reason) => reason.to_string(),
        }
    };
    report::daemon_line(
        &format!("{key}: cannot start before it stops, stopping it first: {refused}"),
        false,
    );
    None
}

/// Starts the replacement of a running container beside it, and stops the running one once the
/// replacement has its name and the calls it was running are answered.
#[expect(
    clippy::too_many_arguments,
    reason = "The restart's state, borrowed apart so the two processes can be held at once"
)]
async fn replace_running(
    ctx: &LifecycleCtx<'_>,
    children: &mut Children,
    records: &mut BTreeMap<String, ChildRecord>,
    key: &str,
    operation_id: &str,
    handover: &Handover,
    shutdown: crate::shutdown::ShutdownSignal,
    began: Instant,
) -> Replaced {
    report::starting(key, "starting beside the running worker");
    emit(
        operation_id,
        key,
        "starting",
        "starting beside the running worker",
    )
    .await;
    let started = Instant::now();
    let configured = match active_config(ctx, key).await {
        Ok(configured) => configured,
        // What cannot be read cannot be put back: nothing is started beside the running worker,
        // which stays whatever becomes of the handover.
        Err(error) => {
            handover.cancel(ctx.engine).await;
            let message = format!("{error}; {key} keeps running as it was");
            return kept_running(records, key, operation_id, &error, message, began).await;
        }
    };
    let outcome = start_one_attempt(
        ctx,
        key,
        Some(shutdown),
        Some(operation_id),
        Beside::Complete(handover),
    );
    match outcome.await {
        StartAttempt::Ready { record, child, .. } => {
            let took = started.elapsed();
            // Nothing is routed to it any more: it only has to exit.
            stop_one(ctx, children, records, key).await;
            report::ready(key, took);
            emit(operation_id, key, "ready", "registered with engine").await;
            records.insert(key.to_string(), record);
            children.insert(key.to_string(), *child);
            report::plan_done();
            report::summary_ok("restart", 1, 1, began.elapsed());
            Replaced::Done(OpResult {
                operation_id: operation_id.to_string(),
                status: OpStatus::Ok,
                changed: true,
                containers: vec![ContainerResult {
                    container: key.to_string(),
                    state: ChildStatus::Ready,
                    changed: true,
                    error: None,
                }],
                primary_error: None,
            })
        }
        StartAttempt::Failed(error) => {
            // An engine that restarted knows no handover, and may have given the free name to the
            // replacement: the running worker is then refused it, for good.
            let refused = matches!(error, ComposeError::HandoverNotOpen { .. })
                && !comes_back(ctx, key).await;
            if refused || handover.may_have_moved(ctx.engine).await {
                report::daemon_line(
                    &format!(
                        "{key}: the replacement failed after it may have taken over, starting again: {error}"
                    ),
                    false,
                );
                return Replaced::Lost;
            }
            let message = match restore_config(ctx, key, configured).await {
                Ok(()) => format!("{error}; {key} keeps running as it was"),
                Err(restore) => format!(
                    "{error}; {key} keeps running, with the configuration its replacement got: {restore}"
                ),
            };
            kept_running(records, key, operation_id, &error, message, began).await
        }
        StartAttempt::Interrupted => {
            if handover.may_have_moved(ctx.engine).await {
                // The name went with the replacement, which is stopped: this one serves nothing.
                stop_one(ctx, children, records, key).await;
            } else {
                // Said on the console: nobody waits for this restart's answer.
                let _ = restore_config(ctx, key, configured).await;
                if let Some(record) = records.get_mut(key) {
                    record.update_pending = true;
                }
            }
            report::plan_done();
            Replaced::Interrupted
        }
    }
}

/// Whether `key`'s worker is registered once its replacement is gone, or within a few seconds.
async fn comes_back(ctx: &LifecycleCtx<'_>, key: &str) -> bool {
    let deadline = Instant::now() + std::time::Duration::from_secs(5);
    loop {
        // First for the engine to see the replacement leave.
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        if let Ok(true) = ctx.engine.is_registered(ctx.project_namespace, key).await {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
    }
}

/// The result of a restart whose replacement did not take over.
async fn kept_running(
    records: &mut BTreeMap<String, ChildRecord>,
    key: &str,
    operation_id: &str,
    error: &ComposeError,
    message: String,
    began: Instant,
) -> Replaced {
    report::failed(key, error.code(), &strip_container_prefix(&message, key));
    emit(operation_id, key, "failed", &message).await;
    if let Some(record) = records.get_mut(key) {
        record.last_error = Some(message.clone());
        record.update_pending = true;
    }
    report::plan_done();
    report::summary_failed("restart", error.code(), began.elapsed());
    // Failed even when the container is not required: that says the project can do without
    // it, and here what was asked for did not happen while it kept running.
    let error = OpError {
        message,
        ..OpError::from(error)
    };
    Replaced::Done(OpResult {
        operation_id: operation_id.to_string(),
        status: OpStatus::Failed,
        changed: false,
        containers: vec![ContainerResult {
            container: key.to_string(),
            state: ChildStatus::Ready,
            changed: false,
            error: Some(error.clone()),
        }],
        primary_error: Some(error),
    })
}

/// Stops one container because its declaration is being removed.
///
/// This path is intentionally narrower than targeted `down`: dependency edges
/// pointing at the container are removed from the new declaration, so stopping
/// dependents would discard healthy processes that the following idempotent
/// `up` is expected to preserve. The old declaration remains available here so
/// the removed container can still run its `post_run` hook.
///
/// A VM container's VM is destroyed: with `prune`, its data too (spec 8.2).
pub async fn remove_one(
    ctx: &LifecycleCtx<'_>,
    children: &mut Children,
    records: &mut BTreeMap<String, ChildRecord>,
    key: &str,
    operation_id: String,
    prune: bool,
) -> OpResult {
    report::in_project_scope(
        &ctx.file.path,
        remove_one_scoped(ctx, children, records, key, operation_id, prune),
    )
    .await
}

async fn remove_one_scoped(
    ctx: &LifecycleCtx<'_>,
    children: &mut Children,
    records: &mut BTreeMap<String, ChildRecord>,
    key: &str,
    operation_id: String,
    prune: bool,
) -> OpResult {
    let began = Instant::now();
    if !ctx.file.containers.contains_key(key) {
        let error = ComposeError::UnknownContainer {
            container: key.to_string(),
        };
        report::summary_failed("remove", error.code(), began.elapsed());
        return failed_op(operation_id, Some(key), &error);
    }

    report::plan(&[(key.to_string(), 0)]);
    let changed = children.contains_key(key);
    if changed {
        report::starting(key, "stopping");
        emit(&operation_id, key, "stopping", "stopping").await;
        stop_one(ctx, children, records, key).await;
        report::stopped(key);
    } else {
        report::unchanged(key, "not running");
    }
    emit(&operation_id, key, "removing", "removing").await;
    // A removed VM container takes its state with it, whatever its record
    // holds: a first boot that failed left no VM in it, a new daemon no record
    // at all. A failure only leaves the state behind, so the removal succeeds.
    // A build of it still running would keep its VM from being destroyed (S509), and write
    // into the build directory removed below.
    // Held to the end of the remove: a start or rebuild of it that takes the slot gives up.
    let _stopping = crate::build_step::stop(&ctx.file.path, key).await;
    let vm = records
        .remove(key)
        .and_then(|record| record.vm)
        .or_else(|| ctx.legacy_vm(key));
    ctx.forget_legacy_vm(key);
    let runs_in_vm = ctx.file.containers.get(key).is_some_and(|container| {
        crate::sandbox::runs_in_vm(container) || crate::sandbox::migration_due(ctx.file, container)
    });
    if vm.is_some() || runs_in_vm {
        let (adapter, namespace) = vm.map_or_else(
            || {
                let adapter = crate::sandbox::adapter_name(ctx.file);
                (adapter.to_string(), ctx.project_namespace.to_string())
            },
            |vm| (vm.adapter, vm.namespace),
        );
        // After a full `down` the declared adapter is stopped, and nothing
        // would ever ask it again: it is started for the call.
        if !ctx.engine.has_exited()
            && crate::sandbox::adapter_gone(ctx.file, &adapter, children)
            && let Ok(Some(adapter_key)) = crate::sandbox::adapter_key(ctx.file, &adapter)
        {
            up(
                ctx,
                children,
                records,
                Some(&adapter_key),
                format!("{operation_id}-adapter"),
            )
            .await;
        }
        crate::sandbox::destroy_vm(ctx, key, &adapter, &namespace, prune).await;
    }
    // Its build goes with it (spec 3.3); `.iii/workers/` follows the lock.
    let build = crate::build_step::build_dir(&ctx.file.path, key);
    if let Err(error) = std::fs::remove_dir_all(&build)
        && error.kind() != std::io::ErrorKind::NotFound
    {
        report::daemon_line(
            &format!("{key}: could not remove {}: {error}", build.display()),
            true,
        );
    }
    report::plan_done();
    report::summary_ok("remove", usize::from(changed), 1, began.elapsed());
    emit(&operation_id, key, "removed", "removed").await;

    OpResult {
        operation_id,
        status: OpStatus::Ok,
        changed,
        containers: vec![ContainerResult {
            container: key.to_string(),
            state: ChildStatus::Stopped,
            changed,
            error: None,
        }],
        primary_error: None,
    }
}

/// How long a name may stay registered after the process holding it exits.
/// Generous, because the cost of being wrong is refusing a restart that would
/// have worked a moment later.
const NAME_RELEASE_WITHIN: Duration = Duration::from_secs(10);

/// Waits for the engine to forget a worker that has already exited.
///
/// Times out into `CONTAINER_NAME_TAKEN`, which by then is true rather than a
/// race: something else is holding the name.
async fn await_name_release(ctx: &LifecycleCtx<'_>, key: &str) -> Result<()> {
    let deadline = Instant::now() + NAME_RELEASE_WITHIN;
    loop {
        if !ctx.engine.is_registered(ctx.project_namespace, key).await? {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(ComposeError::ContainerNameTaken {
                container: key.to_string(),
                namespace: ctx.project_namespace.to_string(),
            });
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Stops `target` (or every local container), dependents first.
pub async fn down(
    ctx: &LifecycleCtx<'_>,
    children: &mut Children,
    records: &mut BTreeMap<String, ChildRecord>,
    target: Option<&str>,
    alone: bool,
    operation_id: String,
) -> OpResult {
    report::in_project_scope(
        &ctx.file.path,
        down_scoped(ctx, children, records, target, alone, operation_id),
    )
    .await
}

async fn down_scoped(
    ctx: &LifecycleCtx<'_>,
    children: &mut Children,
    records: &mut BTreeMap<String, ChildRecord>,
    target: Option<&str>,
    alone: bool,
    operation_id: String,
) -> OpResult {
    let began = Instant::now();
    let mut order = match plan_targets(ctx.file, target) {
        Ok(order) => order,
        Err(error) => {
            report::summary_failed("down", error.code(), began.elapsed());
            return failed_op(operation_id, target, &error);
        }
    };

    // Both branches must end up dependents-first: nothing may stop while
    // something that depends on it is still running.
    match target {
        // A single target takes its local dependents with it, unless it goes `alone`.
        // `transitive_dependents` returns them in stop order, so the target
        // goes last and the list needs no reversing.
        Some(target) => {
            let mut with_dependents = if alone {
                Vec::new()
            } else {
                dag::transitive_dependents(ctx.file, target)
            };
            with_dependents.push(target.to_string());
            order = with_dependents;
        }
        // The full plan comes back dependencies-first; teardown is its mirror.
        None => order.reverse(),
    }
    order.dedup();

    let mut results = Vec::new();
    for key in order {
        if !children.contains_key(&key) {
            // The VM of a killed `iii call sandbox::start` stays up until its lease ends, and the
            // next `up` would reattach to it.
            let changed = crate::sandbox::stop_own_vm(ctx, &key).await;
            if changed {
                let _ = await_name_release(ctx, &key).await;
                report::stopped(&key);
                emit(&operation_id, &key, "stopped", "stopped").await;
            } else {
                report::unchanged(&key, "not running");
            }
            // The operator stopped it, whatever was left to stop: a container that went down
            // failing is no longer one a retried add or update starts again.
            if let Some(record) = records.get_mut(&key) {
                record.status = ChildStatus::Stopped;
            }
            results.push(ContainerResult {
                container: key,
                state: ChildStatus::Stopped,
                changed,
                error: None,
            });
            continue;
        }
        report::starting(&key, "stopping");
        emit(&operation_id, &key, "stopping", "stopping").await;
        stop_one(ctx, children, records, &key).await;
        report::stopped(&key);
        emit(&operation_id, &key, "stopped", "stopped").await;
        results.push(ContainerResult {
            container: key,
            state: ChildStatus::Stopped,
            changed: true,
            error: None,
        });
    }

    let cancelled = results
        .iter()
        .map(|result| result.container.clone())
        .collect::<Vec<_>>();
    report::retries_cancelled(&cancelled);
    let changed = results.iter().filter(|result| result.changed).count();
    report::summary_ok("down", changed, results.len(), began.elapsed());
    OpResult {
        operation_id,
        status: OpStatus::Ok,
        changed: changed > 0,
        containers: results,
        primary_error: None,
    }
}

/// Starts a container and applies its restart policy before the operation
/// settles. The original start is not part of the replacement budget, which
/// matches run-time supervision: a worker gets the configured number of
/// replacements after the process it was using failed.
async fn start_one_with_retries(
    ctx: &LifecycleCtx<'_>,
    key: &str,
    mut shutdown: Option<crate::shutdown::ShutdownSignal>,
    operation_id: Option<&str>,
    beside: Beside<'_>,
) -> StartAttempt {
    let restart_config = ctx
        .file
        .containers
        .get(key)
        .map(|container| container.restart.clone())
        .unwrap_or_default();
    let first = start_one_attempt(ctx, key, shutdown.clone(), operation_id, beside).await;
    let mut error = match first {
        StartAttempt::Failed(error) if retries_start_failure(restart_config.condition, &error) => {
            error
        }
        settled => return settled,
    };

    for attempt in 1..=restart_config.max_attempts {
        report::retry_starting(key, attempt, restart_config.max_attempts);
        if let Some(operation) = operation_id.and_then(crate::operation::active) {
            operation
                .emit(
                    Some(key),
                    "retrying",
                    format!(
                        "starting attempt {attempt} of {}",
                        restart_config.max_attempts
                    ),
                )
                .await;
        }

        let began = Instant::now();
        match start_one_attempt(ctx, key, shutdown.clone(), operation_id, beside).await {
            StartAttempt::Ready {
                record,
                child,
                recovery: _,
            } => {
                return StartAttempt::Ready {
                    record,
                    child,
                    recovery: Some(RetryRecovery {
                        attempt,
                        total_attempts: restart_config.max_attempts,
                        elapsed: began.elapsed(),
                    }),
                };
            }
            StartAttempt::Failed(next_error) => error = next_error,
            StartAttempt::Interrupted => return StartAttempt::Interrupted,
        }

        if attempt == restart_config.max_attempts
            || !retries_start_failure(restart_config.condition, &error)
        {
            break;
        }

        let delay = restart::backoff(&restart_config, attempt);
        let next_attempt = attempt + 1;
        report::retry_waiting(key, next_attempt, restart_config.max_attempts, delay);
        if let Some(operation) = operation_id.and_then(crate::operation::active) {
            operation
                .emit(
                    Some(key),
                    "retrying",
                    format!(
                        "waiting before attempt {next_attempt} of {}",
                        restart_config.max_attempts
                    ),
                )
                .await;
        }
        if !wait_for_retry(&mut shutdown, delay).await {
            return StartAttempt::Interrupted;
        }
    }

    StartAttempt::Failed(error)
}

/// `on-failure` excludes the one start outcome that is not a failure: a child
/// that exits successfully before registration. Every other startup error is a
/// failed attempt, including a rejected `pre_run` hook.
fn retries_start_failure(policy: RestartPolicy, error: &ComposeError) -> bool {
    match policy {
        RestartPolicy::No => false,
        RestartPolicy::Always => true,
        RestartPolicy::OnFailure => {
            !matches!(error, ComposeError::ChildExitedBeforeReady { code: 0, .. })
        }
    }
}

async fn wait_for_retry(
    shutdown: &mut Option<crate::shutdown::ShutdownSignal>,
    delay: Duration,
) -> bool {
    if let Some(signal) = shutdown {
        tokio::select! {
            biased;
            _ = signal.wait() => false,
            _ = tokio::time::sleep(delay) => true,
        }
    } else {
        tokio::time::sleep(delay).await;
        true
    }
}

async fn start_one_attempt(
    ctx: &LifecycleCtx<'_>,
    key: &str,
    shutdown: Option<crate::shutdown::ShutdownSignal>,
    operation_id: Option<&str>,
    beside: Beside<'_>,
) -> StartAttempt {
    match start_one_until_shutdown(ctx, key, shutdown, operation_id, beside).await {
        Ok((record, child)) => StartAttempt::Ready {
            record,
            child: Box::new(child),
            recovery: None,
        },
        Err(StartFailure::Failed(error)) => StartAttempt::Failed(error),
        Err(StartFailure::Interrupted) => StartAttempt::Interrupted,
    }
}

/// With a handover open (`beside`) the container's running process is to be replaced by this one:
/// the name is then expected to be held.
async fn start_one_until_shutdown(
    ctx: &LifecycleCtx<'_>,
    key: &str,
    mut shutdown: Option<crate::shutdown::ShutdownSignal>,
    operation_id: Option<&str>,
    beside: Beside<'_>,
) -> std::result::Result<(ChildRecord, Child), StartFailure> {
    macro_rules! wait_or_interrupt {
        ($future:expr) => {{
            if let Some(signal) = shutdown.as_mut() {
                match signal.run($future).await {
                    Some(result) => result,
                    None => return Err(StartFailure::Interrupted),
                }
            } else {
                $future.await
            }
        }};
    }

    let container = ctx
        .file
        .containers
        .get(key)
        .ok_or_else(|| ComposeError::UnknownContainer {
            container: key.to_string(),
        })?;

    // Nothing 0.26 ran in a VM starts anywhere until the file says where (spec 7.3): every
    // operation that starts containers rewrites it first, so this is a file read without one.
    if crate::sandbox::migration_due(ctx.file, container) {
        return Err(ComposeError::VmScriptsNotWritten {
            container: key.to_string(),
        }
        .into());
    }
    // A VM a 0.26 daemon left running still holds the worker's name. It goes now that the
    // adapter is up (its `start_after`), before any build (spec 7.3, step 2).
    if ctx.legacy_vm(key).is_some() {
        wait_or_interrupt!(crate::sandbox::stop_legacy_vm(ctx, key))?;
        let _ = wait_or_interrupt!(await_name_release(ctx, key));
    }

    // Readiness is "a worker named `key` is registered in this namespace". If
    // one already is before we spawn, that check would pass on the *stranger*:
    // the container would be reported ready in milliseconds while the process
    // we started loses the `(namespace, worker_name)` lease and dies rejected.
    // Refuse instead, and say who is holding the name. The guest of a VM that
    // outlived its `iii call sandbox::start` is no stranger: the command started below
    // reattaches to it, and that registration is the readiness it is after.
    if matches!(beside, Beside::None)
        && wait_or_interrupt!(ctx.engine.is_registered(ctx.project_namespace, key))?
        && wait_or_interrupt!(crate::sandbox::own_vm_running(ctx, key)).is_none()
    {
        return Err(ComposeError::ContainerNameTaken {
            container: key.to_string(),
            namespace: ctx.project_namespace.to_string(),
        }
        .into());
    }

    // Taken here, at the last moment nothing of ours is running yet. Readiness
    // reports differences against it, and a package install below can take
    // seconds — long enough for an unrelated worker to arrive and be mistaken
    // for the child we are about to start.
    let baseline = wait_or_interrupt!(ctx.engine.readiness_baseline(ctx.project_namespace, key))?;

    // A package is acquired here rather than at validation time. Project load
    // attaches a locked registry result, while `validate` stays offline.
    let (start, shipped_config) = match &container.worker {
        crate::config::WorkerSource::Package { reference } => {
            let range = container.version.as_deref().unwrap_or("*");
            report::starting(key, &format!("installing {reference}@{range}"));
            if let Some(operation) = operation_id.and_then(crate::operation::active) {
                operation
                    .emit(
                        Some(key),
                        "installing",
                        format!("installing {reference}@{range}"),
                    )
                    .await;
            }
            // Normally a cache hit, the project's preparation having installed it: a download
            // here still reports its bytes to the operation that starts the container.
            let downloads = operation_id.and_then(crate::operation::active);
            let installed = match &container.resolved_package {
                Some(resolved) => wait_or_interrupt!(crate::operation::reporting_downloads(
                    downloads,
                    crate::registry::install_resolved_on(
                        key,
                        resolved,
                        crate::vm_binary::platform(container),
                        ctx.package_cache,
                    )
                ))?,
                None => wait_or_interrupt!(crate::operation::reporting_downloads(
                    downloads,
                    crate::registry::install_on(
                        key,
                        reference,
                        range,
                        crate::vm_binary::platform(container),
                        ctx.package_cache,
                    )
                ))?,
            };
            let operation = operation_id.and_then(crate::operation::active);
            crate::registry::warn_alias(
                key,
                reference,
                installed.alias_of.as_deref(),
                operation.as_deref(),
            )
            .await;
            report::starting(
                key,
                &format!("starting {} {}", installed.name, installed.version),
            );
            match installed.payload {
                crate::registry::Payload::Binary(program) => (
                    binary_start(key, container, program)?,
                    installed.default_config,
                ),
                // A bundle runs what the file says: `iii call sandbox::start` boots its VM, another
                // command runs it on the host from `.iii/workers/<container>/` (spec 7.5).
                crate::registry::Payload::Bundle(_) => {
                    let Some(run) = container.scripts.run.clone() else {
                        return Err(ComposeError::VmScriptsNotWritten {
                            container: key.to_string(),
                        }
                        .into());
                    };
                    (StartSpec::Shell(run), installed.default_config)
                }
            }
        }
        crate::config::WorkerSource::Path { .. } => {
            (crate::manifest::resolve_start(key, container)?, None)
        }
    };

    report::starting(key, "configuring");
    if let Some(operation) = operation_id.and_then(crate::operation::active) {
        operation
            .emit(Some(key), "configuring", "resolving configuration")
            .await;
    }

    let user_env = container_env(ctx, key, container, true)?;
    let config = wait_or_interrupt!(resolve_config(ctx, container, key, shipped_config))?;
    let working_dir = container_working_dir(ctx, key, container);

    let spawn_ctx = SpawnCtx {
        engine_url: ctx.engine_url,
        namespace: ctx.project_namespace,
        compose_namespace: ctx.compose_namespace,
        compose_file: &ctx.file.path,
        container_key: key,
        start: &start,
        config_name: Some(&config.name),
        working_dir: &working_dir,
        user_env: &user_env,
    };

    // Its first build, or a rebuild for a new package (spec 5.2, 5.3), with its own timeout:
    // `startup_timeout` starts with the run. `pre_run` still runs after it.
    // Held to the end of the build: a build of it already running (a rebuild for a new package,
    // say) ends first and decides what is left to build, and none starts beside this one.
    let slot = wait_or_interrupt!(crate::build_step::slot(&ctx.file.path, key));
    if slot.stopping() {
        // Its remove is under way: it neither builds nor starts.
        return Err(crate::build_step::Outcome::stopped()
            .into_error(key)
            .expect("a stopped build failed")
            .into());
    }
    slot.starting();
    if let Some(reason) = crate::build_step::due(&ctx.file.path, key, container).await {
        let detail = reason.describe();
        report::daemon_line(&format!("{key}: {detail}"), false);
        // Before the build's own output in the container's logs (spec 5.2).
        ctx.logs
            .sink(key)
            .write_line(crate::logs::LogStream::Stdout, &format!("{key}: {detail}"))
            .await;
        report::starting(key, "building");
        if let Some(operation) = operation_id.and_then(crate::operation::active) {
            operation.emit(Some(key), "building", detail).await;
        }
        let adapter = match container.scripts.build_command() {
            Some(command) if crate::sandbox::is_sandbox_build(command) => {
                Some(crate::sandbox::vm_adapter(ctx, key).await)
            }
            _ => None,
        };
        let built = Box::pin(crate::build_step::run(
            &spawn_ctx,
            container,
            &ctx.logs.sink(key),
            shutdown.as_ref(),
            adapter.as_ref(),
        ))
        .await;
        if built == crate::build_step::Outcome::Cancelled {
            return Err(StartFailure::Interrupted);
        }
        if let Some(error) = built.into_error(key) {
            return Err(error.into());
        }
    }
    drop(slot);

    if let Some(script) = &container.scripts.pre_run {
        report::starting(key, "running pre-run hook");
        let Some(result) = hooks::await_pre_run_until_shutdown(
            &spawn_ctx,
            script,
            container.scripts.pre_run_timeout,
            shutdown.as_mut(),
        )
        .await
        else {
            return Err(StartFailure::Interrupted);
        };
        result.map_err(|err| ComposeError::HookFailed {
            container: key.to_string(),
            hook_code: err.code(),
            message: err.to_string(),
        })?;
    }

    // What it runs with, not what it is built with: it says which handover it is for.
    let mut run_env = user_env.clone();
    if let Beside::Ready(handover) | Beside::Complete(handover) = beside {
        run_env.insert(
            "III_ISOLATION".to_string(),
            crate::engine::replacement_isolation(&handover.token),
        );
    }
    let plan = spawn_plan(&SpawnCtx {
        user_env: &run_env,
        ..spawn_ctx
    });
    let Some(command) = plan.command() else {
        return Err(ComposeError::SpawnFailed {
            container: key.to_string(),
            message: "it has no command to run".to_string(),
        }
        .into());
    };
    if shutdown.as_ref().is_some_and(|signal| signal.requested()) {
        return Err(StartFailure::Interrupted);
    }
    let (child, output) =
        spawn_supervised_piped(command).map_err(|err| ComposeError::SpawnFailed {
            container: key.to_string(),
            message: err.to_string(),
        })?;
    // Capture before waiting on readiness: whatever the child prints while starting is exactly
    // what an operator needs when it does not.
    ctx.logs.capture(key, output.stdout, output.stderr);
    report::starting(key, "waiting for engine registration");
    if let Some(operation) = operation_id.and_then(crate::operation::active) {
        operation
            .emit(Some(key), "registering", "waiting for engine registration")
            .await;
    }

    let ready = async {
        match beside {
            Beside::Ready(handover) => {
                let wait = container.startup_timeout;
                return ctx
                    .engine
                    .handover_ready(&handover.id, key, &child, wait, ctx.logs.dir())
                    .await
                    .map(drop);
            }
            Beside::Complete(handover) => {
                handover
                    .completing
                    .store(true, std::sync::atomic::Ordering::SeqCst);
                let completed = ctx
                    .engine
                    .complete_handover(
                        &handover.id,
                        key,
                        Some(&child),
                        container.startup_timeout,
                        ctx.file.stop_timeout,
                        ctx.logs.dir(),
                    )
                    .await;
                match completed {
                    Ok(moved) => report_handed_over(key, moved, operation_id).await,
                    // The engine may have moved the name all the same, and its answer been lost:
                    // this process is the worker then, and stopping it would leave none.
                    Err(error) => {
                        let found = handover.cancel(ctx.engine).await;
                        // Not open for `complete` and not known to have moved: it moved nothing.
                        if found == Cancelled::NotFound
                            && matches!(error, ComposeError::HandoverNotOpen { .. })
                        {
                            let _ = handover.cancelled.set(Cancelled::NothingMoved);
                        }
                        if found != Cancelled::Moved
                            || matches!(child.poll(), crate::process::Outcome::Exited(_))
                        {
                            return Err(error);
                        }
                        ctx.engine
                            .note_replacement(ctx.project_namespace, key)
                            .await;
                        report::daemon_line(
                            &format!(
                                "{key}: took over, though completing the handover answered: {error}"
                            ),
                            false,
                        );
                    }
                }
            }
            Beside::None => {}
        }
        ctx.engine
            .wait_until_ready(
                ctx.project_namespace,
                key,
                &child,
                container.startup_timeout,
                &baseline,
                ctx.logs.dir(),
            )
            .await
    };
    let readiness = if let Some(signal) = shutdown.as_mut() {
        tokio::select! {
            biased;
            _ = signal.wait() => {
                stop_attempt(ctx, &child).await;
                fire_post_run(ctx, &spawn_ctx, container).await;
                return Err(StartFailure::Interrupted);
            }
            readiness = ready => readiness,
        }
    } else {
        ready.await
    };

    if let Err(error) = readiness {
        // The child is ours whether or not it registered; it must not outlive
        // the failed attempt.
        stop_attempt(ctx, &child).await;
        fire_post_run(ctx, &spawn_ctx, container).await;
        return Err(StartFailure::Failed(error));
    }

    let record = ChildRecord::from_child(&child, ChildStatus::Ready);
    Ok((record, child))
}

async fn report_handed_over(
    key: &str,
    left: crate::engine::HandedOver,
    operation_id: Option<&str>,
) {
    if left.unfinished_calls > 0 {
        report::daemon_line(
            &format!(
                "{key}: calls still running when its stop_timeout ended: {}",
                left.unfinished_calls
            ),
            false,
        );
    }
    if !left.functions_left_out.is_empty() {
        let message = format!(
            "the new process took over without registering {}, which the one it replaced served",
            left.functions_left_out.join(", ")
        );
        report::daemon_line(&format!("{key}: {message}"), true);
        if let Some(operation) = operation_id.and_then(crate::operation::active) {
            operation.emit(Some(key), "registering", &message).await;
        }
    }
}

/// Starts a container beside the copy of this project that runs it, if one does: under a
/// handover, so it takes nothing yet, and returns the handover's id. A name nobody holds is
/// started as usual. One that is held and cannot be handed over is waited for.
async fn start_beside(
    ctx: &LifecycleCtx<'_>,
    key: &str,
    mut shutdown: Option<crate::shutdown::ShutdownSignal>,
    operation_id: &str,
) -> (StartAttempt, Option<Handover>) {
    let held = async {
        let container = ctx.file.containers.get(key)?;
        let registered = async || {
            ctx.engine
                .is_registered(ctx.project_namespace, key)
                .await
                .unwrap_or(false)
        };
        if !registered().await {
            return None;
        }
        let refused = if crate::sandbox::runs_in_vm(container) {
            "it runs in a VM".to_string()
        } else {
            match open_with_token(ctx, key).await {
                Ok(handover) => return Some(handover),
                Err(error) if crate::engine::nobody_holds_it(&error) => return None,
                Err(error) => error.to_string(),
            }
        };
        let waiting = format!("waiting for the worker that holds its name to stop: {refused}");
        report::daemon_line(&format!("{key}: {waiting}"), false);
        emit(operation_id, key, "starting", &waiting).await;
        // Past it, the start refuses the name.
        let deadline = Instant::now() + container.startup_timeout;
        while registered().await && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        None
    };
    let handover = match shutdown.as_mut() {
        Some(signal) => match signal.run(held).await {
            Some(handover) => handover,
            None => return (StartAttempt::Interrupted, None),
        },
        None => held.await,
    };
    let beside = handover.as_ref().map_or(Beside::None, Beside::Ready);
    let outcome = start_one_with_retries(ctx, key, shutdown, Some(operation_id), beside).await;
    (outcome, handover)
}

/// A handover whose replacement says it is one: until it completes, the running worker keeps
/// the name, gone and back or not.
async fn open_with_token(
    ctx: &LifecycleCtx<'_>,
    key: &str,
) -> std::result::Result<Handover, iii_sdk::Error> {
    let token = uuid::Uuid::new_v4().simple().to_string();
    let id = ctx
        .engine
        .open_handover_as(ctx.project_namespace, key, &token)
        .await?;
    Ok(Handover {
        id,
        token,
        cancelled: Default::default(),
        completing: Default::default(),
    })
}

/// How many more times one worker's take-over is tried once others have moved.
const TAKE_OVER_RETRIES: u32 = 2;

/// Stops, in the copy being taken over, what was taken from it: a replaced worker would go on
/// firing its schedules. That copy still answers `compose::*`, the last name to move.
struct Retire {
    client: std::sync::Arc<EngineClient>,
    /// The project as that copy names it: its own compose file.
    file: Option<String>,
    stops: tokio::task::JoinSet<(String, Result<()>)>,
}

impl Retire {
    fn new(ctx: &LifecycleCtx<'_>, file: Option<String>) -> Self {
        // A connection of its own: this daemon answers some of `compose::*` itself by now.
        let name = format!("compose-take-over:{}", uuid::Uuid::new_v4().simple());
        let client = EngineClient::connect(ctx.engine_url, &name, ctx.compose_namespace);
        Self {
            client: std::sync::Arc::new(client),
            file,
            stops: tokio::task::JoinSet::new(),
        }
    }

    /// `key` has moved: stops it there, alone, without waiting for it.
    fn moved(&mut self, ctx: &LifecycleCtx<'_>, key: &str) {
        if ctx.take_over.is_some_and(|leave| leave.contains(key)) {
            return;
        }
        let within = ctx
            .file
            .stop_timeout
            .saturating_add(std::time::Duration::from_secs(30));
        let (client, file, key) = (self.client.clone(), self.file.clone(), key.to_string());
        self.stops.spawn(async move {
            let stopped = client.stop_peer_container(&key, file, within).await;
            (key, stopped)
        });
    }

    async fn finish(mut self) {
        while let Some(joined) = self.stops.join_next().await {
            if let Ok((key, Err(error))) = joined {
                report::daemon_line(
                    &format!(
                        "{key}: the copy that ran it did not stop it, and goes on until that copy \
                         is stopped: {error}"
                    ),
                    true,
                );
            }
        }
        self.client.shutdown().await;
    }
}

/// Moves each name taken over to the process started for it, dependencies first. Past the first
/// there is no way back, so it goes to the end whatever fails or asks to stop. Returns the
/// containers the other copy still runs.
async fn complete_take_over(
    ctx: &LifecycleCtx<'_>,
    children: &mut Children,
    records: &mut BTreeMap<String, ChildRecord>,
    order: &[String],
    take_over: &TakeOver,
    results: &mut [ContainerResult],
    mut retire: Retire,
) -> Vec<String> {
    let mut left = Vec::new();
    // An engine that restarts forgets the handovers and never answers the call in flight, and
    // whoever asks first gets each name.
    let mut dropped = false;
    for key in order {
        let (Some(handover), Some(child), Some(container)) = (
            take_over.held.get(key),
            children.get(key),
            ctx.file.containers.get(key),
        ) else {
            continue;
        };
        let moved = ctx
            .engine
            .complete_handover(
                &handover.id,
                key,
                Some(child),
                container.startup_timeout,
                ctx.file.stop_timeout,
                ctx.logs.dir(),
            )
            .await;
        let mut error = match moved {
            Ok(moved) => {
                if moved.from_a_holder {
                    ctx.engine.mark_took_over();
                }
                report_handed_over(key, moved, None).await;
                report::starting(key, "took over");
                retire.moved(ctx, key);
                continue;
            }
            Err(error) => error,
        };
        match ctx.engine.cancel_handover(&handover.id).await {
            // Whatever became of the process, the old one is not coming back to this name.
            Cancelled::Moved => {
                ctx.engine.mark_took_over();
                ctx.engine
                    .note_replacement(ctx.project_namespace, key)
                    .await;
                let within = ctx.file.stop_timeout;
                ctx.engine
                    .wait_for_replaced(ctx.project_namespace, key, within)
                    .await;
                retire.moved(ctx, key);
                if matches!(child.poll(), Outcome::Running | Outcome::Unknown) {
                    continue;
                }
            }
            Cancelled::NothingMoved if ctx.engine.fatal_error().is_none() => {}
            Cancelled::NotFound if ctx.engine.fatal_error().is_none() => dropped = true,
            // The name may be this process's, so it stays.
            _ => {
                report::daemon_line(&format!("{key}: may not have taken over: {error}"), true);
                if let Some(result) = results.iter_mut().find(|result| &result.container == key) {
                    result.state = ChildStatus::Failed;
                    result.error = Some(OpError::from(&error));
                }
                left.push(key.clone());
                continue;
            }
        }
        stop_one(ctx, children, records, key).await;
        let mut moved = false;
        for attempt in 1..=TAKE_OVER_RETRIES {
            report::daemon_line(
                &format!("{key}: did not take over, trying again ({attempt}): {error}"),
                true,
            );
            // Nobody left to take it from: an ordinary start.
            let handover = match open_with_token(ctx, key).await {
                Ok(handover) => Some(handover),
                Err(open) if crate::engine::nobody_holds_it(&open) => None,
                Err(_) => break,
            };
            let beside = handover.as_ref().map_or(Beside::None, Beside::Complete);
            match start_one_attempt(ctx, key, None, None, beside).await {
                StartAttempt::Ready { record, child, .. } => {
                    records.insert(key.clone(), record);
                    children.insert(key.clone(), *child);
                    if handover.is_some() {
                        ctx.engine.mark_took_over();
                    }
                    report::starting(key, "took over");
                    moved = true;
                    break;
                }
                StartAttempt::Failed(next) => {
                    if let Some(handover) = handover {
                        ctx.engine.cancel_handover(&handover.id).await;
                    }
                    error = next;
                }
                StartAttempt::Interrupted => break,
            }
        }
        if moved {
            retire.moved(ctx, key);
            continue;
        }
        left.push(key.clone());
        take_over.restore(ctx, key).await;
        report::daemon_line(
            &format!("{key}: did not take over, so do not stop the other copy yet: {error}"),
            true,
        );
        record_start_failure(ctx, records, key, &error);
        if let Some(result) = results.iter_mut().find(|result| &result.container == key) {
            result.state = ChildStatus::Failed;
            result.changed = false;
            result.error = Some(OpError::from(&error));
        }
    }
    if dropped {
        // A process that lost the race for its name stays without one.
        for key in order {
            if !take_over.held.contains_key(key) || left.contains(key) {
                continue;
            }
            if held_again(ctx, key).await {
                continue;
            }
            report::daemon_line(
                &format!("{key}: nothing holds its name, starting it again"),
                true,
            );
            stop_one(ctx, children, records, key).await;
            match start_one_attempt(ctx, key, None, None, Beside::None).await {
                StartAttempt::Ready { record, child, .. } => {
                    records.insert(key.clone(), record);
                    children.insert(key.clone(), *child);
                }
                StartAttempt::Failed(error) => {
                    record_start_failure(ctx, records, key, &error);
                    if let Some(result) = results.iter_mut().find(|result| &result.container == key)
                    {
                        result.state = ChildStatus::Failed;
                        result.changed = false;
                        result.error = Some(OpError::from(&error));
                    }
                    left.push(key.clone());
                }
                StartAttempt::Interrupted => {}
            }
        }
    }
    retire.finish().await;
    left
}

/// Whether anyone registers `key` within the few seconds a worker takes to come back.
async fn held_again(ctx: &LifecycleCtx<'_>, key: &str) -> bool {
    let deadline = Instant::now() + std::time::Duration::from_secs(5);
    while Instant::now() < deadline {
        if ctx
            .engine
            .is_registered(ctx.project_namespace, key)
            .await
            .unwrap_or(true)
        {
            return true;
        }
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }
    false
}

/// Stops a child whose start did not finish.
async fn stop_attempt(ctx: &LifecycleCtx<'_>, child: &Child) {
    child.stop(grace(ctx)).await;
}

/// The `stop_timeout`, or nothing for what a take-over that lost the engine started: it must not
/// come back to it.
fn grace(ctx: &LifecycleCtx<'_>) -> std::time::Duration {
    if ctx.engine.is_lost() {
        std::time::Duration::ZERO
    } else {
        ctx.file.stop_timeout
    }
}

async fn stop_one(
    ctx: &LifecycleCtx<'_>,
    children: &mut Children,
    records: &mut BTreeMap<String, ChildRecord>,
    key: &str,
) -> bool {
    let Some(child) = children.remove(key) else {
        return false;
    };
    child.stop(grace(ctx)).await;

    // post_run fires after the exit is confirmed, on every path out. Any step
    // that cannot be rebuilt (a container that vanished from the file, an
    // env_file that is gone) simply means no hook runs — teardown never fails
    // because of its own cleanup hook.
    //
    // The spec is the hook's own. A hook is a host shell command whatever the
    // container was, and asking `resolve_start` for one instead gated the hook
    // on an answer only a `path://` container has: a package container's spec
    // comes from what was installed, which teardown cannot resolve offline. So
    // post_run never fired for the containers most likely to need it.
    if let Some(container) = ctx.file.containers.get(key)
        && let Some(script) = container.scripts.post_run.clone()
        && let Ok(user_env) = container_env(ctx, key, container, false)
    {
        let start = StartSpec::Shell(script);
        // Where the container ran, as its start and `pre_run` had it: a bundle's
        // `.iii/workers/<container>/` included.
        let working_dir = container_working_dir(ctx, key, container);
        let spawn_ctx = SpawnCtx {
            engine_url: ctx.engine_url,
            namespace: ctx.project_namespace,
            compose_namespace: ctx.compose_namespace,
            compose_file: &ctx.file.path,
            container_key: key,
            start: &start,
            config_name: None,
            working_dir: &working_dir,
            user_env: &user_env,
        };
        fire_post_run(ctx, &spawn_ctx, container).await;
    }

    if let Some(record) = records.get_mut(key) {
        record.status = ChildStatus::Stopped;
    }

    true
}

/// Stops `key` for the `up` that follows to start it again. That `up` refuses a name the engine
/// still holds, and is the one to report it if the wait here runs out.
pub(crate) async fn stop_for_up(
    ctx: &LifecycleCtx<'_>,
    children: &mut Children,
    records: &mut BTreeMap<String, ChildRecord>,
    key: &str,
) {
    stop_one(ctx, children, records, key).await;
    let _ = await_name_release(ctx, key).await;
}

/// Settles the VMs of an adapter that did not come back from its restart. They
/// ended with it, but an absent adapter leaves them `Unknown`, which counts as
/// running: in `children` they would read `ready`, then be `already running` to
/// the `up` after the fix and a crash to the tick after that. So they go now and
/// that `up` boots them.
pub(crate) async fn fail_vms_of_lost_adapter(
    ctx: &LifecycleCtx<'_>,
    children: &mut Children,
    records: &mut BTreeMap<String, ChildRecord>,
    adapter: &str,
    vms: &[String],
    result: &mut OpResult,
) {
    for vm in vms.iter().rev() {
        stop_for_up(ctx, children, records, vm).await;
    }
    for vm in vms {
        let error = ComposeError::SpawnFailed {
            container: vm.clone(),
            message: format!("its sandbox adapter '{adapter}' did not come back"),
        };
        record_start_failure(ctx, records, vm, &error);
        let error = OpError::from(&error);
        if is_required(ctx.file, vm) {
            result.status = OpStatus::Failed;
            result.primary_error.get_or_insert_with(|| error.clone());
        }
        result.containers.push(ContainerResult {
            container: vm.clone(),
            state: ChildStatus::Failed,
            changed: true,
            error: Some(error),
        });
    }
    result.changed = true;
}

/// Container `key`'s own environment, `env_file` and `environment`, with what Compose lays over
/// it: the adapter's token and roots, a bundle's package directory, and what `iii call sandbox::start` and
/// `iii call sandbox::build` read. `diagnose` reports empty values, as a start does.
pub(crate) fn container_env(
    ctx: &LifecycleCtx<'_>,
    key: &str,
    container: &Container,
    diagnose: bool,
) -> Result<BTreeMap<String, String>> {
    let mut user_env = if diagnose {
        container.resolve_user_env_with_diagnostics(key, Some((key, ctx.empty_env_diagnostics)))?
    } else {
        container.resolve_user_env(key)?
    };
    crate::sandbox::layer_adapter_env(
        ctx.file,
        key,
        ctx.sandbox_token,
        ctx.package_cache,
        &mut user_env,
    )?;
    crate::sandbox::layer_package_env(ctx.file, key, &mut user_env)?;
    crate::sandbox::layer_own_vm_env(
        ctx.file,
        key,
        ctx.sandbox_token,
        ctx.state_dir,
        ctx.project_namespace,
        &mut user_env,
    )?;
    Ok(user_env)
}

/// Where container `key` runs: its `working_dir`, else its worker's directory, which for a bundle
/// is `.iii/workers/<container>/` once it is there (spec 7.5), else the compose file's.
pub(crate) fn container_working_dir(
    ctx: &LifecycleCtx<'_>,
    key: &str,
    container: &Container,
) -> std::path::PathBuf {
    let package = crate::sandbox::is_bundle(container)
        .then(|| crate::build_step::worker_dir(&ctx.file.path, key, container))
        .filter(|dir| dir.is_dir());
    resolve_working_dir(
        container.working_dir.as_deref(),
        container.worker_dir().or(package.as_deref()),
        &ctx.file.base_dir,
    )
}

/// Runs container `key`'s `scripts.build` once for `compose::build` (spec 7.4), with the
/// environment and working directory of its run. `cancel` stops it, and `tap` also reads each
/// line it logs. A container without a non-empty `scripts.build` is `None`: skipped.
pub(crate) async fn build_one(
    ctx: &LifecycleCtx<'_>,
    key: &str,
    cancel: &crate::shutdown::ShutdownSignal,
    tap: Option<crate::logs::LineTap>,
) -> Option<Result<crate::build_step::Outcome>> {
    let container = ctx.file.containers.get(key)?;
    container.scripts.build_command()?;
    let built = async {
        let user_env = container_env(ctx, key, container, false)?;
        let config_name = container.resolved_config_name(ctx.project_namespace, key)?;
        let working_dir = container_working_dir(ctx, key, container);
        let start = StartSpec::Shell(String::new());
        let spawn_ctx = SpawnCtx {
            engine_url: ctx.engine_url,
            namespace: ctx.project_namespace,
            compose_namespace: ctx.compose_namespace,
            compose_file: &ctx.file.path,
            container_key: key,
            start: &start,
            config_name: Some(&config_name),
            working_dir: &working_dir,
            user_env: &user_env,
        };
        let adapter = match container.scripts.build_command() {
            Some(command) if crate::sandbox::is_sandbox_build(command) => {
                Some(crate::sandbox::vm_adapter(ctx, key).await)
            }
            _ => None,
        };
        Ok(crate::build_step::run(
            &spawn_ctx,
            container,
            &ctx.logs.tapped_sink(key, tap),
            Some(cancel),
            adapter.as_ref(),
        )
        .await)
    };
    Some(built.await)
}

/// Makes `.iii/workers/` match the lock after a package install (spec 7.5, 11.2). A project that
/// locks no package and has no `.iii/workers/` has nothing to match.
pub(crate) async fn materialize_packages(
    compose_file: &std::path::Path,
    package_cache: &std::path::Path,
    lock: &crate::lockfile::PreparedLock,
) -> Result<()> {
    let compose_file = crate::spawn::canonical_compose_file(compose_file);
    let compose_dir = compose_file.parent().unwrap_or(std::path::Path::new("."));
    let workers = crate::build_record::workers_root(compose_dir);
    if lock.packages().next().is_none() && !workers.exists() {
        return Ok(());
    }
    crate::registry::materialize_project(compose_dir, package_cache, lock).await
}

/// Tells the operation `operation_id` belongs to, when one is followed, what `key` is doing.
async fn emit(operation_id: &str, key: &str, phase: &str, detail: &str) {
    if let Some(operation) = crate::operation::active(operation_id) {
        operation.emit(Some(key), phase, detail).await;
    }
}

/// Undoes one failed `up`: stops what this operation started, in reverse. Under `--take-over`
/// the handovers are cancelled once nothing waits on them and the configuration put back last,
/// so the other copy never moved.
async fn rollback(
    ctx: &LifecycleCtx<'_>,
    children: &mut Children,
    records: &mut BTreeMap<String, ChildRecord>,
    started: &[String],
    take_over: &TakeOver,
    results: &mut [ContainerResult],
    operation_id: &str,
) {
    for key in started.iter().rev() {
        stop_one(ctx, children, records, key).await;
        report::rolled_back(key);
        emit(operation_id, key, "rolled_back", "rolled back").await;
        if let Some(result) = results.iter_mut().find(|r| &r.container == key) {
            result.state = ChildStatus::Stopped;
            result.changed = false;
        }
    }
    // A connection of its own when this daemon's was dropped.
    let helper = ctx.engine.is_lost().then(|| {
        let name = format!("compose-take-over:{}", uuid::Uuid::new_v4().simple());
        EngineClient::connect(ctx.engine_url, &name, ctx.compose_namespace)
    });
    let ctx = &LifecycleCtx {
        engine: helper.as_ref().unwrap_or(ctx.engine),
        ..*ctx
    };
    // Waited for once, and not by each call.
    if !take_over.configured.is_empty() && !engine_answers(ctx.engine).await {
        report::daemon_line(
            "the engine does not answer: if it still runs, the workers' configuration is what this copy \
             wrote until `compose::restart` in the other one",
            true,
        );
        if let Some(helper) = helper {
            helper.shutdown().await;
        }
        return;
    }
    take_over.cancel(ctx).await;
    for key in take_over.configured.keys() {
        take_over.restore(ctx, key).await;
    }
    if let Some(helper) = helper {
        helper.shutdown().await;
    }
}

/// Whether `engine` is connected, or is within [`ROLLBACK_WAITS`].
async fn engine_answers(engine: &EngineClient) -> bool {
    let deadline = Instant::now() + ROLLBACK_WAITS;
    while !engine.is_connected() {
        if Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    true
}

/// The configuration identity is always delivered, even before first registration.
pub struct ResolvedConfig {
    pub name: String,
}

fn resolve_config_value(
    shipped: Option<serde_yaml::Value>,
    fetched: Option<serde_yaml::Value>,
    overrides: Option<serde_yaml::Value>,
) -> Option<serde_yaml::Value> {
    // An empty published mapping means the package has no public default. Do
    // not inject it before the worker can register its own runtime default.
    let mut value = shipped.filter(
        |value| !matches!(value, serde_yaml::Value::Mapping(mapping) if mapping.is_empty()),
    );

    if let Some(fetched) = fetched {
        value = Some(match value {
            Some(base) => merge(base, fetched),
            None => fetched,
        });
    }

    if let Some(overrides) = overrides {
        value = Some(match value {
            Some(base) => merge(base, overrides),
            None => overrides,
        });
    }

    value
}

/// Resolves the identity and merges package defaults, current values, and overrides.
/// Injects the execution value into the service without persisting it, while
/// service failures propagate rather than silently starting with stale defaults.
async fn resolve_config(
    ctx: &LifecycleCtx<'_>,
    container: &Container,
    key: &str,
    shipped: Option<serde_yaml::Value>,
) -> Result<ResolvedConfig> {
    let name = container.resolved_config_name(ctx.project_namespace, key)?;
    if container.config_name.is_none() {
        let legacy = crate::configuration::legacy_config_name(ctx.project_namespace, key);
        ctx.engine.migrate_config(&legacy, &name).await?;
        // Pre-namespace installations used the container key directly. Only
        // the default namespace may adopt it, and never steal a name another
        // container in this project explicitly owns. The bare legacy source
        // wins even over a destination created by an earlier Compose version.
        // The authority archives the source after publishing the destination.
        if ctx.project_namespace == "default"
            && !ctx
                .file
                .containers
                .values()
                .any(|other| other.config_name.as_deref() == Some(key))
        {
            ctx.engine.migrate_config(key, &name).await?;
        }
    }
    // Lowest to highest: package defaults, current active value, compose override.
    // NOT_FOUND contributes nothing; transport/service failures still fail boot.
    let fetched = ctx.engine.fetch_config(&name).await?;
    let value = resolve_config_value(shipped, fetched, container.config_override.clone());

    // GET supplies the current active value, not a forced reload from disk.
    // Omitting an override keeps that value, including after a worker restart.
    if let Some(value) = execution_value(value) {
        let value = ctx.engine.last_word(&name, value).await?;
        ctx.engine.set_config(&name, value).await?;
    }
    Ok(ResolvedConfig { name })
}

/// The configuration a running container has, as its id and value. `None` when it has none.
async fn active_config(
    ctx: &LifecycleCtx<'_>,
    key: &str,
) -> Result<Option<(String, serde_yaml::Value)>> {
    let Some(container) = ctx.file.containers.get(key) else {
        return Ok(None);
    };
    let name = container.resolved_config_name(ctx.project_namespace, key)?;
    let value = ctx.engine.fetch_config(&name).await?;
    Ok(value.map(|value| (name, value)))
}

/// Puts back the configuration a running container had, which its replacement was started with
/// another of: the two share one entry, and a worker that applies changes live has seen it. As it
/// was read: a `--config-function` had its word on it then, and may answer for the replacement now.
async fn restore_config(
    ctx: &LifecycleCtx<'_>,
    key: &str,
    configured: Option<(String, serde_yaml::Value)>,
) -> Result<()> {
    let Some((name, value)) = configured else {
        return Ok(());
    };
    let restored = match ctx.engine.fetch_config(&name).await {
        Ok(Some(now)) if now == value => return Ok(()),
        Ok(_) => ctx.engine.set_config(&name, value).await,
        Err(error) => Err(error),
    };
    if let Err(error) = &restored {
        report::daemon_line(
            &format!("{key}: its configuration is the one its replacement got: {error}"),
            true,
        );
    }
    restored
}

/// What to inject as the execution value. A null delivers nothing: the active
/// value is already null (or absent), and an injected null would shadow the
/// stored entry, including the default a worker seeds there at boot. That left
/// a fresh project's `ide` failing `configuration::get` on its second start: the
/// first start had persisted a null under the injected defaults (MOT-5355). A
/// null overlay already in a running engine is only replaced by a save or an
/// engine restart.
fn execution_value(value: Option<serde_yaml::Value>) -> Option<serde_yaml::Value> {
    value.filter(|value| !value.is_null())
}

async fn fire_post_run(ctx: &LifecycleCtx<'_>, spawn_ctx: &SpawnCtx<'_>, container: &Container) {
    if let Some(script) = &container.scripts.post_run {
        ctx.post_runs
            .fire(spawn_ctx, script, ctx.file.stop_timeout)
            .await;
    }
}

/// Anything not known to have exited: a VM its adapter cannot answer for right
/// now is still held, never started a second time.
fn is_running(children: &Children, key: &str) -> bool {
    children
        .get(key)
        .is_some_and(|child| !matches!(child.poll(), Outcome::Exited(_)))
}

/// Containers to act on, in dependency order: the whole graph, or the target
/// plus everything it depends on.
fn plan_targets(file: &ComposeFile, target: Option<&str>) -> Result<Vec<String>> {
    plan_target_set(file, target.as_ref().map(std::slice::from_ref))
}

/// The start order of `targets` and every container they depend on, or of the whole file.
fn plan_target_set(file: &ComposeFile, targets: Option<&[&str]>) -> Result<Vec<String>> {
    let order = file.start_order()?;
    let Some(targets) = targets else {
        return Ok(order);
    };
    let mut closure = std::collections::HashSet::new();
    for target in targets {
        if !file.containers.contains_key(*target) {
            return Err(ComposeError::UnknownContainer {
                container: (*target).to_string(),
            });
        }
        closure.extend(dag::dependency_closure(file, target));
    }
    Ok(order
        .into_iter()
        .filter(|key| closure.contains(key))
        .collect())
}

/// The version each planned worker shows beside its name in the panel.
fn version_labels<'a>(
    file: &ComposeFile,
    keys: impl IntoIterator<Item = &'a str>,
) -> Vec<(String, Option<String>)> {
    keys.into_iter()
        .map(|key| {
            (
                key.to_string(),
                file.containers.get(key).and_then(Container::version_label),
            )
        })
        .collect()
}

pub(crate) fn failed_op(
    operation_id: String,
    target: Option<&str>,
    error: &ComposeError,
) -> OpResult {
    OpResult {
        operation_id,
        status: OpStatus::Failed,
        changed: false,
        containers: vec![ContainerResult {
            container: target.unwrap_or("*").to_string(),
            state: ChildStatus::Failed,
            changed: false,
            error: Some(OpError::from(error)),
        }],
        primary_error: Some(OpError::from(error)),
    }
}

/// Grace used when the daemon itself is going down.
pub const SHUTDOWN_GRACE: Duration = Duration::from_secs(10);

/// How binary package container `key` starts, once `program`, its executable, is installed: as
/// it was published, unless the file says how. `iii call sandbox::start` boots its Linux build in a VM,
/// another `scripts.run` runs on the host (spec 4.2). A container whose build is the Linux one of
/// a VM, with no `scripts.run` written yet, fails with `VM_SCRIPTS_MISSING`: the host never
/// runs that build.
fn binary_start(
    key: &str,
    container: &crate::config::Container,
    program: std::path::PathBuf,
) -> std::result::Result<StartSpec, ComposeError> {
    match container.scripts.run.clone() {
        Some(run) => Ok(StartSpec::Shell(run)),
        None if crate::vm_binary::declares_vm(container) => {
            Err(ComposeError::VmScriptsNotWritten {
                container: key.to_string(),
            })
        }
        None => Ok(StartSpec::Exec {
            program,
            args: Vec::new(),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PROJECT: &str = r#"
namespace: orders
containers:
  web:
    worker: path://./workers/web
    start_after: [api]
  api:
    worker: path://./workers/api
    start_after: [database]
  database:
    worker: path://./workers/database
  lonely:
    worker: path://./workers/lonely
"#;

    fn file() -> ComposeFile {
        ComposeFile::parse(PROJECT, "/srv/app/worker-compose.yaml").expect("fixture should parse")
    }

    /// A binary package starts its `scripts.run` when it has one; one whose build is a VM's and
    /// that has none yet fails, and never runs that build on the host.
    #[test]
    fn a_binary_starts_its_scripts_and_never_runs_a_vm_build_on_the_host() {
        let file = ComposeFile::parse(
            r#"
containers:
  plain:
    worker: package://tool
    version: 1.0.0
  wrapped:
    worker: package://tool
    version: 1.0.0
    scripts:
      run: ./tool --port 3000
  in-vm:
    worker: package://tool
    version: 1.0.0
    runtime:
      base_image: docker.io/library/alpine:3.20
    scripts:
      build: iii call sandbox::build
      run: iii call sandbox::start
  vm-to-write:
    worker: package://tool
    version: 1.0.0
    runtime:
      base_image: docker.io/library/alpine:3.20
"#,
            "/srv/app/worker-compose.yaml",
        )
        .unwrap();
        let program = std::path::PathBuf::from("/cache/tool/tool");
        let start = |key: &str| binary_start(key, &file.containers[key], program.clone());
        assert!(matches!(
            start("plain"),
            Ok(StartSpec::Exec { ref program, ref args })
                if program == std::path::Path::new("/cache/tool/tool") && args.is_empty()
        ));
        assert!(matches!(
            start("wrapped"),
            Ok(StartSpec::Shell(ref run)) if run == "./tool --port 3000"
        ));
        assert!(matches!(
            start("in-vm"),
            Ok(StartSpec::Shell(ref run)) if run == "iii call sandbox::start"
        ));
        let error = start("vm-to-write").unwrap_err();
        assert!(matches!(error, ComposeError::VmScriptsNotWritten { .. }));
        assert_eq!(error.code(), "VM_SCRIPTS_MISSING");
    }

    #[test]
    fn a_bare_up_plans_the_whole_graph_in_dependency_order() {
        let plan = plan_targets(&file(), None).unwrap();
        assert_eq!(plan, vec!["database", "lonely", "api", "web"]);
    }

    #[test]
    fn a_targeted_up_plans_the_target_and_what_it_needs() {
        // `api` needs `database`, but nothing else in the project.
        let plan = plan_targets(&file(), Some("api")).unwrap();
        assert_eq!(plan, vec!["database", "api"]);
    }

    #[test]
    fn a_leaf_target_plans_only_itself() {
        assert_eq!(
            plan_targets(&file(), Some("lonely")).unwrap(),
            vec!["lonely"]
        );
    }

    #[test]
    fn an_unknown_target_is_rejected_before_anything_starts() {
        let err = plan_targets(&file(), Some("ghost")).unwrap_err();
        assert_eq!(err.code(), "UNKNOWN_CONTAINER");
        let err = plan_target_set(&file(), Some(&["lonely", "ghost"])).unwrap_err();
        assert_eq!(err.code(), "UNKNOWN_CONTAINER");
    }

    #[test]
    fn several_targets_plan_once_what_each_needs_in_dependency_order() {
        // `api` needs `database`; `lonely` needs nothing; `web` is not asked for.
        let plan = plan_target_set(&file(), Some(&["lonely", "api"])).unwrap();
        assert_eq!(plan, vec!["database", "lonely", "api"]);
        // A dependency named as a target too is planned once.
        let plan = plan_target_set(&file(), Some(&["api", "database"])).unwrap();
        assert_eq!(plan, vec!["database", "api"]);
    }

    fn yaml(text: &str) -> serde_yaml::Value {
        serde_yaml::from_str(text).expect("fixture should parse")
    }

    #[test]
    fn an_empty_shipped_default_without_other_layers_is_not_injected() {
        assert_eq!(resolve_config_value(Some(yaml("{}")), None, None), None);
    }

    #[test]
    fn a_null_shipped_default_is_not_normalized() {
        assert_eq!(
            resolve_config_value(Some(serde_yaml::Value::Null), None, None),
            Some(serde_yaml::Value::Null)
        );
    }
    #[test]
    fn a_stored_null_over_package_defaults_is_not_injected() {
        // The second start of a fresh project: the first one persisted a null
        // under the injected defaults, and the stored null wins the merge.
        let resolved = resolve_config_value(
            Some(yaml("code: {max_read_bytes: 10}")),
            Some(serde_yaml::Value::Null),
            None,
        );
        assert_eq!(resolved, Some(serde_yaml::Value::Null));
        assert_eq!(execution_value(resolved), None);
    }

    #[test]
    fn a_non_null_override_over_a_stored_null_is_still_injected() {
        let resolved = resolve_config_value(
            Some(yaml("port: 1")),
            Some(serde_yaml::Value::Null),
            Some(yaml("port: 2")),
        );
        assert_eq!(execution_value(resolved), Some(yaml("port: 2")));
    }

    #[test]
    fn an_empty_shipped_default_preserves_the_active_configuration() {
        assert_eq!(
            resolve_config_value(Some(yaml("{}")), Some(yaml("port: 5432")), None),
            Some(yaml("port: 5432"))
        );
    }

    #[test]
    fn an_empty_shipped_default_preserves_the_compose_override() {
        assert_eq!(
            resolve_config_value(Some(yaml("{}")), None, Some(yaml("port: 6432"))),
            Some(yaml("port: 6432"))
        );
    }

    #[test]
    fn a_real_shipped_default_preserves_layer_precedence() {
        assert_eq!(
            resolve_config_value(
                Some(yaml("host: package\nport: 1111\n")),
                Some(yaml("port: 2222\n")),
                Some(yaml("port: 3333\n")),
            ),
            Some(yaml("host: package\nport: 3333\n"))
        );
    }

    #[test]
    fn an_explicit_empty_active_configuration_is_not_normalized() {
        assert_eq!(
            resolve_config_value(Some(yaml("{}")), Some(yaml("{}")), None),
            Some(yaml("{}"))
        );
    }

    #[test]
    fn an_explicit_empty_override_is_not_normalized() {
        assert_eq!(
            resolve_config_value(Some(yaml("{}")), None, Some(yaml("{}"))),
            Some(yaml("{}"))
        );
    }

    #[test]
    fn on_failure_does_not_retry_a_clean_exit_before_ready() {
        let error = ComposeError::ChildExitedBeforeReady {
            container: "api".to_string(),
            code: 0,
            tail: None,
        };

        assert!(!retries_start_failure(RestartPolicy::OnFailure, &error));
    }

    #[test]
    fn always_retries_a_clean_exit_before_ready() {
        let error = ComposeError::ChildExitedBeforeReady {
            container: "api".to_string(),
            code: 0,
            tail: None,
        };

        assert!(retries_start_failure(RestartPolicy::Always, &error));
    }

    #[test]
    fn a_failed_plan_reports_the_code_on_the_operation() {
        let error = ComposeError::UnknownContainer {
            container: "ghost".to_string(),
        };
        let result = failed_op("op-1".to_string(), Some("ghost"), &error);

        assert_eq!(result.status, OpStatus::Failed);
        assert!(!result.changed, "a rejected plan changed nothing");
        assert_eq!(
            result.containers[0].error.as_ref().unwrap().code,
            "UNKNOWN_CONTAINER"
        );
    }

    /// `OpResult` is the JSON `compose::up` returns; the field names are a
    /// contract, so this pins them.
    #[test]
    fn op_result_serializes_with_the_documented_shape() {
        let result = OpResult {
            operation_id: "op-1".to_string(),
            status: OpStatus::Ok,
            changed: true,
            containers: vec![ContainerResult {
                container: "api".to_string(),
                state: ChildStatus::Ready,
                changed: true,
                error: None,
            }],
            primary_error: None,
        };

        let json = serde_json::to_value(&result).unwrap();
        assert_eq!(json["operation_id"], "op-1");
        assert_eq!(json["status"], "ok");
        assert_eq!(json["changed"], true);
        assert_eq!(json["containers"][0]["container"], "api");
        assert_eq!(json["containers"][0]["state"], "ready");
        assert!(
            json["containers"][0].get("error").is_none(),
            "a successful container carries no error key"
        );
        assert!(
            json.get("primary_error").is_none(),
            "the internal primary error must not be serialized"
        )
    }
}

#[cfg(test)]
mod teardown_order_tests {
    use super::*;

    /// Regression: a targeted `down` was reversing an already dependents-first
    /// list, stopping the target before the things that depend on it — the exact
    /// state `down` exists to prevent. Found by the smoke-test project.
    #[test]
    fn a_targeted_down_stops_dependents_before_their_dependency() {
        let file = ComposeFile::parse(
            r#"
namespace: orders
containers:
  web:
    worker: path://./workers/web
    start_after: [api]
  api:
    worker: path://./workers/api
    start_after: [database]
  database:
    worker: path://./workers/database
"#,
            "/srv/app/worker-compose.yaml",
        )
        .unwrap();

        let mut order = dag::transitive_dependents(&file, "api");
        order.push("api".to_string());
        assert_eq!(
            order,
            vec!["web", "api"],
            "web depends on api, so web stops first"
        );

        // And the whole-project teardown is the mirror of the start order.
        let mut full = file.start_order().unwrap();
        full.reverse();
        assert_eq!(full, vec!["web", "api", "database"]);
    }

    /// The case the test above cannot reach. With a depth-1 target, discovery
    /// order and reverse-topological order agree, so a breadth-first walk
    /// passes it while still being the wrong rule. Two levels below the target
    /// is where they diverge: discovery returns `[api, reports, web]` and
    /// stops `api` while `web` is still calling it.
    #[test]
    fn a_two_level_cascade_stops_the_far_dependent_first() {
        let file = ComposeFile::parse(
            r#"
namespace: orders
containers:
  web:
    worker: path://./workers/web
    start_after: [api]
  api:
    worker: path://./workers/api
    start_after: [database]
  reports:
    worker: path://./workers/reports
    start_after: [database]
  database:
    worker: path://./workers/database
"#,
            "/srv/app/worker-compose.yaml",
        )
        .unwrap();

        let mut order = dag::transitive_dependents(&file, "database");
        order.push("database".to_string());

        let at = |key: &str| {
            order
                .iter()
                .position(|candidate| candidate == key)
                .unwrap_or_else(|| panic!("{key} missing from {order:?}"))
        };
        assert!(
            at("web") < at("api"),
            "web depends on api, so web stops first: {order:?}"
        );
        assert!(
            at("api") < at("database") && at("reports") < at("database"),
            "the target stops last: {order:?}"
        );
    }
}

#[cfg(all(test, unix))]
mod findings_package_hook_tests {
    use crate::ComposeFile;
    use std::path::{Path, PathBuf};
    fn compose_path(dir: &Path, text: &str) -> PathBuf {
        let path = dir.join("worker-compose.yaml");
        std::fs::write(&path, text).unwrap();
        path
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

    /// Finding 3: a package's `scripts.run` gets `III_PACKAGE_DIR`; its `post_run`, fired by the stop,
    /// must get it too.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread")]
    async fn f03_post_run_of_a_package_gets_its_package_dir() {
        use sha2::Digest;
        use wiremock::{Mock, ResponseTemplate, matchers};

        use crate::sandbox::tests::{answered, fake_engine_url, not_found};

        let server = wiremock::MockServer::start().await;
        let archive = tar_gz(&[("worker", 0o755, b"#!/bin/sh\nexec sleep 60\n")]);
        let sha256 = hex::encode(sha2::Sha256::digest(&archive));
        Mock::given(matchers::method("POST"))
            .and(matchers::path("/resolve"))
            .and(matchers::body_partial_json(
                serde_json::json!({ "worker": "tool" }),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "graph": [{
                    "name": "tool", "version": "1.0.0", "type": "binary",
                    "binaries": { (crate::registry::host_targets()[0]): {
                        "sha256": sha256, "url": format!("{}/tool", server.uri())
                    }},
                }]
            })))
            .mount(&server)
            .await;
        Mock::given(matchers::method("GET"))
            .and(matchers::path("/tool"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(archive))
            .mount(&server)
            .await;

        let dir = tempfile::tempdir().unwrap();
        let cache = tempfile::tempdir().unwrap();
        let out = dir.path().join("hooks.out");
        let pid = dir.path().join("pid");
        let _cleanup = crate::daemon::findings_lifecycle_tests::ProcessCleanup(vec![pid.clone()]);
        std::fs::write(dir.path().join("hook.env"), "HOOK_VALUE=from-file\n").unwrap();
        std::fs::create_dir(dir.path().join("hook-cwd")).unwrap();
        let path = compose_path(
            dir.path(),
            &format!(
                "startup_timeout: 5s\nstop_timeout: 500ms\ncontainers:\n  tool:\n    worker: package://tool\n    version: 1.0.0\n    env_file: [hook.env]\n    working_dir: ./hook-cwd\n    environment: {{HOOK_VALUE: from-environment}}\n    scripts:\n      run: 'echo \"run      III_PACKAGE_DIR=[$III_PACKAGE_DIR|$III_PACKAGE_NAME|$III_PACKAGE_KIND|$HOOK_VALUE|$PWD]\" >> {out}; echo $$$$ > {pid}; exec sleep 60'\n      post_run: 'echo \"post_run III_PACKAGE_DIR=[$III_PACKAGE_DIR|$III_PACKAGE_NAME|$III_PACKAGE_KIND|$HOOK_VALUE|$PWD]\" >> {out}'\n",
                out = out.display(),
                pid = pid.display(),
            ),
        );
        // Lock and copy the package into the project, as `iii compose build` does.
        crate::state::TEST_PACKAGE_CACHE
            .scope(
                cache.path().to_path_buf(),
                crate::registry::TEST_REGISTRY.scope(server.uri(), crate::build::build(&path)),
            )
            .await
            .unwrap();
        let mut file = ComposeFile::load(&path).unwrap();
        crate::lockfile::attach(&mut file).unwrap();

        let pid_file = pid.clone();
        let (url, _called) = fake_engine_url(move |function, _| match function {
            "engine::workers::list" => {
                let alive = std::fs::read_to_string(&pid_file)
                    .ok()
                    .and_then(|pid| pid.trim().parse::<u32>().ok())
                    .is_some_and(crate::process::is_running);
                let workers: Vec<serde_json::Value> = alive
                    .then(|| serde_json::json!({ "name": "tool", "namespace": "shop" }))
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
        let engine = std::sync::Arc::new(crate::engine::EngineClient::connect(&url, "t", "shop"));
        while !engine.is_connected() {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let project = crate::project::Project::open(
            &format!("repro-f03-{}", uuid::Uuid::new_v4()),
            "shop".into(),
            file,
            engine,
            url,
        )
        .await
        .unwrap();
        let up = crate::state::TEST_PACKAGE_CACHE
            .scope(cache.path().to_path_buf(), project.up(None, "up".into()))
            .await;
        assert_eq!(up.status, crate::lifecycle::OpStatus::Ok, "{up:?}");
        let down = crate::state::TEST_PACKAGE_CACHE
            .scope(
                cache.path().to_path_buf(),
                project.down(None, "down".into()),
            )
            .await;
        assert_eq!(down.status, crate::lifecycle::OpStatus::Ok, "{down:?}");

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let lines = loop {
            let text = std::fs::read_to_string(&out).unwrap_or_default();
            if text.contains("post_run") || std::time::Instant::now() > deadline {
                break text;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        };
        let value = |hook: &str| {
            lines
                .lines()
                .find(|line| line.starts_with(hook))
                .and_then(|line| line.split_once("=["))
                .map(|(_, value)| value.trim_end_matches(']').to_string())
        };
        project.shutdown().await;
        let run = value("run").expect("run never ran");
        // Both directories exist; resolve temp-directory symlinks such as /var on macOS.
        let expected = format!(
            "{}|tool|binary|from-environment|{}",
            dir.path()
                .join(".iii/workers/tool")
                .canonicalize()
                .unwrap()
                .display(),
            dir.path()
                .join("hook-cwd")
                .canonicalize()
                .unwrap()
                .display()
        );
        assert_eq!(run, expected, "{lines}");
        assert_eq!(value("post_run"), Some(run), "hook output:\n{lines}");
    }
}

#[cfg(all(test, unix))]
mod start_first_tests {
    use crate::ComposeFile;
    use crate::sandbox::tests::{answered, fake_engine_url, not_found};
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    };

    /// What the fake engine does wrong.
    #[derive(Default)]
    struct Faults {
        /// Fails the next read of a configuration.
        unreadable: AtomicBool,
        /// `api` has a configuration.
        configured: AtomicBool,
        /// The answer to `complete`, which also makes the next read fail when `unreadable_after`.
        complete: Mutex<Option<serde_json::Value>>,
        unreadable_after: AtomicBool,
        /// Holds that answer back while set; `asked` once it does.
        slow: AtomicBool,
        asked: AtomicBool,
        /// The first process does not get its name back.
        refuses_first: AtomicBool,
        /// The answer to `cancel`.
        cancel: Mutex<Option<serde_json::Value>>,
    }

    fn failure(code: &str) -> serde_json::Value {
        serde_json::json!({ "error": { "code": code, "message": "no" } })
    }

    /// A `start-first` worker `api`, up on a fake engine.
    struct Running {
        dir: tempfile::TempDir,
        project: Arc<crate::project::Project>,
        engine: Arc<Faults>,
        _cleanup: crate::daemon::findings_lifecycle_tests::ProcessCleanup,
    }

    impl Running {
        /// `scripts` are more lines of its `scripts`.
        async fn up(scripts: &str) -> Self {
            let dir = tempfile::tempdir().unwrap();
            std::fs::create_dir_all(dir.path().join("workers/api")).unwrap();
            std::fs::write(
                dir.path().join("workers/api/iii.worker.yaml"),
                "name: api\n",
            )
            .unwrap();
            std::fs::write(dir.path().join("workers/api/buildable"), "").unwrap();
            let path = dir.path().join("worker-compose.yaml");
            let starts = dir.path().join("starts");
            std::fs::write(
                &path,
                format!(
                    "startup_timeout: 3s\nstop_timeout: 500ms\ncontainers:\n  api:\n    worker: path://./workers/api\n    restart:\n      condition: on-failure\n      order: start-first\n    scripts:\n      run: 'echo $$$$ >> {}; exec sleep 60'\n{scripts}",
                    starts.display()
                ),
            )
            .unwrap();
            let cleanup =
                crate::daemon::findings_lifecycle_tests::ProcessCleanup(vec![starts.clone()]);
            let file = ComposeFile::load(&path).unwrap();

            let faults = Arc::new(Faults::default());
            let wrong = faults.clone();
            let replacing = starts.clone();
            let (url, _called) = fake_engine_url(move |function, data| match function {
                "engine::workers::list" => {
                    let alive = std::fs::read_to_string(&starts).ok().is_some_and(|pids| {
                        let refused = usize::from(wrong.refuses_first.load(Ordering::SeqCst));
                        let pids = pids.lines().skip(refused);
                        let mut pids = pids.filter_map(|pid| pid.parse::<u32>().ok());
                        pids.any(crate::process::is_running)
                    });
                    let workers: Vec<serde_json::Value> = alive
                        .then(|| serde_json::json!({ "name": "api", "namespace": "shop" }))
                        .into_iter()
                        .collect();
                    answered(serde_json::json!({ "workers": workers }))
                }
                "engine::functions::list" => answered(serde_json::json!({ "functions": [] })),
                "engine::workers::handover" => {
                    let fault = match data["action"].as_str() {
                        Some("complete") => {
                            // The wait must not keep the runtime's timers from the test.
                            tokio::task::block_in_place(|| {
                                let wait =
                                    || std::thread::sleep(std::time::Duration::from_millis(5));
                                // A replacement that registered has run: its script's line is
                                // there.
                                let ran =
                                    || std::fs::read_to_string(&replacing).unwrap_or_default();
                                while ran().lines().count() < 2 {
                                    wait();
                                }
                                wrong.asked.store(true, Ordering::SeqCst);
                                while wrong.slow.load(Ordering::SeqCst) {
                                    wait();
                                }
                            });
                            if wrong.unreadable_after.load(Ordering::SeqCst) {
                                wrong.unreadable.store(true, Ordering::SeqCst);
                            }
                            wrong.complete.lock().unwrap().clone()
                        }
                        Some("cancel") => wrong.cancel.lock().unwrap().clone(),
                        _ => None,
                    };
                    fault.unwrap_or_else(|| answered(serde_json::json!({ "handover_id": "one" })))
                }
                "configuration::get" if wrong.unreadable.swap(false, Ordering::SeqCst) => {
                    failure("TIMEOUT")
                }
                "configuration::get" if wrong.configured.load(Ordering::SeqCst) => {
                    answered(serde_json::json!({ "value": { "mode": "old" } }))
                }
                "configuration::get" => failure("NOT_FOUND"),
                "configuration::set" => answered(serde_json::json!({})),
                "configuration::migration-capabilities" => {
                    answered(serde_json::json!({ "source_priority_archive_revision": 1 }))
                }
                "configuration::migrate" => answered(serde_json::json!({ "action": "missing" })),
                _ => not_found(),
            })
            .await;
            let engine = Arc::new(crate::engine::EngineClient::connect(&url, "t", "shop"));
            while !engine.is_connected() {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            let project = crate::project::Project::open(
                &format!("start-first-{}", uuid::Uuid::new_v4()),
                "shop".into(),
                file,
                engine,
                url,
            )
            .await
            .unwrap();
            let up = project.up(None, "up".into()).await;
            assert_eq!(up.status, crate::lifecycle::OpStatus::Ok, "{up:?}");
            Self {
                dir,
                project,
                engine: faults,
                _cleanup: cleanup,
            }
        }

        /// Restarts `api`, and answers the result and how many processes it has had.
        async fn restart(self) -> (crate::lifecycle::OpResult, usize) {
            let restart = self.project.restart_one("api", "restart".into()).await;
            self.project.shutdown().await;
            let started = std::fs::read_to_string(self.dir.path().join("starts")).unwrap();
            (restart, started.lines().count())
        }

        /// Restarts `api`, which fails before a replacement runs, and answers why.
        async fn failed_restart(self) -> crate::lifecycle::OpError {
            let (restart, started) = self.restart().await;
            let error = restart
                .primary_error
                .clone()
                .unwrap_or_else(|| panic!("{restart:?}"));
            assert!(
                error.message.ends_with("api keeps running as it was"),
                "{error:?}"
            );
            assert_eq!(started, 1, "no replacement started");
            error
        }
    }

    /// A configuration that cannot be read is not one that is not there: nothing could be put
    /// back, so no replacement starts, even if the next read would work.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_replacement_does_not_start_when_the_configuration_cannot_be_read() {
        let api = Running::up("").await;
        api.engine.unreadable.store(true, Ordering::SeqCst);
        assert_eq!(api.failed_restart().await.code, "CONFIG_FETCH_FAILED");
    }

    /// A take-over that cannot read the running copy's configuration starts nothing.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_take_over_does_not_start_when_a_configuration_cannot_be_read() {
        let api = Running::up("").await;
        let down = api.project.down(None, "down".into()).await;
        assert_eq!(down.status, crate::lifecycle::OpStatus::Ok, "{down:?}");
        std::fs::remove_file(api.dir.path().join("starts")).unwrap();
        api.engine.unreadable.store(true, Ordering::SeqCst);
        let shutdown = crate::shutdown::ShutdownController::default();
        let up = api
            .project
            .take_over_until_shutdown("take".into(), shutdown.signal(), &Default::default())
            .await
            .expect("it is not interrupted");
        let error = up.primary_error.clone().unwrap_or_else(|| panic!("{up:?}"));
        api.project.shutdown().await;
        assert_eq!(error.code, "CONFIG_FETCH_FAILED", "{error:?}");
        assert!(!api.dir.path().join("starts").exists(), "nothing started");
    }

    /// A name the engine lost while the others moved, whose worker then does not start again, is
    /// a failed container as any other left behind.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_worker_that_cannot_be_started_again_after_a_take_over_is_reported_failed() {
        let dir = tempfile::tempdir().unwrap();
        for key in ["a", "b"] {
            std::fs::create_dir_all(dir.path().join("workers").join(key)).unwrap();
            std::fs::write(
                dir.path().join(format!("workers/{key}/iii.worker.yaml")),
                format!("name: {key}\n"),
            )
            .unwrap();
        }
        let path = dir.path().join("worker-compose.yaml");
        let started = dir.path().join("started");
        // `a` runs once: started again, it exits.
        std::fs::write(
            &path,
            format!(
                "startup_timeout: 3s\nstop_timeout: 500ms\ncontainers:\n  a:\n    worker: path://./workers/a\n    scripts:\n      run: 'test ! -e {once} && touch {once} && exec sleep 60'\n  b:\n    worker: path://./workers/b\n    start_after: [a]\n    scripts:\n      run: 'exec sleep 60'\n",
                once = started.display()
            ),
        )
        .unwrap();
        let file = ComposeFile::load(&path).unwrap();

        // `a` moves; `b`'s handover is forgotten, and by then nobody holds `a`.
        let forgotten = Arc::new(AtomicBool::new(false));
        let lost = forgotten.clone();
        let completed = std::sync::atomic::AtomicUsize::new(0);
        let (url, _called) = fake_engine_url(move |function, data| match function {
            "engine::workers::list" => {
                let names: &[&str] = match lost.load(Ordering::SeqCst) {
                    true => &["b"],
                    false => &["a", "b"],
                };
                let workers: Vec<_> = names
                    .iter()
                    .map(|name| serde_json::json!({ "name": name, "namespace": "shop" }))
                    .collect();
                answered(serde_json::json!({ "workers": workers }))
            }
            "engine::functions::list" => answered(serde_json::json!({ "functions": [] })),
            "engine::workers::handover" => match data["action"].as_str() {
                Some("complete") if completed.fetch_add(1, Ordering::SeqCst) == 1 => {
                    lost.store(true, Ordering::SeqCst);
                    failure("HANDOVER_NOT_FOUND")
                }
                Some("cancel") => failure("HANDOVER_NOT_FOUND"),
                _ => answered(serde_json::json!({ "handover_id": "one" })),
            },
            "compose::list" => answered(serde_json::json!({ "projects": [] })),
            "configuration::get" => failure("NOT_FOUND"),
            "configuration::set" => answered(serde_json::json!({})),
            "configuration::migration-capabilities" => {
                answered(serde_json::json!({ "source_priority_archive_revision": 1 }))
            }
            "configuration::migrate" => answered(serde_json::json!({ "action": "missing" })),
            _ => not_found(),
        })
        .await;
        let engine = Arc::new(crate::engine::EngineClient::connect(&url, "t", "shop"));
        while !engine.is_connected() {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        // As the take-over of the daemon's name does.
        engine.mark_handover();
        let project = crate::project::Project::open(
            &format!("take-over-again-{}", uuid::Uuid::new_v4()),
            "shop".into(),
            file,
            engine,
            url,
        )
        .await
        .unwrap();
        let shutdown = crate::shutdown::ShutdownController::default();
        let up = project
            .take_over_until_shutdown("take".into(), shutdown.signal(), &Default::default())
            .await
            .expect("it is not interrupted");
        project.shutdown().await;
        let a = up.containers.iter().find(|result| result.container == "a");
        let a = a.expect("a has a result");
        assert_eq!(a.state, crate::state::ChildStatus::Failed, "{up:?}");
        assert!(a.error.is_some(), "{up:?}");
    }

    /// With nothing started, a handover that cannot be given up is no reason to stop the worker.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_worker_is_not_stopped_when_nothing_was_started_beside_it() {
        let api = Running::up("").await;
        api.engine.unreadable.store(true, Ordering::SeqCst);
        *api.engine.cancel.lock().unwrap() = Some(failure("TIMEOUT"));
        assert_eq!(api.failed_restart().await.code, "CONFIG_FETCH_FAILED");
    }

    /// The engine moved the name and its answer was lost: the replacement is the worker.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_replacement_that_took_over_unanswered_is_kept() {
        let api = Running::up("").await;
        *api.engine.complete.lock().unwrap() = Some(failure("TIMEOUT"));
        *api.engine.cancel.lock().unwrap() =
            Some(answered(serde_json::json!({ "status": "completed" })));
        let (restart, started) = api.restart().await;
        assert_eq!(
            restart.status,
            crate::lifecycle::OpStatus::Ok,
            "{restart:?}"
        );
        assert_eq!(started, 2, "the replacement, not one more after it");
    }

    /// What the new process did not register, and so nobody serves, is named.
    #[tokio::test(flavor = "multi_thread")]
    async fn functions_a_replacement_left_out_are_said() {
        let api = Running::up("").await;
        *api.engine.complete.lock().unwrap() = Some(answered(serde_json::json!({
            "status": "completed",
            "unfinished_calls": 0,
            "functions_left_out": ["api::late", "api::old"],
        })));
        let ((restart, _), lines) = crate::report::capture_daemon_lines(api.restart()).await;
        assert_eq!(restart.status, crate::lifecycle::OpStatus::Ok);
        assert!(
            lines.iter().any(|line| line.starts_with("api: ")
                && line.contains("without registering api::late, api::old")),
            "{lines:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_configuration_that_cannot_be_put_back_is_said() {
        let api = Running::up("").await;
        api.engine.configured.store(true, Ordering::SeqCst);
        api.engine.unreadable_after.store(true, Ordering::SeqCst);
        *api.engine.complete.lock().unwrap() = Some(failure("HANDOVER_TIMEOUT"));
        let (restart, _) = api.restart().await;
        let error = restart.primary_error.expect("it failed");
        assert!(
            error
                .message
                .contains("with the configuration its replacement got"),
            "{error:?}"
        );
    }

    /// A replacement whose first build fails says why, as a start that stops first does.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_replacement_whose_build_fails_keeps_the_cause() {
        let api = Running::up("      build: test -f buildable\n").await;
        // No record of a build: it is its first one again, and this time it fails.
        let path = api.dir.path().join("worker-compose.yaml");
        std::fs::remove_dir_all(crate::build_step::build_dir(&path, "api")).unwrap();
        std::fs::remove_file(api.dir.path().join("workers/api/buildable")).unwrap();
        let error = api.failed_restart().await;
        assert_eq!(error.code, "BUILD_FAILED", "{error:?}");
        assert_eq!(error.cause.expect("the build's own error").code, "EXIT_1");
    }

    /// No process was started beside the worker, so nothing can have taken its name: it stays,
    /// also when the engine forgot the handover or does not answer.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_failed_build_never_stops_the_running_worker() {
        for code in ["HANDOVER_NOT_FOUND", "TIMEOUT"] {
            let api = Running::up("      build: test -f buildable\n").await;
            let path = api.dir.path().join("worker-compose.yaml");
            std::fs::remove_dir_all(crate::build_step::build_dir(&path, "api")).unwrap();
            std::fs::remove_file(api.dir.path().join("workers/api/buildable")).unwrap();
            *api.engine.cancel.lock().unwrap() = Some(failure(code));
            assert_eq!(api.failed_restart().await.code, "BUILD_FAILED", "{code}");
        }
    }

    /// A restart asked for by itself changes nothing that an update has to finish later.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_failed_restart_is_not_an_unfinished_update() {
        let api = Running::up("").await;
        *api.engine.complete.lock().unwrap() = Some(failure("HANDOVER_TIMEOUT"));
        let restart = api.project.restart_one("api", "restart".into()).await;
        let file = ComposeFile::load(api.dir.path().join("worker-compose.yaml")).unwrap();
        let pending = api.project.pending_rebuilds(&file).await;
        let status = api.project.status().await.unwrap();
        api.project.shutdown().await;
        assert_eq!(restart.status, crate::lifecycle::OpStatus::Failed);
        assert!(pending.is_empty(), "{pending:?}");
        assert!(status[0].last_error.is_some(), "the failure is shown");
    }

    /// The engine no longer had the handover open, so it moved nothing: the worker stays.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_handover_that_was_no_longer_open_never_stops_the_running_worker() {
        let api = Running::up("").await;
        *api.engine.complete.lock().unwrap() = Some(failure("HANDOVER_NOT_FOUND"));
        *api.engine.cancel.lock().unwrap() = Some(failure("HANDOVER_NOT_FOUND"));
        let (restart, _) = api.restart().await;
        let error = restart.primary_error.expect("the restart failed");
        assert_eq!(error.code, "HANDOVER_NOT_OPEN", "{error:?}");
        assert!(
            error.message.ends_with("api keeps running as it was"),
            "{error:?}"
        );
    }

    /// The engine restarted and gave the free name to the replacement, so it refuses it to the
    /// running worker: that one is started again.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_worker_refused_its_name_after_an_engine_restart_is_started_again() {
        let api = Running::up("").await;
        *api.engine.complete.lock().unwrap() = Some(failure("HANDOVER_NOT_FOUND"));
        *api.engine.cancel.lock().unwrap() = Some(failure("HANDOVER_NOT_FOUND"));
        api.engine.refuses_first.store(true, Ordering::SeqCst);
        let (restart, started) = api.restart().await;
        assert_eq!(
            restart.status,
            crate::lifecycle::OpStatus::Ok,
            "{restart:?}"
        );
        assert_eq!(started, 3, "the replacement, and the worker again");
    }

    /// An update cancelled before it got to a worker leaves that one for the next.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_update_cancelled_before_it_got_to_a_worker_is_still_pending() {
        let api = Running::up("").await;
        let operations = crate::operation::OperationManager::new(api.project.engine().client());
        let operation = operations.create_with_id("add".into(), 1).await.unwrap();
        operation.cancel();
        let path = api.dir.path().join("worker-compose.yaml");
        let text = std::fs::read_to_string(&path).unwrap();
        std::fs::write(&path, text.replace("sleep 60", "sleep 61")).unwrap();
        let file = ComposeFile::load(&path).unwrap();
        let (_, _, interrupted) = api
            .project
            .reconcile_file(file.clone(), &["api".into()], "add".into())
            .await;
        let pending = api.project.pending_rebuilds(&file).await;
        api.project.shutdown().await;
        assert!(interrupted);
        assert_eq!(pending, ["api"]);
    }

    /// The part of a start that applies an edit, interrupted before the replacement took over: the
    /// next add or update finishes it.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_interrupted_update_is_still_pending() {
        let api = Running::up("").await;
        api.engine.slow.store(true, Ordering::SeqCst);
        let controller = crate::shutdown::ShutdownController::default();
        let restart = tokio::spawn({
            let (project, signal) = (api.project.clone(), controller.signal());
            async move {
                project
                    .restart_one_until_shutdown("api", "update".into(), signal)
                    .await
            }
        });
        while !api.engine.asked.load(Ordering::SeqCst) {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        controller.cancel();
        // The fake answers one call at a time: the interrupted restart gets to give up first.
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        api.engine.slow.store(false, Ordering::SeqCst);
        restart.await.unwrap();
        let file = ComposeFile::load(api.dir.path().join("worker-compose.yaml")).unwrap();
        let pending = api.project.pending_rebuilds(&file).await;
        api.project.shutdown().await;
        assert_eq!(pending, ["api"]);
    }
}
