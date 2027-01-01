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
    /// The error, and iii fx: the run of a sealed start that became ready, then failed.
    Failed(ComposeError, Option<iii_sandbox_contract::SealRun>),
    /// iii fx: with the run of a sealed start that became ready before the interruption.
    Interrupted(Option<iii_sandbox_contract::SealRun>),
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

/// One supervised container: a local process group (a VM container's is the
/// `iii call sandbox::start` that boots its VM, spec 7.6), or a sealed run that the daemon
/// drives itself (iii fx, `fx.sealed`).
pub enum Child {
    Process(Supervised),
    Sealed(crate::fx::seal::run::SealedRun),
}

impl From<Supervised> for Child {
    fn from(process: Supervised) -> Self {
        Self::Process(process)
    }
}

impl Child {
    pub fn poll(&self) -> crate::process::Outcome {
        match self {
            Self::Process(process) => process.poll(),
            Self::Sealed(run) => run.poll(),
        }
    }

    /// Stops it; a sealed run is revoked first, as stopped.
    pub async fn stop(&self, grace: Duration) {
        self.stop_for(iii_sandbox_contract::SealRevokeReason::Stop, grace)
            .await;
    }

    /// [`Self::stop`] with the reason a sealed run is revoked for.
    pub async fn stop_for(&self, reason: iii_sandbox_contract::SealRevokeReason, grace: Duration) {
        match self {
            Self::Process(process) => {
                process.stop(grace).await;
            }
            Self::Sealed(run) => run.stop(reason, grace).await,
        }
    }

    /// Whether a previous daemon spawned it. A sealed run is never adopted.
    pub fn is_adopted(&self) -> bool {
        matches!(self, Self::Process(process) if process.is_adopted())
    }

    /// The boundary of a sealed run; `None` for a process.
    pub fn boundary(&self) -> Option<iii_sandbox_contract::SealBoundary> {
        match self {
            Self::Process(_) => None,
            Self::Sealed(run) => run.sealed_boundary(),
        }
    }

    /// Why a sealed run in a jail is not in a VM; `None` for a process and a run in a VM.
    pub fn vm_unavailable(&self) -> Option<String> {
        match self {
            Self::Process(_) => None,
            Self::Sealed(run) => run.vm_unavailable(),
        }
    }

    /// The places that the seal of a sealed run leaves out; none for a process.
    pub fn seal_left_out(&self) -> Vec<crate::fx::seal::LeftOut> {
        match self {
            Self::Process(_) => Vec::new(),
            Self::Sealed(run) => run.left_out(),
        }
    }

    /// How many more places it leaves out than [`Self::seal_left_out`] has.
    pub fn seal_left_out_more(&self) -> usize {
        match self {
            Self::Process(_) => 0,
            Self::Sealed(run) => run.left_out_more(),
        }
    }

    /// Why a sealed run ended on its own, or did not stop; `None` for a process.
    pub fn seal_failure(&self) -> Option<crate::fx::seal::checks::Refusal> {
        match self {
            Self::Process(_) => None,
            Self::Sealed(run) => run.failure(),
        }
    }

    /// iii fx: [`Self::seal_failure`] when the adapter did not confirm the stop of the sealed run.
    pub fn unconfirmed_stop(&self) -> Option<crate::fx::seal::checks::Refusal> {
        self.seal_failure()
            .filter(|failure| failure.code == crate::fx::seal::checks::STOP_UNCONFIRMED)
    }

    /// What tells this child from another one under the same key.
    pub fn identity(&self) -> ChildIdentity {
        match self {
            Self::Process(process) => ChildIdentity::Process(process.pid, process.birth.clone()),
            Self::Sealed(run) => ChildIdentity::Sealed(run.run().clone()),
        }
    }
}

/// [`Child::identity`]: a process by its pid and birth, a sealed run by its boot and seal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChildIdentity {
    Process(u32, crate::process::BirthIdentity),
    Sealed(iii_sandbox_contract::SealRun),
}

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
    let skip = std::collections::BTreeSet::new();
    report::in_project_scope(
        &ctx.file.path,
        up_scoped(
            ctx,
            children,
            records,
            targets,
            &skip,
            operation_id,
            shutdown,
        ),
    )
    .await
}

/// [`up_targets_until_shutdown`] of `targets` (or of the whole graph) without the containers of
/// `skip`: nor is one of `skip` started because a target depends on it. Its dependents start as
/// after a dependency that failed.
pub(crate) async fn up_skipping_until_shutdown(
    ctx: &LifecycleCtx<'_>,
    children: &mut Children,
    records: &mut BTreeMap<String, ChildRecord>,
    targets: Option<&[&str]>,
    skip: &std::collections::BTreeSet<String>,
    operation_id: String,
    shutdown: crate::shutdown::ShutdownSignal,
) -> Option<OpResult> {
    report::in_project_scope(
        &ctx.file.path,
        up_scoped(
            ctx,
            children,
            records,
            targets,
            skip,
            operation_id,
            Some(shutdown.or(ctx.shutdown.signal())),
        ),
    )
    .await
}

async fn up_scoped(
    ctx: &LifecycleCtx<'_>,
    children: &mut Children,
    records: &mut BTreeMap<String, ChildRecord>,
    targets: Option<&[&str]>,
    skip: &std::collections::BTreeSet<String>,
    operation_id: String,
    shutdown: Option<crate::shutdown::ShutdownSignal>,
) -> Option<OpResult> {
    let began = Instant::now();
    let order = match plan_target_set(ctx.file, targets) {
        Ok(order) => order
            .into_iter()
            .filter(|key| !skip.contains(key))
            .collect::<Vec<_>>(),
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
        // iii fx: an earlier sealed stop the adapter did not confirm is settled first.
        let unresolved: BTreeMap<String, Option<crate::state::VmRecord>> = starting
            .iter()
            .filter_map(|key| {
                let record = records.get(key);
                holds_unconfirmed_stop(record).then(|| {
                    (
                        key.clone(),
                        record.and_then(|record| record.sealed_run.clone()),
                    )
                })
            })
            .collect();
        let mut outdated = starting.clone();
        outdated.retain(|key| started_otherwise(ctx, key, records));
        let mut outcomes = futures::stream::iter(starting.into_iter().map(|key| {
            let shutdown = shutdown.clone();
            let start_operation_id = operation_id.clone();
            let unresolved = unresolved.get(&key).cloned();
            let outdated = outdated.contains(&key);
            async move {
                let began = Instant::now();
                // An undelivered final page does not hold the start: the daemon log names it.
                if let Some(boot) = unresolved
                    && let Stop::Unconfirmed(failure) =
                        settle_unconfirmed_stop(ctx, &key, boot.as_ref()).await
                {
                    let error = sealed_refusal(&key, failure);
                    return (
                        key,
                        began.elapsed(),
                        StartAttempt::Failed(error, None),
                        true,
                        None,
                    );
                }
                if outdated
                    && !matches!(
                        crate::sandbox::stop_own_vm(ctx, &key).await,
                        crate::sandbox::VmStop::None
                    )
                    && let Err(error) = await_name_release(ctx, &key).await
                {
                    let failed = StartAttempt::Failed(error, None);
                    return (key, began.elapsed(), failed, false, None);
                }
                let (outcome, handover) = if ctx.take_over.is_some() {
                    start_beside(ctx, &key, shutdown, &start_operation_id).await
                } else {
                    let operation = Some(start_operation_id.as_str());
                    let outcome =
                        start_one_with_retries(ctx, &key, shutdown, operation, Beside::None);
                    (outcome.await, None)
                };
                (key, began.elapsed(), outcome, false, handover)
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
            let Some((key, took, outcome, held, handover)) = next else {
                break;
            };
            let key = &key;
            let beside = handover.is_some();
            if let Some(handover) = handover {
                if matches!(outcome, StartAttempt::Failed(..)) {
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
                StartAttempt::Failed(error, run) => {
                    report::failed(
                        key,
                        error.code(),
                        &strip_container_prefix(&error.to_string(), key),
                    );
                    if held {
                        record_unconfirmed(records, key, &error);
                    } else {
                        record_start_failure(ctx, records, key, &error);
                    }
                    record_failed_run(records, key, run);
                    results.push(ContainerResult {
                        container: key.clone(),
                        state: ChildStatus::Failed,
                        changed: false,
                        error: Some(OpError::from(&error)),
                    });
                    if let Some(operation) = crate::operation::active(&operation_id) {
                        operation.emit(Some(key), "failed", error.to_string()).await;
                    }
                    if fails_operation(ctx.file, key, &error) {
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
                StartAttempt::Interrupted(run) => {
                    record_failed_run(records, key, run);
                    interrupted = true;
                }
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

    // The running copy, as it is once this one's workers have started.
    let mut peer = PeerCopy::default();
    if ctx.take_over.is_some() {
        // On the heap: this function's own state is near what a test thread's stack holds.
        let verdict = Box::pin(before_moving(
            ctx,
            children,
            records,
            &started,
            &mut take_over,
            &mut results,
            &mut peer,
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
        let (results, retire) = (&mut results, Retire::new(ctx, peer));
        // On the heap too.
        let moves = complete_take_over(ctx, children, records, &order, &take_over, results, retire);
        Box::pin(moves).await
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
    peer: &mut PeerCopy,
    not_required_failures: &mut Vec<String>,
    shutdown: Option<crate::shutdown::ShutdownSignal>,
    operation_id: &str,
) -> Option<Option<(String, ComposeError)>> {
    let mut not_ready = Vec::new();
    let conflicts = conflicts(ctx, children, started, take_over, peer, &mut not_ready);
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
/// `required` worker of the new copy, held or not, that is no longer alive and ready. iii fx: or
/// any worker whose running one got other limits since the start looked at them.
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
        let allowed_effects = effect_set_names(ctx.file, key);
        let ready = match take_over.held.get(key) {
            Some(handover) => ctx
                .engine
                .handover_ready(&handover.id, key, child, wait, logs, &allowed_effects)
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
    for key in started
        .iter()
        .filter(|key| take_over.held.contains_key(*key))
    {
        if let Err(error) = check_same_fx(ctx, key).await {
            return Some((key.clone(), error));
        }
    }
    None
}

/// iii fx: refuses to take over a worker that runs with other limits than the file gives it.
async fn check_same_fx(ctx: &LifecycleCtx<'_>, key: &str) -> Result<()> {
    let Some(container) = ctx.file.containers.get(key) else {
        return Ok(());
    };
    if has_other_fx(ctx, container, key).await? {
        return Err(ComposeError::TakeOverFxChanged {
            container: key.to_string(),
        });
    }
    Ok(())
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
    peer: &mut PeerCopy,
    not_ready: &mut Vec<(String, ComposeError)>,
) -> Option<(String, ComposeError)> {
    // Nothing to take over, nothing to compare with.
    if !ctx.engine.holds_handover() {
        return None;
    }
    let peers = match peers(ctx, started, take_over).await {
        Ok(peers) => {
            *peer = peers;
            &peer.containers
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
                let allowed_effects = effect_set_names(ctx.file, key);
                let ready = ctx.engine.handover_ready(
                    &handover.id,
                    key,
                    child,
                    ctx.file.stop_timeout,
                    ctx.logs.dir(),
                    &allowed_effects,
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

/// [`is_required`] for a failure with `error`. iii fx: an unconfirmed sealed stop, or a sealed
/// start the adapter did not answer, fails the operation for any container, as the run may
/// still hold its grants.
fn fails_operation(file: &ComposeFile, key: &str, error: &ComposeError) -> bool {
    is_required(file, key) || leaves_a_boot(&OpError::from(error))
}

/// Drops a leading `container '<name>': ` from a message that is already being
/// printed under that container's name.
fn strip_container_prefix(message: &str, container: &str) -> String {
    let prefix = format!("container '{container}': ");
    message.strip_prefix(&prefix).unwrap_or(message).to_string()
}

/// iii fx: records the unconfirmed sealed stop `error` of container `key`. The record keeps the
/// boot of the run, which a later check that the run ended asks about.
fn record_unconfirmed(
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
            sealed_run: None,
            last_sealed_run: None,
            ceiling: None,
            started: None,
            update_pending: false,
        });
    record.status = ChildStatus::Failed;
    record.last_error = Some(error.to_string());
}

/// The record of `child`, ready or not. iii fx: a sealed run's holds its exact boot at the
/// project's adapter.
pub(crate) fn record_of(ctx: &LifecycleCtx<'_>, child: &Child, status: ChildStatus) -> ChildRecord {
    let mut record = ChildRecord::from_child(child, status);
    if let Child::Sealed(run) = child {
        record.sealed_run = Some(crate::state::VmRecord {
            adapter: crate::sandbox::adapter_name(ctx.file).to_string(),
            namespace: ctx.project_namespace.to_string(),
            vm_id: run.run().vm_id.clone(),
            instance: run.run().instance.get(),
        });
    }
    record
}

/// Whether container `key` last started from another declaration than the file has now, or (iii fx)
/// with another trust. Its VM keeps both, so no start reattaches to it.
fn started_otherwise(
    ctx: &LifecycleCtx<'_>,
    key: &str,
    records: &BTreeMap<String, ChildRecord>,
) -> bool {
    let (Some(record), Some(container)) = (records.get(key), ctx.file.containers.get(key)) else {
        return false;
    };
    let started = record.started.as_deref();
    crate::fx::trust::is_outdated(ctx.file, key, record)
        || started.is_some_and(|started| !crate::project::edit::same(started, container))
}

/// The record of a supervisor attempt that failed: the supervisor retries, or marks the
/// container Failed only after its dependents are down. iii fx: a sealed stop the attempt did
/// not confirm, or a boot of it that may still run, is a hold at once, so a shutdown that skips
/// that cascade keeps it.
fn record_supervised_failure(
    records: &mut BTreeMap<String, ChildRecord>,
    key: &str,
    error: &ComposeError,
) {
    if leaves_a_boot(&OpError::from(error)) {
        record_unconfirmed(records, key, error);
    } else if let Some(record) = records.get_mut(key) {
        record.last_error = Some(error.to_string());
    }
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
            sealed_run: None,
            last_sealed_run: None,
            ceiling: None,
            started: None,
            update_pending: false,
        });
    record.status = ChildStatus::Failed;
    record.last_error = Some(error.to_string());
    // A 0.26 VM this start stopped is forgotten; one it could not stop is asked again next time.
    record.vm = ctx.legacy_vm(key);
    // iii fx: the boot of an earlier run does not stand for this start.
    record.sealed_run = None;
}

/// iii fx: the record of a failed or interrupted start whose sealed run became ready names that
/// run, for `compose::status`: its refusals can still be read. A start with no such run leaves the
/// record's run; a worker with no record yet gets none.
fn record_failed_run(
    records: &mut BTreeMap<String, ChildRecord>,
    key: &str,
    run: Option<iii_sandbox_contract::SealRun>,
) {
    if let (Some(run), Some(record)) = (run, records.get_mut(key)) {
        record.last_sealed_run = Some(run);
    }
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
    // Boxed: the stop and the start of one container make a deep future, and every caller of a
    // restart (an edit, an update, the supervisor) would hold it in its own frame.
    let mut paused = None;
    let result = report::in_project_scope(
        &ctx.file.path,
        Box::pin(restart_one_scoped(
            ctx,
            children,
            records,
            key,
            operation_id,
            shutdown,
            retry,
            cancel_replacement,
            &mut paused,
        )),
    )
    .await;
    // Whatever became of it: nobody waits for a worker that does not come.
    if let Some(pause) = paused {
        ctx.engine.cancel_handover(&pause).await;
    }
    result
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
    paused: &mut Option<String>,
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
        && let Some(handover) = open_handover(ctx, children, records, key).await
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
    *paused = pause_for_restart(ctx, children, key).await;
    // iii fx: a sealed run is revoked as reconfigured, then stopped, and its final page sent,
    // before the start below arms its new seal.
    let stop = stop_one_for(
        ctx,
        children,
        records,
        key,
        iii_sandbox_contract::SealRevokeReason::Reconfigure,
    )
    .await;
    let stopped = !matches!(stop, Stop::Absent);
    // iii fx: a sealed run whose stop the adapter did not confirm, now or before, may still run:
    // it stays failed, and the new one never starts.
    let unresolved = match stop {
        Stop::Unconfirmed(failure) => Some(sealed_refusal(key, failure)),
        // An undelivered final page does not hold the start: the daemon log names it. A
        // supervised retry does not settle: its preflight waits for the boot, and is retried.
        Stop::Absent if retry.is_none() && holds_unconfirmed_stop(records.get(key)) => {
            let boot = records
                .get(key)
                .and_then(|record| record.sealed_run.clone());
            match settle_unconfirmed_stop(ctx, key, boot.as_ref()).await {
                Stop::Unconfirmed(failure) => Some(sealed_refusal(key, failure)),
                Stop::Absent | Stop::Stopped | Stop::Failed(_) => None,
            }
        }
        Stop::Absent | Stop::Stopped | Stop::Failed(_) => None,
    };
    let held = unresolved.is_some();
    let mut earlier = match retry {
        Some(_) => EarlierBoot::of(records.get(key)),
        None => EarlierBoot::Settled,
    };
    let (outcome, took) = if let Some(error) = unresolved {
        (StartAttempt::Failed(error, None), Duration::ZERO)
    } else {
        // The child is gone, but the engine learns that from a socket closing and
        // not from us. Starting into that window makes the replacement collide
        // with the corpse of its predecessor and fail CONTAINER_NAME_TAKEN, which
        // is the honest answer to the wrong question. `down` then `up` never saw
        // this because re-reading the project happened to take long enough.
        //
        // The VM of a dead `iii call sandbox::start` stays up under the name. A supervised
        // retry has no release to wait for, as its command reattaches; a restart
        // someone asked for, after an edit say, boots that VM anew. A sealed run never
        // reattaches, nor does a VM that booted from another declaration or trust than the file
        // gives now.
        let sealed = ctx
            .file
            .containers
            .get(key)
            .is_some_and(|container| container.fx.sealed);
        let outdated = started_otherwise(ctx, key, records);
        let released = async {
            if retry.is_none() || sealed || outdated {
                // A sealed start checks this stop again, before it goes on.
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
            &mut earlier,
        )
        .await;
        (outcome, started.elapsed())
    };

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
        StartAttempt::Failed(error, run) => {
            report::failed(
                key,
                error.code(),
                &strip_container_prefix(&error.to_string(), key),
            );
            emit(&operation_id, key, "failed", &error.to_string()).await;
            if retry.is_some() {
                record_supervised_failure(records, key, &error);
                if earlier == EarlierBoot::NoFinalEvidence
                    && let Some(record) = records.get_mut(key)
                {
                    record.last_error = Some(format!("{error}; {NO_FINAL_EVIDENCE}"));
                }
            } else if held {
                record_unconfirmed(records, key, &error);
            } else {
                record_start_failure(ctx, records, key, &error);
            }
            record_failed_run(records, key, run);
            report::plan_done();
            let required = fails_operation(ctx.file, key, &error);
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
        StartAttempt::Interrupted(run) => {
            record_failed_run(records, key, run);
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
///
/// iii fx: one that gets other limits stops first too. With a replacement that fails, it would go
/// on without them.
async fn open_handover(
    ctx: &LifecycleCtx<'_>,
    children: &Children,
    records: &BTreeMap<String, ChildRecord>,
    key: &str,
) -> Option<Handover> {
    let container = ctx.file.containers.get(key)?;
    if container.restart.order != RestartOrder::StartFirst || !is_running(children, key) {
        return None;
    }
    let refused = if crate::sandbox::runs_in_vm(container) {
        "it runs in a VM or a jail".to_string()
    } else if started_with_other_fx(ctx, key, records) {
        "its fx or its trust changed".to_string()
    } else {
        match has_other_fx(ctx, container, key).await {
            Ok(false) => match open_with_token(ctx, key, false).await {
                Ok(handover) => return Some(handover),
                Err(reason) => reason.to_string(),
            },
            Ok(true) => "its fx.allowed_effects or its trust changed".to_string(),
            Err(reason) => reason.to_string(),
        }
    };
    report::daemon_line(
        &format!("{key}: cannot start before it stops, stopping it first: {refused}"),
        false,
    );
    None
}

/// iii fx: whether container `key` started with another `fx` than the file has now, or with another
/// trust. Another edit of it does not stop it before its replacement starts.
fn started_with_other_fx(
    ctx: &LifecycleCtx<'_>,
    key: &str,
    records: &BTreeMap<String, ChildRecord>,
) -> bool {
    let (Some(record), Some(container)) = (records.get(key), ctx.file.containers.get(key)) else {
        return false;
    };
    let started = record.started.as_deref();
    crate::fx::trust::is_outdated(ctx.file, key, record)
        || started.is_some_and(|started| started.fx != container.fx)
}

/// iii fx: whether the worker that runs for container `key` has other limits than the file gives
/// it: the engine says which ones it registered with.
async fn has_other_fx(ctx: &LifecycleCtx<'_>, container: &Container, key: &str) -> Result<bool> {
    let ceiling = crate::fx::proof::ceiling_now(ctx.file, container);
    let (namespace, allowed_effects) = (ctx.project_namespace, container.fx.allowed_effects());
    ctx.engine
        .runs_with_other_fx(namespace, key, allowed_effects, ceiling.as_str())
        .await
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
    let mut earlier = EarlierBoot::Settled;
    let outcome = start_one_attempt(
        ctx,
        key,
        Some(shutdown),
        Some(operation_id),
        Beside::Complete(handover),
        &mut earlier,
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
        StartAttempt::Failed(error, _) => {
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
        StartAttempt::Interrupted(_) => {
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
    let mut changed = children.contains_key(key);
    // iii fx: an unconfirmed stop of a sealed run fails the remove, which still goes on.
    let mut error = None;
    if changed {
        report::starting(key, "stopping");
        emit(&operation_id, key, "stopping", "stopping").await;
        error = stop_one(ctx, children, records, key).await.into_error(key);
        match &error {
            Some(error) => report_stop_failed(&operation_id, key, error).await,
            None => report::stopped(key),
        }
    } else if holds_unconfirmed_stop(records.get(key)) {
        // iii fx: a sealed stop an earlier operation did not confirm is settled first.
        let boot = records
            .get(key)
            .and_then(|record| record.sealed_run.clone());
        let stop = settle_unconfirmed_stop(ctx, key, boot.as_ref()).await;
        changed = !matches!(stop, Stop::Unconfirmed(_));
        error = stop.into_error(key);
        match &error {
            Some(error) => report_stop_failed(&operation_id, key, error).await,
            None => report::stopped(key),
        }
    } else {
        report::unchanged(key, "not running");
    }
    emit(&operation_id, key, "removing", "removing").await;
    crate::identity::revoke(ctx.engine, ctx.project_namespace, key).await;
    // A removed VM container takes its state with it, whatever its record
    // holds: a first boot that failed left no VM in it, a new daemon no record
    // at all. A failure only leaves the state behind, so the removal succeeds.
    // A build of it still running would keep its VM from being destroyed (S509), and write
    // into the build directory removed below.
    // Held to the end of the remove: a start or rebuild of it that takes the slot gives up.
    let _stopping = crate::build_step::stop(&ctx.file.path, key).await;
    // iii fx: the record of a sealed run that may still run stays, also for a key the file no
    // longer declares: no new run of the key starts until it settles. A key no longer declared
    // settles only once it is declared again.
    let unconfirmed = error
        .as_ref()
        .is_some_and(|error| error.code() == crate::fx::seal::checks::STOP_UNCONFIRMED);
    let record = if unconfirmed {
        records.get(key).cloned()
    } else {
        records.remove(key)
    };
    let vm = record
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
    let error = error.as_ref().map(OpError::from);
    match &error {
        Some(error) => report::summary_failed("remove", &error.code, began.elapsed()),
        None => report::summary_ok("remove", usize::from(changed), 1, began.elapsed()),
    }
    emit(&operation_id, key, "removed", "removed").await;

    OpResult {
        operation_id,
        status: if error.is_some() {
            OpStatus::Failed
        } else {
            OpStatus::Ok
        },
        changed,
        containers: vec![ContainerResult {
            container: key.to_string(),
            state: if error.is_some() {
                ChildStatus::Failed
            } else {
                ChildStatus::Stopped
            },
            changed,
            error: error.clone(),
        }],
        primary_error: error,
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
            // iii fx: a sealed stop the adapter did not confirm, now or before, stays failed
            // until the adapter says that the run ended.
            let (changed, error) = if holds_unconfirmed_stop(records.get(&key)) {
                let boot = records
                    .get(&key)
                    .and_then(|record| record.sealed_run.clone());
                let stop = settle_unconfirmed_stop(ctx, &key, boot.as_ref()).await;
                (!matches!(stop, Stop::Unconfirmed(_)), stop.into_error(&key))
            } else {
                let sealed = ctx
                    .file
                    .containers
                    .get(&key)
                    .is_some_and(|container| container.fx.sealed);
                match crate::sandbox::stop_own_vm(ctx, &key).await {
                    crate::sandbox::VmStop::None => (false, None),
                    crate::sandbox::VmStop::Unconfirmed(not_ended) if sealed => {
                        (true, Some(earlier_run_unconfirmed(&key, &not_ended)))
                    }
                    crate::sandbox::VmStop::Stopped | crate::sandbox::VmStop::Unconfirmed(_) => {
                        (true, None)
                    }
                }
            };
            if let Some(error) = error {
                report_stop_failed(&operation_id, &key, &error).await;
                record_unconfirmed(records, &key, &error);
                // iii fx: a settled stop leaves no boot to ask about.
                if error.code() != crate::fx::seal::checks::STOP_UNCONFIRMED
                    && let Some(record) = records.get_mut(&key)
                {
                    record.sealed_run = None;
                }
                results.push(ContainerResult {
                    container: key,
                    state: ChildStatus::Failed,
                    changed,
                    error: Some(OpError::from(&error)),
                });
                continue;
            }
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
        let error = stop_one(ctx, children, records, &key)
            .await
            .into_error(&key);
        match &error {
            Some(error) => report_stop_failed(&operation_id, &key, error).await,
            None => {
                report::stopped(&key);
                emit(&operation_id, &key, "stopped", "stopped").await;
            }
        }
        results.push(ContainerResult {
            container: key,
            state: if error.is_some() {
                ChildStatus::Failed
            } else {
                ChildStatus::Stopped
            },
            changed: true,
            error: error.as_ref().map(OpError::from),
        });
    }

    let cancelled = results
        .iter()
        .map(|result| result.container.clone())
        .collect::<Vec<_>>();
    report::retries_cancelled(&cancelled);
    let changed = results.iter().filter(|result| result.changed).count();
    // iii fx: a sealed run whose stop is not confirmed may still run: the operation fails.
    let primary_error = results.iter().find_map(|result| result.error.clone());
    match &primary_error {
        Some(error) => report::summary_failed("down", &error.code, began.elapsed()),
        None => report::summary_ok("down", changed, results.len(), began.elapsed()),
    }
    OpResult {
        operation_id,
        status: if primary_error.is_some() {
            OpStatus::Failed
        } else {
            OpStatus::Ok
        },
        changed: changed > 0,
        containers: results,
        primary_error,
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
    let mut earlier = EarlierBoot::Settled;
    let first = start_one_attempt(
        ctx,
        key,
        shutdown.clone(),
        operation_id,
        beside,
        &mut earlier,
    )
    .await;
    let (mut error, mut run) = match first {
        StartAttempt::Failed(error, run)
            if retries_start_failure(restart_config.condition, &error) =>
        {
            (error, run)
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
        let next = start_one_attempt(
            ctx,
            key,
            shutdown.clone(),
            operation_id,
            beside,
            &mut earlier,
        )
        .await;
        match next {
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
            // iii fx: the run of the latest attempt that had one.
            StartAttempt::Failed(next_error, next_run) => {
                error = next_error;
                run = next_run.or(run);
            }
            // iii fx: `error` holds the boot that an earlier attempt left.
            StartAttempt::Interrupted(next_run) if earlier == EarlierBoot::MayRun => {
                return StartAttempt::Failed(error, next_run.or(run));
            }
            StartAttempt::Interrupted(next_run) => {
                return StartAttempt::Interrupted(next_run.or(run));
            }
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
                    retry_wait_detail(key, next_attempt, restart_config.max_attempts, &error),
                )
                .await;
        }
        if !wait_for_retry(&mut shutdown, delay).await {
            if earlier == EarlierBoot::MayRun {
                return StartAttempt::Failed(error, run);
            }
            return StartAttempt::Interrupted(run);
        }
    }

    StartAttempt::Failed(error, run)
}

/// The wait before attempt `next_attempt` of `total`, with why the last attempt failed.
fn retry_wait_detail(key: &str, next_attempt: u32, total: u32, error: &ComposeError) -> String {
    format!(
        "waiting before attempt {next_attempt} of {total}: {}",
        strip_container_prefix(&error.to_string(), key)
    )
}

/// `on-failure` excludes the one start outcome that is not a failure: a child
/// that exits successfully before registration. Every other startup error is a
/// failed attempt, including a rejected `pre_run` hook.
fn retries_start_failure(policy: RestartPolicy, error: &ComposeError) -> bool {
    // iii fx: a sealed start refused before launch, or a worker whose SDK did not apply its
    // fx.allowed_effects, fails the same way on every attempt.
    if crate::fx::seal::checks::PERMANENT.contains(&error.code()) {
        return false;
    }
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

/// iii fx: what an earlier start left of a sealed boot whose stop was not confirmed.
#[derive(Clone, Copy, Debug, PartialEq)]
enum EarlierBoot {
    /// No such boot, or an operation settled it.
    Settled,
    MayRun,
    /// A retry found that it ended: its final evidence never came.
    NoFinalEvidence,
}

/// The end of the `last_error` of a worker that a retry started, or tried to start, past a boot
/// with no final evidence.
const NO_FINAL_EVIDENCE: &str = "FX_SEAL_EVIDENCE_UNDELIVERED: an earlier run ended, but its \
     final evidence was not delivered, as its stop was not confirmed, and it may hold a breach: \
     look at the log of the worker";

impl EarlierBoot {
    /// What the `record` of a worker says, for a retry of the supervisor.
    fn of(record: Option<&ChildRecord>) -> Self {
        let error = record.and_then(|record| record.last_error.as_deref());
        if holds_unconfirmed_stop(record) {
            Self::MayRun
        } else if error.is_some_and(|error| error.ends_with(NO_FINAL_EVIDENCE)) {
            Self::NoFinalEvidence
        } else {
            Self::Settled
        }
    }
}

/// iii fx: `earlier` is what the attempts before left, and is set to what this attempt leaves. An
/// attempt that fails before the adapter says that the boot ended keeps it in its error
/// ([`boot_may_still_run`]).
async fn start_one_attempt(
    ctx: &LifecycleCtx<'_>,
    key: &str,
    shutdown: Option<crate::shutdown::ShutdownSignal>,
    operation_id: Option<&str>,
    beside: Beside<'_>,
    earlier: &mut EarlierBoot,
) -> StartAttempt {
    let mut run = None;
    let start =
        start_one_until_shutdown(ctx, key, shutdown, operation_id, beside, &mut run, earlier);
    match start.await {
        Ok((mut record, child)) => {
            if *earlier == EarlierBoot::NoFinalEvidence {
                record.last_error = Some(NO_FINAL_EVIDENCE.to_string());
            }
            StartAttempt::Ready {
                record,
                child: Box::new(child),
                recovery: None,
            }
        }
        Err(StartFailure::Failed(error)) => {
            let error = if *earlier == EarlierBoot::MayRun {
                boot_may_still_run(error)
            } else {
                error
            };
            if leaves_a_boot(&OpError::from(&error)) {
                *earlier = EarlierBoot::MayRun;
            }
            StartAttempt::Failed(error, run)
        }
        Err(StartFailure::Interrupted) => StartAttempt::Interrupted(run),
    }
}

/// With a handover open (`beside`) the container's running process is to be replaced by this one:
/// the name is then expected to be held.
///
/// iii fx: `run` is set to the run of a sealed start once it is ready, so that a start that fails
/// after it still names its run. `earlier` changes once the adapter says that no boot of an
/// earlier start runs.
async fn start_one_until_shutdown(
    ctx: &LifecycleCtx<'_>,
    key: &str,
    mut shutdown: Option<crate::shutdown::ShutdownSignal>,
    operation_id: Option<&str>,
    beside: Beside<'_>,
    run: &mut Option<iii_sandbox_contract::SealRun>,
    earlier: &mut EarlierBoot,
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
    // iii fx: a sealed worker needs the engine Compose manages and an adapter that seals. A run
    // left from before goes first: a sealed run never reattaches.
    let seal_limits = if container.fx.sealed {
        let limits = wait_or_interrupt!(sealed_preflight(ctx, key))?;
        if *earlier == EarlierBoot::MayRun {
            report::daemon_line(&format!("{key}: {NO_FINAL_EVIDENCE}"), true);
            *earlier = EarlierBoot::NoFinalEvidence;
        }
        Some(limits)
    } else {
        None
    };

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
            crate::fx::trust::warn_unrecorded_author(key, container, operation.as_deref()).await;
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
                // command runs it on the host from `.iii/workers/<container>/` (spec 7.5). Under
                // `--no-vm`, that command is the bundle's own when the file has none.
                crate::registry::Payload::Bundle(package) => {
                    let run = match container.scripts.run.clone() {
                        Some(run) => run,
                        None if crate::sandbox::no_vm() => {
                            crate::manifest::start_command(key, &package)?
                        }
                        None => {
                            return Err(ComposeError::VmScriptsNotWritten {
                                container: key.to_string(),
                            }
                            .into());
                        }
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
    crate::sandbox::check_vm_library(ctx.file, key, &user_env)?;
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
    if let Some(resolved) = &container.resolved_package {
        let file = crate::spawn::canonical_compose_file(&ctx.file.path);
        wait_or_interrupt!(crate::registry::place_package(
            file.parent().unwrap_or(std::path::Path::new(".")),
            ctx.package_cache,
            key,
            resolved,
            crate::vm_binary::platform(container),
        ))?;
    }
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

    // iii fx: compared now, as the build or `pre_run` can write `interface.json`.
    compare_before_spawn(
        ctx,
        &spawn_ctx,
        key,
        container,
        shutdown.as_ref(),
        operation_id,
    )
    .await?;

    // What is there now, after the build and `pre_run`, is what has a proof or not.
    let mut user_env = user_env.clone();
    crate::fx::trust::layer_fx_env(ctx.file, key, &mut user_env);

    let child = if let Some(limits) = seal_limits {
        // iii fx: compiled now, as the build or `pre_run` can write `interface.json`.
        report::starting(key, "starting sealed");
        if let Some(operation) = operation_id.and_then(crate::operation::active) {
            operation
                .emit(Some(key), "sealing", "starting the sealed run")
                .await;
        }
        match start_sealed(
            ctx,
            key,
            container,
            &user_env,
            &config,
            limits,
            shutdown.clone(),
        )
        .await
        {
            Ok(sealed) => {
                *run = Some(sealed.run().clone());
                Child::Sealed(sealed)
            }
            Err(failure) => {
                return Err(after_failed_sealed_start(ctx, &spawn_ctx, container, failure).await);
            }
        }
    } else {
        // iii fx: chosen now, as the build or `pre_run` can write `interface.json`.
        let mut run_env = user_env.clone();
        crate::sandbox::layer_manifest_env(ctx.file, key, &mut run_env)?;
        if let Some(interface) = interface_env(&ctx.file.path, key, container) {
            run_env.insert(crate::spawn::INTERFACE_ENV.to_string(), interface);
        }
        crate::identity::issue(
            ctx.engine,
            &ctx.file.path,
            ctx.project_namespace,
            key,
            container,
            &config.name,
            &mut run_env,
        )
        .await;
        // What it runs with, not what it is built with: it says which handover it is for.
        if let Beside::Ready(handover) | Beside::Complete(handover) = beside {
            run_env.insert(
                "III_ISOLATION".to_string(),
                crate::engine::replacement_isolation(&handover.token),
            );
        }
        let plan = spawn_plan(&SpawnCtx {
            user_env: &run_env,
            ..spawn_ctx.clone()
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
        // Capture before waiting on readiness: whatever the child prints while starting is
        // exactly what an operator needs when it does not.
        ctx.logs.capture(key, output.stdout, output.stderr);
        Child::Process(child)
    };
    report::starting(key, "waiting for engine registration");
    if let Some(operation) = operation_id.and_then(crate::operation::active) {
        operation
            .emit(Some(key), "registering", "waiting for engine registration")
            .await;
    }

    await_ready(
        ctx,
        &spawn_ctx,
        key,
        container,
        &child,
        &baseline,
        beside,
        operation_id,
        shutdown.as_mut(),
    )
    .await?;

    let mut record = record_of(ctx, &child, ChildStatus::Ready);
    let ceiling = crate::fx::trust::ceiling(container, &ctx.file.fx.trusted_authors);
    record.ceiling = Some(ceiling.as_str().to_string());
    record.started = Some(Box::new(container.clone()));
    Ok((record, child))
}

/// Has the engine move the name of the running container to `child`, once `child` has registered.
async fn take_name_over(
    ctx: &LifecycleCtx<'_>,
    key: &str,
    container: &Container,
    child: &Child,
    handover: &Handover,
    operation_id: Option<&str>,
) -> Result<()> {
    handover
        .completing
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let completed = ctx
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
    match completed {
        Ok(moved) => report_handed_over(key, moved, operation_id).await,
        // The engine may have moved the name all the same, and its answer been lost: this
        // process is the worker then, and stopping it would leave none.
        Err(error) => {
            let found = handover.cancel(ctx.engine).await;
            // Not open for `complete` and not known to have moved: it moved nothing.
            if found == Cancelled::NotFound && matches!(error, ComposeError::HandoverNotOpen { .. })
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
                &format!("{key}: took over, though completing the handover answered: {error}"),
                false,
            );
        }
    }
    Ok(())
}

/// iii fx: the names of the `fx.allowed_effects` of container `key`.
fn effect_set_names(file: &ComposeFile, key: &str) -> Vec<String> {
    let container = file.containers.get(key);
    let allowed_effects = container.map_or(&[][..], |container| container.fx.allowed_effects());
    let names = allowed_effects
        .iter()
        .map(|effect_set| effect_set.name().as_str().to_string());
    names.collect()
}

/// Waits for `child` to register, with its `fx.allowed_effects` when it has some, and to take over the name
/// with a handover. One that does not, or that `shutdown` interrupts, stops.
#[expect(
    clippy::too_many_arguments,
    reason = "The start's state, borrowed apart"
)]
async fn await_ready(
    ctx: &LifecycleCtx<'_>,
    spawn_ctx: &SpawnCtx<'_>,
    key: &str,
    container: &Container,
    child: &Child,
    baseline: &crate::engine::ReadinessBaseline,
    beside: Beside<'_>,
    operation_id: Option<&str>,
    shutdown: Option<&mut crate::shutdown::ShutdownSignal>,
) -> std::result::Result<(), StartFailure> {
    let allowed_effects = effect_set_names(ctx.file, key);
    let ready = async {
        // iii fx: one that must have effect sets gets the name only after the engine says that it has
        // them. With an SDK that ignores them, the worker it was to replace goes on.
        if let Beside::Ready(handover) | Beside::Complete(handover) = beside
            && (matches!(beside, Beside::Ready(_))
                || !allowed_effects.is_empty()
                || handover.allow_free)
        {
            let wait = container.startup_timeout;
            ctx.engine
                .handover_ready(
                    &handover.id,
                    key,
                    child,
                    wait,
                    ctx.logs.dir(),
                    &allowed_effects,
                )
                .await?;
        }
        match beside {
            Beside::None => {}
            Beside::Ready(_) => return Ok(()),
            Beside::Complete(handover) => {
                // iii fx: whoever took the free name while this one started.
                if handover.allow_free {
                    check_same_fx(ctx, key).await?;
                }
                take_name_over(ctx, key, container, child, handover, operation_id).await?;
            }
        }
        ctx.engine
            .wait_until_ready(
                ctx.project_namespace,
                key,
                child,
                container.startup_timeout,
                baseline,
                ctx.logs.dir(),
                &allowed_effects,
            )
            .await?;
        crate::sandbox::await_adapter_functions(ctx, key, child).await
    };
    let failure = match shutdown {
        Some(signal) => tokio::select! {
            biased;
            _ = signal.wait() => StartFailure::Interrupted,
            readiness = ready => match readiness {
                Ok(()) => return Ok(()),
                Err(error) => StartFailure::Failed(error),
            },
        },
        None => match ready.await {
            Ok(()) => return Ok(()),
            Err(error) => StartFailure::Failed(error),
        },
    };
    // The child is ours whether or not it registered; it must not outlive
    // the failed attempt.
    stop_attempt(ctx, key, child).await;
    let why = || match &failure {
        StartFailure::Failed(error) => format!(
            "{}: {}",
            error.code(),
            strip_container_prefix(&error.to_string(), key)
        ),
        StartFailure::Interrupted => "the start was interrupted".to_string(),
    };
    // iii fx: a sealed run whose stop is not confirmed may still run with its grants, so this
    // start fails for good: no retry starts another beside it, and no post_run runs.
    let Some(unconfirmed) = child.unconfirmed_stop() else {
        fire_post_run(ctx, spawn_ctx, container).await;
        // iii fx: a confirmed stop whose run failed for a reason no retry changes, such as its
        // final evidence undelivered, fails for good too.
        if let Some(failed) = child
            .seal_failure()
            .filter(|failed| crate::fx::seal::checks::PERMANENT.contains(&failed.code))
        {
            return Err(StartFailure::Failed(sealed_refusal(
                key,
                crate::fx::seal::checks::Refusal::new(
                    failed.code,
                    format!("{}; {}", why(), failed.reason),
                ),
            )));
        }
        return Err(failure);
    };
    Err(StartFailure::Failed(sealed_refusal(
        key,
        crate::fx::seal::checks::Refusal::new(
            unconfirmed.code,
            format!("{}; {}", why(), unconfirmed.reason),
        ),
    )))
}

/// iii fx: what a sealed start of container `key` needs before its build: the engine Compose
/// manages, and an adapter that seals, with the grants one run of it takes. A run left from an
/// earlier start stops now. Boxed here, so no start of an unsealed worker holds its frame.
fn sealed_preflight<'a>(
    ctx: &'a LifecycleCtx<'_>,
    key: &'a str,
) -> futures::future::BoxFuture<'a, Result<iii_sandbox_contract::SealLimits>> {
    Box::pin(sealed_preflight_inner(ctx, key))
}

async fn sealed_preflight_inner(
    ctx: &LifecycleCtx<'_>,
    key: &str,
) -> Result<iii_sandbox_contract::SealLimits> {
    use crate::fx::seal::checks::{NEEDS_MANAGED_ENGINE, Refusal};
    if ctx.engine.seal_control().is_none() {
        return Err(sealed_refusal(
            key,
            Refusal::new(
                NEEDS_MANAGED_ENGINE,
                "a sealed worker runs only on the engine that Compose starts: run \
                 `iii compose --up` on a file with an `engine:` section, without `--engine` and \
                 with III_URL unset",
            ),
        ));
    }
    // A process needs no adapter, and none of an earlier run is left: it ends with its Compose.
    if ctx
        .file
        .containers
        .get(key)
        .is_some_and(crate::fx::seal::native::wanted)
    {
        await_name_release(ctx, key).await?;
        return Ok(crate::fx::seal::native::limits());
    }
    let transport = sealed_transport(ctx, key);
    // An adapter that Compose reports ready has registered as a worker, maybe not yet its
    // `adapter::info`: the start asks again for the wait of Compose's other adapter calls.
    let (limits, adapter) =
        crate::fx::seal::run::check_adapter_registered(&transport, crate::sandbox::INFO_RETRY)
            .await
            .map_err(|refusal| sealed_refusal(key, refusal))?;
    // Compose finds an earlier run by the VM id it derives from the state key, which only the
    // adapters it knows give: for another, no answer says that no earlier run is left.
    if !crate::sandbox::derives_vm_ids(&adapter) {
        return Err(earlier_run_unprovable(key, &adapter));
    }
    // Goes on only once the adapter says that no earlier run is left: it confirms the stop of a
    // running one (exited, stopped or S504) and the engine lets go of the name, or it says that
    // the latest one ended.
    match crate::sandbox::stop_earlier_run(ctx, key).await {
        crate::sandbox::VmStop::None => crate::sandbox::own_vm_ended(ctx, key)
            .await
            .map_err(|not_ended| earlier_run_not_known_ended(key, &not_ended))?,
        crate::sandbox::VmStop::Stopped => await_name_release(ctx, key).await?,
        crate::sandbox::VmStop::Unconfirmed(not_ended) => {
            return Err(earlier_run_unconfirmed(key, &not_ended));
        }
    }
    Ok(limits)
}

/// iii fx: whether `record` failed with an error that no retry changes, an unconfirmed sealed
/// stop included.
pub(crate) fn holds_permanent_error(record: Option<&ChildRecord>) -> bool {
    record.is_some_and(|record| {
        record.status == ChildStatus::Failed
            && record.last_error.as_deref().is_some_and(|error| {
                leading_code(error)
                    .is_some_and(|head| crate::fx::seal::checks::PERMANENT.contains(&head))
                    || error.ends_with(&boot_may_still_run_text())
            })
    })
}

/// The code that a `last_error` starts with, as Compose writes it: `CODE: reason`, also after
/// `container '<key>': ` and `sealed start: `. A code quoted inside the reason is not one.
fn leading_code(error: &str) -> Option<&str> {
    let rest = match error.strip_prefix("container '") {
        Some(rest) => rest.split_once("': ").map_or(error, |(_, rest)| rest),
        None => error,
    };
    let rest = rest.strip_prefix("sealed start: ").unwrap_or(rest);
    rest.split_once(':').map(|(code, _)| code)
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
/// started as usual. One that is held and cannot be handed over is waited for, but for a worker
/// that this copy may not replace, or gives other limits (iii fx): that is refused at once.
async fn start_beside(
    ctx: &LifecycleCtx<'_>,
    key: &str,
    mut shutdown: Option<crate::shutdown::ShutdownSignal>,
    operation_id: &str,
) -> (StartAttempt, Option<Handover>) {
    let held = async {
        let Some(container) = ctx.file.containers.get(key) else {
            return Ok(None);
        };
        let registered = async || {
            ctx.engine
                .is_registered(ctx.project_namespace, key)
                .await
                .unwrap_or(false)
        };
        if !registered().await {
            return Ok(None);
        }
        let refused = if crate::sandbox::runs_in_vm(container) {
            "it runs in a VM or a jail".to_string()
        } else if ctx.file.containers.values().any(crate::sandbox::runs_in_vm)
            && crate::sandbox::is_adapter(ctx.file, key)
        {
            // They boot through the adapter that has its name, so it cannot wait for them.
            "it runs the VMs and jails of the file".to_string()
        } else if has_other_fx(ctx, container, key).await? {
            return Err(ComposeError::TakeOverFxChanged {
                container: key.to_string(),
            });
        } else {
            match open_with_token(ctx, key, false).await {
                Ok(handover) => return Ok(Some(handover)),
                Err(error) if crate::engine::nobody_holds_it(&error) => return Ok(None),
                Err(error) if crate::engine::of_another_principal(&error) => {
                    return Err(ComposeError::TakeOverForbidden {
                        container: key.to_string(),
                        message: error.to_string(),
                    });
                }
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
        Ok(None)
    };
    let held = match shutdown.as_mut() {
        Some(signal) => match signal.run(held).await {
            Some(held) => held,
            None => return (StartAttempt::Interrupted(None), None),
        },
        None => held.await,
    };
    let handover = match held {
        Ok(handover) => handover,
        Err(error) => return (StartAttempt::Failed(error, None), None),
    };
    let beside = handover.as_ref().map_or(Beside::None, Beside::Ready);
    let outcome = start_one_with_retries(ctx, key, shutdown, Some(operation_id), beside).await;
    (outcome, handover)
}

/// A handover whose replacement says it is one: until it completes, the running worker keeps
/// the name, gone and back or not. `allow_free`: also when nobody has the name now.
async fn open_with_token(
    ctx: &LifecycleCtx<'_>,
    key: &str,
    allow_free: bool,
) -> std::result::Result<Handover, iii_sdk::Error> {
    let token = uuid::Uuid::new_v4().simple().to_string();
    let id = ctx
        .engine
        .open_handover_as(ctx.project_namespace, key, &token, allow_free)
        .await?;
    Ok(Handover {
        id,
        token,
        allow_free,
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
    copy: PeerCopy,
    /// What goes on running there.
    leave: BTreeSet<String>,
    stops: tokio::task::JoinSet<(String, Result<()>)>,
}

impl Retire {
    fn new(ctx: &LifecycleCtx<'_>, copy: PeerCopy) -> Self {
        // A connection of its own: this daemon answers some of `compose::*` itself by now.
        let name = format!("compose-take-over:{}", uuid::Uuid::new_v4().simple());
        let client = EngineClient::connect(ctx.engine_url, &name, ctx.compose_namespace);
        Self {
            client: std::sync::Arc::new(client),
            copy,
            leave: ctx.take_over.cloned().unwrap_or_default(),
            stops: tokio::task::JoinSet::new(),
        }
    }

    /// `key` has moved: stops it there, alone, without waiting for it.
    fn moved(&mut self, ctx: &LifecycleCtx<'_>, key: &str) {
        if self.leave.contains(key) {
            return;
        }
        let within = ctx
            .file
            .stop_timeout
            .saturating_add(std::time::Duration::from_secs(30));
        let (client, file, key) = (self.client.clone(), self.copy.file.clone(), key.to_string());
        self.stops.spawn(async move {
            let stopped = client.stop_peer_container(&key, file, within).await;
            (key, stopped)
        });
    }

    /// Waits for the stops asked for so far.
    async fn settle(&mut self) {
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
    }

    async fn finish(mut self) {
        self.settle().await;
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
    // The other copy's VMs end with its adapter, so the adapter moves once they are stopped, and
    // is not stopped there while another worker stays.
    let adapter = order
        .iter()
        .find(|key| crate::sandbox::is_adapter(ctx.file, key));
    let others = order.iter().filter(|key| Some(*key) != adapter);
    for key in others.chain(adapter) {
        if Some(key) == adapter {
            retire.settle().await;
            let stays = |key: &String| left.contains(key) || !children.contains_key(key);
            let mut there = retire.copy.containers.iter();
            if there.any(|other| other != key && stays(other)) {
                retire.leave.insert(key.clone());
            }
        }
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
            if let Err(refused) = check_same_fx(ctx, key).await {
                error = refused;
                break;
            }
            // The other copy's worker can still come back to a free name, before the new one asks
            // for it. An engine that opens none for a free name: an ordinary start.
            let handover = match open_with_token(ctx, key, true).await {
                Ok(handover) => Some(handover),
                Err(open) if crate::engine::nobody_holds_it(&open) => None,
                Err(_) => break,
            };
            let beside = handover.as_ref().map_or(Beside::None, Beside::Complete);
            match start_one_attempt(ctx, key, None, None, beside, &mut EarlierBoot::Settled).await {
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
                StartAttempt::Failed(next, run) => {
                    record_failed_run(records, key, run);
                    if let Some(handover) = handover {
                        ctx.engine.cancel_handover(&handover.id).await;
                    }
                    error = next;
                }
                StartAttempt::Interrupted(_) => break,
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
            match start_one_attempt(
                ctx,
                key,
                None,
                None,
                Beside::None,
                &mut EarlierBoot::Settled,
            )
            .await
            {
                StartAttempt::Ready { record, child, .. } => {
                    records.insert(key.clone(), record);
                    children.insert(key.clone(), *child);
                }
                StartAttempt::Failed(error, run) => {
                    record_start_failure(ctx, records, key, &error);
                    record_failed_run(records, key, run);
                    if let Some(result) = results.iter_mut().find(|result| &result.container == key)
                    {
                        result.state = ChildStatus::Failed;
                        result.changed = false;
                        result.error = Some(OpError::from(&error));
                    }
                    left.push(key.clone());
                }
                StartAttempt::Interrupted(_) => {}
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

/// Stops a child whose start did not finish; a sealed run is revoked as failed.
async fn stop_attempt(ctx: &LifecycleCtx<'_>, key: &str, child: &Child) {
    child
        .stop_for(
            iii_sandbox_contract::SealRevokeReason::Failed,
            grace(ctx, key),
        )
        .await;
}

/// The `stop_timeout`, or nothing for what a take-over that lost the engine started: it must not
/// come back to it.
fn grace(ctx: &LifecycleCtx<'_>, key: &str) -> std::time::Duration {
    if ctx.engine.is_lost() {
        std::time::Duration::ZERO
    } else {
        crate::sandbox::stop_grace(ctx.file, key)
    }
}

/// iii fx: whether `record` holds a sealed stop that the adapter did not confirm, also while a
/// supervised retry is due or runs.
pub(crate) fn holds_unconfirmed_stop(record: Option<&ChildRecord>) -> bool {
    record.is_some_and(|record| {
        matches!(record.status, ChildStatus::Failed | ChildStatus::Restarting)
            && record
                .last_error
                .as_deref()
                .is_some_and(names_unconfirmed_stop)
    })
}

/// iii fx: whether the text of a `last_error` says that a sealed stop was not confirmed, as
/// Compose writes it: the code first (`FX_SEAL_STOP_UNCONFIRMED: ...`, also after
/// `container '<key>': sealed start: `), or the end that [`boot_may_still_run`] adds. The code
/// inside another message, such as a name that a refusal quotes, is not.
fn names_unconfirmed_stop(error: &str) -> bool {
    leading_code(error) == Some(crate::fx::seal::checks::STOP_UNCONFIRMED)
        || error.ends_with(&boot_may_still_run_text())
}

/// iii fx: settles a sealed stop of container `key` that the adapter did not confirm: stops the
/// run's exact `boot`, or without one the VM derived from the state key, if one still runs.
/// [`Stop::Unconfirmed`] while the adapter does not say that the run ended. Once it does,
/// [`Stop::Failed`] with `FX_SEAL_EVIDENCE_UNDELIVERED`: the run's final evidence page was never
/// sent.
async fn settle_unconfirmed_stop(
    ctx: &LifecycleCtx<'_>,
    key: &str,
    boot: Option<&crate::state::VmRecord>,
) -> Stop {
    use crate::fx::seal::checks::{EVIDENCE_UNDELIVERED, Refusal};
    let ended = match boot {
        Some(boot) => crate::sandbox::stop_sealed_boot(ctx, boot).await,
        // The derived VM id stands for the run only at an adapter whose ids Compose derives.
        None => match derives_vm_ids_of(ctx, key).await {
            Err(not_ended) => Err(not_ended),
            Ok(()) => match crate::sandbox::stop_earlier_run(ctx, key).await {
                crate::sandbox::VmStop::Stopped => Ok(()),
                crate::sandbox::VmStop::Unconfirmed(not_ended) => Err(not_ended),
                crate::sandbox::VmStop::None => crate::sandbox::own_vm_ended(ctx, key).await,
            },
        },
    };
    if let Err(not_ended) = ended {
        return Stop::Unconfirmed(earlier_run_unconfirmed_refusal(&not_ended));
    }
    let refusal = Refusal::new(
        EVIDENCE_UNDELIVERED,
        "the adapter says that the run ended, but the final evidence of the run was not \
         delivered, as its stop was not confirmed, and it may hold a breach: look at the run's \
         log, then start the worker with compose::restart or compose::up",
    );
    report::daemon_line(
        &format!("{key}: {}: {}", refusal.code, refusal.reason),
        true,
    );
    Stop::Failed(refusal)
}

/// iii fx: `Ok` when the project's adapter, by its `adapter::info`, is one whose VM ids Compose
/// derives. No answer: no, with the refusal's reason. A settle can come right after the adapter
/// starts, so it waits for the adapter to register `adapter::info`, as a sealed start does.
async fn derives_vm_ids_of(
    ctx: &LifecycleCtx<'_>,
    key: &str,
) -> std::result::Result<(), crate::sandbox::NotEnded> {
    let registering = crate::sandbox::registering(ctx).await;
    match crate::fx::seal::run::check_adapter_registered(&sealed_transport(ctx, key), registering)
        .await
    {
        Ok((_, adapter)) if crate::sandbox::derives_vm_ids(&adapter) => Ok(()),
        Ok(_) => Err(Default::default()),
        Err(refusal) => Err(crate::sandbox::NotEnded::because(refusal.reason)),
    }
}

/// iii fx: no proof that an earlier sealed run ended: the probe has no answer, or the run has
/// not ended. Retried: the run can end, or show as running and be stopped, before the next
/// attempt.
fn earlier_run_not_known_ended(key: &str, not_ended: &crate::sandbox::NotEnded) -> ComposeError {
    sealed_refusal(
        key,
        crate::fx::seal::checks::Refusal::new(
            crate::fx::seal::checks::START_REFUSED,
            format!("{EARLIER_RUN_NOT_KNOWN_ENDED}{}", not_ended.note()),
        ),
    )
}

const EARLIER_RUN_NOT_KNOWN_ENDED: &str = "waiting: an earlier sealed run is not known to have \
     ended; the start goes on once the adapter reports it running, which Compose then stops, or \
     ended";

/// iii fx: an adapter whose VM ids Compose does not derive can never show that no earlier sealed
/// run is left. Retried, as the project can move to an adapter that can.
fn earlier_run_unprovable(key: &str, adapter: &str) -> ComposeError {
    sealed_refusal(
        key,
        crate::fx::seal::checks::Refusal::new(
            crate::fx::seal::checks::START_REFUSED,
            format!(
                "waiting: an earlier sealed run is not known to have ended; adapter {adapter} \
                 cannot prove it, as Compose knows the VM ids of {} only, and no stop or \
                 destroy of the worker clears this today",
                crate::sandbox::DERIVED_VM_ID_ADAPTERS.join(", ")
            ),
        ),
    )
}

/// iii fx: the adapter did not confirm that an earlier run of container `key` ended.
fn earlier_run_unconfirmed(key: &str, not_ended: &crate::sandbox::NotEnded) -> ComposeError {
    sealed_refusal(key, earlier_run_unconfirmed_refusal(not_ended))
}

fn earlier_run_unconfirmed_refusal(
    not_ended: &crate::sandbox::NotEnded,
) -> crate::fx::seal::checks::Refusal {
    crate::fx::seal::checks::Refusal::new(
        crate::fx::seal::checks::STOP_UNCONFIRMED,
        format!(
            "the adapter did not confirm that an earlier run of the worker ended{}; it is not \
             started again until a start stops it",
            not_ended.note()
        ),
    )
}

fn sealed_refusal(key: &str, refusal: crate::fx::seal::checks::Refusal) -> ComposeError {
    ComposeError::SealRefused {
        container: key.to_string(),
        code: refusal.code,
        reason: refusal.reason,
    }
}

/// The calls of a sealed run of container `key`: the daemon's engine connection, the project's
/// adapter in the project namespace, and the container's log.
fn sealed_transport(ctx: &LifecycleCtx<'_>, key: &str) -> crate::fx::seal::run::ClientTransport {
    crate::fx::seal::run::ClientTransport::new(
        ctx.engine.client().clone(),
        crate::sandbox::adapter_name(ctx.file).to_string(),
        ctx.project_namespace.to_string(),
        ctx.logs.sink(key),
    )
}

/// iii fx: why a sealed start gave no run, and whether a boot of it may still run.
struct SealedStartFailure {
    failure: Box<StartFailure>,
    /// The adapter did not say whether the boot started.
    boot_unknown: bool,
}

impl From<ComposeError> for SealedStartFailure {
    fn from(error: ComposeError) -> Self {
        Self {
            failure: Box::new(StartFailure::Failed(error)),
            boot_unknown: false,
        }
    }
}

/// iii fx: `error` of a sealed start that the adapter did not answer: the boot may still run.
/// The code stays, so the start is retried when its code allows; a record that keeps the error
/// holds the boot as it holds an unconfirmed stop, until a later operation settles it.
fn boot_may_still_run(error: ComposeError) -> ComposeError {
    match error {
        ComposeError::SealRefused {
            container,
            code,
            reason,
        } if !leaves_a_boot(&error_of(code, &reason)) => ComposeError::SealRefused {
            container,
            code,
            reason: format!("{reason}{}", boot_may_still_run_text()),
        },
        error => error,
    }
}

/// The end of the reason of a sealed start whose boot may still run.
fn boot_may_still_run_text() -> String {
    format!(
        "; {}: the boot may still run",
        crate::fx::seal::checks::STOP_UNCONFIRMED
    )
}

fn error_of(code: &str, message: &str) -> OpError {
    OpError {
        code: code.to_string(),
        message: message.to_string(),
        cause: None,
    }
}

/// iii fx: whether `error` leaves a sealed boot that may still run: an unconfirmed stop, or a
/// start that [`boot_may_still_run`] marked. The code alone, quoted in another message, is not.
fn leaves_a_boot(error: &OpError) -> bool {
    error.code == crate::fx::seal::checks::STOP_UNCONFIRMED
        || error.message.ends_with(&boot_may_still_run_text())
}

/// iii fx: `post_run` after a failed sealed start, when its `pre_run` ran and no boot of it may
/// still run: an unknown boot, or one whose stop is not confirmed, runs none. The start is
/// retried only when its code allows, and the retry's preflight waits for the earlier run.
async fn after_failed_sealed_start(
    ctx: &LifecycleCtx<'_>,
    spawn_ctx: &SpawnCtx<'_>,
    container: &Container,
    SealedStartFailure {
        failure,
        boot_unknown,
    }: SealedStartFailure,
) -> StartFailure {
    let unconfirmed = matches!(
        &*failure,
        StartFailure::Failed(error) if error.code() == crate::fx::seal::checks::STOP_UNCONFIRMED
    );
    if container.scripts.pre_run.is_some() && !unconfirmed && !boot_unknown {
        fire_post_run(ctx, spawn_ctx, container).await;
    }
    match *failure {
        StartFailure::Failed(error) if boot_unknown => {
            StartFailure::Failed(boot_may_still_run(error))
        }
        failure => failure,
    }
}

/// iii fx: the sealed run of container `key`, after its build, `pre_run` and the
/// compare: the seal, its checks, then [`SealedRun::start`](crate::fx::seal::run::SealedRun).
/// A refusal leaves nothing running, except an unknown boot that the adapter's lease ends.
/// Boxed here, so no start of an unsealed worker holds its frame.
fn start_sealed<'a>(
    ctx: &'a LifecycleCtx<'_>,
    key: &'a str,
    container: &'a Container,
    user_env: &'a BTreeMap<String, String>,
    config: &'a ResolvedConfig,
    limits: iii_sandbox_contract::SealLimits,
    shutdown: Option<crate::shutdown::ShutdownSignal>,
) -> futures::future::BoxFuture<
    'a,
    std::result::Result<crate::fx::seal::run::SealedRun, SealedStartFailure>,
> {
    Box::pin(start_sealed_inner(
        ctx, key, container, user_env, config, limits, shutdown,
    ))
}

async fn start_sealed_inner(
    ctx: &LifecycleCtx<'_>,
    key: &str,
    container: &Container,
    user_env: &BTreeMap<String, String>,
    config: &ResolvedConfig,
    limits: iii_sandbox_contract::SealLimits,
    shutdown: Option<crate::shutdown::ShutdownSignal>,
) -> std::result::Result<crate::fx::seal::run::SealedRun, SealedStartFailure> {
    use crate::fx::seal::checks::{NEEDS_MANAGED_ENGINE, NO_PACKAGE, Refusal, START_REFUSED};
    use crate::fx::seal::{guest_env, package::package_identity, run, start};

    let refused = |refusal| sealed_refusal(key, refusal);
    let control = ctx.engine.seal_control().ok_or_else(|| {
        refused(Refusal::new(
            NEEDS_MANAGED_ENGINE,
            "the engine has no seal control",
        ))
    })?;
    let port = std::num::NonZeroU16::new(control.sealed_listener().port()).ok_or_else(|| {
        refused(Refusal::new(
            START_REFUSED,
            "the sealed listener has no port",
        ))
    })?;
    // Every listener of the engine but the sealed one: each `iii-worker-manager` of its config.
    let listener_ports = control.operator_ports(ctx.engine_url).map_err(|reason| {
        refused(Refusal::new(
            crate::fx::seal::checks::OPERATOR_PLANE,
            format!("a listener port of the engine does not resolve: {reason}"),
        ))
    })?;
    // The guest gets the container's own variables, as a VM does, and never the host's.
    let native = crate::fx::seal::native::wanted(container);
    let own_env = if native {
        // What the file gives it: Compose adds only names that start with `III_`.
        user_env
            .iter()
            .filter(|(name, _)| !guest_env::is_reserved_sealed_env(name))
            .map(|(name, value)| (name.clone(), value.clone()))
            .collect()
    } else {
        crate::vm_call::worker_env(user_env)
    };
    let library = if native {
        Vec::new()
    } else {
        crate::vm_call::mounts(user_env, key)
            .map_err(|reason| refused(Refusal::new(START_REFUSED, reason)))?
    };
    let json = |value: &Option<serde_yaml::Value>| {
        value
            .as_ref()
            .and_then(|value| serde_json::to_value(value).ok())
            .unwrap_or(serde_json::Value::Null)
    };
    let config_value = json(&config.value);
    let grant_value = json(&config.grant_value);
    let home = user_env
        .get("HOME")
        .cloned()
        .or_else(|| dirs::home_dir().map(|home| home.to_string_lossy().into_owned()));
    let package = package_identity(ctx.file, key, container);
    let seal = start::seal_for_start(&start::StartInput {
        file: ctx.file,
        key,
        container,
        user_env: &own_env,
        home: home.as_deref(),
        config: &config_value,
        grant_config: &grant_value,
        package: &package,
        sealed_port: port,
        listener_ports: &listener_ports,
        library: &library,
        limits,
        own_state: &crate::fx::seal::protect::OwnState::of(ctx.file, ctx.state_dir),
    })
    .map_err(refused)?;
    let package = package.map_err(|reason| {
        refused(Refusal::new(
            NO_PACKAGE,
            format!("the worker has no package identity: {reason}"),
        ))
    })?;
    let compose_file = crate::spawn::canonical_compose_file(&ctx.file.path);
    let folder = crate::build_step::worker_dir(&ctx.file.path, key, container);
    let (source, build) = if native {
        (crate::fx::seal::native::source(&folder), None)
    } else {
        crate::vm_call::sealed_source(user_env, key)
            .map_err(|reason| refused(Refusal::new(START_REFUSED, reason)))?
    };
    let token = run::run_token().map_err(refused)?;
    let compose_dir = compose_file
        .parent()
        .unwrap_or(std::path::Path::new("/"))
        .to_string_lossy()
        .into_owned();
    let env = guest_env::guest_env(
        &own_env,
        &guest_env::GuestValues {
            token: &token,
            namespace: ctx.project_namespace,
            config_name: Some(&config.name),
            compose_dir: &compose_dir,
        },
    );
    let fx = user_env
        .get(crate::spawn::FX_ENV)
        .and_then(|value| serde_json::from_str(value).ok());
    let config_override = container
        .config_override
        .as_ref()
        .filter(|config_override| !config_override.is_null())
        .map(serde_json::to_value)
        .transpose()
        .map_err(|_| {
            refused(Refusal::new(
                START_REFUSED,
                "the config_override does not convert to JSON",
            ))
        })?
        .map(iii_sandbox_contract::ConfigOverride);
    let sealed = run::SealedStart {
        control: control.secret().clone(),
        namespace: ctx.project_namespace.to_string(),
        worker: key.to_string(),
        auth: ctx.sandbox_token.to_string(),
        state_key: crate::sandbox::state_key(ctx.state_dir, key),
        source,
        env,
        token,
        engine_url: iii_sandbox_contract::sealed_engine_url(port),
        build,
        seal,
        package,
        fx,
        config_name: Some(config.name.clone()),
        config_references: crate::fx::seal::config_refs::operator_references(
            container.config_override.as_ref(),
        ),
        config_override,
        host_runs_vms: crate::fx::boundary::host_vm().is_ok(),
    };
    let transport: std::sync::Arc<dyn run::SealTransport> = if native {
        let project = std::path::PathBuf::from(&compose_dir);
        let program = crate::fx::seal::native::program(&folder, &project, ctx.state_dir, key)
            .map_err(refused)?;
        std::sync::Arc::new(crate::fx::seal::native::NativeTransport::new(
            sealed_transport(ctx, key),
            program,
            project,
            ctx.logs.sink(key),
        ))
    } else {
        std::sync::Arc::new(sealed_transport(ctx, key))
    };
    run::SealedRun::start_until(
        transport,
        sealed,
        || package_identity(ctx.file, key, container),
        shutdown,
    )
    .await
    .map_err(|error| match error {
        run::StartError::Interrupted => SealedStartFailure {
            failure: Box::new(StartFailure::Interrupted),
            boot_unknown: false,
        },
        run::StartError::Refused(refusal) => refused(refusal).into(),
        run::StartError::BootUnknown(refusal) => SealedStartFailure {
            failure: Box::new(StartFailure::Failed(refused(refusal))),
            boot_unknown: true,
        },
    })
}

async fn stop_one(
    ctx: &LifecycleCtx<'_>,
    children: &mut Children,
    records: &mut BTreeMap<String, ChildRecord>,
    key: &str,
) -> Stop {
    stop_one_for(
        ctx,
        children,
        records,
        key,
        iii_sandbox_contract::SealRevokeReason::Stop,
    )
    .await
}

/// Makes the callers of `key` wait for the one that starts when it has stopped, and lets it finish
/// what it runs. Gives the pause to end, or nothing: an older engine refuses callers meanwhile.
async fn pause_for_restart(
    ctx: &LifecycleCtx<'_>,
    children: &Children,
    key: &str,
) -> Option<String> {
    if !children.contains_key(key) || ctx.engine.is_lost() {
        return None;
    }
    let drain = grace(ctx, key);
    let start = ctx.file.containers.get(key)?.startup_timeout;
    ctx.engine
        .pause_worker(ctx.project_namespace, key, drain, start)
        .await
}

/// What [`stop_one_for`] did.
enum Stop {
    /// No child of that key runs here.
    Absent,
    Stopped,
    /// iii fx: the adapter did not confirm the stop of the sealed run; the record is failed.
    Unconfirmed(crate::fx::seal::checks::Refusal),
    /// iii fx: the stop is confirmed, but the run failed for a reason no retry changes, such as
    /// its final evidence undelivered; the record is failed. A run that failed for another
    /// reason is [`Stop::Stopped`].
    Failed(crate::fx::seal::checks::Refusal),
}

impl Stop {
    /// iii fx: the error an operation reports for container `key`: an unconfirmed stop, or a
    /// run that failed for a reason no retry changes.
    fn into_error(self, key: &str) -> Option<ComposeError> {
        match self {
            Self::Unconfirmed(failure) | Self::Failed(failure) => {
                Some(sealed_refusal(key, failure))
            }
            Self::Absent | Self::Stopped => None,
        }
    }
}

/// Reports the stop of `key` that `error` failed, as [`Stop::into_error`] gives it.
async fn report_stop_failed(operation_id: &str, key: &str, error: &ComposeError) {
    report::failed(
        key,
        error.code(),
        &strip_container_prefix(&error.to_string(), key),
    );
    emit(operation_id, key, "failed", &error.to_string()).await;
}

/// [`stop_one`]; a sealed run is revoked for `reason`.
async fn stop_one_for(
    ctx: &LifecycleCtx<'_>,
    children: &mut Children,
    records: &mut BTreeMap<String, ChildRecord>,
    key: &str,
    reason: iii_sandbox_contract::SealRevokeReason,
) -> Stop {
    let Some(child) = children.remove(key) else {
        return Stop::Absent;
    };
    child.stop_for(reason, grace(ctx, key)).await;
    // iii fx: a sealed run whose stop the adapter did not confirm, or that failed for a reason no
    // retry changes, stays failed.
    let unconfirmed = child.unconfirmed_stop();
    let failed = child.seal_failure().filter(|failure| {
        unconfirmed.is_none() && crate::fx::seal::checks::PERMANENT.contains(&failure.code)
    });

    // post_run fires after the exit is confirmed, on every path out. iii fx: a sealed stop the
    // adapter did not confirm is no confirmed exit, so no hook runs. Any step
    // that cannot be rebuilt (a container that vanished from the file, an
    // env_file that is gone) simply means no hook runs — teardown never fails
    // because of its own cleanup hook.
    //
    // The spec is the hook's own. A hook is a host shell command whatever the
    // container was, and asking `resolve_start` for one instead gated the hook
    // on an answer only a `path://` container has: a package container's spec
    // comes from what was installed, which teardown cannot resolve offline. So
    // post_run never fired for the containers most likely to need it.
    if unconfirmed.is_none()
        && let Some(container) = ctx.file.containers.get(key)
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
        match (&unconfirmed, &failed) {
            // iii fx: it keeps the boot of the run, which a later check asks about.
            (Some(failure), _) => {
                record.status = ChildStatus::Failed;
                record.last_error = Some(format!("{}: {}", failure.code, failure.reason));
            }
            (None, Some(failure)) => {
                record.status = ChildStatus::Failed;
                record.last_error = Some(format!("{}: {}", failure.code, failure.reason));
                record.sealed_run = None;
            }
            (None, None) => record.sealed_run = None,
        }
    }

    match (unconfirmed, failed) {
        (Some(failure), _) => Stop::Unconfirmed(failure),
        (None, Some(failure)) => Stop::Failed(failure),
        (None, None) => Stop::Stopped,
    }
}

/// Stops `key` for the `up` that follows to start it again. That `up` refuses a name the engine
/// still holds, and is the one to report it if the wait here runs out.
///
/// iii fx: gives the error of a sealed stop the adapter did not confirm. The run may still hold
/// its grants: that `up` must not start `key` (see [`held_by_unconfirmed_stops`]). A confirmed
/// stop of a run that failed for a reason no retry changes gives that error too, and that `up`
/// still starts `key`.
pub(crate) async fn stop_for_up(
    ctx: &LifecycleCtx<'_>,
    children: &mut Children,
    records: &mut BTreeMap<String, ChildRecord>,
    key: &str,
) -> Option<ComposeError> {
    let stop = stop_one(ctx, children, records, key).await;
    if !matches!(stop, Stop::Unconfirmed(_)) {
        let _ = await_name_release(ctx, key).await;
    }
    stop.into_error(key)
}

/// [`stop_for_up`] of a worker that an edit changes: as its restart does, it revokes a sealed run
/// as reconfigured and stops the VM it runs in, which that `up` must boot anew.
pub(crate) async fn stop_edited_for_up(
    ctx: &LifecycleCtx<'_>,
    children: &mut Children,
    records: &mut BTreeMap<String, ChildRecord>,
    key: &str,
) -> Option<ComposeError> {
    let error = stop_leaving_vm(ctx, children, records, key).await;
    if !holds_unconfirmed_stop(records.get(key)) {
        let _ = await_name_release(ctx, key).await;
    }
    error
}

/// Stops `key` and the VM it runs in, against `ctx`, the declaration it ran: for an edit that
/// moves it out of its VM, whose next start does not look for that VM. A sealed run is revoked as
/// reconfigured. As in a `down`, a VM of a sealed worker whose stop the adapter did not confirm is
/// an error.
pub(crate) async fn stop_leaving_vm(
    ctx: &LifecycleCtx<'_>,
    children: &mut Children,
    records: &mut BTreeMap<String, ChildRecord>,
    key: &str,
) -> Option<ComposeError> {
    let stop = stop_one_for(
        ctx,
        children,
        records,
        key,
        iii_sandbox_contract::SealRevokeReason::Reconfigure,
    )
    .await;
    if !matches!(stop, Stop::Unconfirmed(_)) {
        let vm = crate::sandbox::stop_own_vm(ctx, key).await;
        let sealed = ctx
            .file
            .containers
            .get(key)
            .is_some_and(|container| container.fx.sealed);
        if let crate::sandbox::VmStop::Unconfirmed(not_ended) = vm
            && sealed
        {
            let error = earlier_run_unconfirmed(key, &not_ended);
            record_unconfirmed(records, key, &error);
            return Some(error);
        }
    }
    stop.into_error(key)
}

/// iii fx: the containers of `results` whose sealed stop the adapter did not confirm, or whose
/// sealed start it did not answer, and what starts after each. They may still run, so no `up`
/// starts them.
pub(crate) fn held_by_unconfirmed_stops<'a>(
    file: &ComposeFile,
    results: impl IntoIterator<Item = &'a ContainerResult>,
) -> std::collections::BTreeSet<String> {
    let mut held = std::collections::BTreeSet::new();
    for result in results {
        if result.error.as_ref().is_some_and(leaves_a_boot) {
            held.insert(result.container.clone());
            held.extend(dag::transitive_dependents(file, &result.container));
        }
    }
    held
}

/// iii fx: stops `key`, which starts after a sealed run whose stop the adapter did not confirm
/// (see [`held_by_unconfirmed_stops`]), for an operation that would restart it. Its replacement
/// does not start. With no child here, an unconfirmed stop of its own is settled, as `down` does.
pub(crate) async fn stop_held(
    ctx: &LifecycleCtx<'_>,
    children: &mut Children,
    records: &mut BTreeMap<String, ChildRecord>,
    key: &str,
    operation_id: String,
) -> OpResult {
    let (changed, error) = match stop_one(ctx, children, records, key).await {
        Stop::Absent if holds_unconfirmed_stop(records.get(key)) => {
            let boot = records
                .get(key)
                .and_then(|record| record.sealed_run.clone());
            let stop = settle_unconfirmed_stop(ctx, key, boot.as_ref()).await;
            let changed = !matches!(stop, Stop::Unconfirmed(_));
            let error = stop.into_error(key);
            if let Some(error) = &error {
                record_unconfirmed(records, key, error);
                // A settled stop leaves no boot to ask about.
                if error.code() != crate::fx::seal::checks::STOP_UNCONFIRMED
                    && let Some(record) = records.get_mut(key)
                {
                    record.sealed_run = None;
                }
            }
            (changed, error)
        }
        stop => (!matches!(stop, Stop::Absent), stop.into_error(key)),
    };
    match &error {
        Some(error) => report_stop_failed(&operation_id, key, error).await,
        None => {
            report::stopped(key);
            emit(
                &operation_id,
                key,
                "stopped",
                "held: it starts after a sealed run whose stop is not confirmed",
            )
            .await;
        }
    }
    let error = error.as_ref().map(OpError::from);
    OpResult {
        operation_id,
        status: if error.is_some() {
            OpStatus::Failed
        } else {
            OpStatus::Ok
        },
        changed,
        containers: vec![ContainerResult {
            container: key.to_string(),
            state: if error.is_some() {
                ChildStatus::Failed
            } else {
                ChildStatus::Stopped
            },
            changed,
            error: error.clone(),
        }],
        primary_error: error,
    }
}

/// iii fx: the stops that [`stop_for_up`] could not confirm, or whose run failed for a reason no
/// retry changes, as one failed operation.
pub(crate) fn unconfirmed_stops_op(
    operation_id: String,
    stops: &[(String, ComposeError)],
) -> Option<OpResult> {
    let (_, first) = stops.first()?;
    Some(OpResult {
        operation_id,
        status: OpStatus::Failed,
        changed: true,
        containers: stops
            .iter()
            .map(|(key, error)| ContainerResult {
                container: key.clone(),
                state: ChildStatus::Failed,
                changed: true,
                error: Some(OpError::from(error)),
            })
            .collect(),
        primary_error: Some(OpError::from(first)),
    })
}

/// [`up_until_shutdown`] of every container but `held`.
pub(crate) async fn up_except_until_shutdown(
    ctx: &LifecycleCtx<'_>,
    children: &mut Children,
    records: &mut BTreeMap<String, ChildRecord>,
    held: &std::collections::BTreeSet<String>,
    operation_id: String,
    shutdown: crate::shutdown::ShutdownSignal,
) -> Option<OpResult> {
    if held.is_empty() {
        return up_until_shutdown(ctx, children, records, None, operation_id, shutdown).await;
    }
    let targets: Vec<&str> = ctx
        .file
        .containers
        .keys()
        .filter(|key| !held.contains(*key))
        .map(String::as_str)
        .collect();
    up_targets_until_shutdown(ctx, children, records, &targets, operation_id, shutdown).await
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
    let mut failed_stops = BTreeMap::new();
    for vm in vms.iter().rev() {
        if let Some(error) = stop_for_up(ctx, children, records, vm).await {
            failed_stops.insert(vm.clone(), error);
        }
    }
    for vm in vms {
        // iii fx: a sealed stop that is unconfirmed, or whose run failed for a reason no retry
        // changes, keeps its record and its code.
        let error = match failed_stops.remove(vm) {
            Some(error) => error,
            None => {
                let error = ComposeError::SpawnFailed {
                    container: vm.clone(),
                    message: format!("its sandbox adapter '{adapter}' did not come back"),
                };
                record_start_failure(ctx, records, vm, &error);
                error
            }
        };
        let fails = fails_operation(ctx.file, vm, &error);
        let error = OpError::from(&error);
        if fails {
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
/// it: the adapter's token and roots, a bundle's package directory, the trust ceiling and effect sets
/// (`III_FX`), and what `iii call sandbox::start` and `iii call sandbox::build` read.
/// `diagnose` reports empty values, as a start does.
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
    // `env_file` adds names after validation. Only the user's own names count: Compose adds its
    // `III_*` variables below, and the seal drops them from the guest.
    if container.fx.sealed
        && let Some(name) = user_env
            .keys()
            .find(|name| crate::fx::seal::guest_env::is_reserved_sealed_env(name))
    {
        return Err(ComposeError::FxSealedReservedEnv {
            container: key.to_string(),
            name: name.clone(),
        });
    }
    crate::sandbox::layer_adapter_env(
        ctx.file,
        key,
        ctx.sandbox_token,
        ctx.package_cache,
        &mut user_env,
    )?;
    crate::sandbox::layer_package_env(ctx.file, key, &mut user_env)?;
    crate::fx::trust::layer_fx_env(ctx.file, key, &mut user_env);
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

/// iii fx: the `III_INTERFACE` of container `key`, the `interface.json` of its worker's
/// directory, or empty when the directory has none. `None` leaves the SDK to find the file from
/// its program: for a VM, whose guest has no host path, and for a worker with no directory here.
pub(crate) fn interface_env(
    compose_file: &std::path::Path,
    key: &str,
    container: &Container,
) -> Option<String> {
    if crate::sandbox::runs_in_vm(container) {
        return None;
    }
    let dir = crate::build_step::worker_dir(compose_file, key, container);
    if !dir.is_dir() {
        return None;
    }
    let file = dir.join("interface.json");
    if !file.is_file() {
        return Some(String::new());
    }
    let file = file.canonicalize().unwrap_or(file);
    Some(file.to_string_lossy().into_owned())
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
        crate::sandbox::check_vm_library(ctx.file, key, &user_env)?;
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
/// locks no package and has no `.iii/workers/` has nothing to match. The directory of a container
/// of `keep` stays as it is, whatever the lock says: its worker still runs from it.
pub(crate) async fn materialize_packages(
    compose_file: &std::path::Path,
    package_cache: &std::path::Path,
    lock: &crate::lockfile::PreparedLock,
    keep: &std::collections::BTreeSet<String>,
) -> Result<()> {
    let compose_file = crate::spawn::canonical_compose_file(compose_file);
    let compose_dir = compose_file.parent().unwrap_or(std::path::Path::new("."));
    let workers = crate::build_record::workers_root(compose_dir);
    if lock.packages().next().is_none() && !workers.exists() {
        return Ok(());
    }
    crate::registry::materialize_project_checked(compose_dir, package_cache, lock, keep, || Ok(()))
        .await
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
        let error = stop_one(ctx, children, records, key).await.into_error(key);
        match &error {
            Some(error) => report_stop_failed(operation_id, key, error).await,
            None => {
                report::rolled_back(key);
                emit(operation_id, key, "rolled_back", "rolled back").await;
            }
        }
        if let Some(result) = results.iter_mut().find(|r| &r.container == key) {
            result.changed = false;
            match error {
                // iii fx: an unconfirmed stop of a sealed run: it may still run.
                Some(error) => {
                    result.state = ChildStatus::Failed;
                    result.error = Some(OpError::from(&error));
                }
                None => result.state = ChildStatus::Stopped,
            }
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
    /// What the start injects: defaults, the active value, then the override. `None` for none.
    pub value: Option<serde_yaml::Value>,
    /// iii fx, a sealed start only: the same without the active value (defaults, then the
    /// override), the one a grant of the seal may come from. `None` for none.
    pub grant_value: Option<serde_yaml::Value>,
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

/// iii fx: the workers that the file seals and that can serve a function in `default`.
fn sealed_in_default<'a>(ctx: &LifecycleCtx<'a>) -> Vec<&'a str> {
    if ctx.project_namespace != crate::engine::DEFAULT_NAMESPACE {
        return Vec::new();
    }
    let sealed = ctx.file.containers.iter();
    let sealed = sealed.filter(|(_, container)| container.fx.sealed);
    sealed.map(|(key, _)| key.as_str()).collect()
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
    if container.fx.sealed
        && let Some(other) = ctx.file.containers.iter().find_map(|(other, sibling)| {
            (other != key
                && sibling
                    .resolved_config_name(ctx.project_namespace, other)
                    .is_ok_and(|theirs| theirs == name))
            .then_some(other)
        })
    {
        return Err(sealed_refusal(
            key,
            crate::fx::seal::checks::Refusal::new(
                crate::fx::seal::checks::CONFIG_SHARED,
                format!(
                    "the container '{other}' has the configuration name {name} too, and its \
                     starts would write the entry of the sealed run; give the sealed worker a \
                     config_name of its own"
                ),
            ),
        ));
    }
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
    let sealed_shipped = container.fx.sealed.then(|| shipped.clone()).flatten();
    // iii fx: a sealed worker may write its own entry, so the active value never places a
    // grant of its next seal (`SealInput::grant_config`).
    let grant_value = container
        .fx
        .sealed
        .then(|| {
            execution_value(resolve_config_value(
                sealed_shipped.clone(),
                None,
                container.config_override.clone(),
            ))
        })
        .flatten();
    let value = resolve_config_value(shipped, fetched, container.config_override.clone());

    // GET supplies the current active value, not a forced reload from disk.
    // Omitting an override keeps that value, including after a worker restart.
    let value = match execution_value(value) {
        // A `--config-function` has the last word, so what it answers is what is checked.
        Some(value) => {
            let sealed = sealed_in_default(ctx);
            Some(ctx.engine.last_word(&name, value, &sealed).await?)
        }
        None => None,
    };
    if container.fx.sealed
        && let Some(value) = &value
    {
        // iii fx: the engine fills a `${VAR}` from its own environment when the worker reads
        // the value, so a sealed start passes only the references the operator writes.
        crate::fx::seal::config_refs::operator_only(
            value,
            sealed_shipped.as_ref(),
            container.config_override.as_ref(),
        )
        .map_err(|refusal| sealed_refusal(key, refusal))?;
    }
    if let Some(value) = &value {
        ctx.engine.set_config(&name, value.clone()).await?;
    }
    Ok(ResolvedConfig {
        name,
        value,
        grant_value,
    })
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

/// iii fx: the compare of container `key` before its spawn ([`crate::fx::start`]), which
/// `shutdown` stops. A start that it refuses or that a stop interrupts runs `post_run` when
/// `pre_run` ran, as a failed readiness does: no child holds what `pre_run` made.
async fn compare_before_spawn(
    ctx: &LifecycleCtx<'_>,
    spawn_ctx: &SpawnCtx<'_>,
    key: &str,
    container: &Container,
    shutdown: Option<&crate::shutdown::ShutdownSignal>,
    operation_id: Option<&str>,
) -> std::result::Result<(), StartFailure> {
    let operation = operation_id.and_then(crate::operation::active);
    let check = crate::fx::start::check(ctx.file, key, container, operation.as_deref());
    let compared = match shutdown {
        Some(signal) => signal.run(check).await,
        None => Some(check.await),
    };
    let failure = match compared {
        Some(Ok(())) => return Ok(()),
        Some(Err(error)) => StartFailure::Failed(error),
        None => StartFailure::Interrupted,
    };
    if container.scripts.pre_run.is_some() {
        fire_post_run(ctx, spawn_ctx, container).await;
    }
    Err(failure)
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
pub(crate) mod tests {
    use std::path::{Path, PathBuf};

    use super::*;

    /// What a [`LifecycleCtx`] borrows: the folder of the test, and its engine.
    pub(crate) struct CtxParts {
        dir: PathBuf,
        url: String,
        pub engine: EngineClient,
        shutdown: crate::shutdown::ShutdownController,
        pub post_runs: hooks::PostRunSupervisor,
        diagnostics: crate::config::EmptyEnvDiagnostics,
        logs: crate::logs::LogStore,
        legacy_vms: std::sync::Mutex<BTreeMap<String, crate::state::VmRecord>>,
    }

    impl CtxParts {
        pub fn new(dir: &Path, url: &str) -> Self {
            Self {
                dir: dir.to_path_buf(),
                url: url.to_string(),
                engine: EngineClient::connect(url, "t", "t"),
                shutdown: Default::default(),
                post_runs: Default::default(),
                diagnostics: Default::default(),
                logs: crate::logs::LogStore::open(dir.join("logs")).unwrap(),
                legacy_vms: Default::default(),
            }
        }

        /// [`Self::new`] with no engine.
        fn offline(dir: &Path) -> Self {
            Self::new(dir, "ws://127.0.0.1:1")
        }

        pub fn ctx<'a>(&'a self, file: &'a ComposeFile) -> LifecycleCtx<'a> {
            LifecycleCtx {
                shutdown: &self.shutdown,
                file,
                engine: &self.engine,
                post_runs: &self.post_runs,
                compose_namespace: "t",
                project_namespace: "shop",
                engine_url: &self.url,
                package_cache: &self.dir,
                logs: &self.logs,
                state_dir: &self.dir,
                sandbox_token: "t",
                empty_env_diagnostics: &self.diagnostics,
                legacy_vms: &self.legacy_vms,
                take_over: None,
            }
        }
    }

    /// A sealed container `api` against a fake engine that holds no worker name, and an engine
    /// Compose does not manage: a sealed start of it is refused before any call.
    struct SealedParts {
        dir: tempfile::TempDir,
        file: ComposeFile,
        with: CtxParts,
    }

    impl SealedParts {
        async fn new() -> Self {
            use crate::sandbox::tests::{answered, not_found};
            Self::with_engine(|function, _| match function {
                "engine::workers::list" => answered(serde_json::json!({ "workers": [] })),
                _ => not_found(),
            })
            .await
        }

        /// [`Self::new`] on a fake engine that gives `answer`.
        async fn with_engine(
            answer: impl Fn(&str, &serde_json::Value) -> serde_json::Value + Send + Sync + 'static,
        ) -> Self {
            let (url, _called) = crate::sandbox::tests::fake_engine_url(answer).await;
            let dir = tempfile::tempdir().unwrap();
            let file = ComposeFile::parse(
                "stop_timeout: 100ms
containers:
  api: {worker: path://./api, fx: {sealed: true}}
",
                dir.path().join("worker-compose.yaml"),
            )
            .unwrap();
            let with = CtxParts::new(dir.path(), &url);
            while !with.engine.is_connected() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            Self { dir, file, with }
        }

        fn ctx(&self) -> LifecycleCtx<'_> {
            self.with.ctx(&self.file)
        }

        /// `api` as a live sealed run of `fake`.
        async fn running(
            fake: &std::sync::Arc<crate::fx::seal::run::tests::Fake>,
        ) -> (Children, BTreeMap<String, ChildRecord>) {
            let child = Child::Sealed(crate::fx::seal::run::tests::started(fake).await);
            let record = ChildRecord::from_child(&child, ChildStatus::Ready);
            (
                BTreeMap::from([("api".to_string(), child)]),
                BTreeMap::from([("api".to_string(), record)]),
            )
        }
    }

    /// iii fx: a restart whose stop of the sealed run is not confirmed stays failed and never
    /// starts the new run (reconfiguration, step 2).
    #[tokio::test]
    async fn a_reconfigure_whose_stop_is_not_confirmed_never_starts_the_new_run() {
        use crate::fx::seal::run::tests::{Fake, refused, revoke_reasons};
        let parts = SealedParts::new().await;
        let ctx = parts.ctx();
        let fake = Fake::with(|name, _, _| {
            (name == iii_sandbox_contract::WORKER_STOP).then(|| refused("S500", false).unwrap())
        });
        let (mut children, mut records) = SealedParts::running(&fake).await;
        let result = restart_one_scoped(
            &ctx,
            &mut children,
            &mut records,
            "api",
            "restart".into(),
            None,
            None,
            true,
            &mut None,
        )
        .await
        .unwrap();
        let unconfirmed = crate::fx::seal::checks::STOP_UNCONFIRMED;
        assert_eq!(result.containers[0].state, ChildStatus::Failed);
        assert_eq!(
            result.containers[0].error.as_ref().unwrap().code,
            unconfirmed,
            "{result:?}"
        );
        assert!(!children.contains_key("api"));
        assert_eq!(records["api"].status, ChildStatus::Failed);
        assert!(
            records["api"]
                .last_error
                .as_deref()
                .is_some_and(|error| error.contains(unconfirmed)),
            "{:?}",
            records["api"]
        );
        assert_eq!(revoke_reasons(&fake), [serde_json::json!("reconfigure")]);
    }

    /// iii fx: `down`, a remove and a rollback report a sealed run whose stop the adapter does
    /// not confirm as failed with `FX_SEAL_STOP_UNCONFIRMED`, not as stopped.
    #[tokio::test]
    async fn down_remove_and_rollback_report_an_unconfirmed_sealed_stop() {
        use crate::fx::seal::run::tests::{Fake, refused};
        let parts = SealedParts::new().await;
        let ctx = parts.ctx();
        let unconfirmed = crate::fx::seal::checks::STOP_UNCONFIRMED;
        let running = || async {
            SealedParts::running(&Fake::with(|name, _, _| {
                (name == iii_sandbox_contract::WORKER_STOP).then(|| refused("S500", false).unwrap())
            }))
            .await
        };
        let failed = |result: &ContainerResult| {
            result.state == ChildStatus::Failed
                && result
                    .error
                    .as_ref()
                    .is_some_and(|error| error.code == unconfirmed)
        };

        let (mut children, mut records) = running().await;
        let result = down(
            &ctx,
            &mut children,
            &mut records,
            None,
            false,
            "down".into(),
        )
        .await;
        assert_eq!(result.status, OpStatus::Failed, "{result:?}");
        assert_eq!(result.primary_error.as_ref().unwrap().code, unconfirmed);
        assert!(failed(&result.containers[0]), "{result:?}");
        assert_eq!(records["api"].status, ChildStatus::Failed);

        let (mut children, mut records) = running().await;
        let result = remove_one(
            &ctx,
            &mut children,
            &mut records,
            "api",
            "remove".into(),
            false,
        )
        .await;
        assert_eq!(result.status, OpStatus::Failed, "{result:?}");
        assert_eq!(result.primary_error.as_ref().unwrap().code, unconfirmed);
        assert!(failed(&result.containers[0]), "{result:?}");

        let (mut children, mut records) = running().await;
        let mut results = vec![ContainerResult {
            container: "api".into(),
            state: ChildStatus::Ready,
            changed: true,
            error: None,
        }];
        rollback(
            &ctx,
            &mut children,
            &mut records,
            &["api".to_string()],
            &TakeOver::default(),
            &mut results,
            "up",
        )
        .await;
        assert!(failed(&results[0]), "{results:?}");
        assert_eq!(records["api"].status, ChildStatus::Failed);
    }

    /// iii fx: a remove of a worker whose sealed stop an earlier `down` did not confirm settles
    /// that stop first. While the adapter does not say that the run ended, the remove fails with
    /// `FX_SEAL_STOP_UNCONFIRMED` and the record stays, so a later operation asks again. A
    /// remove whose own stop is not confirmed keeps the record too.
    #[tokio::test]
    async fn a_remove_after_an_unconfirmed_down_reports_stop_unconfirmed() {
        use crate::fx::seal::run::tests::{Fake, refused};
        let parts = SealedParts::new().await;
        let ctx = parts.ctx();
        let unconfirmed = crate::fx::seal::checks::STOP_UNCONFIRMED;
        let fake = || {
            Fake::with(|name, _, _| {
                (name == iii_sandbox_contract::WORKER_STOP).then(|| refused("S500", false).unwrap())
            })
        };
        let (mut children, mut records) = SealedParts::running(&fake()).await;
        let first = down(
            &ctx,
            &mut children,
            &mut records,
            None,
            false,
            "down".into(),
        )
        .await;
        assert_eq!(first.primary_error.as_ref().unwrap().code, unconfirmed);
        let result = remove_one(
            &ctx,
            &mut children,
            &mut records,
            "api",
            "remove".into(),
            false,
        )
        .await;
        assert_eq!(result.status, OpStatus::Failed, "{result:?}");
        assert_eq!(result.primary_error.as_ref().unwrap().code, unconfirmed);
        assert_eq!(result.containers[0].state, ChildStatus::Failed);
        assert!(holds_unconfirmed_stop(records.get("api")), "{records:?}");

        let (mut children, mut records) = SealedParts::running(&fake()).await;
        let result = remove_one(
            &ctx,
            &mut children,
            &mut records,
            "api",
            "remove".into(),
            false,
        )
        .await;
        assert_eq!(result.primary_error.as_ref().unwrap().code, unconfirmed);
        assert!(holds_unconfirmed_stop(records.get("api")), "{records:?}");
    }

    /// iii fx: a confirmed stop of a run that failed reports the failure only when no retry
    /// changes it, and a restart starts the new run either way.
    #[tokio::test]
    async fn a_failed_sealed_run_fails_its_down_only_when_permanent_and_never_holds_a_restart() {
        use crate::fx::seal::checks::BREACH_NOT_PERSISTED;
        use crate::fx::seal::run::tests::{Fake, is_final, refused};
        let parts = SealedParts::new().await;
        let ctx = parts.ctx();
        let catch_up_fails = |code: &'static str| {
            Fake::with(move |name, payload, _| {
                (name == iii_sandbox_contract::SEAL_EVENTS && !is_final(payload))
                    .then(|| refused(code, false).unwrap())
            })
        };

        let (mut children, mut records) =
            SealedParts::running(&catch_up_fails(BREACH_NOT_PERSISTED)).await;
        let result = down(
            &ctx,
            &mut children,
            &mut records,
            None,
            false,
            "down".into(),
        )
        .await;
        assert_eq!(result.status, OpStatus::Failed, "{result:?}");
        assert_eq!(
            result.primary_error.as_ref().unwrap().code,
            BREACH_NOT_PERSISTED
        );

        let (mut children, mut records) =
            SealedParts::running(&catch_up_fails("FX_SEAL_GAP")).await;
        let result = down(
            &ctx,
            &mut children,
            &mut records,
            None,
            false,
            "down".into(),
        )
        .await;
        assert_ne!(result.status, OpStatus::Failed, "{result:?}");
        assert_eq!(records["api"].status, ChildStatus::Stopped);

        // The stop before an adapter's `up` reports a permanent failure and does not hold.
        let (mut children, mut records) =
            SealedParts::running(&catch_up_fails(BREACH_NOT_PERSISTED)).await;
        let error = stop_for_up(&ctx, &mut children, &mut records, "api").await;
        assert_eq!(error.unwrap().code(), BREACH_NOT_PERSISTED);
        let (mut children, mut records) =
            SealedParts::running(&catch_up_fails("FX_SEAL_GAP")).await;
        assert!(
            stop_for_up(&ctx, &mut children, &mut records, "api")
                .await
                .is_none()
        );

        let (mut children, mut records) =
            SealedParts::running(&catch_up_fails(BREACH_NOT_PERSISTED)).await;
        let result = restart_one_scoped(
            &ctx,
            &mut children,
            &mut records,
            "api",
            "restart".into(),
            None,
            None,
            true,
            &mut None,
        )
        .await
        .unwrap();
        // The new start ran: its own refusal (no managed engine here) is reported.
        let code = result.containers[0]
            .error
            .as_ref()
            .map(|error| error.code.clone());
        assert_eq!(
            code.as_deref(),
            Some(crate::fx::seal::checks::NEEDS_MANAGED_ENGINE),
            "{result:?}"
        );
    }

    /// iii fx: `post_run` runs after a confirmed exit only. A sealed stop the adapter does not
    /// confirm, in a `down` or after a start that did not get ready, runs none.
    #[tokio::test]
    async fn post_run_waits_for_a_confirmed_sealed_stop() {
        use crate::fx::seal::run::tests::{Fake, refused, started};
        let mut parts = SealedParts::new().await;
        std::fs::create_dir_all(parts.dir.path().join("api")).unwrap();
        parts.file.stop_timeout = Duration::from_secs(5);
        let api = parts.file.containers.get_mut("api").unwrap();
        api.scripts.post_run = Some("echo x >> post_run".into());
        api.startup_timeout = Duration::from_millis(50);
        let ctx = parts.ctx();
        let unconfirmed = || {
            Fake::with(|name, _, _| {
                (name == iii_sandbox_contract::WORKER_STOP).then(|| refused("S500", false).unwrap())
            })
        };
        let start = StartSpec::Shell("true".into());
        let env = BTreeMap::new();
        let spawn_ctx = SpawnCtx {
            engine_url: &parts.with.url,
            namespace: "shop",
            compose_namespace: "t",
            compose_file: &parts.file.path,
            container_key: "api",
            start: &start,
            config_name: None,
            working_dir: &parts.dir.path().join("api"),
            user_env: &env,
        };

        let (mut children, mut records) = SealedParts::running(&unconfirmed()).await;
        let down_result = down(
            &ctx,
            &mut children,
            &mut records,
            None,
            false,
            "down".into(),
        )
        .await;
        assert_eq!(down_result.status, OpStatus::Failed, "{down_result:?}");
        let child = Child::Sealed(started(&unconfirmed()).await);
        let container = &ctx.file.containers["api"];
        let baseline = Default::default();
        await_ready(
            &ctx,
            &spawn_ctx,
            "api",
            container,
            &child,
            &baseline,
            Beside::None,
            None,
            None,
        )
        .await
        .unwrap_err();
        parts.with.post_runs.shutdown().await;
        let runs = || {
            std::fs::read_to_string(parts.dir.path().join("api/post_run"))
                .map_or(0, |text| text.lines().count())
        };
        assert_eq!(runs(), 0, "post_run ran before a confirmed exit");

        // A confirmed stop runs it, as before.
        let post_runs = hooks::PostRunSupervisor::default();
        let ctx = LifecycleCtx {
            post_runs: &post_runs,
            ..parts.ctx()
        };
        let (mut children, mut records) = SealedParts::running(&Fake::new()).await;
        let down_result = down(
            &ctx,
            &mut children,
            &mut records,
            None,
            false,
            "down".into(),
        )
        .await;
        assert_eq!(down_result.status, OpStatus::Ok, "{down_result:?}");
        post_runs.shutdown().await;
        assert_eq!(runs(), 1);
    }

    /// iii fx: an unconfirmed sealed stop fails the restart even of a `required: false`
    /// container: the run may still hold its grants.
    #[tokio::test]
    async fn an_unconfirmed_sealed_stop_fails_the_restart_of_an_optional_container() {
        use crate::fx::seal::run::tests::{Fake, refused};
        let mut parts = SealedParts::new().await;
        parts.file.containers.get_mut("api").unwrap().required = false;
        let ctx = parts.ctx();
        let fake = Fake::with(|name, _, _| {
            (name == iii_sandbox_contract::WORKER_STOP).then(|| refused("S500", false).unwrap())
        });
        let (mut children, mut records) = SealedParts::running(&fake).await;
        let result = restart_one(&ctx, &mut children, &mut records, "api", "restart".into()).await;
        let unconfirmed = crate::fx::seal::checks::STOP_UNCONFIRMED;
        assert_eq!(result.status, OpStatus::Failed, "{result:?}");
        assert_eq!(result.primary_error.as_ref().unwrap().code, unconfirmed);
    }

    /// iii fx: a failed start whose sealed run became ready names that run in the record, in place
    /// of the earlier one, for `compose::status`. A failed start with no ready run keeps the
    /// earlier one.
    #[tokio::test]
    async fn a_failed_start_names_its_ready_sealed_run() {
        use crate::fx::seal::run::tests::{Fake, started};
        let parts = SealedParts::new().await;
        let ctx = parts.ctx();
        let child = Child::Sealed(started(&Fake::new()).await);
        let mut records = BTreeMap::from([(
            "api".to_string(),
            record_of(&ctx, &child, ChildStatus::Stopped),
        )]);
        let earlier = records["api"].last_sealed_run.clone();
        assert!(earlier.is_some());
        child.stop(Duration::ZERO).await;
        let error = ComposeError::SpawnFailed {
            container: "api".into(),
            message: "no".into(),
        };

        record_start_failure(&ctx, &mut records, "api", &error);
        record_failed_run(&mut records, "api", None);
        assert_eq!(records["api"].last_sealed_run, earlier);

        let failed: iii_sandbox_contract::SealRun = serde_json::from_value(serde_json::json!({
            "vm_id": "vm-1", "instance": 2, "seal_id": "b".repeat(32),
        }))
        .unwrap();
        record_start_failure(&ctx, &mut records, "api", &error);
        record_failed_run(&mut records, "api", Some(failed.clone()));
        assert_eq!(records["api"].status, ChildStatus::Failed);
        assert_eq!(records["api"].sealed_run, None);
        assert_eq!(records["api"].last_sealed_run, Some(failed));
    }

    /// iii fx: the record of a sealed run holds its exact boot, at the project's adapter.
    #[tokio::test]
    async fn the_record_of_a_sealed_run_holds_its_exact_boot() {
        use crate::fx::seal::run::tests::{Fake, started};
        let parts = SealedParts::new().await;
        let child = Child::Sealed(started(&Fake::new()).await);
        let record = record_of(&parts.ctx(), &child, ChildStatus::Ready);
        assert_eq!(record.sealed_run, Some(exact_boot()));
        child.stop(Duration::ZERO).await;
    }

    /// The boot that the fake adapter of `run::tests` gives a sealed run.
    fn exact_boot() -> crate::state::VmRecord {
        crate::state::VmRecord {
            adapter: "sandbox-libkrun".into(),
            namespace: "shop".into(),
            vm_id: "vm-1".into(),
            instance: 1,
        }
    }

    /// iii fx: an unconfirmed sealed stop whose record holds its exact boot ends only when the
    /// adapter says that this boot ended: an S504 for the boot derived from the state key does
    /// not end it. A record without the boot keeps that derived probe (see
    /// `a_second_down_keeps_an_unconfirmed_sealed_stop_until_the_adapter_says_it_ended`).
    #[tokio::test]
    async fn an_unconfirmed_sealed_stop_with_its_exact_boot_ends_only_with_that_boot() {
        use crate::fx::seal::run::tests::{Fake, refused};
        use crate::sandbox::tests::{answered, not_found};
        use std::sync::atomic::{AtomicBool, Ordering};
        let ended = std::sync::Arc::new(AtomicBool::new(false));
        let says_ended = ended.clone();
        let mut parts = SealedParts::with_engine(move |function, data| {
            let exact = data["vm_id"] == "vm-1" && data["instance"] == 1;
            match function {
                "engine::workers::list" => answered(serde_json::json!({ "workers": [] })),
                "sandbox-libkrun::worker::stop" | "sandbox-libkrun::worker::status" => {
                    if !exact || says_ended.load(Ordering::SeqCst) {
                        crate::sandbox::tests::refused(
                            iii_sandbox_contract::SandboxErrorCode::S504,
                            0,
                        )
                    } else {
                        not_found()
                    }
                }
                _ => not_found(),
            }
        })
        .await;
        parts.file.containers.get_mut("api").unwrap().scripts.run =
            Some("iii call sandbox::start worker=api".into());
        let ctx = parts.ctx();
        let fake = Fake::with(|name, _, _| {
            (name == iii_sandbox_contract::WORKER_STOP).then(|| refused("S500", false).unwrap())
        });
        let (mut children, mut records) = SealedParts::running(&fake).await;
        records.get_mut("api").unwrap().sealed_run = Some(exact_boot());
        let unconfirmed = crate::fx::seal::checks::STOP_UNCONFIRMED;
        let first = down(
            &ctx,
            &mut children,
            &mut records,
            None,
            false,
            "down-1".into(),
        )
        .await;
        assert_eq!(first.primary_error.as_ref().unwrap().code, unconfirmed);
        assert_eq!(records["api"].sealed_run, Some(exact_boot()));

        let second = down(
            &ctx,
            &mut children,
            &mut records,
            None,
            false,
            "down-2".into(),
        )
        .await;
        assert_eq!(second.status, OpStatus::Failed, "{second:?}");
        assert_eq!(second.primary_error.as_ref().unwrap().code, unconfirmed);
        assert_eq!(records["api"].sealed_run, Some(exact_boot()));

        // The run ended, and its final evidence was never sent.
        ended.store(true, Ordering::SeqCst);
        let third = down(
            &ctx,
            &mut children,
            &mut records,
            None,
            false,
            "down-3".into(),
        )
        .await;
        assert_eq!(
            third.primary_error.as_ref().unwrap().code,
            crate::fx::seal::checks::EVIDENCE_UNDELIVERED,
            "{third:?}"
        );
        assert!(!holds_unconfirmed_stop(records.get("api")));
        assert_eq!(records["api"].sealed_run, None);
    }

    /// iii fx: a settle of a sealed stop that the adapter did not confirm sends no final evidence
    /// page. Once the adapter says that the run ended, `down` and a remove report
    /// `FX_SEAL_EVIDENCE_UNDELIVERED`, and a restart or an `up` start the worker anyway.
    #[tokio::test]
    async fn a_settled_unconfirmed_stop_without_its_final_page_is_undelivered() {
        use crate::fx::seal::checks::{
            EVIDENCE_UNDELIVERED, NEEDS_MANAGED_ENGINE, STOP_UNCONFIRMED,
        };
        use crate::sandbox::tests::{answered, not_found};
        let parts = SealedParts::with_engine(|function, data| match function {
            "engine::workers::list" => answered(serde_json::json!({ "workers": [] })),
            "sandbox-libkrun::worker::stop" | "sandbox-libkrun::worker::status"
                if data["vm_id"] == "vm-1" =>
            {
                crate::sandbox::tests::refused(iii_sandbox_contract::SandboxErrorCode::S504, 0)
            }
            _ => not_found(),
        })
        .await;
        let ctx = parts.ctx();
        let held = || {
            BTreeMap::from([(
                "api".to_string(),
                ChildRecord {
                    pid: None,
                    birth: None,
                    vm: None,
                    status: ChildStatus::Failed,
                    started_at: 0,
                    last_error: Some(format!("{STOP_UNCONFIRMED}: the stop was not confirmed")),
                    sealed_run: Some(exact_boot()),
                    last_sealed_run: None,
                    ceiling: None,
                    started: None,
                    update_pending: false,
                },
            )])
        };
        let undelivered = |error: Option<&OpError>| {
            error.is_some_and(|error| {
                error.code == EVIDENCE_UNDELIVERED && error.message.contains("final evidence")
            })
        };
        let started = |result: &OpResult| {
            result.containers[0]
                .error
                .as_ref()
                .map(|error| error.code.clone())
                == Some(NEEDS_MANAGED_ENGINE.to_string())
        };

        let mut records = held();
        let result = down(
            &ctx,
            &mut Children::new(),
            &mut records,
            None,
            false,
            "down".into(),
        )
        .await;
        assert_eq!(result.status, OpStatus::Failed, "{result:?}");
        assert!(undelivered(result.primary_error.as_ref()), "{result:?}");
        assert!(!holds_unconfirmed_stop(records.get("api")), "{records:?}");
        assert_eq!(records["api"].status, ChildStatus::Failed);
        assert_eq!(records["api"].sealed_run, None);

        let mut records = held();
        let result = remove_one(
            &ctx,
            &mut Children::new(),
            &mut records,
            "api",
            "remove".into(),
            false,
        )
        .await;
        assert_eq!(result.status, OpStatus::Failed, "{result:?}");
        assert!(undelivered(result.primary_error.as_ref()), "{result:?}");
        assert!(!records.contains_key("api"), "{records:?}");

        // The new run starts: its own refusal (no managed engine here) is reported.
        let mut records = held();
        let result = restart_one_scoped(
            &ctx,
            &mut Children::new(),
            &mut records,
            "api",
            "restart".into(),
            None,
            None,
            true,
            &mut None,
        )
        .await
        .unwrap();
        assert!(started(&result), "{result:?}");

        let mut records = held();
        let result = up(&ctx, &mut Children::new(), &mut records, None, "up".into()).await;
        assert!(started(&result), "{result:?}");
    }

    /// iii fx: a sealed start stops a run of the worker left from before. When the adapter does
    /// not confirm that stop, the start goes no further.
    #[tokio::test]
    async fn a_sealed_start_does_not_go_on_past_an_earlier_run_that_did_not_stop() {
        use crate::sandbox::tests::{answered, not_found, refused, status};
        let mut parts = SealedParts::with_engine(|function, data| match function {
            "engine::workers::list" => answered(serde_json::json!({
                "workers": [{ "name": "api", "namespace": "shop" }]
            })),
            "sandbox-libkrun::adapter::info" => answered(serde_json::json!({
                "adapter": "sandbox-libkrun", "adapter_version": "0.6.0",
                "contract": {"major": 1, "minor": 8},
                "features": [iii_sandbox_contract::FEATURE_WORKER_SEAL],
            })),
            // The boot probe names live instance 7, which runs.
            "sandbox-libkrun::worker::status" if data["instance"] == 0 => {
                refused(iii_sandbox_contract::SandboxErrorCode::S503, 7)
            }
            "sandbox-libkrun::worker::status" => {
                answered(status(iii_sandbox_contract::State::Running, None, None))
            }
            // No answer to the stop.
            _ => not_found(),
        })
        .await;
        parts.file.containers.get_mut("api").unwrap().scripts.run =
            Some("iii call sandbox::start worker=api".into());
        parts
            .with
            .engine
            .set_seal_control(crate::managed_engine::SealControl::for_tests(
                parts.dir.path(),
            ));
        let error = sealed_preflight(&parts.ctx(), "api").await.unwrap_err();
        assert_eq!(
            error.code(),
            crate::fx::seal::checks::STOP_UNCONFIRMED,
            "{error}"
        );
    }

    /// iii fx: a supervised attempt that ends with an unconfirmed sealed stop records the hold
    /// itself, so a shutdown that skips the supervisor's cascade does not lose it. Any other
    /// failure only notes its error: the supervisor decides the state.
    #[test]
    fn a_supervised_attempt_with_an_unconfirmed_stop_records_the_hold() {
        use crate::fx::seal::checks::{Refusal, START_REFUSED, STOP_UNCONFIRMED};
        let record = |status| ChildRecord {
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
        };
        let failed = |code| sealed_refusal("api", Refusal::new(code, "the attempt failed"));

        let mut records = BTreeMap::from([("api".to_string(), record(ChildStatus::Stopped))]);
        record_supervised_failure(&mut records, "api", &failed(STOP_UNCONFIRMED));
        assert!(holds_unconfirmed_stop(records.get("api")), "{records:?}");

        let mut records = BTreeMap::from([("api".to_string(), record(ChildStatus::Restarting))]);
        record_supervised_failure(&mut records, "api", &failed(START_REFUSED));
        assert_eq!(records["api"].status, ChildStatus::Restarting);
        assert!(records["api"].last_error.is_some());

        // A start the adapter did not answer keeps its code and holds its boot.
        let mut records = BTreeMap::from([("api".to_string(), record(ChildStatus::Restarting))]);
        record_supervised_failure(
            &mut records,
            "api",
            &boot_may_still_run(failed(START_REFUSED)),
        );
        assert!(holds_unconfirmed_stop(records.get("api")), "{records:?}");
    }

    /// iii fx: only the code where Compose writes it holds a stop: not the same text as a name
    /// inside another refusal, such as an env name that `FX_SEAL_OPERATOR_PLANE` quotes.
    #[test]
    fn a_quoted_code_in_a_refusal_holds_no_stop() {
        use crate::fx::seal::checks::{OPERATOR_PLANE, Refusal, START_REFUSED, STOP_UNCONFIRMED};
        let failed = |error: String| ChildRecord {
            pid: None,
            birth: None,
            vm: None,
            status: ChildStatus::Failed,
            started_at: 0,
            last_error: Some(error),
            sealed_run: None,
            last_sealed_run: None,
            ceiling: None,
            started: None,
            update_pending: false,
        };
        let refusal =
            |code, reason: String| sealed_refusal("api", Refusal::new(code, reason)).to_string();
        let quoted = refusal(
            OPERATOR_PLANE,
            format!(
                "1 destination(s) of the seal reach the engine or the host's loopback: \
                 localhost:5432 from env {STOP_UNCONFIRMED} (the host's loopback). A sealed \
                 worker reaches the engine through its sealed listener only"
            ),
        );
        assert!(!holds_unconfirmed_stop(Some(&failed(quoted))));
        for held in [
            refusal(STOP_UNCONFIRMED, "the attempt failed".into()),
            refusal(
                START_REFUSED,
                format!("no answer{}", boot_may_still_run_text()),
            ),
            format!("{STOP_UNCONFIRMED}: the adapter did not confirm the stop"),
            format!("{START_REFUSED}: no answer; {STOP_UNCONFIRMED}: the boot may still run"),
        ] {
            assert!(
                holds_unconfirmed_stop(Some(&failed(held.clone()))),
                "{held}"
            );
        }
    }

    /// iii fx: only the code that an error starts with makes it permanent, not one that a reason
    /// quotes (an env name, for one).
    #[test]
    fn a_quoted_code_in_a_refusal_is_no_permanent_error() {
        use crate::fx::seal::checks::{OPERATOR_PLANE, Refusal, START_REFUSED, STOP_UNCONFIRMED};
        let failed = |error: String| ChildRecord {
            pid: None,
            birth: None,
            vm: None,
            status: ChildStatus::Failed,
            started_at: 0,
            last_error: Some(error),
            sealed_run: None,
            last_sealed_run: None,
            ceiling: None,
            started: None,
            update_pending: false,
        };
        let refusal =
            |code, reason: String| sealed_refusal("api", Refusal::new(code, reason)).to_string();
        let quoted = refusal(
            START_REFUSED,
            format!("the adapter said {OPERATOR_PLANE}: not a real refusal"),
        );
        assert!(!holds_permanent_error(Some(&failed(quoted))));
        for held in [
            refusal(OPERATOR_PLANE, "reach the host".into()),
            refusal(STOP_UNCONFIRMED, "the attempt failed".into()),
            format!("{OPERATOR_PLANE}: reach the host"),
            format!("{START_REFUSED}: no answer{}", boot_may_still_run_text()),
        ] {
            assert!(holds_permanent_error(Some(&failed(held.clone()))), "{held}");
        }
    }

    /// iii fx: a sealed container with an `III_*` name in its `env_file` is refused when its
    /// environment resolves; the `III_*` names that Compose adds do not count, and an unsealed
    /// container keeps its own.
    #[tokio::test]
    async fn a_sealed_container_refuses_an_iii_name_of_its_env_file_only() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("bad.env"), "III_CUSTOM=x\n").unwrap();
        std::fs::write(dir.path().join("good.env"), "OWN=x\n").unwrap();
        let file = ComposeFile::parse(
            "containers:\n  \
               bad: {worker: path://./bad, scripts: {run: ./bad}, fx: {sealed: true}, env_file: [bad.env]}\n  \
               good: {worker: path://./good, scripts: {run: ./good}, fx: {sealed: true}, env_file: [good.env]}\n  \
               plain: {worker: path://./plain, scripts: {run: ./plain}, env_file: [bad.env]}\n",
            dir.path().join("worker-compose.yaml"),
        )
        .unwrap();
        let parts = CtxParts::offline(dir.path());
        let ctx = parts.ctx(&file);
        let env = |key: &str| container_env(&ctx, key, &file.containers[key], false);
        let error = env("bad").unwrap_err();
        assert_eq!(error.code(), "FX_SEALED_RESERVED_ENV", "{error}");
        assert!(env("good").is_ok());
        assert!(env("plain").is_ok());
    }

    /// iii fx: a boot that may still run fails the operation for any container, as an
    /// unconfirmed stop does, and holds what starts after it; its error keeps the start's code.
    /// Only the text that Compose adds says so, not the same code inside another message.
    #[test]
    fn a_boot_that_may_still_run_fails_the_operation_for_any_container() {
        use crate::fx::seal::checks::{Refusal, START_REFUSED, STOP_UNCONFIRMED};
        let file = ComposeFile::parse(
            "containers:\n  api: {worker: path://./api, required: false, fx: {sealed: true}}\n  \
             web: {worker: path://./web, required: false, start_after: [api]}\n",
            "/srv/app/worker-compose.yaml",
        )
        .unwrap();
        let refused = sealed_refusal("api", Refusal::new(START_REFUSED, "no answer"));
        assert!(!fails_operation(&file, "api", &refused));
        let held = boot_may_still_run(refused);
        assert_eq!(held.code(), START_REFUSED);
        assert!(fails_operation(&file, "api", &held), "{held}");
        let result = |error: &ComposeError| ContainerResult {
            container: "api".into(),
            state: ChildStatus::Failed,
            changed: false,
            error: Some(OpError::from(error)),
        };
        assert_eq!(
            held_by_unconfirmed_stops(&file, [&result(&held)]),
            ["api".to_string(), "web".to_string()].into()
        );

        let quoted = sealed_refusal(
            "api",
            Refusal::new(
                START_REFUSED,
                format!("the adapter said: {STOP_UNCONFIRMED} elsewhere"),
            ),
        );
        assert!(!fails_operation(&file, "api", &quoted), "{quoted}");
        assert!(held_by_unconfirmed_stops(&file, [&result(&quoted)]).is_empty());
    }

    /// iii fx: a sealed start that gets no answer from the adapter may have booted. It runs no
    /// `post_run`, and it is retried: a retry goes no further while the adapter still reports
    /// that boot, and goes on once the adapter says that it ended.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_sealed_start_with_no_answer_runs_no_post_run_and_its_retry_waits_for_the_run() {
        use crate::fx::seal::checks::{Refusal, START_REFUSED};
        use crate::sandbox::tests::{answered, not_found, refused, status};
        use iii_sandbox_contract::State;
        use std::sync::atomic::{AtomicBool, Ordering};
        let ended = std::sync::Arc::new(AtomicBool::new(false));
        let boot_ended = ended.clone();
        let mut parts = SealedParts::with_engine(move |function, data| match function {
            "engine::workers::list" => answered(serde_json::json!({ "workers": [] })),
            "sandbox-libkrun::adapter::info" => answered(serde_json::json!({
                "adapter": "sandbox-libkrun", "adapter_version": "0.6.0",
                "contract": {"major": 1, "minor": 8},
                "features": [iii_sandbox_contract::FEATURE_WORKER_SEAL],
            })),
            // The boot that the start with no answer made: live instance 7, still preparing,
            // until the adapter's lease ends it.
            "sandbox-libkrun::worker::status" if data["instance"] == 0 => {
                refused(iii_sandbox_contract::SandboxErrorCode::S503, 7)
            }
            "sandbox-libkrun::worker::status" => answered(status(
                if boot_ended.load(Ordering::SeqCst) {
                    State::Exited
                } else {
                    State::Preparing
                },
                None,
                None,
            )),
            _ => not_found(),
        })
        .await;
        let api = parts.file.containers.get_mut("api").unwrap();
        api.scripts.run = Some("iii call sandbox::start worker=api".into());
        api.scripts.pre_run = Some("true".into());
        api.scripts.post_run = Some("echo x >> post_run".into());
        parts
            .with
            .engine
            .set_seal_control(crate::managed_engine::SealControl::for_tests(
                parts.dir.path(),
            ));
        let working_dir = parts.dir.path().join("api");
        std::fs::create_dir_all(&working_dir).unwrap();
        let ctx = parts.ctx();
        let container = &parts.file.containers["api"];
        let (start, user_env) = (StartSpec::Shell("true".into()), BTreeMap::new());
        let spawn_ctx = SpawnCtx {
            engine_url: ctx.engine_url,
            namespace: ctx.project_namespace,
            compose_namespace: ctx.compose_namespace,
            compose_file: &ctx.file.path,
            container_key: "api",
            start: &start,
            config_name: None,
            working_dir: &working_dir,
            user_env: &user_env,
        };
        let failure = |boot_unknown| SealedStartFailure {
            failure: Box::new(StartFailure::Failed(sealed_refusal(
                "api",
                Refusal::new(START_REFUSED, "the adapter did not answer the sealed start"),
            ))),
            boot_unknown,
        };

        let StartFailure::Failed(error) =
            after_failed_sealed_start(&ctx, &spawn_ctx, container, failure(true)).await
        else {
            panic!("not a failure");
        };
        assert_eq!(error.code(), START_REFUSED, "{error}");
        assert!(retries_start_failure(RestartPolicy::OnFailure, &error));
        // When no retry follows, its record holds the boot.
        let mut records = BTreeMap::new();
        record_start_failure(&ctx, &mut records, "api", &error);
        assert!(holds_unconfirmed_stop(records.get("api")), "{records:?}");
        // The retry waits, retried again, and says why.
        let waiting = sealed_preflight(&ctx, "api").await.unwrap_err();
        assert_eq!(waiting.code(), START_REFUSED, "{waiting}");
        assert!(retries_start_failure(RestartPolicy::OnFailure, &waiting));
        let detail = retry_wait_detail("api", 2, 3, &waiting);
        assert!(
            detail.starts_with("waiting before attempt 2 of 3: ")
                && detail.contains("waiting: an earlier sealed run is not known to have ended"),
            "{detail}"
        );
        // The adapter's lease ended the boot: the next retry goes on.
        ended.store(true, Ordering::SeqCst);
        sealed_preflight(&ctx, "api").await.unwrap();

        // A refusal that says no boot started runs `post_run`, once, and holds nothing.
        let StartFailure::Failed(error) =
            after_failed_sealed_start(&ctx, &spawn_ctx, container, failure(false)).await
        else {
            panic!("not a failure");
        };
        let mut records = BTreeMap::new();
        record_start_failure(&ctx, &mut records, "api", &error);
        assert!(!holds_unconfirmed_stop(records.get("api")), "{records:?}");
        parts.with.post_runs.shutdown().await;
        let runs = std::fs::read_to_string(working_dir.join("post_run"))
            .map_or(0, |text| text.lines().count());
        assert_eq!(runs, 1, "post_run ran for a boot that may still run");
    }

    /// iii fx: the answer of the first sealed start names no run, so a boot of it may still run,
    /// and then the adapter is gone. The retry fails before it can ask for that boot, and the
    /// record still holds it: a `down` does not say `stopped`.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_retry_keeps_the_boot_of_the_first_start() {
        a_boot_is_held_after_its_first_start("1ms").await;
    }

    /// iii fx: as above, and compose shuts down while the start waits for its retry.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_shutdown_in_a_backoff_keeps_the_boot_of_the_first_start() {
        a_boot_is_held_after_its_first_start("60s").await;
    }

    /// The sealed `api`, with more `fields`, behind the adapter `sb`. The engine and the adapter
    /// answer each call of its start, and it registers once sealed; `first` answers before them.
    #[cfg(unix)]
    async fn sealed_api(
        fields: &str,
        first: impl Fn(&str, &serde_json::Value) -> Option<serde_json::Value> + Send + Sync + 'static,
    ) -> (SealedParts, tempfile::TempDir) {
        use crate::sandbox::tests::{answered, not_found, refused, status};
        use serde_json::json;
        use std::sync::atomic::{AtomicBool, Ordering};
        let sealed = AtomicBool::new(false);
        let mut parts = SealedParts::with_engine(move |function, data| {
            if let Some(answer) = first(function, data) {
                return answer;
            }
            match function {
                "sandbox-libkrun::adapter::info" => sealing_adapter_info(),
                "sandbox-libkrun::worker::status" if data["instance"] == 0 => {
                    refused(iii_sandbox_contract::SandboxErrorCode::S504, 0)
                }
                "sandbox-libkrun::worker::status" => {
                    answered(status(iii_sandbox_contract::State::Running, None, None))
                }
                "sandbox-libkrun::worker::start-sealed" => {
                    sealed.store(true, Ordering::SeqCst);
                    let run =
                        json!({"vm_id": "v", "instance": 1, "seal_id": data["seal"]["seal_id"]});
                    answered(json!({"run": run, "boundary": "vm"}))
                }
                "sandbox-libkrun::worker::seal-events" => answered(json!({
                    "run": data["run"], "events": [], "next": data["after"], "dropped": 0,
                })),
                "engine::functions::list" => answered(json!({ "functions": [] })),
                "engine::workers::list" if sealed.load(Ordering::SeqCst) => answered(json!({
                    "workers": [{ "name": "api", "namespace": "shop" }]
                })),
                "engine::workers::list" => answered(json!({ "workers": [] })),
                "configuration::migration-capabilities" => {
                    answered(json!({ "source_priority_archive_revision": 1 }))
                }
                "configuration::migrate" => answered(json!({ "action": "missing" })),
                "configuration::get" => {
                    json!({ "error": { "code": "NOT_FOUND", "message": "none" } })
                }
                "configuration::set" => answered(json!({})),
                "engine::fx::seal::events" => answered(json!({
                    "state": "live", "cursor": data["page"]["next"], "breached": false,
                })),
                name if name.starts_with("engine::fx::seal::") => {
                    answered(json!({ "state": "live", "breached": false }))
                }
                _ => not_found(),
            }
        })
        .await;
        // Not under /tmp: a sealed guest keeps it for itself.
        let root = tempfile::Builder::new()
            .prefix(".seal-retry-")
            .tempdir_in(env!("CARGO_MANIFEST_DIR"))
            .unwrap();
        for (folder, name) in [("api", "api"), ("sb", "sandbox-libkrun")] {
            std::fs::create_dir(root.path().join(folder)).unwrap();
            std::fs::write(
                root.path().join(folder).join("iii.worker.yaml"),
                format!("name: {name}\nscripts: {{start: exit 1}}\n"),
            )
            .unwrap();
        }
        parts.file = ComposeFile::parse(
            &format!(
                "stop_timeout: 100ms\ncontainers:\n  sb: {{worker: path://./sb}}\n  api:\n    \
                 worker: path://./api\n    start_after: [sb]\n    fx: {{sealed: true}}\n    \
                 scripts: {{build: '', run: iii call sandbox::start}}\n    {fields}\n"
            ),
            root.path().join("worker-compose.yaml"),
        )
        .unwrap();
        let control = crate::managed_engine::SealControl::for_tests(parts.dir.path());
        parts.with.engine.set_seal_control(control);
        (parts, root)
    }

    /// With a `delay` of 60 s, compose shuts down in the backoff after the first retry.
    #[cfg(unix)]
    async fn a_boot_is_held_after_its_first_start(delay: &str) {
        use crate::fx::seal::checks::{ADAPTER_UNAVAILABLE, STOP_UNCONFIRMED};
        use crate::sandbox::tests::{answered, not_found};
        use std::sync::atomic::{AtomicBool, Ordering};
        let gone = std::sync::Arc::new(AtomicBool::new(false));
        let retried = std::sync::Arc::new(AtomicBool::new(false));
        let (goes, retries) = (gone.clone(), retried.clone());
        let fields = format!(
            "restart: {{condition: on-failure, max_attempts: 2, delay: {delay}, max_delay: 60s}}"
        );
        let (parts, _root) = sealed_api(&fields, move |function, _| {
            if !function.starts_with("sandbox-libkrun::") {
                return None;
            }
            if goes.load(Ordering::SeqCst) {
                retries.store(true, Ordering::SeqCst);
                return Some(not_found());
            }
            (function == "sandbox-libkrun::worker::start-sealed").then(|| {
                goes.store(true, Ordering::SeqCst);
                answered(serde_json::json!({ "run": null }))
            })
        })
        .await;
        let ctx = parts.ctx();
        let (mut children, mut records) = (Children::new(), BTreeMap::new());

        let shuts_down = delay == "60s";
        let shutdown = async {
            while shuts_down && !retried.load(Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            if shuts_down {
                tokio::time::sleep(Duration::from_secs(1)).await;
                parts.with.shutdown.cancel();
            }
        };
        let up = async {
            let result = up(&ctx, &mut children, &mut records, None, "up".into()).await;
            // In the backoff: the start went on until the shutdown.
            assert_eq!(parts.with.shutdown.signal().requested(), shuts_down);
            result
        };
        let (result, ()) = tokio::join!(up, shutdown);

        assert!(gone.load(Ordering::SeqCst), "no sealed start: {result:?}");
        if !shuts_down {
            let api = |container: &&ContainerResult| container.container == "api";
            let error = result.containers.iter().find(api).unwrap().error.as_ref();
            assert_eq!(error.unwrap().code, ADAPTER_UNAVAILABLE, "{result:?}");
        }
        assert!(holds_unconfirmed_stop(records.get("api")), "{records:?}");
        let down = down(
            &ctx,
            &mut children,
            &mut records,
            None,
            false,
            "down".into(),
        )
        .await;
        assert_eq!(down.status, OpStatus::Failed, "{down:?}");
        let error = down.primary_error.as_ref().unwrap();
        assert_eq!(error.code, STOP_UNCONFIRMED, "{down:?}");
    }

    /// iii fx: a retry that starts the worker again after a boot whose stop was not confirmed
    /// says that the final evidence of that boot never came: in the daemon log, and in the record
    /// of the new run, also when another retry failed between.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_retry_past_a_held_boot_names_its_missing_evidence() {
        use crate::fx::seal::checks::EVIDENCE_UNDELIVERED;
        use crate::sandbox::tests::{answered, not_found};
        use std::sync::atomic::{AtomicU32, Ordering};
        for supervised in [false, true] {
            let starts = AtomicU32::new(0);
            let fields = "restart: {condition: on-failure, max_attempts: 3, delay: 1ms}";
            let (parts, _root) = sealed_api(fields, move |function, _| match function {
                // No run in the answer: a boot of it may still run.
                "sandbox-libkrun::worker::start-sealed"
                    if !supervised && starts.fetch_add(1, Ordering::SeqCst) == 0 =>
                {
                    Some(answered(serde_json::json!({ "run": null })))
                }
                "engine::fx::seal::arm"
                    if supervised && starts.fetch_add(1, Ordering::SeqCst) == 0 =>
                {
                    Some(not_found())
                }
                _ => None,
            })
            .await;
            let ctx = parts.ctx();
            let (mut children, mut records) = (Children::new(), BTreeMap::new());
            let mut errors = Vec::new();
            let start = async {
                if !supervised {
                    up(&ctx, &mut children, &mut records, None, "up".into()).await;
                    return;
                }
                records = held_stop(None);
                records.get_mut("api").unwrap().status = ChildStatus::Restarting;
                for attempt in 1..=2 {
                    let name = "supervisor:api".to_string();
                    restart_one_scoped(
                        &ctx,
                        &mut children,
                        &mut records,
                        "api",
                        name,
                        None,
                        Some((attempt, 2)),
                        true,
                        &mut None,
                    )
                    .await;
                    errors.push(records["api"].last_error.clone().unwrap_or_default());
                }
            };
            let ((), lines) = crate::report::capture_daemon_lines(start).await;
            let api = &records["api"];
            assert_eq!(api.status, ChildStatus::Ready, "{api:?} {lines:?}");
            let named = lines
                .iter()
                .filter(|line| line.contains(EVIDENCE_UNDELIVERED));
            assert_eq!(named.count(), 1, "{lines:?}");
            let error = api.last_error.as_deref().unwrap_or_default();
            assert!(error.starts_with(EVIDENCE_UNDELIVERED), "{api:?}");
            if supervised {
                assert!(errors[0].len() > error.len(), "{errors:?}");
                assert!(errors[0].ends_with(error), "{errors:?}");
            }
            children["api"].stop(Duration::ZERO).await;
        }
    }

    /// iii fx: the `config_override` of a sealed start goes to the engine in the seal's `arm`,
    /// with no key for none. No configuration call has it as a field, or the control token.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_sealed_start_gives_its_override_to_the_arm_only() {
        use serde_json::json;
        for (fields, expected) in [
            (
                "config_override: {token: mine}",
                Some(json!({"token": "mine"})),
            ),
            ("", None),
        ] {
            let calls = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let seen = calls.clone();
            let (parts, _root) = sealed_api(fields, move |function, data| {
                seen.lock()
                    .unwrap()
                    .push((function.to_string(), data.clone()));
                (function == "configuration::get").then(|| {
                    crate::sandbox::tests::answered(
                        json!({"value": {"port": 1, "token": "stored"}}),
                    )
                })
            })
            .await;
            let ctx = parts.ctx();
            let (mut children, mut records) = (Children::new(), BTreeMap::new());
            up(&ctx, &mut children, &mut records, None, "up".into()).await;
            assert_eq!(records["api"].status, ChildStatus::Ready, "{records:?}");
            children["api"].stop(Duration::ZERO).await;

            let secret = ctx
                .engine
                .seal_control()
                .unwrap()
                .secret()
                .as_str()
                .to_owned();
            let calls = calls.lock().unwrap();
            let mut arms = calls
                .iter()
                .filter(|(name, _)| name == "engine::fx::seal::arm");
            let (_, arm) = arms.next().expect("an arm");
            assert_eq!(arm.get("config_override"), expected.as_ref());
            for (name, data) in calls.iter() {
                let control = name.starts_with("engine::fx::seal::");
                assert_eq!(data.to_string().contains(&secret), control, "{name}");
                if name == "configuration::set" {
                    let keys: Vec<_> = data.as_object().unwrap().keys().collect();
                    assert_eq!(keys, ["flush", "id", "value"]);
                }
            }
        }
    }

    /// iii fx: the preflight stops an earlier run that is running, and goes on only once the
    /// adapter confirms that stop. A stop answered with a run that has not ended goes no further.
    #[tokio::test]
    async fn a_sealed_start_goes_on_past_a_running_earlier_run_only_once_its_stop_is_confirmed() {
        use crate::sandbox::tests::{answered, not_found, refused, status};
        use iii_sandbox_contract::State;
        use std::sync::atomic::{AtomicBool, Ordering};
        let confirm = std::sync::Arc::new(AtomicBool::new(false));
        let confirms = confirm.clone();
        let stopped = std::sync::Arc::new(AtomicBool::new(false));
        let stops = stopped.clone();
        let mut parts = SealedParts::with_engine(move |function, data| match function {
            "engine::workers::list" => answered(serde_json::json!({ "workers": [] })),
            "sandbox-libkrun::adapter::info" => answered(serde_json::json!({
                "adapter": "sandbox-libkrun", "adapter_version": "0.6.0",
                "contract": {"major": 1, "minor": 8},
                "features": [iii_sandbox_contract::FEATURE_WORKER_SEAL],
            })),
            "sandbox-libkrun::worker::status" if data["instance"] == 0 => {
                refused(iii_sandbox_contract::SandboxErrorCode::S503, 7)
            }
            "sandbox-libkrun::worker::status" => answered(status(
                if stops.load(Ordering::SeqCst) {
                    State::Exited
                } else {
                    State::Running
                },
                None,
                None,
            )),
            "sandbox-libkrun::worker::stop" if confirms.load(Ordering::SeqCst) => {
                stops.store(true, Ordering::SeqCst);
                answered(status(State::Exited, Some(0), None))
            }
            // The adapter answers the stop, and the run still runs.
            "sandbox-libkrun::worker::stop" => answered(status(State::Running, None, None)),
            _ => not_found(),
        })
        .await;
        parts.file.containers.get_mut("api").unwrap().scripts.run =
            Some("iii call sandbox::start worker=api".into());
        parts
            .with
            .engine
            .set_seal_control(crate::managed_engine::SealControl::for_tests(
                parts.dir.path(),
            ));
        let error = sealed_preflight(&parts.ctx(), "api").await.unwrap_err();
        assert_eq!(
            error.code(),
            crate::fx::seal::checks::STOP_UNCONFIRMED,
            "{error}"
        );
        assert!(!stopped.load(Ordering::SeqCst));

        confirm.store(true, Ordering::SeqCst);
        sealed_preflight(&parts.ctx(), "api").await.unwrap();
        assert!(stopped.load(Ordering::SeqCst), "it went on before the stop");
    }

    /// iii fx: Compose finds an earlier sealed run by the VM id it derives, which only the adapters
    /// it knows give. The same S504 lets a start of `sandbox-libkrun` go on and keeps a start of
    /// another adapter refused, retried, with the reason.
    #[tokio::test]
    async fn only_an_adapter_whose_vm_ids_compose_derives_can_say_no_earlier_run_is_left() {
        use crate::sandbox::tests::{answered, refused};
        for (adapter, goes_on) in [("sandbox-libkrun", true), ("other-vm", false)] {
            let mut parts = SealedParts::with_engine(move |function, _| match function {
                "sandbox-libkrun::adapter::info" => answered(serde_json::json!({
                    "adapter": adapter, "adapter_version": "0.6.0",
                    "contract": {"major": 1, "minor": 8},
                    "features": [iii_sandbox_contract::FEATURE_WORKER_SEAL],
                })),
                // The derived id: the adapter holds no boot of it.
                "sandbox-libkrun::worker::status" => {
                    refused(iii_sandbox_contract::SandboxErrorCode::S504, 0)
                }
                _ => answered(serde_json::json!({ "workers": [] })),
            })
            .await;
            parts.file.containers.get_mut("api").unwrap().scripts.run =
                Some("iii call sandbox::start worker=api".into());
            parts
                .with
                .engine
                .set_seal_control(crate::managed_engine::SealControl::for_tests(
                    parts.dir.path(),
                ));
            let preflight = sealed_preflight(&parts.ctx(), "api").await;
            if goes_on {
                preflight.unwrap();
                continue;
            }
            let error = preflight.unwrap_err();
            assert_eq!(
                error.code(),
                crate::fx::seal::checks::START_REFUSED,
                "{error}"
            );
            assert!(retries_start_failure(RestartPolicy::OnFailure, &error));
            assert!(
                error.to_string().contains(
                    "waiting: an earlier sealed run is not known to have ended; adapter other-vm \
                     cannot prove it"
                ),
                "{error}"
            );
        }
    }

    /// iii fx: Compose reports the adapter ready once it registers as a worker, which can be before
    /// it registers `adapter::info`. A sealed start in that window waits for it, then goes on.
    #[tokio::test]
    async fn a_sealed_start_waits_for_an_adapter_that_registers_adapter_info_late() {
        use crate::sandbox::tests::{answered, not_found, refused};
        use std::sync::atomic::{AtomicUsize, Ordering};
        let asks = std::sync::Arc::new(AtomicUsize::new(0));
        let asked = asks.clone();
        let mut parts = SealedParts::with_engine(move |function, _| match function {
            // `adapter::info` registers after the third ask.
            "sandbox-libkrun::adapter::info" if asked.fetch_add(1, Ordering::SeqCst) < 3 => {
                not_found()
            }
            "sandbox-libkrun::adapter::info" => answered(serde_json::json!({
                "adapter": "sandbox-libkrun", "adapter_version": "0.6.0",
                "contract": {"major": 1, "minor": 8},
                "features": [iii_sandbox_contract::FEATURE_WORKER_SEAL],
            })),
            "sandbox-libkrun::worker::status" => {
                refused(iii_sandbox_contract::SandboxErrorCode::S504, 0)
            }
            _ => answered(serde_json::json!({ "workers": [] })),
        })
        .await;
        parts.file.containers.get_mut("api").unwrap().scripts.run =
            Some("iii call sandbox::start worker=api".into());
        parts
            .with
            .engine
            .set_seal_control(crate::managed_engine::SealControl::for_tests(
                parts.dir.path(),
            ));
        sealed_preflight(&parts.ctx(), "api").await.unwrap();
        assert_eq!(asks.load(Ordering::SeqCst), 4);
    }

    /// The `adapter::info` answer of an adapter that seals.
    fn sealing_adapter_info() -> serde_json::Value {
        crate::sandbox::tests::answered(serde_json::json!({
            "adapter": "sandbox-libkrun", "adapter_version": "0.6.0",
            "contract": {"major": 1, "minor": 8},
            "features": [iii_sandbox_contract::FEATURE_WORKER_SEAL],
        }))
    }

    /// `api` held by a sealed stop that the adapter did not confirm, with `boot` when the record
    /// has the run's exact boot.
    fn held_stop(boot: Option<crate::state::VmRecord>) -> BTreeMap<String, ChildRecord> {
        BTreeMap::from([(
            "api".to_string(),
            ChildRecord {
                pid: None,
                birth: None,
                vm: None,
                status: ChildStatus::Failed,
                started_at: 0,
                last_error: Some(format!(
                    "{}: the stop was not confirmed",
                    crate::fx::seal::checks::STOP_UNCONFIRMED
                )),
                sealed_run: boot,
                last_sealed_run: None,
                ceiling: None,
                started: None,
                update_pending: false,
            },
        )])
    }

    /// iii fx: the adapter can register `worker::status` after `adapter::info`. A sealed start
    /// waits for it too, then goes on.
    #[tokio::test]
    async fn a_sealed_start_waits_for_an_adapter_that_registers_worker_status_late() {
        use crate::sandbox::tests::{answered, not_found, refused};
        use std::sync::atomic::{AtomicUsize, Ordering};
        let asks = std::sync::Arc::new(AtomicUsize::new(0));
        let asked = asks.clone();
        let mut parts = SealedParts::with_engine(move |function, _| match function {
            "sandbox-libkrun::adapter::info" => sealing_adapter_info(),
            // `worker::status` registers after the third ask; the adapter holds no boot.
            "sandbox-libkrun::worker::status" if asked.fetch_add(1, Ordering::SeqCst) < 3 => {
                not_found()
            }
            "sandbox-libkrun::worker::status" => {
                refused(iii_sandbox_contract::SandboxErrorCode::S504, 0)
            }
            _ => answered(serde_json::json!({ "workers": [] })),
        })
        .await;
        parts.file.containers.get_mut("api").unwrap().scripts.run =
            Some("iii call sandbox::start worker=api".into());
        parts
            .with
            .engine
            .set_seal_control(crate::managed_engine::SealControl::for_tests(
                parts.dir.path(),
            ));
        sealed_preflight(&parts.ctx(), "api").await.unwrap();
        // Three unanswered asks and the probe's S504, then the check that no boot ended late.
        assert_eq!(asks.load(Ordering::SeqCst), 5);
    }

    /// iii fx: an `up` after a crash settles a sealed stop that the adapter did not confirm,
    /// right after the adapter starts again. Compose reports the adapter ready once it connects,
    /// which can be before it registers `worker::stop`: the settle waits for it, the new adapter
    /// says that it holds no such boot, and the start goes on.
    #[tokio::test]
    async fn an_up_settles_a_held_stop_at_an_adapter_that_registers_worker_stop_late() {
        use crate::sandbox::tests::{answered, not_found, refused};
        use std::sync::atomic::{AtomicUsize, Ordering};
        let asks = std::sync::Arc::new(AtomicUsize::new(0));
        let asked = asks.clone();
        let parts = SealedParts::with_engine(move |function, _| match function {
            "engine::workers::list" => answered(serde_json::json!({ "workers": [] })),
            // `worker::stop` registers after the third ask.
            "sandbox-libkrun::worker::stop" if asked.fetch_add(1, Ordering::SeqCst) < 3 => {
                not_found()
            }
            "sandbox-libkrun::worker::stop" => {
                refused(iii_sandbox_contract::SandboxErrorCode::S504, 0)
            }
            _ => not_found(),
        })
        .await;
        let ctx = parts.ctx();
        let mut records = held_stop(Some(exact_boot()));
        let result = up(&ctx, &mut Children::new(), &mut records, None, "up".into()).await;
        // Settled: the start went on, to its own refusal (no managed engine here).
        assert_eq!(
            result.containers[0]
                .error
                .as_ref()
                .map(|error| error.code.as_str()),
            Some(crate::fx::seal::checks::NEEDS_MANAGED_ENGINE),
            "{result:?}"
        );
        assert_eq!(asks.load(Ordering::SeqCst), 4);
        assert!(!holds_unconfirmed_stop(records.get("api")), "{records:?}");
    }

    /// iii fx: the wait for `worker::stop` is bounded. An adapter that never registers it does
    /// not say that the run ended: the start fails, the hold stays, and the refusal names the
    /// function.
    #[tokio::test]
    async fn a_held_stop_stays_when_the_adapter_never_registers_worker_stop() {
        use crate::sandbox::tests::{answered, not_found};
        use std::sync::atomic::{AtomicUsize, Ordering};
        let asks = std::sync::Arc::new(AtomicUsize::new(0));
        let asked = asks.clone();
        let parts = SealedParts::with_engine(move |function, _| match function {
            "engine::workers::list" => answered(serde_json::json!({ "workers": [] })),
            "sandbox-libkrun::worker::stop" => {
                asked.fetch_add(1, Ordering::SeqCst);
                not_found()
            }
            _ => not_found(),
        })
        .await;
        let ctx = parts.ctx();
        let mut records = held_stop(Some(exact_boot()));
        let began = std::time::Instant::now();
        let result = up(&ctx, &mut Children::new(), &mut records, None, "up".into()).await;
        let error = result.containers[0].error.as_ref().unwrap();
        assert_eq!(
            error.code,
            crate::fx::seal::checks::STOP_UNCONFIRMED,
            "{result:?}"
        );
        assert!(
            error
                .message
                .contains("the engine had no sandbox-libkrun::worker::stop"),
            "{error:?}"
        );
        assert!(asks.load(Ordering::SeqCst) > 1);
        assert!(began.elapsed() >= crate::sandbox::INFO_RETRY);
        assert!(holds_unconfirmed_stop(records.get("api")), "{records:?}");
        assert_eq!(records["api"].sealed_run, Some(exact_boot()));
    }

    /// iii fx: a settle without the run's exact boot first asks `adapter::info`, which the adapter
    /// can register after it connects: the settle waits for it too.
    #[tokio::test]
    async fn a_settle_without_its_boot_waits_for_a_late_adapter_info() {
        use crate::sandbox::tests::{answered, not_found, refused};
        use std::sync::atomic::{AtomicUsize, Ordering};
        let asks = std::sync::Arc::new(AtomicUsize::new(0));
        let asked = asks.clone();
        let mut parts = SealedParts::with_engine(move |function, _| match function {
            "engine::workers::list" => answered(serde_json::json!({ "workers": [] })),
            // `adapter::info` registers after the third ask.
            "sandbox-libkrun::adapter::info" if asked.fetch_add(1, Ordering::SeqCst) < 3 => {
                not_found()
            }
            "sandbox-libkrun::adapter::info" => sealing_adapter_info(),
            // It holds no boot of `api`.
            "sandbox-libkrun::worker::status" => {
                refused(iii_sandbox_contract::SandboxErrorCode::S504, 0)
            }
            _ => not_found(),
        })
        .await;
        parts.file.containers.get_mut("api").unwrap().scripts.run =
            Some("iii call sandbox::start worker=api".into());
        let ctx = parts.ctx();
        let mut records = held_stop(None);
        let result = down(
            &ctx,
            &mut Children::new(),
            &mut records,
            None,
            false,
            "down".into(),
        )
        .await;
        // Settled: the run ended, and its final evidence was never sent.
        assert_eq!(
            result
                .primary_error
                .as_ref()
                .map(|error| error.code.as_str()),
            Some(crate::fx::seal::checks::EVIDENCE_UNDELIVERED),
            "{result:?}"
        );
        assert_eq!(asks.load(Ordering::SeqCst), 4);
        assert!(!holds_unconfirmed_stop(records.get("api")), "{records:?}");
    }

    /// iii fx: a settle without its boot, at an adapter that never registers `adapter::info`,
    /// keeps the hold, and its refusal says why.
    #[tokio::test]
    async fn a_settle_without_its_boot_names_an_adapter_info_never_registered() {
        use crate::sandbox::tests::{answered, not_found};
        let mut parts = SealedParts::with_engine(|function, _| match function {
            "engine::workers::list" => answered(serde_json::json!({ "workers": [] })),
            _ => not_found(),
        })
        .await;
        parts.file.containers.get_mut("api").unwrap().scripts.run =
            Some("iii call sandbox::start worker=api".into());
        let ctx = parts.ctx();
        let mut records = held_stop(None);
        let result = down(
            &ctx,
            &mut Children::new(),
            &mut records,
            None,
            false,
            "down".into(),
        )
        .await;
        let error = result.primary_error.as_ref().unwrap();
        assert_eq!(
            error.code,
            crate::fx::seal::checks::STOP_UNCONFIRMED,
            "{result:?}"
        );
        assert!(
            error.message.contains("does not answer adapter::info"),
            "{error:?}"
        );
        assert!(holds_unconfirmed_stop(records.get("api")), "{records:?}");
    }

    /// iii fx: when the worker of the project's adapter container is not connected, none of its
    /// functions comes: a settle does not wait for one, so a `down` with the adapter gone does
    /// not wait for each held worker.
    #[tokio::test]
    async fn a_settle_does_not_wait_for_an_adapter_that_is_not_connected() {
        use crate::sandbox::tests::{answered, not_found};
        use std::sync::atomic::{AtomicUsize, Ordering};
        let asks = std::sync::Arc::new(AtomicUsize::new(0));
        let asked = asks.clone();
        let mut parts = SealedParts::with_engine(move |function, _| match function {
            "engine::workers::list" => answered(serde_json::json!({ "workers": [] })),
            "sandbox-libkrun::worker::stop" => {
                asked.fetch_add(1, Ordering::SeqCst);
                not_found()
            }
            _ => not_found(),
        })
        .await;
        parts.file = ComposeFile::parse(
            "stop_timeout: 100ms
containers:
  api: {worker: path://./api, fx: {sealed: true}}
  sb: {worker: package://sandbox-libkrun, version: 1.0.0}
",
            parts.dir.path().join("worker-compose.yaml"),
        )
        .unwrap();
        let ctx = parts.ctx();
        let mut records = held_stop(Some(exact_boot()));
        let began = std::time::Instant::now();
        let result = down(
            &ctx,
            &mut Children::new(),
            &mut records,
            None,
            false,
            "down".into(),
        )
        .await;
        let error = result.primary_error.as_ref().unwrap();
        assert_eq!(
            error.code,
            crate::fx::seal::checks::STOP_UNCONFIRMED,
            "{result:?}"
        );
        assert!(
            error
                .message
                .contains("the engine had no sandbox-libkrun::worker::stop"),
            "{error:?}"
        );
        assert_eq!(asks.load(Ordering::SeqCst), 1);
        assert!(began.elapsed() < crate::sandbox::INFO_RETRY);
        assert!(holds_unconfirmed_stop(records.get("api")), "{records:?}");
    }

    /// iii fx: a sealed start whose probe of an earlier run gets no answer goes no further: no
    /// answer does not say that no run is left. It is retried.
    #[tokio::test]
    async fn a_sealed_start_does_not_go_on_when_the_adapter_cannot_say_no_earlier_run_is_left() {
        use crate::sandbox::tests::{answered, not_found};
        let mut parts = SealedParts::with_engine(|function, _| match function {
            "engine::workers::list" => answered(serde_json::json!({ "workers": [] })),
            "sandbox-libkrun::adapter::info" => answered(serde_json::json!({
                "adapter": "sandbox-libkrun", "adapter_version": "0.6.0",
                "contract": {"major": 1, "minor": 8},
                "features": [iii_sandbox_contract::FEATURE_WORKER_SEAL],
            })),
            // No answer to the status of the earlier run.
            _ => not_found(),
        })
        .await;
        parts.file.containers.get_mut("api").unwrap().scripts.run =
            Some("iii call sandbox::start worker=api".into());
        parts
            .with
            .engine
            .set_seal_control(crate::managed_engine::SealControl::for_tests(
                parts.dir.path(),
            ));
        let error = sealed_preflight(&parts.ctx(), "api").await.unwrap_err();
        // Refused for now, and retried: the adapter may answer the next time.
        assert_eq!(
            error.code(),
            crate::fx::seal::checks::START_REFUSED,
            "{error}"
        );
        assert!(retries_start_failure(RestartPolicy::OnFailure, &error));
        assert!(
            error
                .to_string()
                .contains("an earlier sealed run is not known to have ended"),
            "{error}"
        );
        // The adapter never registered `worker::status`: after the wait, the refusal names it.
        assert!(
            error
                .to_string()
                .contains("the engine had no sandbox-libkrun::worker::status"),
            "{error}"
        );
    }

    /// iii fx: a `down` after one that did not confirm a sealed stop fails the same way while the
    /// adapter cannot say that the run ended. Once it says so, the `down` reports the final
    /// evidence undelivered and holds no more, and the next one changes nothing.
    #[tokio::test]
    async fn a_second_down_keeps_an_unconfirmed_sealed_stop_until_the_adapter_says_it_ended() {
        use crate::fx::seal::run::tests::{Fake, refused};
        use crate::sandbox::tests::answered;
        use std::sync::atomic::{AtomicBool, Ordering};
        let gone = std::sync::Arc::new(AtomicBool::new(false));
        let says_gone = gone.clone();
        let mut parts = SealedParts::with_engine(move |function, _| match function {
            "engine::workers::list" => answered(serde_json::json!({ "workers": [] })),
            // The derived VM id counts only for the adapter whose ids Compose derives.
            "sandbox-libkrun::adapter::info" => answered(serde_json::json!({
                "adapter": "sandbox-libkrun", "adapter_version": "0.6.0",
                "contract": {"major": 1, "minor": 8},
                "features": [iii_sandbox_contract::FEATURE_WORKER_SEAL],
            })),
            "sandbox-libkrun::worker::status" if says_gone.load(Ordering::SeqCst) => {
                crate::sandbox::tests::refused(iii_sandbox_contract::SandboxErrorCode::S504, 0)
            }
            _ => crate::sandbox::tests::not_found(),
        })
        .await;
        parts.file.containers.get_mut("api").unwrap().scripts.run =
            Some("iii call sandbox::start worker=api".into());
        let ctx = parts.ctx();
        let fake = Fake::with(|name, _, _| {
            (name == iii_sandbox_contract::WORKER_STOP).then(|| refused("S500", false).unwrap())
        });
        let (mut children, mut records) = SealedParts::running(&fake).await;
        let unconfirmed = crate::fx::seal::checks::STOP_UNCONFIRMED;
        let first = down(
            &ctx,
            &mut children,
            &mut records,
            None,
            false,
            "down-1".into(),
        )
        .await;
        assert_eq!(first.primary_error.as_ref().unwrap().code, unconfirmed);

        // The adapter does not answer: nothing says that the run ended.
        let second = down(
            &ctx,
            &mut children,
            &mut records,
            None,
            false,
            "down-2".into(),
        )
        .await;
        assert_eq!(second.status, OpStatus::Failed, "{second:?}");
        assert_eq!(second.primary_error.as_ref().unwrap().code, unconfirmed);
        assert_eq!(second.containers[0].state, ChildStatus::Failed);
        assert_eq!(records["api"].status, ChildStatus::Failed);

        // It holds no VM of `api` any more: the run ended, and its final evidence was never sent.
        gone.store(true, Ordering::SeqCst);
        let third = down(
            &ctx,
            &mut children,
            &mut records,
            None,
            false,
            "down-3".into(),
        )
        .await;
        assert_eq!(
            third.primary_error.as_ref().unwrap().code,
            crate::fx::seal::checks::EVIDENCE_UNDELIVERED,
            "{third:?}"
        );
        assert!(third.changed, "{third:?}");
        assert!(!holds_unconfirmed_stop(records.get("api")));
        let fourth = down(
            &ctx,
            &mut children,
            &mut records,
            None,
            false,
            "down-4".into(),
        )
        .await;
        assert_eq!(fourth.status, OpStatus::Ok, "{fourth:?}");
        assert!(!fourth.changed, "{fourth:?}");
    }

    /// An edit stops a worker whose process is gone and whose VM still runs. When the adapter does
    /// not confirm the stop of that VM, a sealed worker is failed and held, as after a `down`.
    #[tokio::test]
    async fn an_edit_reports_a_sealed_vm_whose_stop_is_not_confirmed() {
        use crate::sandbox::tests::{answered, refused, status};
        use iii_sandbox_contract::{SandboxErrorCode, State};
        for sealed in [true, false] {
            let mut parts = SealedParts::with_engine(|function, data| match function {
                "engine::workers::list" => answered(serde_json::json!({ "workers": [] })),
                // The probe asks for no instance: the answer names the one that runs.
                "sandbox-libkrun::worker::status" if data["instance"] == 0 => {
                    refused(SandboxErrorCode::S503, 1)
                }
                "sandbox-libkrun::worker::status" => answered(status(State::Running, None, None)),
                _ => crate::sandbox::tests::not_found(),
            })
            .await;
            let api = parts.file.containers.get_mut("api").unwrap();
            api.scripts.run = Some("iii call sandbox::start worker=api".into());
            api.fx.sealed = sealed;
            let ctx = parts.ctx();
            let (mut children, mut records) = Default::default();
            let error = stop_edited_for_up(&ctx, &mut children, &mut records, "api").await;
            assert_eq!(
                error.as_ref().map(ComposeError::code),
                sealed.then_some(crate::fx::seal::checks::STOP_UNCONFIRMED),
                "{error:?}"
            );
            assert_eq!(holds_unconfirmed_stop(records.get("api")), sealed);
        }
    }

    /// iii fx: a confirmed stop for a reconfiguration, then a start that fails, leaves the
    /// container failed and stopped (reconfiguration, steps 3 and 4).
    #[tokio::test]
    async fn a_failed_recompile_or_start_after_reconfigure_stays_stopped() {
        use crate::fx::seal::run::tests::{Fake, revoke_reasons};
        let parts = SealedParts::new().await;
        let ctx = parts.ctx();
        let fake = Fake::new();
        let (mut children, mut records) = SealedParts::running(&fake).await;
        let result = restart_one_scoped(
            &ctx,
            &mut children,
            &mut records,
            "api",
            "restart".into(),
            None,
            None,
            true,
            &mut None,
        )
        .await
        .unwrap();
        let refused = crate::fx::seal::checks::NEEDS_MANAGED_ENGINE;
        assert_eq!(result.containers[0].state, ChildStatus::Failed);
        assert_eq!(
            result.containers[0].error.as_ref().unwrap().code,
            refused,
            "{result:?}"
        );
        assert!(!children.contains_key("api"));
        assert_eq!(records["api"].status, ChildStatus::Failed);
        assert!(
            records["api"]
                .last_error
                .as_deref()
                .is_some_and(|error| error.contains(refused)),
            "{:?}",
            records["api"]
        );
        assert_eq!(revoke_reasons(&fake), [serde_json::json!("reconfigure")]);
        assert_eq!(fake.count(iii_sandbox_contract::WORKER_STOP), 1);
    }

    /// iii fx: a sealed start whose readiness fails, or that a stop interrupts, revokes its seal
    /// as failed, not as stopped.
    #[tokio::test]
    async fn a_sealed_start_that_does_not_finish_revokes_failed() {
        use crate::fx::seal::run::tests::{Fake, revoke_reasons, started};
        let parts = SealedParts::new().await;
        let fake = Fake::new();
        let child = Child::Sealed(started(&fake).await);
        stop_attempt(&parts.ctx(), "api", &child).await;
        assert_eq!(revoke_reasons(&fake), [serde_json::json!("failed")]);
    }

    /// iii fx: a sealed start that fails readiness, or that a shutdown interrupts, and whose stop
    /// the adapter does not confirm, fails with `FX_SEAL_STOP_UNCONFIRMED`: the run may still hold
    /// its grants, so no retry starts another. A confirmed stop keeps the first failure.
    #[tokio::test]
    async fn a_failed_sealed_start_whose_stop_is_not_confirmed_is_not_retried() {
        use crate::fx::seal::run::tests::{Fake, refused, revoke_reasons};
        let unconfirmed = || {
            Fake::with(|name, _, _| {
                (name == iii_sandbox_contract::WORKER_STOP).then(|| refused("S500", false).unwrap())
            })
        };
        for shutdown in [false, true] {
            let fake = unconfirmed();
            let StartFailure::Failed(error) = failed_sealed_start(fake.clone(), shutdown).await
            else {
                panic!("an unconfirmed stop must fail the start, not interrupt it");
            };
            assert_eq!(
                error.code(),
                crate::fx::seal::checks::STOP_UNCONFIRMED,
                "{error}"
            );
            assert!(!retries_start_failure(RestartPolicy::Always, &error));
            assert_eq!(revoke_reasons(&fake), [serde_json::json!("failed")]);
        }

        let StartFailure::Failed(error) = failed_sealed_start(Fake::new(), false).await else {
            panic!("readiness failed");
        };
        assert_eq!(error.code(), "STARTUP_TIMEOUT", "{error}");
        assert!(matches!(
            failed_sealed_start(Fake::new(), true).await,
            StartFailure::Interrupted
        ));
    }

    /// iii fx: a sealed start that fails readiness, or that a shutdown interrupts, whose stop is
    /// confirmed but whose final evidence the engine did not take, fails with
    /// `FX_SEAL_EVIDENCE_UNDELIVERED`, which no retry starts past. The first cause stays.
    #[tokio::test]
    async fn a_failed_sealed_start_whose_final_evidence_is_undelivered_is_not_retried() {
        use crate::fx::seal::run::tests::{Fake, is_final, refused};
        let undelivered = || {
            Fake::with(|name, payload, _| {
                (name == iii_sandbox_contract::SEAL_EVENTS && is_final(payload))
                    .then(|| refused("FX_SEAL_GAP", false).unwrap())
            })
        };
        for (shutdown, cause) in [(false, "STARTUP_TIMEOUT"), (true, "interrupted")] {
            let StartFailure::Failed(error) = failed_sealed_start(undelivered(), shutdown).await
            else {
                panic!("undelivered final evidence must fail the start, not interrupt it");
            };
            assert_eq!(
                error.code(),
                crate::fx::seal::checks::EVIDENCE_UNDELIVERED,
                "{error}"
            );
            assert!(error.to_string().contains(cause), "{error}");
            assert!(error.to_string().contains("final evidence"), "{error}");
            assert!(!retries_start_failure(RestartPolicy::Always, &error));
        }
    }

    /// The failure of `await_ready` for a sealed run of `fake` that does not register within
    /// 50ms, or that a shutdown interrupts.
    async fn failed_sealed_start(
        fake: std::sync::Arc<crate::fx::seal::run::tests::Fake>,
        shutdown: bool,
    ) -> StartFailure {
        let mut parts = SealedParts::new().await;
        parts
            .file
            .containers
            .get_mut("api")
            .unwrap()
            .startup_timeout = Duration::from_millis(50);
        let ctx = parts.ctx();
        let container = &ctx.file.containers["api"];
        let start = StartSpec::Shell("true".into());
        let env = BTreeMap::new();
        let spawn_ctx = SpawnCtx {
            engine_url: &parts.with.url,
            namespace: "shop",
            compose_namespace: "t",
            compose_file: &parts.file.path,
            container_key: "api",
            start: &start,
            config_name: None,
            working_dir: parts.dir.path(),
            user_env: &env,
        };
        let child = Child::Sealed(crate::fx::seal::run::tests::started(&fake).await);
        let controller = crate::shutdown::ShutdownController::default();
        let mut signal = controller.signal();
        if shutdown {
            controller.cancel();
        }
        let shutdown = shutdown.then_some(&mut signal);
        let baseline = Default::default();
        await_ready(
            &ctx,
            &spawn_ctx,
            "api",
            container,
            &child,
            &baseline,
            Beside::None,
            None,
            shutdown,
        )
        .await
        .unwrap_err()
    }

    /// iii fx: a sealed start expands only the `${VAR}` references that `config_override`
    /// writes. A package default's or a stored value's reference refuses the start, for good,
    /// before Compose injects the value; the operator's own reference passes.
    #[tokio::test]
    async fn a_sealed_start_expands_only_the_operators_configuration_references() {
        use crate::fx::seal::checks::{CONFIG_REFERENCE, PERMANENT};
        use crate::sandbox::tests::{answered, not_found};
        async fn start(
            sealed: bool,
            stored: Option<serde_json::Value>,
            shipped: Option<&str>,
            overrides: &str,
        ) -> (Result<ResolvedConfig>, Vec<serde_json::Value>) {
            let sets = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let seen = sets.clone();
            let mut parts = SealedParts::with_engine(move |function, data| match function {
                "configuration::get" => match &stored {
                    Some(value) => answered(serde_json::json!({ "value": value })),
                    None => {
                        serde_json::json!({ "error": { "code": "NOT_FOUND", "message": "none" } })
                    }
                },
                "configuration::set" => {
                    seen.lock().unwrap().push(data["value"].clone());
                    answered(serde_json::json!({}))
                }
                _ => not_found(),
            })
            .await;
            parts.file = ComposeFile::parse(
                &format!(
                    "containers:\n  api:\n    worker: path://./api\n    config_name: api\n    \
                     fx: {{sealed: {sealed}}}\n{overrides}"
                ),
                parts.dir.path().join("worker-compose.yaml"),
            )
            .unwrap();
            let container = parts.file.containers["api"].clone();
            let resolved = resolve_config(&parts.ctx(), &container, "api", shipped.map(yaml)).await;
            let sets = sets.lock().unwrap().clone();
            (resolved, sets)
        }
        let refused = |(resolved, sets): (Result<ResolvedConfig>, Vec<serde_json::Value>)| {
            let error = resolved.err().expect("the sealed start goes on");
            assert_eq!(error.code(), CONFIG_REFERENCE, "{error}");
            assert!(PERMANENT.contains(&error.code()));
            assert!(sets.is_empty(), "the value was injected: {sets:?}");
            error.to_string()
        };

        // A package default that the operator did not write.
        let error = refused(start(true, None, Some("token: ${GH_TOKEN}"), "").await);
        assert!(
            error.contains(
                "the package default token references ${GH_TOKEN}; to pass it, write token: \
                 ${GH_TOKEN} in config_override"
            ),
            "{error}"
        );
        // A stored value: an earlier unsealed run's seed, or an operator's set.
        let stored = serde_json::json!({ "auth": { "key": "Bearer ${HOME}" }, "port": 1 });
        let error = refused(start(true, Some(stored.clone()), None, "").await);
        assert!(error.contains("the stored configuration auth.key references ${HOME}"));
        // An override of another path does not cover it.
        let other = "    config_override:\n      port: 2\n";
        refused(start(true, Some(stored.clone()), None, other).await);

        // The operator writes the same reference: it passes and is injected.
        let operator = "    config_override:\n      auth:\n        key: Bearer ${HOME}\n";
        let (resolved, sets) = start(true, Some(stored.clone()), None, operator).await;
        resolved.expect("the operator's reference passes");
        assert_eq!(sets, std::slice::from_ref(&stored));

        // An unsealed start is unchanged.
        let (resolved, sets) = start(false, Some(stored.clone()), None, "").await;
        resolved.expect("an unsealed start expands every reference");
        assert_eq!(sets, [stored]);

        // The remedy works through the real merge: the operator writes the package's reference.
        let operator = "    config_override:\n      token: ${GH_TOKEN}\n";
        let (resolved, sets) = start(true, None, Some("token: ${GH_TOKEN}"), operator).await;
        resolved.expect("the operator passes the package's reference");
        assert_eq!(sets, [serde_json::json!({ "token": "${GH_TOKEN}" })]);
    }

    /// A worker of another principal is refused at once: nothing starts, and nothing waits for it.
    #[tokio::test]
    async fn a_take_over_of_another_principals_worker_is_refused_at_once() {
        use crate::sandbox::tests::{answered, not_found};
        let mut parts = SealedParts::with_engine(|function, _| match function {
            "engine::workers::list" => answered(serde_json::json!({
                "workers": [{ "name": "api", "namespace": "shop" }]
            })),
            "engine::workers::info" => answered(serde_json::json!({ "worker": {} })),
            "engine::workers::handover" => serde_json::json!({
                "error": { "code": "HANDOVER_OTHER_PRINCIPAL", "message": "of another principal" }
            }),
            _ => not_found(),
        })
        .await;
        parts.file = ComposeFile::parse(
            "startup_timeout: 60s\ncontainers:\n  api: {worker: path://./api, scripts: {run: ./api}}\n",
            parts.dir.path().join("worker-compose.yaml"),
        )
        .unwrap();
        let ctx = parts.ctx();
        let refused = start_beside(&ctx, "api", None, "op");
        let refused = tokio::time::timeout(Duration::from_secs(10), refused).await;
        let (StartAttempt::Failed(error, None), None) = refused.expect("it does not wait") else {
            panic!("it started");
        };
        assert_eq!(error.code(), "TAKE_OVER_FORBIDDEN", "{error}");
    }

    /// iii fx: a worker of the running copy keeps its limits until it stops, so a copy that gives
    /// it others does not take it over. An SDK that sends no `fx` says nothing of the trust.
    #[tokio::test]
    async fn a_take_over_that_changes_the_fx_of_a_worker_is_refused() {
        use crate::sandbox::tests::{answered, not_found};
        for (runs_with, fx, code) in [
            (
                serde_json::json!(null),
                ", fx: {allowed_effects: [read-only]}",
                "TAKE_OVER_FX_CHANGED",
            ),
            (
                serde_json::json!({ "ceiling": "confirmed" }),
                "",
                "TAKE_OVER_FX_CHANGED",
            ),
            (
                serde_json::json!({ "ceiling": "self-declared", "allowed_effects": [{ "name": "other" }] }),
                "",
                "TAKE_OVER_FX_CHANGED",
            ),
            // The next step, which this engine refuses.
            (
                serde_json::json!({ "ceiling": "self-declared" }),
                "",
                "TAKE_OVER_FORBIDDEN",
            ),
            (serde_json::json!(null), "", "TAKE_OVER_FORBIDDEN"),
        ] {
            let info = serde_json::json!({ "worker": { "fx": runs_with } });
            let mut parts = SealedParts::with_engine(move |function, _| match function {
                "engine::workers::list" => answered(serde_json::json!({
                    "workers": [{ "name": "api", "namespace": "shop" }]
                })),
                "engine::workers::info" => answered(info.clone()),
                "engine::workers::handover" => serde_json::json!({
                    "error": { "code": "HANDOVER_OTHER_PRINCIPAL", "message": "no" }
                }),
                _ => not_found(),
            })
            .await;
            parts.file = ComposeFile::parse(
                &format!(
                    "containers:\n  api: {{worker: path://./api, scripts: {{run: ./api}}{fx}}}\n"
                ),
                parts.dir.path().join("worker-compose.yaml"),
            )
            .unwrap();
            let started = start_beside(&parts.ctx(), "api", None, "op").await;
            let (StartAttempt::Failed(error, None), None) = started else {
                panic!("it started");
            };
            assert_eq!(error.code(), code, "{runs_with}{fx}: {error}");
        }
    }

    /// iii fx: the answer of a `--config-function` is checked as any other value, and no grant of
    /// the seal comes from it.
    #[tokio::test]
    async fn a_sealed_start_checks_what_the_config_function_answers() {
        use crate::sandbox::tests::{answered, not_found};
        async fn start(word: serde_json::Value) -> (Result<ResolvedConfig>, usize) {
            let sets = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let seen = sets.clone();
            let mut parts = SealedParts::with_engine(move |function, _| match function {
                "configuration::get" => answered(serde_json::json!({ "value": { "port": 1 } })),
                "engine::functions::info" => answered(serde_json::json!({
                    "function_id": "host::config", "worker_name": "host", "sealed": false,
                })),
                "host::config" => answered(serde_json::json!({ "value": word })),
                "configuration::set" => {
                    seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    answered(serde_json::json!({}))
                }
                _ => not_found(),
            })
            .await;
            parts.with.engine.use_config_function("host::config".into());
            parts.file = ComposeFile::parse(
                "containers:\n  api:\n    worker: path://./api\n    config_name: api\n    \
                 fx: {sealed: true}\n    config_override:\n      data: /srv/own\n",
                parts.dir.path().join("worker-compose.yaml"),
            )
            .unwrap();
            let container = parts.file.containers["api"].clone();
            let resolved = resolve_config(&parts.ctx(), &container, "api", None).await;
            (resolved, sets.load(std::sync::atomic::Ordering::SeqCst))
        }
        let (refused, sets) = start(serde_json::json!({ "key": "${HOME}" })).await;
        let error = refused.err().expect("the sealed start goes on");
        assert_eq!(error.code(), crate::fx::seal::checks::CONFIG_REFERENCE);
        assert_eq!(sets, 0, "the value was injected");

        let (resolved, sets) = start(serde_json::json!({ "data": "/home/op" })).await;
        let resolved = resolved.expect("resolved");
        assert_eq!(resolved.value, Some(yaml("data: /home/op")));
        assert_eq!(resolved.grant_value, Some(yaml("data: /srv/own")));
        assert_eq!(sets, 1);
    }

    /// A sealed worker that registered the id of the `--config-function` first neither reads nor
    /// decides the configuration of another worker. What the engine says of it counts, not the
    /// file, but for an engine that says nothing.
    #[tokio::test]
    async fn a_sealed_worker_does_not_answer_as_the_config_function() {
        use crate::sandbox::tests::{answered, not_found};
        const API: &str = "containers:\n  api: {worker: path://./api, config_name: api}\n";
        const VAULT: &str = "  vault: {worker: path://./vault, config_name: vault}\n";
        const SEALED: &str =
            "  vault: {worker: path://./vault, config_name: vault, fx: {sealed: true}}\n";
        let cases = [
            (
                "the host serves it",
                "host",
                Some(false),
                "default",
                SEALED,
                true,
            ),
            (
                "a sealed worker of the project",
                "vault",
                Some(true),
                "default",
                SEALED,
                false,
            ),
            (
                "one of another project",
                "vault",
                Some(true),
                "shop",
                "",
                false,
            ),
            (
                "one that the file no longer seals",
                "vault",
                Some(true),
                "default",
                VAULT,
                false,
            ),
            (
                "a host with its name",
                "vault",
                Some(false),
                "default",
                SEALED,
                true,
            ),
            (
                "an older engine, the host",
                "host",
                None,
                "default",
                SEALED,
                true,
            ),
            (
                "an older engine, a sealed worker",
                "vault",
                None,
                "default",
                SEALED,
                false,
            ),
        ];
        for (case, server, sealed, namespace, vault, allowed) in cases {
            let asked = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let seen = asked.clone();
            let mut parts = SealedParts::with_engine(move |function, _| match function {
                "engine::functions::info" => {
                    let mut info = serde_json::json!({
                        "function_id": "host::config", "namespace": "default",
                        "worker_name": server,
                    });
                    if let Some(sealed) = sealed {
                        info["sealed"] = sealed.into();
                    }
                    answered(info)
                }
                "configuration::get" => answered(serde_json::json!({ "value": { "url": "a" } })),
                "host::config" => {
                    seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    answered(serde_json::json!({ "value": { "url": server } }))
                }
                "configuration::set" => answered(serde_json::json!({})),
                _ => not_found(),
            })
            .await;
            parts.with.engine.use_config_function("host::config".into());
            parts.file = ComposeFile::parse(
                &format!("{API}{vault}"),
                parts.dir.path().join("worker-compose.yaml"),
            )
            .unwrap();
            let container = parts.file.containers["api"].clone();
            let mut ctx = parts.ctx();
            ctx.project_namespace = namespace;
            let resolved = resolve_config(&ctx, &container, "api", None).await;
            let asked = asked.load(std::sync::atomic::Ordering::SeqCst);
            assert_eq!(resolved.is_ok(), allowed, "{case}: {:?}", resolved.err());
            assert_eq!(asked, usize::from(allowed), "{case}: read it");
        }
    }

    /// iii fx: a sealed worker may write its own entry, so the value a grant of its seal may
    /// come from leaves the stored value out: the package defaults, then `config_override`.
    /// The worker still gets the whole merge. An unsealed start has no such value.
    #[tokio::test]
    async fn a_sealed_start_takes_grants_only_from_defaults_and_the_override() {
        use crate::sandbox::tests::{answered, not_found};
        async fn start(sealed: bool) -> ResolvedConfig {
            let stored = serde_json::json!({
                "data": { "dir": "/home/op" },
                "buckets": { "b1": { "provider": "local" } },
                "port": 9,
            });
            let mut parts = SealedParts::with_engine(move |function, _| match function {
                "configuration::get" => answered(serde_json::json!({ "value": stored })),
                "configuration::set" => answered(serde_json::json!({})),
                _ => not_found(),
            })
            .await;
            parts.file = ComposeFile::parse(
                &format!(
                    "containers:\n  api:\n    worker: path://./api\n    config_name: api\n    \
                     fx: {{sealed: {sealed}}}\n    config_override:\n      port: 2\n"
                ),
                parts.dir.path().join("worker-compose.yaml"),
            )
            .unwrap();
            let container = parts.file.containers["api"].clone();
            resolve_config(
                &parts.ctx(),
                &container,
                "api",
                Some(yaml("log: info\nport: 1")),
            )
            .await
            .expect("resolved")
        }
        let sealed = start(true).await;
        assert_eq!(
            sealed.grant_value,
            Some(yaml("log: info\nport: 2")),
            "no stored key"
        );
        assert_eq!(
            sealed.value,
            Some(yaml(
                "log: info\nport: 2\ndata:\n  dir: /home/op\nbuckets:\n  b1:\n    provider: local"
            )),
            "the worker gets the whole merge"
        );
        assert_eq!(start(false).await.grant_value, None);
    }

    /// iii fx: a sealed start compiles its grants from `grant_value`, not from the value the
    /// worker reads: a folder that only the stored value names refuses the start before any
    /// adapter call; the same folder in both is not refused for that. Unix only: the seal
    /// compiles only an absolute POSIX compose folder.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_sealed_start_compiles_its_grants_from_the_grant_value() {
        use crate::fx::seal::checks::NOT_COMPILED;
        let parts = SealedParts::new().await;
        parts
            .with
            .engine
            .set_seal_control(crate::managed_engine::SealControl::for_tests(
                parts.dir.path(),
            ));
        let api = parts.dir.path().join("api");
        std::fs::create_dir_all(api.join("data")).unwrap();
        std::fs::create_dir_all(parts.dir.path().join("data")).unwrap();
        let interface = serde_json::json!({
            "worker": "api",
            "functions": [{
                "id": "api::save", "grade": "confirmed", "laws": [],
                "effects": [{
                    "kind": "write", "name": "api:Data",
                    "place": {"folder": "/srv/recorded", "config": "data.dir", "default": "data"},
                    "evidence": "seen",
                }],
            }],
        });
        std::fs::write(api.join("interface.json"), interface.to_string()).unwrap();
        let container = parts.file.containers["api"].clone();
        let limits = iii_sandbox_contract::SealLimits {
            files: None,
            folders: None,
            mixed: true,
            writable_folders: true,
        };
        let start = |value: &str, grant: &str| {
            let config = ResolvedConfig {
                name: "shop-api".into(),
                value: Some(yaml(value)),
                grant_value: Some(yaml(grant)),
            };
            let ctx = parts.ctx();
            let container = container.clone();
            async move {
                match start_sealed_inner(
                    &ctx,
                    "api",
                    &container,
                    &BTreeMap::new(),
                    &config,
                    limits,
                    None,
                )
                .await
                {
                    Ok(_) => panic!("no adapter: the start cannot finish"),
                    Err(failure) => match *failure.failure {
                        StartFailure::Failed(error) => error,
                        StartFailure::Interrupted => panic!("not interrupted"),
                    },
                }
            }
        };
        let error = start("data: {dir: /home/op}", "{}").await;
        assert_eq!(error.code(), NOT_COMPILED, "{error}");
        assert!(
            error
                .to_string()
                .contains("the stored configuration entry changes configuration key `data.dir`"),
            "{error}"
        );
        assert!(!error.to_string().contains("/home/op"), "{error}");
        // The same value in both: no such refusal (the test folder may refuse it for another
        // reason, such as a path under /tmp).
        let error = start("data: {dir: data}", "{}").await;
        assert!(
            !error.to_string().contains("stored configuration entry"),
            "{error}"
        );
    }

    /// iii fx: a sealed worker with an optional backend on localhost (as `queue` with its
    /// `builtin` adapter) starts when nobody sets the backend's key: the adapter gets a seal with
    /// no loopback address, and the operator reads which defaults are not open. With the key set
    /// to the same address, no call reaches the adapter.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_sealed_start_leaves_out_the_loopback_defaults_of_unset_keys() {
        use crate::fx::seal::checks::OPERATOR_PLANE;
        use crate::sandbox::tests::{answered, not_found};
        // Not under /tmp: a sealed guest keeps it for itself.
        let root = tempfile::Builder::new()
            .prefix(".seal-default-")
            .tempdir_in(env!("CARGO_MANIFEST_DIR"))
            .unwrap();
        let started = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = started.clone();
        let (url, _called) =
            crate::sandbox::tests::fake_engine_url(move |function, data| match function {
                "configuration::get" => serde_json::json!({
                    "error": { "code": "NOT_FOUND", "message": "none" }
                }),
                "configuration::set" => answered(serde_json::json!({})),
                "sandbox-libkrun::worker::start-sealed" => {
                    seen.lock().unwrap().push(data["seal"].clone());
                    answered(serde_json::json!({
                        "run": {
                            "vm_id": "vm-1", "instance": 1, "seal_id": data["seal"]["seal_id"],
                        },
                        "boundary": "vm",
                    }))
                }
                "sandbox-libkrun::worker::seal-events" => answered(serde_json::json!({
                    "run": data["run"], "events": [], "next": data["after"], "dropped": 0,
                })),
                "sandbox-libkrun::worker::status" | "sandbox-libkrun::worker::stop" => {
                    answered(serde_json::json!({
                        "vm_id": data["vm_id"], "instance": data["instance"],
                        "state": if function.ends_with("stop") { "stopped" } else { "running" },
                        "exit_code": null, "signal": null, "started_at_ms": 1, "ended_at_ms": null,
                    }))
                }
                "engine::fx::seal::events" => answered(serde_json::json!({
                    "state": "live", "cursor": data["page"]["next"], "breached": false,
                })),
                name if name.starts_with("engine::fx::seal::") => {
                    answered(serde_json::json!({ "state": "live", "breached": false }))
                }
                _ => not_found(),
            })
            .await;
        let mut parts = SealedParts::new().await;
        parts.with.engine = EngineClient::connect(&url, "t", "t");
        while !parts.with.engine.is_connected() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        parts
            .with
            .engine
            .set_seal_control(crate::managed_engine::SealControl::for_tests(root.path()));
        crate::sandbox::tests::manifest(root.path(), "queue", "scripts: {start: run}\n");
        let backend = |key: &str, default: &str| {
            serde_json::json!({
                "kind": "connect", "name": format!("queue:{key}"),
                "place": {"config": key, "default": default}, "evidence": "in code",
            })
        };
        let interface = serde_json::json!({
            "worker": "queue",
            "functions": [{
                "id": "queue::define", "grade": "confirmed", "laws": [],
                "effects": [
                    backend("adapter.config.amqp_url", "amqp://localhost:5672"),
                    backend("adapter.config.redis_url", "redis://localhost:6379"),
                ],
            }],
        });
        std::fs::write(
            root.path().join("queue/interface.json"),
            interface.to_string(),
        )
        .unwrap();
        let mut start = async |overrides: &str| {
            parts.file = ComposeFile::parse(
                &format!(
                    "containers:\n  sb: {{worker: package://sandbox-libkrun, version: 0.5.0}}\n  \
                     queue:\n    worker: path://./queue\n    config_name: queue\n    start_after: [sb]\n    \
                     fx: {{sealed: true, stale: ignore}}\n    scripts: {{build: iii call \
                     sandbox::build worker=queue, run: iii call sandbox::start \
                     worker=queue}}\n{overrides}"
                ),
                root.path().join("worker-compose.yaml"),
            )
            .unwrap();
            let container = parts.file.containers["queue"].clone();
            let ctx = parts.ctx();
            let shipped = yaml("adapter: {name: builtin, config: {save_interval_ms: 5000}}");
            let config = resolve_config(&ctx, &container, "queue", Some(shipped))
                .await
                .unwrap();
            let user_env = container_env(&ctx, "queue", &container, false).unwrap();
            let limits = iii_sandbox_contract::SealLimits::FIRST_RELEASE;
            crate::report::capture_daemon_lines(async {
                match start_sealed_inner(
                    &ctx, "queue", &container, &user_env, &config, limits, None,
                )
                .await
                {
                    Ok(run) => {
                        run.stop(iii_sandbox_contract::SealRevokeReason::Stop, Duration::ZERO)
                            .await;
                        Ok(())
                    }
                    Err(failure) => match *failure.failure {
                        StartFailure::Failed(error) => Err(error),
                        StartFailure::Interrupted => panic!("not interrupted"),
                    },
                }
            })
            .await
        };

        let (result, lines) = start("").await;
        result.expect("the operator uses neither backend");
        let seals = std::mem::take(&mut *started.lock().unwrap());
        assert_eq!(seals.len(), 1);
        let network = seals[0]["network"].as_array().unwrap();
        assert_eq!(network.len(), 1, "only the engine: {network:?}");
        assert_eq!(
            network[0]["host"],
            serde_json::json!(iii_sandbox_contract::SEALED_ENGINE_GATEWAY)
        );
        for (key, address) in [
            ("amqp_url", "localhost:5672"),
            ("redis_url", "localhost:6379"),
        ] {
            let notice = format!(
                "the compose file does not set configuration key `adapter.config.{key}`, and its \
                 default {address} is closed to a sealed worker (the host's loopback)"
            );
            assert!(
                lines
                    .iter()
                    .any(|line| line.contains("left out of the seal: ") && line.contains(&notice)),
                "{lines:?}"
            );
        }

        // The operator writes the same address: the refusal stays, before any adapter call.
        let set =
            "    config_override: {adapter: {config: {redis_url: 'redis://localhost:6379'}}}\n";
        let (result, _) = start(set).await;
        let error = result.expect_err("the operator chose the host's loopback");
        assert_eq!(error.code(), OPERATOR_PLANE, "{error}");
        assert!(
            error
                .to_string()
                .contains("localhost:6379 from configuration key `adapter.config.redis_url`"),
            "{error}"
        );
        assert!(!error.to_string().contains("amqp_url"), "{error}");
        assert!(started.lock().unwrap().is_empty());
    }

    /// iii fx: a sealed container's configuration entry is its own. A start of another
    /// container of the project that shares the name would inject that container's values,
    /// references included, under the sealed run; the sealed start is refused for good.
    #[tokio::test]
    async fn a_sealed_start_refuses_a_configuration_name_another_container_shares() {
        use crate::fx::seal::checks::{CONFIG_SHARED, PERMANENT};
        use crate::sandbox::tests::{answered, not_found};
        let check = |text: &str, expected: Option<&str>| {
            let text = text.to_owned();
            let expected = expected.map(str::to_owned);
            async move {
                let mut parts = SealedParts::with_engine(|function, _| match function {
                    "configuration::get" => serde_json::json!({
                        "error": { "code": "NOT_FOUND", "message": "none" }
                    }),
                    "configuration::set" => answered(serde_json::json!({})),
                    _ => not_found(),
                })
                .await;
                parts.file =
                    ComposeFile::parse(&text, parts.dir.path().join("worker-compose.yaml"))
                        .unwrap();
                let container = parts.file.containers["api"].clone();
                let resolved = resolve_config(&parts.ctx(), &container, "api", None).await;
                match expected {
                    None => {
                        resolved.expect("no other container has the name");
                    }
                    Some(other) => {
                        let error = resolved.err().expect("a shared name must be refused");
                        assert_eq!(error.code(), CONFIG_SHARED, "{error}");
                        assert!(PERMANENT.contains(&error.code()));
                        assert!(error.to_string().contains(&format!("'{other}'")), "{error}");
                    }
                }
            }
        };
        // An explicit name that a sibling also gives.
        check(
            "containers:\n  api: {worker: path://./api, config_name: shared, fx: {sealed: true}}\n  \
             web: {worker: path://./web, config_name: shared}\n",
            Some("web"),
        )
        .await;
        // A sibling's explicit name equal to the sealed container's generated one.
        check(
            "containers:\n  api: {worker: path://./api, fx: {sealed: true}}\n  \
             web: {worker: path://./web, config_name: shop-api}\n",
            Some("web"),
        )
        .await;
        check(
            "containers:\n  api: {worker: path://./api, config_name: own, fx: {sealed: true}}\n  \
             web: {worker: path://./web}\n",
            None,
        )
        .await;
    }

    /// iii fx: a sealed worker on an engine Compose does not manage is refused before any call,
    /// and the refusal is not retried.
    #[tokio::test]
    async fn no_managed_engine_refuses_a_sealed_start_before_any_call() {
        let (url, mut called) =
            crate::sandbox::tests::fake_engine_url(|_, _| crate::sandbox::tests::not_found()).await;
        let dir = tempfile::tempdir().unwrap();
        let file = ComposeFile::parse(
            "containers:\n  api: {worker: path://./api, fx: {sealed: true}}\n",
            dir.path().join("worker-compose.yaml"),
        )
        .unwrap();
        let parts = CtxParts::new(dir.path(), &url);
        let ctx = parts.ctx(&file);
        let error = sealed_preflight(&ctx, "api").await.unwrap_err();
        assert_eq!(error.code(), crate::fx::seal::checks::NEEDS_MANAGED_ENGINE);
        assert!(!retries_start_failure(RestartPolicy::Always, &error));
        while let Ok((function, _)) = called.try_recv() {
            assert!(
                !function.contains("adapter::info") && !function.contains("fx::seal"),
                "{function}"
            );
        }
    }

    /// iii fx: a worker on this machine is handed the `interface.json` of its directory, or an
    /// empty value when there is none; a VM and a worker with no directory here are not.
    #[test]
    fn a_worker_is_handed_the_interface_json_of_its_directory() {
        let root = tempfile::tempdir().unwrap();
        for dir in ["with", "without", "vm"] {
            std::fs::create_dir_all(root.path().join(dir)).unwrap();
        }
        std::fs::write(root.path().join("with/interface.json"), "{}").unwrap();
        std::fs::write(root.path().join("vm/interface.json"), "{}").unwrap();
        let file = ComposeFile::parse(
            r#"
containers:
  with: {worker: path://./with, scripts: {run: ./with}}
  without: {worker: path://./without, scripts: {run: ./without}}
  gone: {worker: path://./gone, scripts: {run: ./gone}}
  vm: {worker: path://./vm, scripts: {run: iii call sandbox::start worker=vm}}
"#,
            root.path().join("worker-compose.yaml"),
        )
        .unwrap();
        let env = |key: &str| interface_env(&file.path, key, &file.containers[key]);

        let with = root
            .path()
            .join("with/interface.json")
            .canonicalize()
            .unwrap();
        assert_eq!(env("with"), Some(with.to_string_lossy().into_owned()));
        assert_eq!(env("without"), Some(String::new()));
        assert_eq!(env("gone"), None);
        assert_eq!(env("vm"), None);
    }

    /// iii fx: a start that its compare refuses, or that a stop interrupts during the compare,
    /// runs `post_run` once when its `pre_run` ran; a start that goes on runs none.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_start_refused_or_stopped_at_its_compare_runs_post_run() {
        let dir = tempfile::tempdir().unwrap();
        for worker in ["stale", "fresh", "plain"] {
            crate::sandbox::tests::manifest(dir.path(), worker, "scripts: {start: sh run.sh}\n");
        }
        for worker in ["stale", "plain"] {
            std::fs::write(
                dir.path().join(worker).join("interface.json"),
                r#"{"source": {"iii.worker.yaml": "sha256:00"}}"#,
            )
            .unwrap();
        }
        let file = ComposeFile::parse(
            r#"
fx: {stale: refuse}
containers:
  stale: {worker: path://./stale, scripts: {pre_run: 'true', post_run: 'echo x >> post_run'}}
  fresh: {worker: path://./fresh, scripts: {pre_run: 'true', post_run: 'echo x >> post_run'}}
  plain: {worker: path://./plain, scripts: {post_run: 'echo x >> post_run'}}
"#,
            dir.path().join("worker-compose.yaml"),
        )
        .unwrap();
        let parts = CtxParts::offline(dir.path());
        let ctx = parts.ctx(&file);
        let stopped = crate::shutdown::ShutdownController::default();
        stopped.cancel();
        let running = crate::shutdown::ShutdownController::default();
        let compare = |key: &'static str, signal: crate::shutdown::ShutdownSignal| {
            let (ctx, dir) = (&ctx, dir.path());
            async move {
                let start = StartSpec::Shell("true".into());
                let working_dir = dir.join(key);
                let user_env = BTreeMap::new();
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
                let container = &ctx.file.containers[key];
                match compare_before_spawn(ctx, &spawn_ctx, key, container, Some(&signal), None)
                    .await
                {
                    Ok(()) => "started",
                    Err(StartFailure::Interrupted) => "interrupted",
                    Err(StartFailure::Failed(error)) => {
                        assert_eq!(error.code(), "INTERFACE_STALE");
                        "refused"
                    }
                }
            }
        };

        assert_eq!(compare("stale", running.signal()).await, "refused");
        assert_eq!(compare("fresh", running.signal()).await, "started");
        assert_eq!(compare("fresh", stopped.signal()).await, "interrupted");
        assert_eq!(compare("plain", running.signal()).await, "refused");
        parts.post_runs.shutdown().await;

        let runs = |key: &str| {
            std::fs::read_to_string(dir.path().join(key).join("post_run"))
                .map_or(0, |text| text.lines().count())
        };
        assert_eq!(runs("stale"), 1, "refused after pre_run");
        assert_eq!(
            runs("fresh"),
            1,
            "interrupted after pre_run, not after the start"
        );
        assert_eq!(runs("plain"), 0, "refused with no pre_run");
    }

    /// Hosts and VM start requests carry the same FX policy, including the legacy ceiling alone.
    #[tokio::test]
    async fn fx_policy_matches_in_host_and_vm_start_environments() {
        let dir = tempfile::tempdir().unwrap();
        for worker in ["api", "vm"] {
            crate::sandbox::tests::manifest(
                dir.path(),
                worker,
                "runtime: {base_image: python}\nscripts: {start: run}\n",
            );
        }
        let mut file = ComposeFile::parse(
            r#"
fx:
  trust: {authors: [acme]}
  allowed_effects:
    support: {effects: {write: [orders:Ticket]}, grade: confirmed}
containers:
  sb: {worker: package://sandbox-libkrun, version: 0.5.0}
  api: {worker: path://./api, scripts: {run: ./api}, fx: {allowed_effects: [read-only, support]}}
  vm:
    worker: path://./vm
    fx: {allowed_effects: [read-only, support]}
    start_after: [sb]
    scripts: {build: iii call sandbox::build worker=vm, run: iii call sandbox::start worker=vm}
  orders: {worker: package://@acme/orders, version: 1.0.0}
  kit:
    worker: package://kit
    version: 1.0.0
    start_after: [sb]
    scripts: {build: iii call sandbox::build worker=kit, run: iii call sandbox::start worker=kit}
"#,
            dir.path().join("worker-compose.yaml"),
        )
        .unwrap();
        for (key, kind, author) in [
            ("sb", "binary", Some("iii")),
            ("orders", "binary", Some("acme")),
            ("kit", "bundle", Some("mozilla")),
        ] {
            let mut package: crate::registry::ResolvedPackage = serde_yaml::from_str(&format!(
                "{{name: {key}, version: 1.0.0, type: {kind}, artifacts: {{}}}}"
            ))
            .unwrap();
            package.author = author.map(str::to_string);
            file.containers[key].resolved_package = Some(package);
        }
        let parts = CtxParts::offline(dir.path());
        let ctx = parts.ctx(&file);
        let plan = |key: &str| {
            let user_env = container_env(&ctx, key, &file.containers[key], false).unwrap();
            let start =
                StartSpec::Shell(file.containers[key].scripts.run.clone().unwrap_or_default());
            spawn_plan(&SpawnCtx {
                engine_url: ctx.engine_url,
                namespace: ctx.project_namespace,
                compose_namespace: ctx.compose_namespace,
                compose_file: &file.path,
                container_key: key,
                start: &start,
                config_name: None,
                working_dir: dir.path(),
                user_env: &user_env,
            })
            .env
        };
        for (key, source) in [
            ("vm", serde_json::json!({"kind": "path", "dir": "./vm"})),
            (
                "kit",
                serde_json::json!({"kind": "package", "name": "kit", "version": "1.0.0", "sha256": "sha256:1"}),
            ),
        ] {
            let build_dir = crate::build_record::build_dir(dir.path(), key);
            std::fs::create_dir_all(&build_dir).unwrap();
            std::fs::write(
                build_dir.join("build.json"),
                serde_json::json!({
                    "schema": 1, "container": key, "source": source,
                    "command": format!("iii call sandbox::build worker={key}"),
                    "dependency_files": {}, "built_at": "2026-11-19T00:00:00Z",
                    "image": {"file": "image.erofs", "build_id": "sha256:1",
                        "base_image": {"reference": "python"},
                        "adapter": {"name": "sandbox-libkrun", "version": "0.5.0"},
                        "contract": {"major": 1, "minor": 4}}
                })
                .to_string(),
            )
            .unwrap();
        }
        let guest = |env: &BTreeMap<String, String>| {
            serde_json::from_str::<serde_json::Value>(&env[crate::vm_call::CALL_DEFAULTS_ENV])
                .unwrap()[crate::vm_call::CALL_NAMESPACE]["sandbox::start"]["env"]
                [crate::spawn::FX_ENV]
                .as_str()
                .expect("FX environment in VM start request")
                .to_owned()
        };
        let self_declared = r#"{"ceiling":"self-declared"}"#;

        let host = plan("api");
        let host_fx = &host[crate::spawn::FX_ENV];
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(host_fx).unwrap(),
            serde_json::json!({
                "ceiling": "self-declared",
                "allowed_effects": [
                    {"name": "read-only", "grade": "declared", "effects": {"read": "all", "connects": "all"}},
                    {"name": "support", "grade": "confirmed", "effects": {"write": ["orders:Ticket"]}}
                ]
            })
        );
        assert_eq!(
            plan("sb")[crate::spawn::FX_ENV],
            r#"{"ceiling":"confirmed"}"#
        );
        assert_eq!(
            plan("orders")[crate::spawn::FX_ENV],
            r#"{"ceiling":"confirmed"}"#
        );
        let vm = plan("vm");
        assert_eq!(&vm[crate::spawn::FX_ENV], host_fx);
        assert_eq!(&guest(&vm), host_fx);
        let kit = plan("kit");
        assert_eq!(kit[crate::spawn::FX_ENV], self_declared);
        assert_eq!(guest(&kit), self_declared);
    }

    /// iii fx: a sealed start reads what it boots from the environment that `container_env`
    /// lays, for every kind of worker. A lock-attached binary package is named by its container
    /// key, as the host plan's `III_WORKER_NAME` names it.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_sealed_start_reads_the_source_of_every_kind_of_worker() {
        use iii_sandbox_contract::WorkerSource as Source;
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        crate::sandbox::tests::manifest(dir.path(), "local", "scripts: {start: run}\n");
        let vm = |key: &str| {
            format!(
                "start_after: [sb], scripts: {{build: iii call sandbox::build worker={key}, run: iii call sandbox::start worker={key}}}"
            )
        };
        let mut file = ComposeFile::parse(
            &format!(
                "containers:\n  sb: {{worker: package://sandbox-libkrun, version: 0.5.0}}\n  \
                 state: {{worker: package://state, version: 1.0.0, runtime: {{base_image: docker.io/library/alpine:3.20}}, fx: {{sealed: true}}, {}}}\n  \
                 kit: {{worker: package://kit, version: 1.0.0, fx: {{sealed: true}}, {}}}\n  \
                 local: {{worker: path://./local, fx: {{sealed: true}}, {}}}\n",
                vm("state"),
                vm("kit"),
                vm("local"),
            ),
            dir.path().join("worker-compose.yaml"),
        )
        .unwrap();
        for (key, kind) in [("sb", "binary"), ("state", "binary"), ("kit", "bundle")] {
            let package: crate::registry::ResolvedPackage = serde_yaml::from_str(&format!(
                "{{name: {key}, version: 1.0.0, type: {kind}, artifacts: {{}}}}"
            ))
            .unwrap();
            file.containers[key].resolved_package = Some(package);
            std::fs::create_dir_all(crate::build_record::package_dir(dir.path(), key)).unwrap();
        }
        let binary = crate::build_record::package_dir(dir.path(), "state").join("state");
        std::fs::write(&binary, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755)).unwrap();
        let parts = CtxParts::offline(dir.path());
        let ctx = parts.ctx(&file);
        let source = |key: &str| {
            let user_env = container_env(&ctx, key, &file.containers[key], false).unwrap();
            crate::vm_call::sealed_source(&user_env, key)
                .unwrap_or_else(|reason| panic!("{key}: {reason}"))
                .0
        };
        match source("state") {
            Source::Binary {
                package,
                executable,
                ..
            } => assert_eq!((package.as_str(), executable.as_str()), ("state", "state")),
            other => panic!("not a binary: {other:?}"),
        }
        assert!(matches!(source("kit"), Source::Bundle { package, .. } if package == "kit"));
        assert!(matches!(source("local"), Source::Local { .. }));
    }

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

    /// iii fx: a project without `fx.sealed` runs as before: its up, restart and down make no
    /// `adapter::info` call and no seal call.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread")]
    async fn an_unsealed_project_makes_no_adapter_info_or_seal_call() {
        use crate::sandbox::tests::{answered, fake_engine_url, not_found};

        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("api")).unwrap();
        let pid = dir.path().join("pid");
        let _cleanup = crate::daemon::findings_lifecycle_tests::ProcessCleanup(vec![pid.clone()]);
        let path = compose_path(
            dir.path(),
            &format!(
                "startup_timeout: 5s\nstop_timeout: 500ms\ncontainers:\n  api:\n    worker: path://./api\n    scripts:\n      run: 'echo $$$$ > {pid}; exec sleep 60'\n",
                pid = pid.display(),
            ),
        );
        let pid_file = pid.clone();
        let (url, mut called) = fake_engine_url(move |function, _| match function {
            "engine::workers::list" => {
                let alive = std::fs::read_to_string(&pid_file)
                    .ok()
                    .and_then(|pid| pid.trim().parse::<u32>().ok())
                    .is_some_and(crate::process::is_running);
                let workers: Vec<serde_json::Value> = alive
                    .then(|| serde_json::json!({ "name": "api", "namespace": "shop" }))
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
            &format!("unsealed-{}", uuid::Uuid::new_v4()),
            "shop".into(),
            ComposeFile::load(&path).unwrap(),
            engine,
            url,
        )
        .await
        .unwrap();
        let up = project.up(None, "up".into()).await;
        assert_eq!(up.status, crate::lifecycle::OpStatus::Ok, "{up:?}");
        let restart = project.restart_one("api", "restart".into()).await;
        assert_eq!(
            restart.status,
            crate::lifecycle::OpStatus::Ok,
            "{restart:?}"
        );
        let down = project.down(None, "down".into()).await;
        assert_eq!(down.status, crate::lifecycle::OpStatus::Ok, "{down:?}");
        project.shutdown().await;

        let mut functions = Vec::new();
        while let Ok((function, _)) = called.try_recv() {
            functions.push(function);
        }
        assert!(
            functions
                .iter()
                .any(|function| function == "engine::workers::list"),
            "{functions:?}"
        );
        for function in &functions {
            assert!(
                !function.contains("adapter::info")
                    && !function.contains("fx::seal")
                    && !function.contains("start-sealed")
                    && !function.contains("seal-events"),
                "{function}"
            );
        }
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
        atomic::{AtomicBool, AtomicUsize, Ordering},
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
        /// Holds that answer back while set; `asked` once `complete` comes.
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
        url: String,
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
                    "startup_timeout: 3s\nstop_timeout: 500ms\ncontainers:\n  api:\n    worker: path://./workers/api\n    restart:\n      condition: on-failure\n      order: start-first\n    scripts:\n      run: 'echo \"$$III_FX\" >> {}; echo $$$$ >> {}; exec sleep 60'\n{scripts}",
                    dir.path().join("fx").display(),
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
            let ran = move || {
                let starts = std::fs::read_to_string(&replacing).unwrap_or_default();
                starts.lines().count()
            };
            let before = AtomicUsize::new(0);
            // What the last process says when it registers.
            let announced = dir.path().join("fx");
            let fx = move || {
                let sent = std::fs::read_to_string(&announced).unwrap_or_default();
                let last = sent.lines().last().unwrap_or_default();
                serde_json::from_str::<serde_json::Value>(last).unwrap_or_default()
            };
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
                "engine::workers::info" => answered(serde_json::json!({
                    "worker": { "name": "api", "namespace": "shop", "fx": fx() }
                })),
                "engine::workers::handover" => {
                    let fault = match data["action"].as_str() {
                        Some("open") => {
                            before.store(ran(), Ordering::SeqCst);
                            None
                        }
                        Some(action @ ("ready" | "complete")) => {
                            // The wait must not keep the runtime's timers from the test.
                            tokio::task::block_in_place(|| {
                                let wait =
                                    || std::thread::sleep(std::time::Duration::from_millis(5));
                                // A replacement that registered has run: its script's line is
                                // there.
                                while ran() <= before.load(Ordering::SeqCst) {
                                    wait();
                                }
                                if action == "ready" {
                                    return;
                                }
                                wrong.asked.store(true, Ordering::SeqCst);
                                while wrong.slow.load(Ordering::SeqCst) {
                                    wait();
                                }
                            });
                            if action == "ready" {
                                let fx = fx();
                                let allowed_effects = fx["allowed_effects"].as_array().into_iter().flatten();
                                let names: Vec<_> = allowed_effects.map(|effect_set| &effect_set["name"]).collect();
                                return answered(
                                    serde_json::json!({ "handover_id": "one", "fx_allowed_effects": names }),
                                );
                            }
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
                "compose::list" => answered(serde_json::json!({ "projects": [] })),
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
                url.clone(),
            )
            .await
            .unwrap();
            let up = project.up(None, "up".into()).await;
            assert_eq!(up.status, crate::lifecycle::OpStatus::Ok, "{up:?}");
            Self {
                dir,
                project,
                engine: faults,
                url,
                _cleanup: cleanup,
            }
        }

        /// `compose::up` of the file with `from` changed to `to`.
        async fn edit(&self, from: &str, to: &str) -> crate::lifecycle::OpResult {
            let path = self.dir.path().join("worker-compose.yaml");
            let text = std::fs::read_to_string(&path).unwrap();
            assert!(text.contains(from), "{text}");
            std::fs::write(&path, text.replace(from, to)).unwrap();
            self.project
                .up_declared_until_shutdown(
                    ComposeFile::load(&path).unwrap(),
                    None,
                    &Default::default(),
                    Vec::new(),
                    "edit".into(),
                    crate::shutdown::ShutdownController::default().signal(),
                )
                .await
                .unwrap()
        }

        /// The processes that `api` has had, and whether the last one runs.
        fn processes(&self) -> (usize, bool) {
            let starts = std::fs::read_to_string(self.dir.path().join("starts")).unwrap();
            let last = starts.lines().last().and_then(|pid| pid.parse().ok());
            (
                starts.lines().count(),
                last.is_some_and(crate::process::is_running),
            )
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

    /// The engine forgets the handover of a worker and by then nobody has its name: the new
    /// process gets the name by a handover all the same, whoever comes back to it first. Not
    /// from a worker with other limits (iii fx).
    #[tokio::test(flavor = "multi_thread")]
    async fn a_take_over_tried_again_does_not_race_for_a_free_name() {
        for limited in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            std::fs::create_dir_all(dir.path().join("api")).unwrap();
            std::fs::write(dir.path().join("api/iii.worker.yaml"), "name: api\n").unwrap();
            let path = dir.path().join("worker-compose.yaml");
            std::fs::write(
                &path,
                "startup_timeout: 3s\nstop_timeout: 500ms\ncontainers:\n  api:\n    worker: path://./api\n    scripts: { run: 'exec sleep 60' }\n",
            )
            .unwrap();
            let file = ComposeFile::load(&path).unwrap();
            // Two opens, and which of them was completed.
            let opened = Arc::new(Mutex::new(Vec::new()));
            let completed = Arc::new(Mutex::new(Vec::new()));
            let (opens, completes) = (opened.clone(), completed.clone());
            let replaced = AtomicBool::new(false);
            let (url, _called) = fake_engine_url(move |function, data| match function {
                "engine::workers::list" => answered(serde_json::json!({
                    "workers": [{ "name": "api", "namespace": "shop" }]
                })),
                "engine::functions::list" => answered(serde_json::json!({ "functions": [] })),
                // Who comes back to the name does so after the second `open`.
                "engine::workers::info" => {
                    let allowed_effects = match limited && replaced.load(Ordering::SeqCst) {
                        true => serde_json::json!([{ "name": "read-only" }]),
                        false => serde_json::json!([]),
                    };
                    answered(serde_json::json!({ "worker": { "fx": { "allowed_effects": allowed_effects } } }))
                }
                "engine::workers::handover" => match data["action"].as_str() {
                    Some("open") => {
                        let mut opens = opens.lock().unwrap();
                        let free = !opens.is_empty();
                        replaced.store(free, Ordering::SeqCst);
                        opens.push(data["allow_free"].clone());
                        match free && data["allow_free"] != true {
                            true => failure("HANDOVER_NO_HOLDER"),
                            false => answered(serde_json::json!({
                                "handover_id": format!("handover {}", opens.len())
                            })),
                        }
                    }
                    Some("complete") if data["handover_id"] == "handover 1" => {
                        failure("HANDOVER_NOT_FOUND")
                    }
                    Some("complete") => {
                        completes.lock().unwrap().push(data["handover_id"].clone());
                        answered(serde_json::json!({ "handover_id": data["handover_id"] }))
                    }
                    Some("cancel") => failure("HANDOVER_NOT_FOUND"),
                    _ => answered(serde_json::json!({})),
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
            engine.mark_handover();
            let project = crate::project::Project::open(
                &format!("take-over-free-{}", uuid::Uuid::new_v4()),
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
            assert_eq!(*opened.lock().unwrap(), [false, true], "{up:?}");
            let completed = completed.lock().unwrap().clone();
            let api = up
                .containers
                .iter()
                .find(|result| result.container == "api");
            let api = api.expect("api has a result");
            if limited {
                assert!(completed.is_empty(), "{up:?}");
                let error = api.error.as_ref().unwrap_or_else(|| panic!("{up:?}"));
                assert_eq!(error.code, "TAKE_OVER_FX_CHANGED", "{up:?}");
            } else {
                assert_eq!(completed, ["handover 2"], "{up:?}");
                assert_eq!(up.status, crate::lifecycle::OpStatus::Ok, "{up:?}");
            }
        }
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

    /// The replacement of an edit failed, so the worker runs what it ran before: the next `up` of
    /// the same file tries the edit again.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_edit_whose_replacement_failed_is_tried_again_by_the_next_up() {
        let api = Running::up("").await;
        *api.engine.complete.lock().unwrap() = Some(failure("HANDOVER_TIMEOUT"));
        let failed = api.edit("sleep 60", "sleep 61").await;
        assert_eq!(failed.status, crate::lifecycle::OpStatus::Failed);
        *api.engine.complete.lock().unwrap() = None;
        let again = api.edit("sleep 61", "sleep 61").await;
        let processes = api.processes();
        let last = api.edit("sleep 61", "sleep 61").await;
        let unchanged = api.processes();
        api.project.shutdown().await;
        assert_eq!(again.status, crate::lifecycle::OpStatus::Ok, "{again:?}");
        assert_eq!(processes, (3, true));
        assert_eq!(last.status, crate::lifecycle::OpStatus::Ok, "{last:?}");
        assert_eq!(unchanged, processes, "applied once");
    }

    /// What `api` runs, seen from the file before and after its `sleep 60` became `sleep 61`: for
    /// each, whether `api` still has to restart for it.
    async fn outdated_for(api: &Running, before: &ComposeFile) -> (bool, bool) {
        let after = ComposeFile::load(api.dir.path().join("worker-compose.yaml")).unwrap();
        let outdated = async |file| api.project.outdated(file).await == ["api"];
        (outdated(before).await, outdated(&after).await)
    }

    /// An edit of another setting than `fx` starts the replacement beside the running worker. It
    /// took over, so the worker runs the edit.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_replacement_that_takes_over_runs_the_edit() {
        let api = Running::up("").await;
        let before = api.project.held_file().await;
        let up = api.edit("sleep 60", "sleep 61").await;
        let outdated = outdated_for(&api, &before).await;
        api.project.shutdown().await;
        assert_eq!(up.status, crate::lifecycle::OpStatus::Ok, "{up:?}");
        let asked = api.engine.asked.load(Ordering::SeqCst);
        assert!(asked, "the running one stopped first");
        assert_eq!(outdated, (true, false));
    }

    /// One that fails leaves the worker as it was, and the edit open.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_replacement_that_fails_leaves_the_edit_open() {
        let api = Running::up("").await;
        let before = api.project.held_file().await;
        *api.engine.complete.lock().unwrap() = Some(failure("HANDOVER_TIMEOUT"));
        let up = api.edit("sleep 60", "sleep 61").await;
        let outdated = outdated_for(&api, &before).await;
        api.project.shutdown().await;
        assert_eq!(up.status, crate::lifecycle::OpStatus::Failed, "{up:?}");
        assert_eq!(outdated, (false, true));
    }

    /// A second copy with an edited file takes `api` over from the running one: the worker that it
    /// started runs that file.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_worker_that_was_taken_over_runs_the_file_of_the_new_copy() {
        let api = Running::up("").await;
        let before = api.project.held_file().await;
        let path = api.dir.path().join("worker-compose.yaml");
        let text = std::fs::read_to_string(&path).unwrap();
        std::fs::write(&path, text.replace("sleep 60", "sleep 61")).unwrap();
        let after = ComposeFile::load(&path).unwrap();
        let engine = crate::engine::EngineClient::connect(&api.url, "second", "shop");
        while !engine.is_connected() {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        // As the take-over of the daemon's name does.
        engine.mark_handover();
        let copy = crate::project::Project::open(
            &format!("second-copy-{}", uuid::Uuid::new_v4()),
            "shop".into(),
            after.clone(),
            Arc::new(engine),
            api.url.clone(),
        )
        .await
        .unwrap();
        let shutdown = crate::shutdown::ShutdownController::default();
        let up = copy
            .take_over_until_shutdown("take".into(), shutdown.signal(), &Default::default())
            .await
            .expect("it is not interrupted");
        let outdated = (copy.outdated(&before).await, copy.outdated(&after).await);
        copy.shutdown().await;
        api.project.shutdown().await;
        assert_eq!(up.status, crate::lifecycle::OpStatus::Ok, "{up:?}");
        let asked = api.engine.asked.load(Ordering::SeqCst);
        assert!(asked, "it did not take the name over");
        assert_eq!(outdated, (vec!["api".to_string()], vec![]));
    }

    const EFFECT_SETS: &str = "      order: start-first\n    fx: {allowed_effects: [read-only]}\n";
    const NO_EFFECT_SETS: &str = "      order: start-first\n";

    /// An edit of `fx` stops the worker first, so it does not go on without its new limits because
    /// its replacement did not come up.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_edit_that_gives_effect_sets_stops_the_worker_first() {
        let api = Running::up("").await;
        *api.engine.complete.lock().unwrap() = Some(failure("HANDOVER_TIMEOUT"));
        let up = api.edit(NO_EFFECT_SETS, EFFECT_SETS).await;
        let starts = std::fs::read_to_string(api.dir.path().join("starts")).unwrap();
        let first = starts.lines().next().unwrap().parse().unwrap();
        let (first, processes) = (crate::process::is_running(first), api.processes());
        api.project.shutdown().await;
        assert_eq!(up.status, crate::lifecycle::OpStatus::Ok, "{up:?}");
        assert!(!first, "the process without effect sets still runs: {up:?}");
        assert_eq!(processes, (2, true));
        let asked = api.engine.asked.load(Ordering::SeqCst);
        assert!(!asked, "it was replaced beside the running one");
        let fx = std::fs::read_to_string(api.dir.path().join("fx")).unwrap();
        assert!(fx.lines().last().unwrap().contains("\"read-only\""), "{fx}");
    }

    /// So does another trust of its package, also when no edit of the file gave it.
    #[tokio::test(flavor = "multi_thread")]
    async fn another_trust_stops_the_worker_first() {
        let api = Running::up("").await;
        let registered_with = "{\"ceiling\":\"confirmed\"}\n";
        std::fs::write(api.dir.path().join("fx"), registered_with).unwrap();
        let engine = api.engine.clone();
        let (restart, started) = api.restart().await;
        assert_eq!(
            restart.status,
            crate::lifecycle::OpStatus::Ok,
            "{restart:?}"
        );
        assert_eq!(started, 2);
        let asked = engine.asked.load(Ordering::SeqCst);
        assert!(!asked, "it was replaced beside the running one");
    }

    /// A replacement whose SDK ignores the effect sets never gets the name: the worker it was to
    /// replace goes on, and the answer says why.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_replacement_that_ignores_its_effect_sets_leaves_the_worker_running() {
        let api = Running::up("").await;
        let limited = api.edit(NO_EFFECT_SETS, EFFECT_SETS).await;
        assert_eq!(
            limited.status,
            crate::lifecycle::OpStatus::Ok,
            "{limited:?}"
        );
        let up = api.edit("$$III_FX", "an old SDK").await;
        let name_moved = api.engine.asked.load(Ordering::SeqCst);
        let starts = std::fs::read_to_string(api.dir.path().join("starts")).unwrap();
        let running: Vec<bool> = starts
            .lines()
            .map(|pid| crate::process::is_running(pid.parse().unwrap()))
            .collect();
        api.project.shutdown().await;
        let failed = up.containers.iter().find_map(|it| it.error.as_ref());
        let failed = failed.expect("why");
        assert_eq!(failed.code, "FX_ALLOWED_EFFECTS_NOT_APPLIED", "{up:?}");
        assert!(
            failed.message.ends_with("api keeps running as it was"),
            "{failed:?}"
        );
        assert_eq!(running, [false, true, false], "{up:?}");
        assert!(!name_moved, "{up:?}");
    }

    /// The running copy gives `api` effect sets while the take-over prepares (a build, another
    /// worker). The second copy, whose file has none, does not take it over without them.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_take_over_sees_the_fx_that_a_worker_got_while_it_prepared() {
        for changes in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            std::fs::create_dir_all(dir.path().join("api")).unwrap();
            std::fs::write(dir.path().join("api/iii.worker.yaml"), "name: api\n").unwrap();
            let path = dir.path().join("worker-compose.yaml");
            std::fs::write(
                &path,
                "startup_timeout: 3s\nstop_timeout: 500ms\ncontainers:\n  api:\n    worker: path://./api\n    scripts: { run: 'exec sleep 60' }\n",
            )
            .unwrap();
            let file = ComposeFile::load(&path).unwrap();
            let moved = Arc::new(AtomicBool::new(false));
            let (moves, opened) = (moved.clone(), AtomicBool::new(false));
            let (url, _called) = fake_engine_url(move |function, data| match function {
                "engine::workers::list" => answered(serde_json::json!({
                    "workers": [{ "name": "api", "namespace": "shop" }]
                })),
                "engine::functions::list" => answered(serde_json::json!({ "functions": [] })),
                "engine::workers::info" => {
                    let limited =
                        changes && opened.load(Ordering::SeqCst) && !moves.load(Ordering::SeqCst);
                    let allowed_effects = match limited {
                        true => serde_json::json!([{ "name": "read-only" }]),
                        false => serde_json::json!([]),
                    };
                    answered(serde_json::json!({ "worker": { "fx": {
                        "ceiling": "self-declared", "allowed_effects": allowed_effects,
                    } } }))
                }
                "engine::workers::handover" => {
                    match data["action"].as_str() {
                        Some("open") => opened.store(true, Ordering::SeqCst),
                        Some("complete") => moves.store(true, Ordering::SeqCst),
                        _ => {}
                    }
                    answered(serde_json::json!({ "handover_id": "one" }))
                }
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
            engine.mark_handover();
            let project = crate::project::Project::open(
                &format!("take-over-fx-{}", uuid::Uuid::new_v4()),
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
            // The control: with the same fx to the end, the name moves.
            assert_eq!(
                moved.load(Ordering::SeqCst),
                !changes,
                "changes: {changes}: {up:?}"
            );
        }
    }

    /// An update cancelled before it got to a worker leaves that one for the next.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_update_cancelled_before_it_got_to_a_worker_is_still_pending() {
        let api = Running::up("").await;
        let operations = crate::operation::OperationManager::new(api.project.engine().client());
        // An id of its own: operations are found by their prefix, in the whole process.
        let id = format!("cancelled-{}", uuid::Uuid::new_v4());
        let operation = operations.create_with_id(id.clone(), 1).await.unwrap();
        operation.cancel();
        let path = api.dir.path().join("worker-compose.yaml");
        let text = std::fs::read_to_string(&path).unwrap();
        std::fs::write(&path, text.replace("sleep 60", "sleep 61")).unwrap();
        let file = ComposeFile::load(&path).unwrap();
        let (_, _, interrupted) = api
            .project
            .reconcile_file(file.clone(), &["api".into()], id)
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
