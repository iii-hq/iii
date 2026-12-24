// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! A sealed run, driven by the Compose daemon (R7 task 6). Arm the engine, start the worker
//! through `worker::start-sealed`, bind the receipt, relay every event page, and revoke first on
//! every way out. A failure before the receipt starts no worker code; a failure after it stops
//! the run. Nothing falls back to `worker::start`.
//!
//! ```text
//!  start: arm ─► start-sealed ─► receipt check ─► package post == pre ─► ready (Live)
//!  every tick: seal-events ─► engine events ─► worker::status
//!  stop:  catch-up page ─► revoke ─► worker::stop ─► final page ("final": true)
//!  exit:  catch-up page ─► revoke ─► final page ─► a code not 0: FX_SEAL_WORKLOAD_EXITED,
//!         or the adapter's typed end (`end_reason`), such as FX_SEAL_MEMORY_LIMIT
//!  lost:  revoke{lost} ─► worker::stop
//! ```

use std::process::ExitStatus;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use futures::future::BoxFuture;
use iii_sandbox_contract::{
    ADAPTER_INFO_SUFFIX, AdapterInfo, AdapterInfoRequest, BOUNDARY_JAIL, BOUNDARY_VM,
    ContentDigest, ControlSecret, PROOF_VOUCH, ProofVouchRequest, SEAL_ARM, SEAL_ARM_DEADLINE_MS,
    SEAL_EVENTS, SEAL_READY, SEAL_REVOKE, SealArmRequest, SealBoundary, SealControlResponse,
    SealEvent, SealEventsRequest, SealId, SealLimits, SealReadyRequest, SealRevokeReason,
    SealRevokeRequest, SealRun, SealState, State, TokenHash, WORKER_SEAL_EVENTS,
    WORKER_START_SEALED, WORKER_STATUS, WORKER_STOP, WorkerBuildRef, WorkerSealEventsRequest,
    WorkerSealEventsResponse, WorkerSource, WorkerStartSealedRequest, WorkerStartSealedResponse,
    WorkerStatus, WorkerStatusRequest, WorkerStopRequest,
};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use tokio::sync::{Mutex, watch};
use tokio::task::JoinHandle;

use super::checks::{
    ADAPTER_UNAVAILABLE, ADAPTER_UNSUPPORTED, BREACH_NOT_PERSISTED, CONTROL, EVIDENCE_UNDELIVERED,
    LOST, MAX_LISTED, MEMORY_LIMIT, PACKAGE_CHANGED, PERMANENT, RECEIPT, Refusal, START_REFUSED,
    STOP_UNCONFIRMED, WORKLOAD_EXITED,
};
use super::left_out::notices;
use super::{CompiledSeal, LeftOut, SealNote};
use crate::process::Outcome;
use crate::shutdown::ShutdownSignal;

/// How often a live run's events are relayed: well inside the engine's lease.
pub const TICK: Duration = Duration::from_millis(if cfg!(test) { 20 } else { 2_000 });
/// Every other call's budget.
const CALL_TIMEOUT_MS: u64 = 10_000;
const CALL_TIMEOUT: Duration = Duration::from_millis(CALL_TIMEOUT_MS);
/// Room for the receipt and package checks between the start and `ready`.
const READY_MARGIN_MS: u64 = 5_000;
/// `worker::start-sealed` boots the guest. The engine revokes an armed seal with no `ready`
/// by its arm deadline, so the start, the checks and `ready` all end before it.
const START_TIMEOUT: Duration =
    Duration::from_millis(SEAL_ARM_DEADLINE_MS - CALL_TIMEOUT_MS - READY_MARGIN_MS);
/// The adapter's own bound on a sealed `worker::stop` (revoke, reap, drain). It does not use
/// `grace_ms`.
const ADAPTER_SEALED_STOP: Duration = crate::sandbox::ADAPTER_VM_STOP_GRACE;
/// The adapter waits up to this long for the reap before it answers `worker::seal-events` of a
/// run that ended.
const ADAPTER_REAP_WAIT_MS: u64 = 30_000;
/// The final page's budget: the adapter's reap wait, then one call.
const FINAL_PAGE_TIMEOUT: Duration = Duration::from_millis(ADAPTER_REAP_WAIT_MS + CALL_TIMEOUT_MS);

/// The budget of the `adapter::info` that says why a run is in a jail. It runs beside the live
/// run, never in its way, and the adapter may check the signed door again (each check up to 20 s).
const VM_REASON_TIMEOUT: Duration = Duration::from_secs(30);

/// How long Compose waits for a sealed `worker::stop` with `grace`.
fn stop_wait(grace: Duration) -> Duration {
    grace.max(ADAPTER_SEALED_STOP) + CALL_TIMEOUT
}

/// Whether the boot ended: what a confirmed `worker::stop` answers.
fn ended(status: &WorkerStatus) -> bool {
    matches!(status.state, State::Stopped | State::Exited)
}

/// Engine control codes a sealed start passes through unchanged.
const ENGINE_CODES: [&str; 7] = [
    "FX_SEAL_UNAVAILABLE",
    "FX_SEAL_FORBIDDEN",
    "FX_SEAL_UNBOUND",
    "FX_SEAL_BUSY",
    "FX_SEAL_GAP",
    SEAL_INVALID,
    BREACH_NOT_PERSISTED,
];
const SEAL_INVALID: &str = "FX_SEAL_INVALID";

/// A call that did not succeed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallError {
    /// The remote code: an S-code of the adapter, or an engine code.
    pub code: Option<String>,
    pub message: String,
    /// No answer came: no connection, or a timeout. The next tick asks again.
    pub transient: bool,
}

impl CallError {
    fn is(&self, code: &str) -> bool {
        self.code.as_deref() == Some(code)
    }
}

/// The calls of a sealed run. The daemon's is [`ClientTransport`]; tests record them.
pub trait SealTransport: Send + Sync + 'static {
    /// `<adapter>::<suffix>` in the adapter's namespace.
    fn adapter(
        &self,
        suffix: &'static str,
        payload: Value,
        timeout: Duration,
    ) -> BoxFuture<'_, Result<Value, CallError>>;
    /// A function of the engine, such as `engine::fx::seal::arm`.
    fn engine(
        &self,
        function: &'static str,
        payload: Value,
        timeout: Duration,
    ) -> BoxFuture<'_, Result<Value, CallError>>;
    /// Copies the log of boot `vm_id` to the container's log while it runs. Ends when the stream
    /// closes.
    fn follow_logs(&self, auth: String, vm_id: String) -> BoxFuture<'_, ()>;
}

async fn adapter_call<T: DeserializeOwned>(
    transport: &dyn SealTransport,
    suffix: &'static str,
    request: &impl Serialize,
    timeout: Duration,
) -> Result<T, CallError> {
    registered_call(transport, suffix, request, timeout, Duration::ZERO).await
}

/// [`adapter_call`], with a function that the adapter has not registered asked again for up to
/// `registering` (see [`crate::sandbox::until_registered`]).
async fn registered_call<T: DeserializeOwned>(
    transport: &dyn SealTransport,
    suffix: &'static str,
    request: &impl Serialize,
    timeout: Duration,
    registering: Duration,
) -> Result<T, CallError> {
    let payload = serde_json::to_value(request).map_err(invalid)?;
    let reply = crate::sandbox::until_registered(registering, unregistered, || {
        transport.adapter(suffix, payload.clone(), timeout)
    })
    .await?;
    serde_json::from_value(reply).map_err(invalid)
}

/// Whether the engine answered that no worker registered the function.
fn unregistered(error: &CallError) -> bool {
    error.is("function_not_found")
}

async fn engine_call(
    transport: &dyn SealTransport,
    function: &'static str,
    request: &impl Serialize,
) -> Result<SealControlResponse, CallError> {
    let payload = serde_json::to_value(request).map_err(invalid)?;
    let reply = transport.engine(function, payload, CALL_TIMEOUT).await?;
    serde_json::from_value(reply).map_err(invalid)
}

/// Tells the engine which programs a live run executes, when a build on this machine knows them.
/// The answer is a line for the operator. No failure here stops the worker: it runs sealed and
/// registers, with the grade that it has without a proof.
async fn vouch(
    transport: &dyn SealTransport,
    ready: &SealReadyRequest,
    seal_id: &SealId,
    request: &WorkerStartSealedRequest,
) -> Option<String> {
    use crate::fx::prove::programs;
    let start = super::proof::Started {
        source: &request.source,
        build: request.build.as_ref(),
        env: &request.env,
        package: &ready.package,
    };
    let programs = match super::proof::vouched(&start, programs) {
        Ok(programs) if programs.is_empty() => return None,
        Ok(programs) => programs,
        Err(reason) => return Some(format!("no function of it can be proven: {reason}")),
    };
    let known = programs.len();
    let vouch = ProofVouchRequest {
        control_token: ready.control_token.clone(),
        namespace: ready.namespace.clone(),
        worker: ready.worker.clone(),
        seal_id: seal_id.clone(),
        package: ready.package.clone(),
        programs,
    };
    let payload = serde_json::to_value(&vouch).ok()?;
    match transport.engine(PROOF_VOUCH, payload, CALL_TIMEOUT).await {
        Ok(_) => Some(format!("{known} of its functions can be proven")),
        Err(error) => Some(format!(
            "no function of it can be proven: {}",
            error.message
        )),
    }
}

fn invalid(error: serde_json::Error) -> CallError {
    CallError {
        code: None,
        message: format!("the answer does not read: {error}"),
        transient: false,
    }
}

/// Gives the grants one sealed run of the adapter takes. An adapter that does not answer
/// `adapter::info` (absent, down, or restarting) is [`ADAPTER_UNAVAILABLE`], which a retry can
/// change; one that answers without `worker.seal` is [`ADAPTER_UNSUPPORTED`].
pub async fn check_adapter(transport: &dyn SealTransport) -> Result<SealLimits, Refusal> {
    check_adapter_named(transport)
        .await
        .map(|(limits, _)| limits)
}

/// [`check_adapter`], with the name that the adapter gives itself.
pub async fn check_adapter_named(
    transport: &dyn SealTransport,
) -> Result<(SealLimits, String), Refusal> {
    check_adapter_registered(transport, Duration::ZERO).await
}

/// [`check_adapter_named`] for a sealed start. An adapter that is up but has not registered
/// `adapter::info` yet, which the engine answers `function_not_found`, is asked again for up to
/// `registering` from the first such answer. The engine answers the same when no adapter runs,
/// so that refusal comes after the wait too. Every other answer, and one still not found after
/// the wait, gives what [`check_adapter_named`] gives.
pub async fn check_adapter_registered(
    transport: &dyn SealTransport,
    registering: Duration,
) -> Result<(SealLimits, String), Refusal> {
    let payload = serde_json::to_value(AdapterInfoRequest {}).expect("an empty request");
    let answer = crate::sandbox::until_registered(registering, unregistered, || {
        transport.adapter(ADAPTER_INFO_SUFFIX, payload.clone(), CALL_TIMEOUT)
    })
    .await;
    let answer = answer.map_err(|error| {
        Refusal::new(
            ADAPTER_UNAVAILABLE,
            format!(
                "the sandbox adapter does not answer adapter::info ({}); start or install it",
                error.message
            ),
        )
    })?;
    let info: AdapterInfo = serde_json::from_value(answer).map_err(|error| {
        Refusal::new(
            ADAPTER_UNSUPPORTED,
            format!("the sandbox adapter's adapter::info does not read: {error}"),
        )
    })?;
    if info.supports_worker_seal() {
        return Ok((info.seal_mount_limits(), info.adapter));
    }
    let said = unavailable_reasons(info.seal_unavailable.as_deref().unwrap_or_default());
    // An adapter of contract 1.8 that says why knows this host: its reasons (a folder rule, a
    // missing cgroup, the root step), not the kind of host, say what to fix.
    let speaks_seal =
        info.contract.major == iii_sandbox_contract::CONTRACT_MAJOR && info.contract.minor >= 8;
    let reason = match said {
        Some(said) if speaks_seal => format!(
            "sandbox adapter {} {} cannot seal a worker here; the adapter says: {said}",
            info.adapter, info.adapter_version
        ),
        said => {
            let mut reason = format!(
                "sandbox adapter {} {} cannot seal a worker here: a sealed worker needs contract \
                 1.8 with worker.seal, which a Linux host with a VM or jail boundary, or an Apple \
                 Silicon Mac with Hypervisor.framework, has",
                info.adapter, info.adapter_version
            );
            if let Some(said) = said {
                reason.push_str("; the adapter says: ");
                reason.push_str(&said);
            }
            reason
        }
    };
    Err(Refusal::new(ADAPTER_UNSUPPORTED, reason))
}

/// Most `seal_unavailable` reasons a refusal shows.
const MAX_UNAVAILABLE_REASONS: usize = 8;
/// Most characters of one reason: room for a remedy and the docs link that follows it.
const MAX_REASON_CHARS: usize = 400;

/// The adapter's reasons on one line, bounded so it cannot flood the refusal; `None` for none
/// (blank ones do not count).
pub(crate) fn unavailable_reasons(reasons: &[String]) -> Option<String> {
    let reasons: Vec<&String> = reasons.iter().filter(|r| !r.trim().is_empty()).collect();
    if reasons.is_empty() {
        return None;
    }
    let mut shown: Vec<String> = reasons
        .iter()
        .take(MAX_UNAVAILABLE_REASONS)
        .map(|reason| {
            let mut chars = reason.chars().map(|c| if c.is_control() { ' ' } else { c });
            let mut line: String = chars.by_ref().take(MAX_REASON_CHARS).collect();
            if chars.next().is_some() {
                line.push('…');
            }
            line
        })
        .collect();
    let more = reasons.len().saturating_sub(MAX_UNAVAILABLE_REASONS);
    if more > 0 {
        shown.push(format!("and {more} more"));
    }
    Some(shown.join("; "))
}

/// Why run `worker` is in a jail and not in a VM: the adapter's `seal_vm_unavailable`, asked
/// once the run is ready, or what Compose knows when the adapter does not say; bounded as a
/// refusal's reasons. On a host that runs VMs, a warning in the daemon's log names it: a jail
/// shares the host's kernel. An adapter that has not registered `adapter::info` yet is asked
/// again (see [`crate::sandbox::until_registered`]).
async fn why_not_vm(transport: &dyn SealTransport, worker: &str, host_runs_vms: bool) -> String {
    let payload = serde_json::to_value(AdapterInfoRequest {}).expect("an empty request");
    let reply = crate::sandbox::until_registered(crate::sandbox::INFO_RETRY, unregistered, || {
        transport.adapter(ADAPTER_INFO_SUFFIX, payload.clone(), VM_REASON_TIMEOUT)
    })
    .await;
    let why = match reply {
        Ok(reply) => match serde_json::from_value::<AdapterInfo>(reply) {
            Ok(info) => info
                .seal_vm_unavailable
                .filter(|reason| !reason.trim().is_empty())
                .unwrap_or_else(|| {
                    format!(
                        "the sandbox adapter {} {} gave no reason",
                        info.adapter, info.adapter_version
                    )
                }),
            Err(error) => format!("the adapter's adapter::info does not read: {error}"),
        },
        Err(error) => format!(
            "the adapter did not say: adapter::info failed ({})",
            error.message
        ),
    };
    let why = unavailable_reasons(&[why]).unwrap_or_default();
    if host_runs_vms {
        warn_jail(worker, &why);
    }
    why
}

/// The warning of a run in a jail on a host that runs VMs, with why it is not in a VM.
fn warn_jail(worker: &str, why: &str) {
    crate::report::daemon_line(
        &format!(
            "{worker}: sealed run in a jail, not in a VM, on a host that runs VMs: {why}; a jail \
             shares the host's kernel, a weaker boundary than a VM"
        ),
        true,
    );
}

/// The reason in the warning of a run stopped before the adapter said why it is in a jail.
const STOPPED_BEFORE_THE_REASON: &str = "the run stopped before the adapter said why";

/// The name of `boundary` on the wire: `vm` or `jail`.
fn boundary_name(boundary: SealBoundary) -> &'static str {
    match boundary {
        SealBoundary::Vm => BOUNDARY_VM,
        SealBoundary::Jail => BOUNDARY_JAIL,
    }
}

/// The engine code of `error` as a refusal; one Compose does not name is [`CONTROL`].
fn engine_refusal(error: &CallError, what: &str) -> Refusal {
    let code = ENGINE_CODES
        .into_iter()
        .find(|code| error.is(code))
        .unwrap_or(CONTROL);
    Refusal::new(code, format!("{what}: {}", error.message))
}

/// The boot of a sealed start that failed: the run the adapter named, and whether `ready` went
/// to the engine, which may then hold the run.
#[derive(Clone, Copy)]
struct Boot<'a> {
    auth: &'a str,
    state_key: &'a str,
    run: &'a SealRun,
    ready_sent: bool,
}

/// A sealed start failed after `arm`: revoke first, then stop the boot, if there is one. A stop
/// the adapter does not confirm is [`STOP_UNCONFIRMED`], so no restart starts the worker again.
/// After a confirmed stop, the boot's evidence: the final page when the engine may hold the run,
/// else a check that the boot saw no refusal.
async fn failed(
    transport: &dyn SealTransport,
    revoke: &SealRevokeRequest,
    boot: Option<Boot<'_>>,
    refusal: Refusal,
) -> Refusal {
    let _ = engine_call(transport, SEAL_REVOKE, revoke).await;
    let Some(boot) = boot else {
        return refusal;
    };
    // A start can come right after the adapter starts: a function that it has not registered yet
    // is asked again.
    let stopped = registered_call::<WorkerStatus>(
        transport,
        WORKER_STOP,
        &WorkerStopRequest {
            auth: boot.auth.to_string(),
            vm_id: boot.run.vm_id.clone(),
            instance: boot.run.instance.get(),
            grace_ms: 0,
        },
        stop_wait(Duration::ZERO),
        crate::sandbox::INFO_RETRY,
    )
    .await;
    if !matches!(&stopped, Ok(status) if ended(status)) {
        let note = match &stopped {
            Err(error) if unregistered(error) => format!(
                " (the engine had no {WORKER_STOP} of the adapter: the adapter does not run, or \
                 does not serve it)"
            ),
            _ => String::new(),
        };
        return Refusal::new(
            STOP_UNCONFIRMED,
            format!(
                "{}: {}; the adapter did not confirm the stop of the sealed run{note}, so it is \
                 not started again until a start stops it",
                refusal.code, refusal.reason
            ),
        );
    }
    let request = WorkerSealEventsRequest {
        auth: boot.auth.to_string(),
        state_key: boot.state_key.to_string(),
        run: boot.run.clone(),
        after: 0,
    };
    let page = fetch_events(
        transport,
        &request,
        FINAL_PAGE_TIMEOUT,
        crate::sandbox::INFO_RETRY,
    )
    .await;
    if !boot.ready_sent {
        // The engine never bound the run: no page goes there, so a refusal is never a breach.
        return match page {
            Ok(Some(page)) => refused_before_bind(&revoke.worker, &page, refusal),
            _ => refusal,
        };
    }
    let cause = match page {
        Ok(Some(page)) => {
            let last = SealEventsRequest {
                control_token: revoke.control_token.clone(),
                namespace: revoke.namespace.clone(),
                worker: revoke.worker.clone(),
                after: 0,
                page,
                last: true,
            };
            match engine_call(transport, SEAL_EVENTS, &last).await {
                Ok(_) => return refusal,
                Err(error) if error.transient => "no answer in time".to_string(),
                Err(error) => {
                    let refused = engine_refusal(&error, "the engine refused a page");
                    format!("{}: {}", refused.code, refused.reason)
                }
            }
        }
        Ok(None) => "no answer in time".to_string(),
        Err(lost) => format!("{}: {}", lost.code, lost.reason),
    };
    let undelivered = undelivered(&revoke.worker, cause);
    Refusal::new(
        undelivered.code,
        format!(
            "{}; the start had failed with {}: {}",
            undelivered.reason, refusal.code, refusal.reason
        ),
    )
}

/// `refusal` of a start whose boot the engine never bound, once the adapter gave the boot's
/// events: refusals there reach no breach, so the start fails for good with
/// [`EVIDENCE_UNDELIVERED`], and the record keeps what the start had.
fn refused_before_bind(worker: &str, page: &WorkerSealEventsResponse, refusal: Refusal) -> Refusal {
    let count = page.events.len() as u64 + page.dropped;
    if count == 0 {
        return refusal;
    }
    let first = page.events.first().map_or_else(
        || "lost by the adapter".to_string(),
        |event| format!("{}:{}", event.host.as_str(), event.port),
    );
    let refused = Refusal::new(
        EVIDENCE_UNDELIVERED,
        format!(
            "{count} {} before the run was bound (first: {first}), which the engine never \
             records as a breach; the start had failed with {}: {}; the worker is not started \
             again on its own: look at the run's log, then start it with compose::restart or \
             compose::up",
            if count == 1 { "refusal" } else { "refusals" },
            refusal.code,
            refusal.reason
        ),
    );
    crate::report::daemon_line(
        &format!("{worker}: {}: {}", refused.code, refused.reason),
        true,
    );
    refused
}

/// Reads the run's events after `request.after`. `Ok(None)` when the adapter did not answer; `Err`
/// when it lost them, or the page does not hold. `registering` as for [`registered_call`].
async fn fetch_events(
    transport: &dyn SealTransport,
    request: &WorkerSealEventsRequest,
    budget: Duration,
    registering: Duration,
) -> Result<Option<WorkerSealEventsResponse>, Refusal> {
    let page: WorkerSealEventsResponse =
        match registered_call(transport, WORKER_SEAL_EVENTS, request, budget, registering).await {
            Ok(page) => page,
            Err(error) if error.transient => return Ok(None),
            Err(error) => {
                let code = error.code.as_deref().unwrap_or("no code");
                return Err(Refusal::new(
                    LOST,
                    format!("the adapter lost the run's events ({code})"),
                ));
            }
        };
    page.validate_for(request)
        .map_err(|error| Refusal::new(LOST, format!("a page does not hold: {error}")))?;
    Ok(Some(page))
}

/// Why the final page of `worker`'s run did not count, from `cause`: a breach of the worker is
/// not persisted (C9), whether the engine took the page or not, or the page never reached it.
fn undelivered(worker: &str, cause: String) -> Refusal {
    let refusal = if cause.starts_with(BREACH_NOT_PERSISTED) {
        Refusal::new(
            BREACH_NOT_PERSISTED,
            format!("the engine did not persist the final evidence of the run: {cause}"),
        )
    } else {
        Refusal::new(
            EVIDENCE_UNDELIVERED,
            format!(
                "the final evidence of the run did not reach the engine ({cause}), and it may \
                 hold a breach; the worker is not started again on its own: look at the run's \
                 log, then start it with compose::restart or compose::up"
            ),
        )
    };
    crate::report::daemon_line(
        &format!("{worker}: {}: {}", refusal.code, refusal.reason),
        true,
    );
    refusal
}

/// What one sealed start needs beside the seal.
pub struct SealedStart {
    pub control: ControlSecret,
    /// The project namespace.
    pub namespace: String,
    /// The container key: the guest's worker name.
    pub worker: String,
    /// The project's sandbox token.
    pub auth: String,
    pub state_key: String,
    pub source: WorkerSource,
    /// [`super::guest_env::guest_env`], with the run token as `III_TOKEN`.
    pub env: std::collections::BTreeMap<String, String>,
    /// The run token of `env`.
    pub token: String,
    pub engine_url: String,
    pub build: Option<WorkerBuildRef>,
    pub seal: CompiledSeal,
    /// The package identity before the start.
    pub package: ContentDigest,
    /// The operator's fx, the value `III_FX` would hold.
    pub fx: Option<Value>,
    /// The guest's `III_CONFIG_NAME`: the one configuration entry the guest may reach.
    pub config_name: Option<String>,
    /// The references of the operator's `config_override`: the only ones that expand in a
    /// read of the entry by the guest (see [`super::config_refs`]).
    pub config_references: Vec<iii_sandbox_contract::ConfigReference>,
    /// The operator's `config_override`.
    pub config_override: Option<iii_sandbox_contract::ConfigOverride>,
    /// Whether this host runs VMs ([`crate::fx::boundary::host_vm`]). A run in a jail on such a
    /// host gets a warning: the VM was not available for a reason other than no KVM.
    pub host_runs_vms: bool,
}

/// 32 random bytes as lowercase hex: the run token of a sealed start.
pub fn run_token() -> Result<String, Refusal> {
    random_hex::<32>()
}

fn random_hex<const N: usize>() -> Result<String, Refusal> {
    let mut bytes = [0_u8; N];
    getrandom::getrandom(&mut bytes)
        .map_err(|error| Refusal::new(START_REFUSED, format!("no random bytes: {error}")))?;
    Ok(hex::encode(bytes))
}

/// Why a sealed start gave no run.
#[derive(Debug)]
pub enum StartError {
    Refused(Refusal),
    /// The adapter did not say whether a boot started: no answer, or an answer that names no
    /// run of this seal. The seal is revoked. A boot that runs ends with the adapter's lease, and
    /// a retry goes on only once its preflight confirms that no earlier run is left.
    BootUnknown(Refusal),
    /// The shutdown signal came first. Nothing stays armed, and a boot that started is stopped.
    Interrupted,
}

impl From<Refusal> for StartError {
    fn from(refusal: Refusal) -> Self {
        Self::Refused(refusal)
    }
}

/// The run the adapter's answer to `worker::start-sealed` names, when it is `seal_id`'s.
fn named_run(reply: &Value, seal_id: &SealId) -> Option<SealRun> {
    reply
        .get("run")
        .cloned()
        .and_then(|run| serde_json::from_value::<SealRun>(run).ok())
        .filter(|run| &run.seal_id == seal_id)
}

/// A start interrupted after `arm`: [`failed`], then [`StartError::Interrupted`], unless the
/// adapter did not confirm the stop of the boot, or the boot saw refusals.
async fn interrupted(
    transport: &dyn SealTransport,
    revoke: &SealRevokeRequest,
    boot: Option<Boot<'_>>,
) -> StartError {
    let refusal = Refusal::new(START_REFUSED, "the sealed start was interrupted");
    let refusal = failed(transport, revoke, boot, refusal).await;
    // A stop not confirmed, or refusals of the boot that reach no breach, stay on record.
    if PERMANENT.contains(&refusal.code) {
        return StartError::Refused(refusal);
    }
    StartError::Interrupted
}

fn requested(shutdown: &Option<ShutdownSignal>) -> bool {
    shutdown.as_ref().is_some_and(ShutdownSignal::requested)
}

/// One live sealed run. Dropped without [`Self::stop`], it ends its tasks: the adapter's lease
/// then stops the guest, and the engine drops the binding with the daemon's connection.
pub struct SealedRun {
    inner: Arc<Inner>,
    exit: watch::Receiver<Option<ExitStatus>>,
    tasks: StdMutex<Vec<JoinHandle<()>>>,
    /// A run in a jail: the ask for why it is not in a VM. A stop ends it first.
    reason: StdMutex<Option<JoinHandle<()>>>,
    /// The host runs VMs: a run in a jail is a fallback, and its log has a warning.
    host_runs_vms: bool,
}

struct Inner {
    transport: Arc<dyn SealTransport>,
    control: ControlSecret,
    namespace: String,
    worker: String,
    auth: String,
    state_key: String,
    arm: SealArmRequest,
    ready: SealReadyRequest,
    run: SealRun,
    live: Mutex<Live>,
    exit: watch::Sender<Option<ExitStatus>>,
    /// The engine connection dropped: arm and ready again before the next page.
    reestablish: AtomicBool,
    stop_unconfirmed: AtomicBool,
    /// The engine took the revoke of the seal: the run has no boundary any more.
    revoked: AtomicBool,
    /// Why the run failed: it ended on its own (not a stop, not the guest's exit 0), or its
    /// evidence is not whole.
    failure: StdMutex<Option<Refusal>>,
    /// A run in a jail: why not in a VM ([`why_not_vm`]), once the adapter answered.
    vm_unavailable: std::sync::OnceLock<String>,
    /// The places that the seal leaves out, and how many more it does not name.
    left_out: Vec<LeftOut>,
    left_out_more: usize,
}

struct Live {
    cursor: u64,
    ended: bool,
    /// A poll's failure, kept under the lock: a stop that takes the lock before the poll ends
    /// the run still reports it.
    failed: Option<Refusal>,
    /// A page the engine took said the adapter lost events (`dropped`): the evidence of the
    /// run is not whole.
    dropped: bool,
    /// The places of [`Inner::left_out`] that the guest tried, by index.
    tried: std::collections::BTreeSet<usize>,
}

impl SealedRun {
    /// Starts a sealed run. `package_now` reads the package identity after the receipt; it must
    /// equal `start.package`.
    pub async fn start(
        transport: Arc<dyn SealTransport>,
        start: SealedStart,
        package_now: impl FnOnce() -> Result<ContentDigest, String>,
    ) -> Result<SealedRun, Refusal> {
        Self::start_until(transport, start, package_now, None)
            .await
            .map_err(|error| match error {
                StartError::Refused(refusal) | StartError::BootUnknown(refusal) => refusal,
                StartError::Interrupted => {
                    Refusal::new(START_REFUSED, "the sealed start was interrupted")
                }
            })
    }

    /// [`Self::start`] that `shutdown` interrupts: before `arm`, nothing is armed; after it,
    /// the seal is revoked. A `worker::start-sealed` in flight runs to its end, bounded, and
    /// the boot it started is stopped.
    pub(crate) async fn start_until(
        transport: Arc<dyn SealTransport>,
        mut start: SealedStart,
        package_now: impl FnOnce() -> Result<ContentDigest, String>,
        shutdown: Option<ShutdownSignal>,
    ) -> Result<SealedRun, StartError> {
        let left_out = std::mem::take(&mut start.seal.left_out);
        let left_out_more = start.seal.left_out_more;
        let notes = std::mem::take(&mut start.seal.notes);
        let seal_id = SealId::try_from(random_hex::<16>()?)
            .map_err(|error| Refusal::new(START_REFUSED, error))?;
        let arm = SealArmRequest {
            control_token: start.control.clone(),
            namespace: start.namespace.clone(),
            worker: start.worker.clone(),
            seal_id: seal_id.clone(),
            generation: ContentDigest::try_from(start.seal.digest.clone())
                .map_err(|error| Refusal::new(START_REFUSED, error.to_string()))?,
            package: start.package.clone(),
            token_hash: TokenHash::of(&start.token),
            fx: start.fx.clone(),
            config_name: start.config_name.clone(),
            config_references: (!start.config_references.is_empty())
                .then(|| start.config_references.clone()),
            check: false,
            config_override: start.config_override.clone(),
        };
        let revoke = SealRevokeRequest {
            control_token: start.control.clone(),
            namespace: start.namespace.clone(),
            worker: start.worker.clone(),
            seal_id: seal_id.clone(),
            reason: SealRevokeReason::Failed,
        };
        let request = WorkerStartSealedRequest {
            auth: start.auth.clone(),
            state_key: start.state_key.clone(),
            worker_name: start.worker.clone(),
            source: start.source,
            env: start.env,
            engine_url: start.engine_url,
            build: start.build,
            seal: start.seal.into_seal(seal_id),
        };
        // Lexical checks first: nothing is armed for a request the adapter must refuse.
        request.validate().map_err(|error| {
            Refusal::new(
                START_REFUSED,
                format!("the sealed start is invalid: {error}"),
            )
        })?;
        let t = transport.as_ref();
        if requested(&shutdown) {
            return Err(StartError::Interrupted);
        }
        if let Err(error) = engine_call(t, SEAL_ARM, &arm).await {
            // No answer: the seal may be armed. The revoke names this seal id only.
            if error.transient {
                let _ = engine_call(t, SEAL_REVOKE, &revoke).await;
            }
            return Err(engine_refusal(&error, "the engine did not arm the seal").into());
        }

        // Armed: from here every failure revokes.
        if requested(&shutdown) {
            return Err(interrupted(t, &revoke, None).await);
        }
        let payload = serde_json::to_value(&request).map_err(|error| {
            Refusal::new(
                START_REFUSED,
                format!("the sealed start does not encode: {error}"),
            )
        })?;
        // An adapter that just started may not have registered the start yet: the engine then
        // ran nothing, so it is asked again, all within the start's budget, until a shutdown.
        let deadline = tokio::time::Instant::now() + START_TIMEOUT;
        let reply = crate::sandbox::until_registered(
            crate::sandbox::INFO_RETRY,
            |error| unregistered(error) && !requested(&shutdown),
            || {
                let left = deadline.saturating_duration_since(tokio::time::Instant::now());
                t.adapter(WORKER_START_SEALED, payload.clone(), left)
            },
        )
        .await;
        if requested(&shutdown) {
            let run = reply
                .as_ref()
                .ok()
                .and_then(|reply| named_run(reply, &arm.seal_id));
            if let Some(run) = &run {
                let boot = Boot {
                    auth: &start.auth,
                    state_key: &start.state_key,
                    run,
                    ready_sent: false,
                };
                return Err(interrupted(t, &revoke, Some(boot)).await);
            }
            // A refusal says that no boot started. No answer, or one that does not name the
            // run, says nothing: the stop of a boot that may run stays unconfirmed.
            if matches!(&reply, Err(error) if !error.transient) {
                return Err(interrupted(t, &revoke, None).await);
            }
            let refusal = Refusal::new(
                STOP_UNCONFIRMED,
                "the sealed start was interrupted before the adapter said whether the boot \
                 started; it is not started again until a start stops it",
            );
            return Err(StartError::Refused(failed(t, &revoke, None, refusal).await));
        }
        let receipt: WorkerStartSealedResponse = match reply {
            Ok(reply) => match serde_json::from_value(reply.clone()) {
                Ok(receipt) => receipt,
                // A success that does not read: the boot may run. Stop the run it names
                // when it is this seal's; else the adapter's lease stops it.
                Err(error) => {
                    let run = named_run(&reply, &arm.seal_id);
                    let refusal = Refusal::new(
                        RECEIPT,
                        format!(
                            "the adapter's answer to the sealed start does not read ({error}); \
                                 the seal is revoked, {}",
                            if run.is_some() {
                                "and the run it names is stopped"
                            } else {
                                "and the adapter's lease stops a boot that did start"
                            }
                        ),
                    );
                    return Err(match run {
                        Some(run) => {
                            let boot = Boot {
                                auth: &start.auth,
                                state_key: &start.state_key,
                                run: &run,
                                ready_sent: false,
                            };
                            failed(t, &revoke, Some(boot), refusal).await.into()
                        }
                        None => StartError::BootUnknown(failed(t, &revoke, None, refusal).await),
                    });
                }
            },
            // No answer says nothing of the boot: the adapter's lease stops one that started.
            Err(error) if error.transient => {
                let refusal = Refusal::new(
                    START_REFUSED,
                    format!(
                        "the adapter did not answer the sealed start ({}); the seal is \
                             revoked, the adapter's lease stops a boot that did start, and it is \
                             never retried unsealed",
                        error.message
                    ),
                );
                return Err(StartError::BootUnknown(
                    failed(t, &revoke, None, refusal).await,
                ));
            }
            Err(error) => {
                let code = error.code.as_deref().unwrap_or("no code");
                let refusal = Refusal::new(
                    START_REFUSED,
                    format!(
                        "the adapter refused the sealed start ({code}): {}; no worker code \
                             ran, and it is never retried unsealed",
                        error.message
                    ),
                );
                return Err(failed(t, &revoke, None, refusal).await.into());
            }
        };
        // A receipt that names no run of this seal says nothing of this seal's boot. The run it
        // names may be another worker's: nothing is stopped.
        if let Err(error) = receipt.validate_for(&request) {
            return Err(StartError::BootUnknown(
                failed(t, &revoke, None, Refusal::new(RECEIPT, error)).await,
            ));
        }
        let boot = Boot {
            auth: &start.auth,
            state_key: &start.state_key,
            run: &receipt.run,
            ready_sent: false,
        };
        let package = match package_now() {
            Ok(package) if package == start.package => package,
            _ => {
                let refusal = Refusal::new(
                    PACKAGE_CHANGED,
                    "the package changed while the worker started; start it again",
                );
                return Err(failed(t, &revoke, Some(boot), refusal).await.into());
            }
        };
        let ready = SealReadyRequest {
            control_token: start.control.clone(),
            namespace: start.namespace.clone(),
            worker: start.worker.clone(),
            package,
            receipt: receipt.clone(),
        };
        if let Err(error) = engine_call(t, SEAL_READY, &ready).await {
            let refusal = engine_refusal(&error, "the engine did not take the receipt");
            let boot = Boot {
                ready_sent: true,
                ..boot
            };
            return Err(failed(t, &revoke, Some(boot), refusal).await.into());
        }
        if let Some(line) = vouch(t, &ready, &arm.seal_id, &request).await {
            crate::report::daemon_line(&format!("{}: {line}", start.worker), false);
        }
        // The boundary and the seal's digest only: a value of the seal can be a secret.
        crate::report::daemon_line(
            &format!(
                "{}: sealed run ready: boundary {}, seal {}",
                start.worker,
                boundary_name(receipt.boundary),
                arm.generation.as_str()
            ),
            false,
        );
        let notes = notes.iter().filter_map(SealNote::notice);
        for notice in notices(&left_out, left_out_more).into_iter().chain(notes) {
            crate::report::daemon_line(&format!("{}: {notice}", start.worker), false);
        }

        let (exit, exit_rx) = watch::channel(None);
        let inner = Arc::new(Inner {
            transport: transport.clone(),
            control: start.control,
            namespace: start.namespace,
            worker: start.worker,
            auth: start.auth,
            state_key: start.state_key,
            arm,
            ready,
            run: receipt.run,
            live: Mutex::new(Live {
                cursor: 0,
                ended: false,
                failed: None,
                dropped: false,
                tried: Default::default(),
            }),
            exit,
            reestablish: AtomicBool::new(false),
            stop_unconfirmed: AtomicBool::new(false),
            revoked: AtomicBool::new(false),
            failure: StdMutex::new(None),
            vm_unavailable: std::sync::OnceLock::new(),
            left_out,
            left_out_more,
        });
        let supervisor = tokio::spawn(supervise(inner.clone()));
        let logs = tokio::spawn({
            let inner = inner.clone();
            async move { follow_logs(inner).await }
        });
        // A run in a jail: why not in a VM, beside the run, so a slow adapter never holds it.
        let host_runs_vms = start.host_runs_vms;
        let reason = (inner.ready.receipt.boundary == SealBoundary::Jail).then(|| {
            let inner = inner.clone();
            tokio::spawn(async move {
                let why = why_not_vm(inner.transport.as_ref(), &inner.worker, host_runs_vms).await;
                let _ = inner.vm_unavailable.set(why);
            })
        });
        Ok(SealedRun {
            inner,
            exit: exit_rx,
            tasks: StdMutex::new(vec![supervisor, logs]),
            reason: StdMutex::new(reason),
            host_runs_vms,
        })
    }

    /// The boot this run is.
    pub fn run(&self) -> &SealRun {
        &self.inner.run
    }

    /// The boundary the adapter applied, as its receipt states.
    pub fn boundary(&self) -> SealBoundary {
        self.inner.ready.receipt.boundary
    }

    /// [`Self::boundary`] while the seal holds: `None` once the engine took its revoke.
    pub fn sealed_boundary(&self) -> Option<SealBoundary> {
        (!self.inner.revoked.load(Ordering::SeqCst)).then(|| self.boundary())
    }

    /// For a run in a jail, while the seal holds: why it is not in a VM, as the adapter said
    /// after the run became ready. `None` for a run in a VM, until the adapter answered, and once
    /// the engine took its revoke.
    pub fn vm_unavailable(&self) -> Option<String> {
        self.sealed_boundary()?;
        self.inner.vm_unavailable.get().cloned()
    }

    /// The places that the seal leaves out, while the seal holds.
    pub fn left_out(&self) -> Vec<LeftOut> {
        self.sealed_boundary()
            .map(|_| self.inner.left_out.clone())
            .unwrap_or_default()
    }

    /// How many more places it leaves out: [`Self::left_out`] has the first ones only.
    pub fn left_out_more(&self) -> usize {
        self.sealed_boundary()
            .map_or(0, |_| self.inner.left_out_more)
    }

    /// `Exited` once the run ended: stopped, lost, or the guest's own end.
    pub fn poll(&self) -> Outcome {
        match *self.exit.borrow() {
            Some(status) => Outcome::Exited(status),
            None => Outcome::Running,
        }
    }

    /// Why the run failed: it ended on its own (not a stop, not the guest's exit 0), or its
    /// evidence is not whole.
    pub fn failure(&self) -> Option<Refusal> {
        lock(&self.inner.failure).clone()
    }

    /// Whether the last stop was not confirmed by the adapter.
    pub fn stop_unconfirmed(&self) -> bool {
        self.inner.stop_unconfirmed.load(Ordering::SeqCst)
    }

    /// Stops the run: catch-up page, revoke with `reason`, `worker::stop`, final page.
    /// Idempotent; a run that already ended is left as it is. Boxed here, so the stop of a
    /// process child does not hold its frame.
    pub fn stop(&self, reason: SealRevokeReason, grace: Duration) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            // Once the seal is revoked the reason is not shown: the ask ends here, out of the
            // stop's way. The warning it had not given yet is given now, so it is never lost.
            let ask = lock(&self.reason).take();
            if let Some(ask) = ask {
                ask.abort();
                let _ = ask.await;
                if self.host_runs_vms && self.inner.vm_unavailable.get().is_none() {
                    warn_jail(&self.inner.worker, STOPPED_BEFORE_THE_REASON);
                }
            }
            self.inner.end(reason, grace, None).await;
            self.halt_tasks().await;
        })
    }

    async fn halt_tasks(&self) {
        let tasks = std::mem::take(&mut *lock(&self.tasks));
        for task in tasks {
            // The log follower ends with the boot; give it a moment to copy the last lines.
            let abort = task.abort_handle();
            if tokio::time::timeout(Duration::from_secs(2), task)
                .await
                .is_err()
            {
                abort.abort();
            }
        }
    }
}

impl Drop for SealedRun {
    fn drop(&mut self) {
        for task in lock(&self.tasks).drain(..) {
            task.abort();
        }
        // The ask, if any, is left to end within its budget: its warning is not lost.
    }
}

fn lock<T>(mutex: &StdMutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl Inner {
    /// Revokes the seal. Once the engine took it, the run has no boundary.
    async fn revoke_seal(&self, reason: SealRevokeReason) {
        let revoked = engine_call(self.transport.as_ref(), SEAL_REVOKE, &self.revoke(reason)).await;
        if revoked.is_ok() {
            self.revoked.store(true, Ordering::SeqCst);
        }
    }

    fn revoke(&self, reason: SealRevokeReason) -> SealRevokeRequest {
        SealRevokeRequest {
            control_token: self.control.clone(),
            namespace: self.namespace.clone(),
            worker: self.worker.clone(),
            seal_id: self.run.seal_id.clone(),
            reason,
        }
    }

    /// Reads the page after `live.cursor` and relays it. `last` is the one final page after the
    /// revoke (X3): it records breaches only. `Ok(true)` when the engine took the page,
    /// `Ok(false)` when a call did not answer. `Err` is terminal for the run: a page that does
    /// not hold, or an engine answer that ends the binding.
    async fn relay(&self, live: &mut Live, last: bool) -> Result<bool, Refusal> {
        let transport = self.transport.as_ref();
        if !last && self.reestablish.load(Ordering::SeqCst) {
            for result in [
                engine_call(transport, SEAL_ARM, &self.arm).await,
                engine_call(transport, SEAL_READY, &self.ready).await,
            ] {
                match result {
                    Ok(_) => {}
                    Err(error) if error.transient => return Ok(false),
                    Err(error) => {
                        return Err(engine_refusal(
                            &error,
                            "the engine did not take the run back",
                        ));
                    }
                }
            }
            self.reestablish.store(false, Ordering::SeqCst);
        }
        let after = live.cursor;
        let request = WorkerSealEventsRequest {
            auth: self.auth.clone(),
            state_key: self.state_key.clone(),
            run: self.run.clone(),
            after,
        };
        // After a stop, or the guest's own end, the adapter answers once the boot is reaped.
        let budget = if last {
            FINAL_PAGE_TIMEOUT
        } else {
            CALL_TIMEOUT
        };
        let Some(page) = fetch_events(transport, &request, budget, Duration::ZERO).await? else {
            return Ok(false);
        };
        self.note_tried(live, &page.events);
        let next = page.next;
        let dropped = page.dropped > 0;
        let relayed = engine_call(
            transport,
            SEAL_EVENTS,
            &SealEventsRequest {
                control_token: self.control.clone(),
                namespace: self.namespace.clone(),
                worker: self.worker.clone(),
                after,
                page,
                last,
            },
        )
        .await;
        match relayed {
            Ok(answer) => {
                live.cursor = answer.cursor.unwrap_or(next);
                live.dropped |= dropped;
                // Lost events: the engine holds the run invalid, so it ends now.
                if !last && answer.state == SealState::Invalid {
                    return Err(Refusal::new(
                        SEAL_INVALID,
                        "the adapter lost events of the run: the engine holds its evidence \
                         incomplete",
                    ));
                }
                Ok(true)
            }
            Err(error) if error.transient => {
                self.reestablish.store(true, Ordering::SeqCst);
                Ok(false)
            }
            Err(error) => {
                // The engine took this page and moved its cursor before its breach table write
                // failed: the next page starts there. The same code also answers a page that the
                // engine refused (its message says so); the run ends with it either way.
                if error.is(BREACH_NOT_PERSISTED) {
                    live.cursor = next;
                }
                Err(engine_refusal(&error, "the engine refused a page"))
            }
        }
    }

    /// Says, once per place and for [`MAX_LISTED`] of them, that the guest tried an address that
    /// its seal leaves out: the breach itself names only a host and a port.
    fn note_tried(&self, live: &mut Live, events: &[SealEvent]) {
        for (index, place) in self.left_out.iter().enumerate() {
            let tried = events
                .iter()
                .any(|event| place.covers(event.host.as_str(), event.port.get()));
            if tried && live.tried.insert(index) && live.tried.len() <= MAX_LISTED {
                crate::report::daemon_line(
                    &format!(
                        "{}: the sandbox refused a connection to a place left out of the seal: \
                         {place}. The engine keeps the breach after that change: end it with \
                         engine::fx::clear-breach",
                        self.worker,
                    ),
                    true,
                );
            }
        }
    }

    /// `end`, the workload's own, with the first place left out of the seal that the guest
    /// tried, and a count of the others: a worker that needs one often ends because of it.
    fn with_tried(&self, mut end: Refusal, live: &Live) -> Refusal {
        if end.code == WORKLOAD_EXITED
            && let Some(first) = live.tried.first()
        {
            end.reason.push_str(&format!(
                "; before that, the sandbox refused a connection to a place left out of the \
                 seal: {}",
                self.left_out[*first]
            ));
            if live.tried.len() > 1 {
                end.reason
                    .push_str(&format!(" (and {} more)", live.tried.len() - 1));
            }
        }
        end
    }

    /// The catch-up page before the revoke: what the guest did up to now reaches the engine
    /// first. Its refusal, with the engine's code, is a failure of the run.
    async fn catch_up(&self, live: &mut Live) -> Option<Refusal> {
        let refusal = self.relay(live, false).await.err()?;
        crate::report::daemon_line(
            &format!("{}: {}: {}", self.worker, refusal.code, refusal.reason),
            true,
        );
        Some(refusal)
    }

    /// The one final page. `Err` when the engine did not take it: the run's last evidence may be
    /// missing there, so the run does not end clean, whether or not the boot stopped.
    async fn final_page(&self, live: &mut Live) -> Result<(), Refusal> {
        let cause = match self.relay(live, true).await {
            Ok(true) => return Ok(()),
            Ok(false) => "no answer in time".to_string(),
            Err(refusal) => format!("{}: {}", refusal.code, refusal.reason),
        };
        Err(undelivered(&self.worker, cause))
    }

    /// The boot's state at the adapter; `None` when it did not answer.
    async fn status(&self) -> Result<Option<WorkerStatus>, Refusal> {
        let request = WorkerStatusRequest {
            auth: self.auth.clone(),
            vm_id: self.run.vm_id.clone(),
            instance: self.run.instance.get(),
        };
        match adapter_call(
            self.transport.as_ref(),
            WORKER_STATUS,
            &request,
            CALL_TIMEOUT,
        )
        .await
        {
            Ok(status) => Ok(Some(status)),
            Err(error) if error.transient => Ok(None),
            Err(error) => Err(Refusal::new(
                LOST,
                format!(
                    "the adapter lost the run ({})",
                    error.code.as_deref().unwrap_or("no code")
                ),
            )),
        }
    }

    /// Ends the run once. `failure` is why it ended on its own; `None` for a stop.
    async fn end(&self, reason: SealRevokeReason, grace: Duration, failure: Option<Refusal>) {
        let mut live = self.live.lock().await;
        if live.ended {
            return;
        }
        live.ended = true;
        let transport = self.transport.as_ref();
        let lost = reason == SealRevokeReason::Lost;
        let mut failure = failure.or(live.failed.take());
        if !lost && let Some(refusal) = self.catch_up(&mut live).await {
            failure.get_or_insert(refusal);
        }
        self.revoke_seal(reason).await;
        let stopped = adapter_call::<WorkerStatus>(
            transport,
            WORKER_STOP,
            &WorkerStopRequest {
                auth: self.auth.clone(),
                vm_id: self.run.vm_id.clone(),
                instance: self.run.instance.get(),
                grace_ms: grace.as_millis() as u64,
            },
            stop_wait(grace),
        )
        .await;
        let mut undelivered = None;
        let status = match stopped {
            Ok(status) if ended(&status) => {
                // The final page, after the confirmed reap.
                if !lost {
                    undelivered = self.final_page(&mut live).await.err();
                }
                crate::sandbox::vm_exit(status.exit_code, status.signal)
            }
            _ => {
                self.stop_unconfirmed.store(true, Ordering::SeqCst);
                let reason = "the adapter did not confirm the stop of the sealed run; it is not \
                              started again until a start stops it";
                // The hold is the code; an earlier failure stays in its reason.
                let reason = match failure.take() {
                    Some(earlier) => format!(
                        "{reason}; the run had failed with {}: {}",
                        earlier.code, earlier.reason
                    ),
                    None => reason.to_string(),
                };
                *lock(&self.failure) = Some(Refusal::new(STOP_UNCONFIRMED, reason));
                crate::sandbox::vm_exit(Some(1), None)
            }
        };
        // A final page with lost events leaves the evidence incomplete, after a stop too.
        if let Some(failure) = with_undelivered(undelivered, failure)
            .or_else(|| live.dropped.then(|| lost_events(None)))
        {
            lock(&self.failure).get_or_insert(failure);
        }
        let _ = self.exit.send(Some(status));
    }

    /// The guest ended on its own: catch-up page, revoke, final page, its status. Once the
    /// engine took every page, with no lost event, a code that is not 0 is the workload's own
    /// end.
    async fn exited(&self, status: WorkerStatus) {
        let mut live = self.live.lock().await;
        if live.ended {
            return;
        }
        live.ended = true;
        let catch_up = self.catch_up(&mut live).await;
        self.revoke_seal(SealRevokeReason::Stop).await;
        let undelivered = self.final_page(&mut live).await.err();
        if let Some(failure) = with_undelivered(undelivered, catch_up)
            .or_else(|| workload_end(&status, live.dropped).map(|end| self.with_tried(end, &live)))
        {
            lock(&self.failure).get_or_insert(failure);
        }
        let _ = self.exit.send(Some(crate::sandbox::vm_exit(
            status.exit_code,
            status.signal,
        )));
    }
}

/// [`WORKLOAD_EXITED`] for a guest that ended by itself (`exited`, not a stop of the adapter)
/// with a code that is not 0; `None` for exit 0. The code is the one of its exit status
/// ([`crate::sandbox::vm_exit`]). One from 129 to 192 is the one the guest's init gives for a
/// signal: 128 + the signal. An end the adapter names (`end_reason`) is its own code when
/// Compose knows it, such as [`MEMORY_LIMIT`]; else the reason adds it to the exit's. With
/// events the adapter lost (`dropped`), the run is [`SEAL_INVALID`] instead, whatever its exit
/// code: its evidence is not whole.
fn workload_end(status: &WorkerStatus, dropped: bool) -> Option<Refusal> {
    let end = own_end(status);
    if dropped {
        return Some(lost_events(end.map(|(_, end)| end).as_deref()));
    }
    end.map(|(code, end)| Refusal::new(code, end))
}

/// [`SEAL_INVALID`] for a run whose adapter lost events: `end` is the run's own end, if any.
fn lost_events(end: Option<&str>) -> Refusal {
    let lost = "the adapter lost events of the run: its evidence is incomplete";
    Refusal::new(
        SEAL_INVALID,
        match end {
            Some(end) => format!("{lost}; {end}"),
            None => lost.to_string(),
        },
    )
}

/// The code and reason of [`workload_end`] with no lost event; `None` for exit 0 or a run the
/// adapter stopped.
fn own_end(status: &WorkerStatus) -> Option<(&'static str, String)> {
    if !matches!(status.state, State::Exited) {
        return None;
    }
    let exited = || exit_end(status).unwrap_or_else(|| "the sealed run ended".to_string());
    let (code, end) = match &status.end_reason {
        Some(typed) => match (typed_end(&typed.code), one_line(&typed.message)) {
            (Some(code), text) if !text.is_empty() => (code, text),
            (Some(code), _) => (code, exited()),
            (None, text) => {
                let code = one_line(&typed.code);
                let named = if text.is_empty() {
                    code
                } else {
                    format!("{code}: {text}")
                };
                (
                    WORKLOAD_EXITED,
                    format!("{}; the adapter ended it: {named}", exited()),
                )
            }
        },
        None => (WORKLOAD_EXITED, exit_end(status)?),
    };
    Some((code, end))
}

/// The end codes an adapter gives in `end_reason` that Compose shows as their own.
fn typed_end(code: &str) -> Option<&'static str> {
    [MEMORY_LIMIT].into_iter().find(|known| *known == code)
}

/// Text of the adapter for one row: its first line, with no control character, at most
/// [`END_TEXT_MAX`] characters with the `...` of a cut.
fn one_line(text: &str) -> String {
    let line: String = text
        .lines()
        .next()
        .unwrap_or_default()
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let line = line.trim();
    match line.char_indices().nth(END_TEXT_MAX) {
        Some(_) => {
            let (at, _) = line
                .char_indices()
                .nth(END_TEXT_MAX - 3)
                .unwrap_or_default();
            format!("{}...", &line[..at])
        }
        None => line.to_string(),
    }
}
const END_TEXT_MAX: usize = 300;

/// The exit of a guest that ended by itself, as a reason; `None` for exit 0.
fn exit_end(status: &WorkerStatus) -> Option<String> {
    let exit = crate::sandbox::vm_exit(status.exit_code, status.signal);
    Some(match (status.exit_code.and(exit.code()), status.signal) {
        (Some(0), _) => return None,
        (Some(code), _) => match code
            .checked_sub(128)
            .filter(|signal| (1..=64).contains(signal))
        {
            Some(signal) => {
                format!("the sealed workload exited with code {code} (128 + signal {signal})")
            }
            None => format!("the sealed workload exited with code {code}"),
        },
        (None, Some(signal)) if (1..=64).contains(&signal) => {
            format!("the sealed run was ended by signal {signal}")
        }
        (None, _) => "the sealed run ended with no exit code".to_string(),
    })
}

/// The failure of a run that ended. The final page's failure wins when no retry changes it
/// (undelivered evidence, a breach not persisted) and the earlier one can be retried.
fn with_undelivered(undelivered: Option<Refusal>, earlier: Option<Refusal>) -> Option<Refusal> {
    let permanent = |refusal: &Refusal| PERMANENT.contains(&refusal.code);
    match (undelivered, earlier) {
        (Some(undelivered), Some(earlier))
            if undelivered.code == EVIDENCE_UNDELIVERED
                || (permanent(&undelivered) && !permanent(&earlier)) =>
        {
            Some(Refusal::new(
                undelivered.code,
                format!(
                    "{}; the run had ended with {}: {}",
                    undelivered.reason, earlier.code, earlier.reason
                ),
            ))
        }
        (undelivered, earlier) => earlier.or(undelivered),
    }
}

async fn supervise(inner: Arc<Inner>) {
    loop {
        tokio::time::sleep(TICK).await;
        let outcome = {
            let mut live = inner.live.lock().await;
            if live.ended {
                return;
            }
            let outcome = match inner.relay(&mut live, false).await {
                Err(refusal) => Err(refusal),
                Ok(_) => inner.status().await,
            };
            if let Err(refusal) = &outcome {
                live.failed = Some(refusal.clone());
            }
            outcome
        };
        match outcome {
            Ok(Some(status)) if ended(&status) => {
                inner.exited(status).await;
                return;
            }
            Ok(_) => {}
            Err(refusal) => {
                let reason = if refusal.code == BREACH_NOT_PERSISTED {
                    SealRevokeReason::Failed
                } else {
                    SealRevokeReason::Lost
                };
                crate::report::daemon_line(
                    &format!("{}: {}: {}", inner.worker, refusal.code, refusal.reason),
                    true,
                );
                inner.end(reason, Duration::ZERO, Some(refusal)).await;
                return;
            }
        }
    }
}

async fn follow_logs(inner: Arc<Inner>) {
    loop {
        inner
            .transport
            .follow_logs(inner.auth.clone(), inner.run.vm_id.clone())
            .await;
        if inner.exit.borrow().is_some() {
            return;
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

/// The daemon's [`SealTransport`]: its engine connection. A call goes out only while connected,
/// and ends when the connection drops, so a call is never queued for a later connection.
pub struct ClientTransport {
    client: iii_sdk::IIIClient,
    adapter: String,
    adapter_namespace: String,
    logs: crate::logs::LogSink,
    /// The last log record copied: a stream opened again resumes after it.
    log_cursor: StdMutex<Option<u64>>,
}

impl ClientTransport {
    pub(crate) fn new(
        client: iii_sdk::IIIClient,
        adapter: String,
        adapter_namespace: String,
        logs: crate::logs::LogSink,
    ) -> Self {
        Self {
            client,
            adapter,
            adapter_namespace,
            logs,
            log_cursor: StdMutex::new(None),
        }
    }

    async fn copy_logs(&self, auth: String, vm_id: String) -> Result<(), iii_sdk::Error> {
        use futures::StreamExt;
        use iii_sandbox_contract::{LogRecord, LogStream, WORKER_LOGS, WorkerLogsRequest};

        let mut pipe: Value = crate::sandbox::call_id(
            &self.client,
            "engine::channels::create".to_string(),
            "default",
            &serde_json::json!({ "buffer_size": Value::Null }),
            CALL_TIMEOUT,
        )
        .await?;
        let mut end = |key: &str| pipe.get_mut(key).map(Value::take).unwrap_or_default();
        let unread = |error: serde_json::Error| iii_sdk::Error::Serde(error.to_string());
        let writer: iii_sandbox_contract::StreamChannelRef =
            serde_json::from_value(end("writer")).map_err(unread)?;
        let reader: iii_sdk::protocol::StreamChannelRef =
            serde_json::from_value(end("reader")).map_err(unread)?;
        let request = WorkerLogsRequest {
            auth,
            vm_id,
            cursor: *lock(&self.log_cursor),
            follow: true,
            channel: writer,
            from_end: false,
        };
        crate::sandbox::call::<Value>(
            &self.client,
            &self.adapter,
            &self.adapter_namespace,
            WORKER_LOGS,
            &request,
            CALL_TIMEOUT,
        )
        .await?;
        let stream = iii_sdk::InputStream::from_ref(reader, &self.client)?;
        let mut records = stream.messages::<LogRecord>();
        while let Some(Ok(record)) = records.next().await {
            *lock(&self.log_cursor) = Some(record.cursor);
            let stream = match record.stream {
                LogStream::Stdout => crate::logs::LogStream::Stdout,
                LogStream::Stderr => crate::logs::LogStream::Stderr,
            };
            self.logs.write_line(stream, &record.line).await;
        }
        Ok(())
    }
}

/// An SDK error as [`ClientTransport`] gives it: no answer is transient; a remote code passes.
pub fn call_error(error: iii_sdk::Error) -> CallError {
    match error {
        iii_sdk::Error::NotConnected | iii_sdk::Error::Timeout => CallError {
            code: None,
            message: error.to_string(),
            transient: true,
        },
        iii_sdk::Error::Remote { code, message, .. } => CallError {
            code: Some(
                iii_sandbox_contract::code_of(&message)
                    .map_or(code, |code| code.as_str().to_string()),
            ),
            message,
            transient: false,
        },
        other => CallError {
            code: None,
            message: other.to_string(),
            transient: false,
        },
    }
}

impl SealTransport for ClientTransport {
    fn adapter(
        &self,
        suffix: &'static str,
        payload: Value,
        timeout: Duration,
    ) -> BoxFuture<'_, Result<Value, CallError>> {
        Box::pin(async move {
            crate::sandbox::call(
                &self.client,
                &self.adapter,
                &self.adapter_namespace,
                suffix,
                &payload,
                timeout,
            )
            .await
            .map_err(call_error)
        })
    }

    fn engine(
        &self,
        function: &'static str,
        payload: Value,
        timeout: Duration,
    ) -> BoxFuture<'_, Result<Value, CallError>> {
        Box::pin(async move {
            crate::sandbox::call_id(
                &self.client,
                function.to_string(),
                "default",
                &payload,
                timeout,
            )
            .await
            .map_err(call_error)
        })
    }

    fn follow_logs(&self, auth: String, vm_id: String) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            let _ = self.copy_logs(auth, vm_id).await;
        })
    }
}

#[cfg(test)]
#[path = "run_tests.rs"]
pub(crate) mod tests;
