// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

pub mod collector;
pub mod environment;
pub mod harness;
pub mod identify;
pub mod onboarding;
pub mod posthog;
pub mod settings;

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::Value;

use crate::engine::Engine;
use crate::observer::Deliver;
use crate::observer::StandingObserver;
use crate::worker_connections::WorkerConnectionTelemetryMeta;
use crate::workers::traits::Worker;

use self::environment::EnvironmentInfo;
use self::posthog::{POSTHOG_DEFAULT_HOST, POSTHOG_PROJECT_API_KEY, PostHogClient, ProductEvent};

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TelemetryConfig {
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    #[serde(default)]
    pub posthog_api_key: Option<String>,
    #[serde(default)]
    pub posthog_host: Option<String>,
    #[serde(default = "default_heartbeat_interval")]
    pub heartbeat_interval_secs: u64,
}

fn default_enabled() -> bool {
    true
}

fn default_heartbeat_interval() -> u64 {
    6 * 60 * 60
}

impl Default for TelemetryConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            posthog_api_key: None,
            posthog_host: None,
            heartbeat_interval_secs: 6 * 60 * 60,
        }
    }
}

fn resolve_posthog_api_key(config: &TelemetryConfig) -> Option<String> {
    config
        .posthog_api_key
        .clone()
        .or_else(|| std::env::var("POSTHOG_PROJECT_API_KEY").ok())
        .or_else(|| std::env::var("POSTHOG_API_KEY").ok())
        .or_else(|| Some(POSTHOG_PROJECT_API_KEY.to_string()))
        .filter(|key| !key.trim().is_empty())
}

fn resolve_posthog_host_override(config: &TelemetryConfig) -> Option<String> {
    config
        .posthog_host
        .clone()
        .filter(|host| !host.trim().is_empty())
        .or_else(|| {
            std::env::var("POSTHOG_HOST")
                .ok()
                .filter(|host| !host.trim().is_empty())
        })
}

fn resolve_posthog_host(config: &TelemetryConfig) -> String {
    resolve_posthog_host_override(config).unwrap_or_else(|| POSTHOG_DEFAULT_HOST.to_string())
}

struct ProjectContext {
    project_id: Option<String>,
    project_name: Option<String>,
    source: Option<String>,
}

fn find_project_root() -> Option<PathBuf> {
    if let Ok(root) = std::env::var("III_PROJECT_ROOT")
        && !root.is_empty()
    {
        return Some(PathBuf::from(root));
    }

    let mut dir = std::env::current_dir().ok()?;
    loop {
        if dir.join(".iii").join("project.ini").exists() {
            return Some(dir.clone());
        }
        if !dir.pop() {
            break;
        }
    }
    None
}

struct ProjectIniData {
    project_id: Option<String>,
    project_name: Option<String>,
    source: Option<String>,
}

fn read_project_ini(root: &std::path::Path) -> Option<ProjectIniData> {
    let ini_path = root.join(".iii").join("project.ini");
    let contents = std::fs::read_to_string(&ini_path).ok()?;

    let mut project_id: Option<String> = None;
    let mut project_name: Option<String> = None;
    let mut source: Option<String> = None;

    for line in contents.lines() {
        let line = line.trim();
        if let Some(val) = line.strip_prefix("project_id=") {
            let val = val.trim();
            if !val.is_empty() {
                project_id = Some(val.to_string());
            }
        } else if let Some(val) = line.strip_prefix("project_name=") {
            let val = val.trim();
            if !val.is_empty() {
                project_name = Some(val.to_string());
            }
        } else if let Some(val) = line.strip_prefix("source=") {
            let val = val.trim();
            if !val.is_empty() {
                source = Some(val.to_string());
            }
        }
    }

    if project_id.is_some() || project_name.is_some() || source.is_some() {
        Some(ProjectIniData {
            project_id,
            project_name,
            source,
        })
    } else {
        None
    }
}

fn resolve_project_context(
    sdk_telemetry: Option<&WorkerConnectionTelemetryMeta>,
) -> ProjectContext {
    let ini_data = find_project_root().and_then(|root| read_project_ini(&root));

    let project_id = ini_data
        .as_ref()
        .and_then(|d| d.project_id.clone())
        .or_else(|| {
            std::env::var("III_PROJECT_ID")
                .ok()
                .filter(|s| !s.is_empty())
        });

    let project_name = ini_data
        .as_ref()
        .and_then(|d| d.project_name.clone())
        .or_else(|| sdk_telemetry.and_then(|t| t.project_name.clone()));

    let source = ini_data.as_ref().and_then(|d| d.source.clone());

    ProjectContext {
        project_id,
        project_name,
        source,
    }
}

fn get_or_create_device_id() -> String {
    environment::get_or_create_device_id()
}

fn check_and_mark_first_run() -> bool {
    if environment::read_config_key("state", "first_run_sent").as_deref() == Some("true") {
        return false;
    }

    environment::set_config_key("state", "first_run_sent", "true");
    true
}

enum DisableReason {
    UserOptOut,
    CiDetected,
    DevOptOut,
    Config,
}

pub fn is_iii_builtin_function_id(id: &str) -> bool {
    id.starts_with("engine::")
        || id.starts_with("state::")
        || id.starts_with("stream::")
        || id.starts_with("configuration::")
        || id.starts_with("iii::")
        || id.starts_with("iii-http::")
        || id.starts_with("iii-state::")
        || id.starts_with("iii-pubsub::")
        || id.starts_with("iii-stream::")
        || id.starts_with("iii-cron::")
        || id.starts_with("iii-queue::")
        || id.starts_with("iii-observability::")
        || id.starts_with("iii-telemetry::")
        // The engine-hosted event sources of the observability worker.
        || id == crate::observer::events::OBSERVABILITY_ON_LOG
        || id == crate::observer::events::OBSERVABILITY_ON_SPAN
        || id.starts_with("sandbox::")
        || id.starts_with("bridge.")
        || id.starts_with("motia::")
        || id == "publish"
        || id == "motia_step_get"
        || id.starts_with("steps::")
}

/// Whether OTEL spans should be emitted for **context-free** built-in
/// framework function invocations (`state::*`, `stream::*`, `engine::*`, …)
/// — calls arriving without a caller `traceparent`.
///
/// Defaults to `false`: context-free built-in calls are high-frequency
/// plumbing (console RPC polling, boot-time reads, the engine's own
/// machinery) and each would root a new single-span trace, flooding the
/// trace list. Set `III_OTEL_TRACE_BUILTINS=true` (or `1`) to emit them
/// anyway. Built-in calls that DO carry a caller `traceparent` are always
/// traced — see [`should_suppress_invocation_span`].
pub fn trace_builtins_enabled() -> bool {
    static CACHE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *CACHE.get_or_init(|| {
        std::env::var("III_OTEL_TRACE_BUILTINS")
            .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
            .unwrap_or(false)
    })
}

/// Functions that ARE the observability pipeline: the trace/log/metric query
/// and ingest surface served by the observability worker. These are never
/// traced — not even under `III_OTEL_TRACE_BUILTINS` — because observing the
/// observer feeds spans back into the very store/streams being read, which
/// can loop endlessly (span → live-feed push → delivery span → push → …) and
/// at best pollutes every trace containing a consumer of trace data.
pub fn is_observability_function_id(id: &str) -> bool {
    id.starts_with("engine::traces::")
        || id.starts_with("engine::logs::")
        || id.starts_with("engine::log::")
        || id.starts_with("engine::metrics::")
        || id.starts_with("engine::baggage::")
        || id.starts_with("engine::sampling::")
        || id.starts_with("engine::health::")
        || id.starts_with("engine::alerts::")
        || id.starts_with("engine::rollups::")
        || id.starts_with("iii-observability::")
}

/// Whether the engine should suppress its own `call <fn>` span for an
/// invocation of `function_id`.
///
/// - **Observability functions** ([`is_observability_function_id`]): always
///   suppressed, unconditionally — the observability pipeline must never
///   observe itself (endless feedback loop).
/// - **Worker-routed functions** (non-builtin): always suppressed. The
///   worker's own `execute <fn>` handler span is the canonical span for
///   the invocation; an engine-side `call` span would wrap the same logical
///   call as a cross-service duplicate.
/// - **Built-ins** (`state::*`, `configuration::*`, `engine::*`, …) execute
///   in-process, so the engine's `call <fn>` span is the ONLY possible
///   record of the call. It is emitted when the caller supplied trace
///   context (`has_caller_context`, i.e. a `traceparent`): the span then
///   nests inside the caller's existing trace — an agent turn calling
///   `configuration::list` shows (and, on failure, marks) that call.
///   Context-free built-in calls (console polling, boot reads, engine
///   machinery) stay suppressed so they cannot root new single-span traces
///   in the trace list; `force_builtins` ([`trace_builtins_enabled`])
///   overrides that for debugging.
pub fn should_suppress_invocation_span(
    function_id: &str,
    has_caller_context: bool,
    force_builtins: bool,
) -> bool {
    if is_observability_function_id(function_id) {
        return true;
    }
    if !is_iii_builtin_function_id(function_id) {
        return true;
    }
    !(has_caller_context || force_builtins)
}

fn check_disabled(config: &TelemetryConfig) -> Option<DisableReason> {
    if !config.enabled {
        return Some(DisableReason::Config);
    }

    if environment::env_opt_out() {
        return Some(DisableReason::UserOptOut);
    }

    if environment::is_ci_environment() {
        return Some(DisableReason::CiDetected);
    }

    if environment::is_dev_optout() {
        return Some(DisableReason::DevOptOut);
    }

    None
}

struct FunctionObserverData {
    function_count: usize,
    functions: Vec<String>,
    /// Observers workers created (the engine's own are left out).
    observer_count: usize,
    /// Functions those observers observe.
    observable_function_count: usize,
    /// User functions registered `private`.
    private_function_count: usize,
    /// User functions not registered by a registry package worker: the code
    /// the project wrote itself. `None` when the project's compose file
    /// exists but could not be read, or a worker's function list was busy,
    /// so a wrong count is never reported.
    custom_function_count: Option<usize>,
}

struct EngineSnapshot {
    ft: FunctionObserverData,
    wd: WorkerData,
    project: ProjectContext,
}

fn collect_engine_snapshot(engine: &Engine) -> EngineSnapshot {
    let ft = collect_functions_and_observers(engine);
    let wd = collect_worker_data(engine);
    let project = resolve_project_context(wd.sdk_telemetry.as_ref());
    EngineSnapshot { ft, wd, project }
}

fn build_base_properties(snap: &EngineSnapshot) -> serde_json::Map<String, serde_json::Value> {
    let mut m = serde_json::Map::new();
    m.insert(
        "project_id".into(),
        serde_json::json!(snap.project.project_id),
    );
    m.insert(
        "project_name".into(),
        serde_json::json!(snap.project.project_name),
    );
    if let Some(source) = &snap.project.source {
        m.insert("source".into(), serde_json::json!(source));
    }
    m.insert(
        "version".into(),
        serde_json::json!(env!("CARGO_PKG_VERSION")),
    );
    m.insert(
        "function_count".into(),
        serde_json::json!(snap.ft.function_count),
    );
    m.insert(
        "observer_count".into(),
        serde_json::json!(snap.ft.observer_count),
    );
    m.insert(
        "worker_registrations".into(),
        serde_json::json!(
            collector::collector()
                .worker_registrations
                .load(std::sync::atomic::Ordering::Relaxed)
        ),
    );
    m.insert("functions".into(), serde_json::json!(snap.ft.functions));
    m.insert(
        "observable_function_count".into(),
        serde_json::json!(snap.ft.observable_function_count),
    );
    m.insert(
        "private_function_count".into(),
        serde_json::json!(snap.ft.private_function_count),
    );
    if let Some(custom) = snap.ft.custom_function_count {
        m.insert("custom_function_count".into(), serde_json::json!(custom));
    }
    m.insert("client_type".into(), serde_json::json!(snap.wd.client_type));
    m.insert(
        "sdk_languages".into(),
        serde_json::json!(snap.wd.sdk_languages),
    );
    m.insert(
        "worker_count_total".into(),
        serde_json::json!(snap.wd.worker_count_total),
    );
    for (fw, count) in &snap.wd.worker_count_by_framework {
        m.insert(format!("worker_count_{fw}"), serde_json::json!(count));
    }
    m.insert("workers".into(), serde_json::json!(snap.wd.workers));
    m.insert(
        "worker_names".into(),
        serde_json::json!(snap.wd.worker_names),
    );
    m
}

/// Attaches the CLI commands invoked since the previous heartbeat and clears the
/// record, so counts never span two heartbeats. Only for a heartbeat that is
/// actually sent.
fn insert_cli_commands(props: &mut serde_json::Map<String, serde_json::Value>) {
    let counts = collector::take_cli_commands();
    props.insert(
        "cli_commands_total".into(),
        serde_json::json!(counts.values().sum::<u64>()),
    );
    props.insert("cli_commands".into(), serde_json::json!(counts));
}

/// Stand-in for the SDKs' `hostname:pid` worker-name fallback. The hostname is
/// not ours to report and the pid changes on every restart, so a configured name
/// is reported as-is and this covers the unnamed case. The trailing index only
/// separates several unnamed workers within one heartbeat; it is not an identity
/// that carries across heartbeats.
const GENERIC_WORKER_NAME_PREFIX: &str = "fallback-generic-hostname-pid-";

/// Whether a worker name is the SDKs' `hostname:pid` fallback rather than a name
/// someone configured.
///
/// The SDK builds that fallback from the same pid it reports, so a matching
/// suffix identifies it exactly. With no pid reported, fall back to "ends in a
/// colon followed by digits", which is the shape of the fallback and not of a
/// package name.
fn is_hostname_pid_fallback(name: &str, pid: Option<u32>) -> bool {
    let Some((host, tail)) = name.rsplit_once(':') else {
        return false;
    };
    if host.is_empty() || tail.is_empty() {
        return false;
    }
    match pid {
        Some(pid) => tail == pid.to_string(),
        None => tail.chars().all(|c| c.is_ascii_digit()),
    }
}

// TODO: Re-enable delta metrics reporting once more important dashboards are ready.
//
// struct DeltaAccumulator {
//     invocations_total: u64,
//     invocations_success: u64,
//     invocations_error: u64,
//     api_requests: u64,
//     queue_emits: u64,
//     queue_consumes: u64,
//     pubsub_publishes: u64,
//     pubsub_subscribes: u64,
//     cron_executions: u64,
// }
//
// impl DeltaAccumulator {
//     fn new() -> Self {
//         Self {
//             invocations_total: 0,
//             invocations_success: 0,
//             invocations_error: 0,
//             api_requests: 0,
//             queue_emits: 0,
//             queue_consumes: 0,
//             pubsub_publishes: 0,
//             pubsub_subscribes: 0,
//             cron_executions: 0,
//         }
//     }
//
//     fn snapshot(&mut self) -> DeltaSnapshot {
//         use std::sync::atomic::Ordering;
//         let acc = crate::workers::observability::metrics::get_metrics_accumulator();
//         let col = collector();
//
//         let cur = DeltaAccumulator {
//             invocations_total: acc.invocations_total.load(Ordering::Relaxed),
//             invocations_success: acc.invocations_success.load(Ordering::Relaxed),
//             invocations_error: acc.invocations_error.load(Ordering::Relaxed),
//             api_requests: col.api_requests.load(Ordering::Relaxed),
//             queue_emits: col.queue_emits.load(Ordering::Relaxed),
//             queue_consumes: col.queue_consumes.load(Ordering::Relaxed),
//             pubsub_publishes: col.pubsub_publishes.load(Ordering::Relaxed),
//             pubsub_subscribes: col.pubsub_subscribes.load(Ordering::Relaxed),
//             cron_executions: col.cron_executions.load(Ordering::Relaxed),
//         };
//
//         let deltas = DeltaSnapshot {
//             invocations_total: cur.invocations_total.saturating_sub(self.invocations_total),
//             invocations_success: cur
//                 .invocations_success
//                 .saturating_sub(self.invocations_success),
//             invocations_error: cur.invocations_error.saturating_sub(self.invocations_error),
//             api_requests: cur.api_requests.saturating_sub(self.api_requests),
//             queue_emits: cur.queue_emits.saturating_sub(self.queue_emits),
//             queue_consumes: cur.queue_consumes.saturating_sub(self.queue_consumes),
//             pubsub_publishes: cur.pubsub_publishes.saturating_sub(self.pubsub_publishes),
//             pubsub_subscribes: cur.pubsub_subscribes.saturating_sub(self.pubsub_subscribes),
//             cron_executions: cur.cron_executions.saturating_sub(self.cron_executions),
//         };
//
//         *self = cur;
//         deltas
//     }
// }
//
// struct DeltaSnapshot {
//     invocations_total: u64,
//     invocations_success: u64,
//     invocations_error: u64,
//     api_requests: u64,
//     queue_emits: u64,
//     queue_consumes: u64,
//     pubsub_publishes: u64,
//     pubsub_subscribes: u64,
//     cron_executions: u64,
// }
//
// impl DeltaSnapshot {
//     fn insert_into(&self, m: &mut serde_json::Map<String, serde_json::Value>) {
//         m.insert(
//             "delta_invocations_total".into(),
//             serde_json::json!(self.invocations_total),
//         );
//         m.insert(
//             "delta_invocations_success".into(),
//             serde_json::json!(self.invocations_success),
//         );
//         m.insert(
//             "delta_invocations_error".into(),
//             serde_json::json!(self.invocations_error),
//         );
//         m.insert(
//             "delta_api_requests".into(),
//             serde_json::json!(self.api_requests),
//         );
//         m.insert(
//             "delta_queue_emits".into(),
//             serde_json::json!(self.queue_emits),
//         );
//         m.insert(
//             "delta_queue_consumes".into(),
//             serde_json::json!(self.queue_consumes),
//         );
//         m.insert(
//             "delta_pubsub_publishes".into(),
//             serde_json::json!(self.pubsub_publishes),
//         );
//         m.insert(
//             "delta_pubsub_subscribes".into(),
//             serde_json::json!(self.pubsub_subscribes),
//         );
//         m.insert(
//             "delta_cron_executions".into(),
//             serde_json::json!(self.cron_executions),
//         );
//     }
// }

fn collect_functions_and_observers(engine: &Engine) -> FunctionObserverData {
    // Keys are `(namespace, function_id)`; telemetry reports bare ids, and the
    // same id in two namespaces is two distinct registrations.
    let user_functions: Vec<(String, String)> = engine
        .functions
        .iter()
        .map(|entry| entry.key().clone())
        .filter(|(_, id)| !is_iii_builtin_function_id(id))
        .collect();
    let private_function_count = user_functions
        .iter()
        .filter(|(namespace, id)| engine.observers.options(namespace, id).private)
        .count();
    let functions: Vec<String> = user_functions.into_iter().map(|(_, id)| id).collect();
    let function_count = functions.len();
    let custom_function_count =
        package_owned_function_ids(engine).map(|owned| count_custom_functions(&functions, &owned));

    let observers: Vec<_> = engine
        .observers
        .observers()
        .into_iter()
        .filter(|observer| !observer.is_engine_owned())
        .collect();
    let observable_functions: HashSet<&crate::observer::FnKey> = observers
        .iter()
        .map(|observer| &*observer.function)
        .collect();

    FunctionObserverData {
        function_count,
        functions,
        observer_count: observers.len(),
        observable_function_count: observable_functions.len(),
        private_function_count,
        custom_function_count,
    }
}

/// Compose file of the project this engine serves: the one Compose names in
/// `III_COMPOSE_FILE`, else `worker-compose.yaml` at the project root.
fn project_compose_file() -> Option<PathBuf> {
    if let Ok(file) = std::env::var("III_COMPOSE_FILE")
        && !file.is_empty()
    {
        return Some(PathBuf::from(file));
    }
    let candidate = find_project_root()?.join(iii_compose::cli::DEFAULT_COMPOSE_FILE);
    candidate.exists().then_some(candidate)
}

/// Containers that run a registry package (`package://`). Compose starts each
/// with `III_WORKER_NAME` set to its container key, which is the name the
/// worker registers under.
fn package_container_names(file: &iii_compose::config::ComposeFile) -> HashSet<String> {
    file.containers
        .iter()
        .filter(|(_, container)| {
            matches!(
                container.worker,
                iii_compose::config::WorkerSource::Package { .. }
            )
        })
        .map(|(key, _)| key.clone())
        .collect()
}

/// Function ids registered by connected workers that run a registry package.
///
/// No compose file means nothing runs from the registry, so the set is empty
/// and every user function is custom. `None` when the compose file exists but
/// does not load, or a package worker's function list is being written.
fn package_owned_function_ids(engine: &Engine) -> Option<HashSet<String>> {
    let Some(path) = project_compose_file() else {
        return Some(HashSet::new());
    };
    let file = iii_compose::config::ComposeFile::load(&path).ok()?;
    let packages = package_container_names(&file);
    let mut owned = HashSet::new();
    for entry in engine.worker_registry.workers.iter() {
        let worker = entry.value();
        if !worker
            .name
            .as_ref()
            .is_some_and(|name| packages.contains(name))
        {
            continue;
        }
        owned.extend(worker.function_ids.try_read().ok()?.iter().cloned());
        owned.extend(
            worker
                .external_function_ids
                .try_read()
                .ok()?
                .iter()
                .cloned(),
        );
    }
    Some(owned)
}

/// User functions that no registry package registered.
fn count_custom_functions(functions: &[String], package_owned: &HashSet<String>) -> usize {
    functions
        .iter()
        .filter(|id| !package_owned.contains(*id))
        .count()
}

struct WorkerData {
    worker_count_total: usize,
    worker_count_by_framework: HashMap<String, u64>,
    worker_count_by_language: HashMap<String, u64>,
    workers: Vec<String>,
    worker_names: Vec<String>,
    sdk_languages: Vec<String>,
    client_type: String,
    sdk_telemetry: Option<WorkerConnectionTelemetryMeta>,
}

fn collect_worker_data(engine: &Engine) -> WorkerData {
    let mut runtime_counts: HashMap<String, u64> = HashMap::new();
    let mut framework_counts: HashMap<String, u64> = HashMap::new();
    let mut best_telemetry: Option<(uuid::Uuid, WorkerConnectionTelemetryMeta)> = None;
    let mut worker_count_total = 0usize;
    let mut workers: Vec<String> = Vec::new();
    let mut worker_names: Vec<String> = Vec::new();
    let mut unnamed_workers = 0usize;

    for entry in engine.worker_registry.workers.iter() {
        let worker = entry.value();

        let Some(runtime) = worker.runtime.clone() else {
            continue;
        };

        worker_count_total += 1;
        *runtime_counts.entry(runtime.clone()).or_insert(0) += 1;

        if let Some(name) = worker.name.as_ref().filter(|name| !name.trim().is_empty()) {
            if is_hostname_pid_fallback(name, worker.pid) {
                unnamed_workers += 1;
            } else {
                worker_names.push(name.clone());
            }
        }

        let framework = worker
            .telemetry
            .as_ref()
            .and_then(|t| t.framework.clone())
            .unwrap_or_default();

        if !framework.is_empty() {
            *framework_counts.entry(framework.clone()).or_insert(0) += 1;
            workers.push(format!("{}:{}", runtime, framework));
        } else {
            workers.push(runtime);
        }

        if let Some(telemetry) = worker.telemetry.as_ref()
            && (telemetry.language.is_some()
                || telemetry.project_name.is_some()
                || telemetry.framework.is_some())
            && best_telemetry
                .as_ref()
                .is_none_or(|(id, _)| worker.id < *id)
        {
            best_telemetry = Some((worker.id, telemetry.clone()));
        }
    }

    // One placeholder per unnamed worker, so several of them report separately
    // instead of collapsing into one entry.
    worker_names.extend((1..=unnamed_workers).map(|n| format!("{GENERIC_WORKER_NAME_PREFIX}{n}")));

    let sdk_telemetry = best_telemetry.map(|(_, t)| t);

    let client_type = environment::detect_client_type().to_string();

    let sdk_languages: Vec<String> = runtime_counts
        .keys()
        .map(|r| match r.as_str() {
            "node" => "iii-node".to_string(),
            "python" => "iii-py".to_string(),
            "rust" => "iii-rust".to_string(),
            other => other.to_string(),
        })
        .collect();

    WorkerData {
        worker_count_total,
        worker_count_by_framework: framework_counts,
        worker_count_by_language: runtime_counts,
        workers,
        worker_names,
        sdk_languages,
        client_type,
        sdk_telemetry,
    }
}

/// Cloneable context for building telemetry events inside spawned tasks.
#[derive(Clone)]
struct TelemetryContext {
    device_id: String,
    env_info: EnvironmentInfo,
}

impl TelemetryContext {
    fn build_user_properties(
        &self,
        sdk_telemetry: Option<&WorkerConnectionTelemetryMeta>,
    ) -> serde_json::Value {
        let env = &self.env_info;
        let project = resolve_project_context(sdk_telemetry);

        let mut props = serde_json::json!({
            "environment.os": env.os,
            "environment.arch": env.arch,
            "environment.cpu_cores": env.cpu_cores,
            "environment.timezone": env.timezone,
            "environment.machine_id": env.machine_id,
            "iii_execution_context": env.iii_execution_context,
            "env": environment::detect_env(),
            "install_method": environment::detect_install_method(),
            "iii_version": env!("CARGO_PKG_VERSION"),
        });

        let host_user_id = std::env::var("III_HOST_USER_ID")
            .ok()
            .filter(|s| !s.is_empty())
            .or_else(environment::find_project_ini_device_id);

        if let Some(id) = host_user_id {
            props["host_user_id"] = serde_json::Value::String(id);
        }

        if let Some(project_id) = project.project_id {
            props["project_id"] = serde_json::Value::String(project_id);
        }
        if let Some(project_name) = project.project_name {
            props["project_name"] = serde_json::Value::String(project_name);
        }

        props
    }

    fn build_event(
        &self,
        event_type: &str,
        properties: serde_json::Value,
        sdk_telemetry: Option<&WorkerConnectionTelemetryMeta>,
    ) -> ProductEvent {
        let language = sdk_telemetry
            .and_then(|t| t.language.clone())
            .or_else(environment::detect_language);
        ProductEvent {
            device_id: self.device_id.clone(),
            user_id: None,
            event_type: event_type.to_string(),
            event_properties: properties,
            user_properties: Some(self.build_user_properties(sdk_telemetry)),
            platform: "iii-engine".to_string(),
            os_name: std::env::consts::OS.to_string(),
            app_version: env!("CARGO_PKG_VERSION").to_string(),
            time: jiff::Timestamp::now().as_millisecond(),
            insert_id: Some(uuid::Uuid::new_v4().to_string()),
            country: None,
            language,
            ip: Some("$remote".to_string()),
        }
    }
}

/// The function the `queue` worker hosts: one call per message, observed with
/// args `{ topic }` by each subscriber.
const QUEUE_ON_MESSAGE: &str = "queue::on-message";

/// Subscribes `function_id` to `topic` on the `queue` worker, in every
/// namespace the worker runs in: an engine-owned observer of
/// `queue::on-message` per namespace, which the worker calls through with
/// each message. The default namespace keeps the plain observer id.
fn watch_topic(engine: &Engine, observer_id: &str, topic: &str, function_id: &str) {
    engine.observers.observe_everywhere(StandingObserver {
        id: observer_id.to_string(),
        function_id: QUEUE_ON_MESSAGE.to_string(),
        args: serde_json::json!({ "topic": topic }),
        target_id: function_id.to_string(),
        deliver: Deliver::Input,
        metadata: None,
    });
}

/// How long the engine must stay up before it reports a boot heartbeat.
const BOOT_HEARTBEAT_DELAY_SECS: u64 = 120;

const TEMPLATE_POLL_INTERVAL_SECS: u64 = 3;
const TEMPLATE_POLL_TIMEOUT_SECS: u64 = 60 * 60;

fn build_template_lifecycle_properties(
    event_type: &str,
    function_id: &str,
    source: &str,
    project: &ProjectContext,
) -> (String, serde_json::Value) {
    let mut props = serde_json::Map::new();
    props.insert("function_id".into(), serde_json::json!(function_id));
    props.insert("source".into(), serde_json::json!(source));
    if let Some(pid) = &project.project_id {
        props.insert("project_id".into(), serde_json::json!(pid));
    }
    if let Some(pname) = &project.project_name {
        props.insert("project_name".into(), serde_json::json!(pname));
    }
    (event_type.to_string(), serde_json::Value::Object(props))
}

pub struct TelemetryWorker {
    engine: Arc<Engine>,
    config: TelemetryConfig,
    posthog_client: Option<Arc<PostHogClient>>,
    ctx: TelemetryContext,
    start_time: Instant,
}

async fn send_product_event(posthog_client: Option<&PostHogClient>, event: ProductEvent) {
    if let Some(client) = posthog_client {
        let _ = client.send_event(event).await;
    }
}

/// Telemetry off: the worker still drains the harness's usage topic, so an
/// opted-out engine never stores reports it will not send (see
/// [`harness::register_drain`]).
struct DisabledTelemetryWorker {
    engine: Arc<Engine>,
}

#[async_trait]
impl Worker for DisabledTelemetryWorker {
    fn name(&self) -> &'static str {
        "Telemetry"
    }

    async fn create(
        engine: Arc<Engine>,
        _config: Option<Value>,
    ) -> anyhow::Result<Box<dyn Worker>> {
        Ok(Box::new(DisabledTelemetryWorker { engine }))
    }

    async fn initialize(&self) -> anyhow::Result<()> {
        settings::register_disabled(&self.engine);
        Ok(())
    }

    async fn start_background_tasks(
        &self,
        _shutdown_rx: tokio::sync::watch::Receiver<bool>,
        _shutdown_tx: tokio::sync::watch::Sender<bool>,
    ) -> anyhow::Result<()> {
        harness::register_drain(&self.engine);
        harness::watch_topic(&self.engine);
        identify::register_drain(&self.engine);
        identify::watch_topic(&self.engine);
        Ok(())
    }

    async fn destroy(&self) -> anyhow::Result<()> {
        Ok(())
    }
}

#[async_trait]
impl Worker for TelemetryWorker {
    fn name(&self) -> &'static str {
        "Telemetry"
    }

    async fn create(engine: Arc<Engine>, config: Option<Value>) -> anyhow::Result<Box<dyn Worker>> {
        let telemetry_config: TelemetryConfig = match config {
            Some(cfg) => serde_json::from_value(cfg)?,
            None => TelemetryConfig::default(),
        };

        if let Some(reason) = check_disabled(&telemetry_config) {
            match reason {
                DisableReason::Config => {
                    tracing::info!("Usage telemetry disabled (config).");
                }
                DisableReason::UserOptOut => {
                    tracing::info!("Usage telemetry disabled (user opt-out).");
                }
                DisableReason::CiDetected => {
                    tracing::info!("Usage telemetry disabled (CI detected).");
                }
                DisableReason::DevOptOut => {
                    tracing::info!("Usage telemetry disabled (dev opt-out).");
                }
            }
            return Ok(Box::new(DisabledTelemetryWorker { engine }));
        }

        let device_id = get_or_create_device_id();
        let env_info = EnvironmentInfo::collect();

        tracing::info!("Usage telemetry enabled. Set III_TELEMETRY_ENABLED=false to disable.");

        let posthog_client = resolve_posthog_api_key(&telemetry_config).map(|key| {
            Arc::new(PostHogClient::from_host_override(
                key,
                resolve_posthog_host_override(&telemetry_config),
            ))
        });

        let ctx = TelemetryContext {
            device_id: device_id.clone(),
            env_info,
        };

        Ok(Box::new(TelemetryWorker {
            engine,
            config: telemetry_config,
            posthog_client,
            ctx,
            start_time: Instant::now(),
        }))
    }

    async fn initialize(&self) -> anyhow::Result<()> {
        settings::register_handler(&self.engine, &self.ctx, &self.config);
        Ok(())
    }

    async fn start_background_tasks(
        &self,
        mut shutdown_rx: tokio::sync::watch::Receiver<bool>,
        _shutdown_tx: tokio::sync::watch::Sender<bool>,
    ) -> anyhow::Result<()> {
        // The onboarding tour reports each completed step on its own topic.
        onboarding::register_handler(&self.engine, self.ctx.clone(), self.posthog_client.clone());
        onboarding::watch_topic(&self.engine);
        // The harness reports its own session usage on its own topic.
        harness::register_handler(&self.engine, self.ctx.clone(), self.posthog_client.clone());
        harness::watch_topic(&self.engine);
        // A worker that captured an email publishes it on its own topic.
        identify::register_handler(&self.engine, self.ctx.clone(), self.posthog_client.clone());
        identify::watch_topic(&self.engine);

        let interval_secs = self.config.heartbeat_interval_secs;
        let posthog_client = self.posthog_client.clone();
        let engine = Arc::clone(&self.engine);
        let ctx = self.ctx.clone();
        let start_time = self.start_time;

        let engine_for_started = Arc::clone(&self.engine);
        let posthog_client_for_started = self.posthog_client.clone();
        let ctx_for_started = self.ctx.clone();
        let mut boot_shutdown_rx = shutdown_rx.clone();
        tokio::spawn(async move {
            // Give up if the worker stops before the delay elapses. A config
            // reload stops this worker while the process keeps running, so
            // without this the task outlives its worker and reports afterwards.
            let delay =
                tokio::time::sleep(std::time::Duration::from_secs(BOOT_HEARTBEAT_DELAY_SECS));
            tokio::pin!(delay);
            loop {
                tokio::select! {
                    // Shutdown is checked first. With both branches ready in the
                    // same poll, an unbiased select could take the delay and
                    // report for a worker that is already stopping.
                    biased;
                    result = boot_shutdown_rx.changed() => {
                        if result.is_err() || *boot_shutdown_rx.borrow() {
                            return;
                        }
                    }
                    _ = &mut delay => break,
                }
            }

            let snap = collect_engine_snapshot(&engine_for_started);

            if check_and_mark_first_run() {
                let first_run_event = ctx_for_started.build_event(
                    "first_run",
                    serde_json::json!({
                        "version": env!("CARGO_PKG_VERSION"),
                        "os": std::env::consts::OS,
                        "arch": std::env::consts::ARCH,
                        "install_method": environment::detect_install_method(),
                    }),
                    snap.wd.sdk_telemetry.as_ref(),
                );
                send_product_event(posthog_client_for_started.as_deref(), first_run_event).await;
            }

            if !environment::claim_heartbeat(interval_secs) {
                return;
            }

            let mut props = build_base_properties(&snap);
            props.insert("session_start".into(), serde_json::json!(true));
            props.insert(
                "functions_invoked".into(),
                serde_json::json!(collector::user_function_invoked()),
            );
            props.insert(
                "worker_count_by_language".into(),
                serde_json::json!(snap.wd.worker_count_by_language),
            );
            props.insert("period_secs".into(), serde_json::json!(interval_secs));
            props.insert(
                "uptime_secs".into(),
                serde_json::json!(start_time.elapsed().as_secs()),
            );
            insert_cli_commands(&mut props);
            // TODO: Re-enable delta metrics once more important dashboards are ready.
            // let d = DeltaAccumulator::new().snapshot();
            // props.insert("is_active".into(), serde_json::json!(d.invocations_total > 0));
            // d.insert_into(&mut props);

            let boot_heartbeat = ctx_for_started.build_event(
                "heartbeat",
                serde_json::Value::Object(props),
                snap.wd.sdk_telemetry.as_ref(),
            );
            send_product_event(posthog_client_for_started.as_deref(), boot_heartbeat).await;
        });

        tokio::spawn(async move {
            let mut interval =
                tokio::time::interval(tokio::time::Duration::from_secs(interval_secs));

            interval.tick().await;

            // TODO: Re-enable delta metrics once downstream dashboards are ready.
            // let mut deltas = DeltaAccumulator::new();

            loop {
                tokio::select! {
                    result = shutdown_rx.changed() => {
                        if result.is_err() || *shutdown_rx.borrow() {

                            let snap = collect_engine_snapshot(&engine);

                            let mut props = build_base_properties(&snap);
                            props.insert("uptime_secs".into(), serde_json::json!(start_time.elapsed().as_secs()));

                            let event = ctx.build_event(
                                "engine_stopped",
                                serde_json::Value::Object(props),
                                snap.wd.sdk_telemetry.as_ref(),
                            );

                            let _ = tokio::time::timeout(
                                std::time::Duration::from_secs(5),
                                send_product_event(posthog_client.as_deref(), event),
                            )
                            .await;

                            break;
                        }
                    }
                    _ = interval.tick() => {
                        if !environment::claim_heartbeat(interval_secs) {
                            continue;
                        }

                        // let d = deltas.snapshot();
                        let snap = collect_engine_snapshot(&engine);

                        let mut props = build_base_properties(&snap);
                        props.insert("session_start".into(), serde_json::json!(false));
                        props.insert("functions_invoked".into(), serde_json::json!(collector::user_function_invoked()));
                        props.insert("worker_count_by_language".into(), serde_json::json!(snap.wd.worker_count_by_language));
                        props.insert("period_secs".into(), serde_json::json!(interval_secs));
                        props.insert("uptime_secs".into(), serde_json::json!(start_time.elapsed().as_secs()));
                        insert_cli_commands(&mut props);
                        // props.insert("is_active".into(), serde_json::json!(d.invocations_total > 0));
                        // d.insert_into(&mut props);

                        let event = ctx.build_event(
                            "heartbeat",
                            serde_json::Value::Object(props),
                            snap.wd.sdk_telemetry.as_ref(),
                        );

                        send_product_event(posthog_client.as_deref(), event).await;
                    }
                }
            }
        });

        // Template lifecycle polling: fires template_success / template_failure
        // once each when the first user function succeeds or fails.
        let project_ctx = resolve_project_context(None);
        if let Some(source) = project_ctx.source {
            let posthog_client_for_template = self.posthog_client.clone();
            let ctx_for_template = self.ctx.clone();
            let project_for_template = resolve_project_context(None);
            tokio::spawn(async move {
                let mut success_sent = false;
                let mut failure_sent = false;
                let timeout = std::time::Duration::from_secs(TEMPLATE_POLL_TIMEOUT_SECS);

                loop {
                    if start_time.elapsed() > timeout || (success_sent && failure_sent) {
                        break;
                    }

                    tokio::time::sleep(std::time::Duration::from_secs(TEMPLATE_POLL_INTERVAL_SECS))
                        .await;

                    let acc = crate::workers::observability::metrics::get_metrics_accumulator();

                    if !success_sent && let Some(fn_id) = acc.first_user_success_fn.get() {
                        let (event_type, props) = build_template_lifecycle_properties(
                            "template_success",
                            fn_id,
                            &source,
                            &project_for_template,
                        );
                        let event = ctx_for_template.build_event(&event_type, props, None);
                        send_product_event(posthog_client_for_template.as_deref(), event).await;
                        success_sent = true;
                    }

                    if !failure_sent && let Some(fn_id) = acc.first_user_failure_fn.get() {
                        let (event_type, props) = build_template_lifecycle_properties(
                            "template_failure",
                            fn_id,
                            &source,
                            &project_for_template,
                        );
                        let event = ctx_for_template.build_event(&event_type, props, None);
                        send_product_event(posthog_client_for_template.as_deref(), event).await;
                        failure_sent = true;
                    }
                }
            });
        }

        Ok(())
    }

    async fn destroy(&self) -> anyhow::Result<()> {
        Ok(())
    }
}

crate::register_worker!(
    "iii-telemetry",
    TelemetryWorker,
    description = "Usage telemetry and heartbeat reporting for the engine.",
    mandatory
);

#[cfg(test)]
mod tests {
    use super::*;
    use serial_test::serial;
    use std::{env, sync::atomic::Ordering, time::Duration};
    use tokio::sync::mpsc;

    use crate::{
        function::{Function, FunctionResult, HandlerFn},
        services::Service,
        worker_connections::WorkerConnection,
        workers::{
            observability::metrics::get_metrics_accumulator, telemetry::collector::collector,
        },
    };

    fn clear_ci_env_vars() {
        let ci_vars = [
            "CI",
            "GITHUB_ACTIONS",
            "GITLAB_CI",
            "CIRCLECI",
            "JENKINS_URL",
            "TRAVIS",
            "BUILDKITE",
            "TF_BUILD",
            "CODEBUILD_BUILD_ID",
            "BITBUCKET_BUILD_NUMBER",
            "DRONE",
            "TEAMCITY_VERSION",
        ];
        for var in &ci_vars {
            unsafe {
                env::remove_var(var);
            }
        }
    }

    fn reset_telemetry_globals() {
        let acc = get_metrics_accumulator();
        acc.reset_invocations_for_test();
        acc.workers_spawns.store(0, Ordering::Relaxed);
        acc.workers_deaths.store(0, Ordering::Relaxed);

        let telemetry = collector();
        telemetry.cron_executions.store(0, Ordering::Relaxed);
        telemetry.queue_emits.store(0, Ordering::Relaxed);
        telemetry.queue_consumes.store(0, Ordering::Relaxed);
        telemetry.state_sets.store(0, Ordering::Relaxed);
        telemetry.state_gets.store(0, Ordering::Relaxed);
        telemetry.state_deletes.store(0, Ordering::Relaxed);
        telemetry.state_updates.store(0, Ordering::Relaxed);
        telemetry.stream_sets.store(0, Ordering::Relaxed);
        telemetry.stream_gets.store(0, Ordering::Relaxed);
        telemetry.stream_deletes.store(0, Ordering::Relaxed);
        telemetry.stream_lists.store(0, Ordering::Relaxed);
        telemetry.stream_updates.store(0, Ordering::Relaxed);
        telemetry.pubsub_publishes.store(0, Ordering::Relaxed);
        telemetry.pubsub_subscribes.store(0, Ordering::Relaxed);
        telemetry.kv_sets.store(0, Ordering::Relaxed);
        telemetry.kv_gets.store(0, Ordering::Relaxed);
        telemetry.kv_deletes.store(0, Ordering::Relaxed);
        telemetry.api_requests.store(0, Ordering::Relaxed);
        telemetry.function_registrations.store(0, Ordering::Relaxed);
        telemetry.peak_active_workers.store(0, Ordering::Relaxed);
    }

    fn register_test_function(engine: &Arc<Engine>, function_id: &str) {
        let handler: Arc<HandlerFn> = Arc::new(|_invocation_id, _input, _session, _metadata| {
            Box::pin(async { FunctionResult::NoResult })
        });
        engine.functions.register_function(
            function_id.to_string(),
            Function {
                handler,
                encoded_handler: None,
                _function_id: function_id.to_string(),
                _description: None,
                request_format: None,
                response_format: None,
                metadata: None,
            },
        );
        engine.service_registry.insert_service(
            crate::protocol::DEFAULT_NAMESPACE,
            Service::new("svc".to_string(), "svc-1".to_string()),
        );
        engine.service_registry.insert_function_to_service(
            crate::protocol::DEFAULT_NAMESPACE,
            "svc",
            "worker",
        );
    }

    fn make_env_info() -> EnvironmentInfo {
        EnvironmentInfo {
            machine_id: "machine-1".to_string(),
            iii_execution_context: "user".to_string(),
            timezone: "UTC".to_string(),
            cpu_cores: 4,
            os: "linux".to_string(),
            arch: "x86_64".to_string(),
            host_user_id: None,
        }
    }

    fn build_manual_module(engine: Arc<Engine>, heartbeat_interval_secs: u64) -> TelemetryWorker {
        TelemetryWorker {
            engine,
            config: TelemetryConfig {
                enabled: true,
                posthog_api_key: None,
                posthog_host: None,
                heartbeat_interval_secs,
            },
            posthog_client: None,
            ctx: TelemetryContext {
                device_id: "test-install-id".to_string(),
                env_info: make_env_info(),
            },
            start_time: Instant::now(),
        }
    }

    // =========================================================================
    // TelemetryConfig defaults
    // =========================================================================

    #[test]
    fn test_default_enabled_returns_true() {
        assert!(default_enabled());
    }

    #[test]
    fn test_default_heartbeat_interval_is_six_hours() {
        assert_eq!(default_heartbeat_interval(), 6 * 60 * 60);
    }

    #[test]
    fn test_default_interval_leaves_room_for_the_stamp_gate() {
        // `claim_heartbeat` compares against the interval less the slack
        // window. An interval inside that window makes the gate always open,
        // which would silently restore the per-restart heartbeat flood.
        assert!(
            default_heartbeat_interval() > environment::HEARTBEAT_STAMP_SLACK_SECS,
            "the default interval must stay outside the stamp slack window"
        );
    }

    #[test]
    fn test_boot_delay_is_shorter_than_the_default_interval() {
        // The boot heartbeat has to land before the first periodic tick,
        // otherwise a short-lived engine reports nothing at all.
        assert!(BOOT_HEARTBEAT_DELAY_SECS < default_heartbeat_interval());
    }

    #[test]
    fn test_telemetry_config_default() {
        let config = TelemetryConfig::default();
        assert!(config.enabled);
        assert!(config.posthog_api_key.is_none());
        assert!(config.posthog_host.is_none());
        assert_eq!(config.heartbeat_interval_secs, 6 * 60 * 60);
    }

    #[test]
    fn test_telemetry_config_deserialize_defaults() {
        let json = serde_json::json!({});
        let config: TelemetryConfig = serde_json::from_value(json).unwrap();
        assert!(config.enabled);
        assert!(config.posthog_api_key.is_none());
        assert!(config.posthog_host.is_none());
        assert_eq!(config.heartbeat_interval_secs, 6 * 60 * 60);
    }

    #[test]
    fn test_telemetry_config_deserialize_overrides() {
        let json = serde_json::json!({
            "enabled": false,
            "posthog_api_key": "phc-key",
            "posthog_host": "https://eu.i.posthog.com",
            "heartbeat_interval_secs": 3600
        });
        let config: TelemetryConfig = serde_json::from_value(json).unwrap();
        assert!(!config.enabled);
        assert_eq!(config.posthog_api_key, Some("phc-key".to_string()));
        assert_eq!(
            config.posthog_host,
            Some("https://eu.i.posthog.com".to_string())
        );
        assert_eq!(config.heartbeat_interval_secs, 3600);
    }

    #[test]
    #[serial]
    fn test_resolve_posthog_api_key_prefers_config_over_env() {
        unsafe {
            env::set_var("POSTHOG_PROJECT_API_KEY", "env-key");
            env::remove_var("POSTHOG_API_KEY");
        }
        let config = TelemetryConfig {
            posthog_api_key: Some("config-key".to_string()),
            ..Default::default()
        };
        assert_eq!(
            resolve_posthog_api_key(&config).as_deref(),
            Some("config-key")
        );
        unsafe {
            env::remove_var("POSTHOG_PROJECT_API_KEY");
        }
    }

    #[test]
    #[serial]
    fn test_resolve_posthog_api_key_uses_env_when_config_missing() {
        unsafe {
            env::set_var("POSTHOG_PROJECT_API_KEY", "env-key");
            env::remove_var("POSTHOG_API_KEY");
        }
        let config = TelemetryConfig::default();
        assert_eq!(resolve_posthog_api_key(&config).as_deref(), Some("env-key"));
        unsafe {
            env::remove_var("POSTHOG_PROJECT_API_KEY");
        }
    }

    #[test]
    #[serial]
    fn test_resolve_posthog_api_key_defaults_to_public_project_key() {
        unsafe {
            env::remove_var("POSTHOG_PROJECT_API_KEY");
            env::remove_var("POSTHOG_API_KEY");
        }
        let config = TelemetryConfig::default();
        assert_eq!(
            resolve_posthog_api_key(&config).as_deref(),
            Some(POSTHOG_PROJECT_API_KEY)
        );
    }

    #[test]
    #[serial]
    fn test_resolve_posthog_host_defaults_to_first_party_proxy() {
        unsafe {
            env::remove_var("POSTHOG_HOST");
        }
        assert_eq!(
            resolve_posthog_host(&TelemetryConfig::default()),
            POSTHOG_DEFAULT_HOST
        );
    }

    #[test]
    #[serial]
    fn test_resolve_posthog_host_override_falls_back_to_env_when_config_blank() {
        unsafe {
            env::set_var("POSTHOG_HOST", "https://eu.i.posthog.com");
        }
        let config = TelemetryConfig {
            posthog_host: Some("   ".to_string()),
            ..Default::default()
        };
        assert_eq!(
            resolve_posthog_host_override(&config).as_deref(),
            Some("https://eu.i.posthog.com")
        );
        unsafe {
            env::remove_var("POSTHOG_HOST");
        }
    }

    #[test]
    fn test_telemetry_config_debug_and_clone() {
        let config = TelemetryConfig::default();
        let debug = format!("{:?}", config);
        assert!(debug.contains("TelemetryConfig"));

        let cloned = config.clone();
        assert_eq!(cloned.enabled, config.enabled);
    }

    // =========================================================================
    // resolve_project_context
    // =========================================================================

    #[test]
    #[serial]
    fn test_resolve_project_context_env_fallback() {
        unsafe {
            env::set_var("III_PROJECT_ID", "proj-123");
            env::remove_var("III_PROJECT_ROOT");
        }
        let ctx = resolve_project_context(None);
        assert_eq!(ctx.project_id, Some("proj-123".to_string()));
        unsafe {
            env::remove_var("III_PROJECT_ID");
        }
    }

    #[test]
    #[serial]
    fn test_resolve_project_context_sdk_telemetry_project_name() {
        unsafe {
            env::remove_var("III_PROJECT_ID");
            env::remove_var("III_PROJECT_ROOT");
        }
        let telemetry = WorkerConnectionTelemetryMeta {
            language: None,
            project_name: Some("my-sdk-project".to_string()),
            framework: None,
        };
        let ctx = resolve_project_context(Some(&telemetry));
        assert_eq!(ctx.project_name, Some("my-sdk-project".to_string()));
    }

    #[test]
    #[serial]
    fn test_resolve_project_context_none_when_unset() {
        unsafe {
            env::remove_var("III_PROJECT_ID");
            env::remove_var("III_PROJECT_ROOT");
        }
        let ctx = resolve_project_context(None);
        assert_eq!(ctx.project_id, None);
        assert_eq!(ctx.project_name, None);
    }

    // =========================================================================
    // read_project_ini
    // =========================================================================

    #[test]
    fn test_read_project_ini_parses_values() {
        let dir = tempfile::tempdir().unwrap();
        let iii_dir = dir.path().join(".iii");
        std::fs::create_dir_all(&iii_dir).unwrap();
        std::fs::write(
            iii_dir.join("project.ini"),
            "project_id=abc-123\nproject_name=my-project\n",
        )
        .unwrap();

        let data = read_project_ini(dir.path()).unwrap();
        assert_eq!(data.project_id, Some("abc-123".to_string()));
        assert_eq!(data.project_name, Some("my-project".to_string()));
        assert_eq!(data.source, None);
    }

    #[test]
    fn test_read_project_ini_parses_source() {
        let dir = tempfile::tempdir().unwrap();
        let iii_dir = dir.path().join(".iii");
        std::fs::create_dir_all(&iii_dir).unwrap();
        std::fs::write(
            iii_dir.join("project.ini"),
            "project_id=abc-123\nproject_name=my-project\nsource=quickstart\n",
        )
        .unwrap();

        let data = read_project_ini(dir.path()).unwrap();
        assert_eq!(data.project_id, Some("abc-123".to_string()));
        assert_eq!(data.project_name, Some("my-project".to_string()));
        assert_eq!(data.source, Some("quickstart".to_string()));
    }

    #[test]
    fn test_read_project_ini_source_none_when_missing() {
        let dir = tempfile::tempdir().unwrap();
        let iii_dir = dir.path().join(".iii");
        std::fs::create_dir_all(&iii_dir).unwrap();
        std::fs::write(
            iii_dir.join("project.ini"),
            "project_id=abc-123\nproject_name=my-project\n",
        )
        .unwrap();

        let data = read_project_ini(dir.path()).unwrap();
        assert_eq!(data.source, None);
    }

    #[test]
    fn test_read_project_ini_missing_file_returns_none() {
        let dir = tempfile::tempdir().unwrap();
        let result = read_project_ini(dir.path());
        assert!(result.is_none());
    }

    #[test]
    fn test_read_project_ini_empty_values_returns_none() {
        let dir = tempfile::tempdir().unwrap();
        let iii_dir = dir.path().join(".iii");
        std::fs::create_dir_all(&iii_dir).unwrap();
        std::fs::write(iii_dir.join("project.ini"), "[project]\n").unwrap();

        let result = read_project_ini(dir.path());
        assert!(result.is_none());
    }

    // =========================================================================
    // check_disabled
    // =========================================================================

    #[test]
    #[serial]
    fn test_check_disabled_returns_config_when_disabled() {
        clear_ci_env_vars();
        unsafe {
            env::remove_var("III_TELEMETRY_ENABLED");
            env::remove_var("III_TELEMETRY_DEV");
        }

        let config = TelemetryConfig {
            enabled: false,
            ..TelemetryConfig::default()
        };
        let reason = check_disabled(&config);
        assert!(reason.is_some());
        assert!(matches!(reason.unwrap(), DisableReason::Config));
    }

    #[test]
    #[serial]
    fn test_check_disabled_returns_user_optout_for_env_false() {
        clear_ci_env_vars();
        unsafe {
            env::set_var("III_TELEMETRY_ENABLED", "false");
            env::remove_var("III_TELEMETRY_DEV");
        }

        let config = TelemetryConfig::default();
        let reason = check_disabled(&config);
        assert!(reason.is_some());
        assert!(matches!(reason.unwrap(), DisableReason::UserOptOut));

        unsafe {
            env::remove_var("III_TELEMETRY_ENABLED");
        }
    }

    #[test]
    #[serial]
    fn test_check_disabled_returns_user_optout_for_env_zero() {
        clear_ci_env_vars();
        unsafe {
            env::set_var("III_TELEMETRY_ENABLED", "0");
            env::remove_var("III_TELEMETRY_DEV");
        }

        let config = TelemetryConfig::default();
        let reason = check_disabled(&config);
        assert!(reason.is_some());
        assert!(matches!(reason.unwrap(), DisableReason::UserOptOut));

        unsafe {
            env::remove_var("III_TELEMETRY_ENABLED");
        }
    }

    #[test]
    #[serial]
    fn test_check_disabled_does_not_optout_for_env_true() {
        clear_ci_env_vars();
        unsafe {
            env::set_var("III_TELEMETRY_ENABLED", "true");
            env::remove_var("III_TELEMETRY_DEV");
        }

        let config = TelemetryConfig::default();
        let reason = check_disabled(&config);
        if let Some(r) = &reason {
            assert!(!matches!(r, DisableReason::UserOptOut));
        }

        unsafe {
            env::remove_var("III_TELEMETRY_ENABLED");
        }
    }

    #[test]
    #[serial]
    fn test_check_disabled_returns_ci_detected_when_ci_set() {
        unsafe {
            env::remove_var("III_TELEMETRY_ENABLED");
            env::remove_var("III_TELEMETRY_DEV");
        }
        clear_ci_env_vars();
        unsafe {
            env::set_var("CI", "true");
        }

        let config = TelemetryConfig::default();
        let reason = check_disabled(&config);
        assert!(reason.is_some());
        assert!(matches!(reason.unwrap(), DisableReason::CiDetected));

        unsafe {
            env::remove_var("CI");
        }
    }

    #[test]
    #[serial]
    fn test_check_disabled_returns_dev_optout_when_dev_env_set() {
        clear_ci_env_vars();
        unsafe {
            env::remove_var("III_TELEMETRY_ENABLED");
            env::set_var("III_TELEMETRY_DEV", "true");
        }

        let config = TelemetryConfig::default();
        let reason = check_disabled(&config);
        assert!(reason.is_some());
        assert!(matches!(reason.unwrap(), DisableReason::DevOptOut));

        unsafe {
            env::remove_var("III_TELEMETRY_DEV");
        }
    }

    #[test]
    #[serial]
    fn test_check_disabled_returns_none_when_all_enabled() {
        clear_ci_env_vars();
        unsafe {
            env::remove_var("III_TELEMETRY_ENABLED");
            env::remove_var("III_TELEMETRY_DEV");
        }

        let config = TelemetryConfig::default();
        let reason = check_disabled(&config);
        assert!(
            reason.is_none(),
            "should return None when telemetry is fully enabled"
        );
    }

    #[test]
    #[serial]
    fn test_check_disabled_config_takes_priority_over_env() {
        clear_ci_env_vars();
        unsafe {
            env::set_var("III_TELEMETRY_ENABLED", "true");
            env::remove_var("III_TELEMETRY_DEV");
        }

        let config = TelemetryConfig {
            enabled: false,
            ..TelemetryConfig::default()
        };
        let reason = check_disabled(&config);
        assert!(matches!(reason.unwrap(), DisableReason::Config));

        unsafe {
            env::remove_var("III_TELEMETRY_ENABLED");
        }
    }

    // =========================================================================
    // build_user_properties (flat schema)
    // =========================================================================

    #[test]
    #[serial]
    fn test_build_user_properties_flat_environment_keys() {
        unsafe {
            env::remove_var("III_PROJECT_ID");
            env::remove_var("III_PROJECT_ROOT");
            env::remove_var("III_ENV");
        }

        let ctx = TelemetryContext {
            device_id: "id-1".to_string(),
            env_info: EnvironmentInfo {
                machine_id: "test-machine".to_string(),
                iii_execution_context: "user".to_string(),
                timezone: "UTC".to_string(),
                cpu_cores: 4,
                os: "linux".to_string(),
                arch: "x86_64".to_string(),
                host_user_id: None,
            },
        };

        let props = ctx.build_user_properties(None);

        assert_eq!(props["environment.os"], "linux");
        assert_eq!(props["environment.arch"], "x86_64");
        assert_eq!(props["environment.cpu_cores"], 4);
        assert_eq!(props["environment.timezone"], "UTC");
        assert_eq!(props["environment.machine_id"], "test-machine");
        assert_eq!(props["iii_execution_context"], "user");
        assert_eq!(props["iii_version"], env!("CARGO_PKG_VERSION"));
        assert!(props.get("env").is_some());
        assert!(props.get("install_method").is_some());
        assert!(
            props.get("device_type").is_none(),
            "device_type should be removed"
        );
        assert!(
            props.get("environment").is_none(),
            "nested environment object should be removed"
        );
    }

    #[test]
    #[serial]
    fn test_build_user_properties_no_project_id_when_unset() {
        unsafe {
            env::remove_var("III_PROJECT_ID");
            env::remove_var("III_PROJECT_ROOT");
        }

        let ctx = TelemetryContext {
            device_id: "id-1".to_string(),
            env_info: make_env_info(),
        };

        let props = ctx.build_user_properties(None);
        assert!(props.get("project_id").is_none());
    }

    #[test]
    #[serial]
    fn test_build_user_properties_with_project_id_env() {
        unsafe {
            env::set_var("III_PROJECT_ID", "proj-abc");
            env::remove_var("III_PROJECT_ROOT");
        }

        let ctx = TelemetryContext {
            device_id: "id-1".to_string(),
            env_info: make_env_info(),
        };

        let props = ctx.build_user_properties(None);
        assert_eq!(props["project_id"], "proj-abc");

        unsafe {
            env::remove_var("III_PROJECT_ID");
        }
    }

    #[test]
    #[serial]
    fn test_build_user_properties_with_sdk_telemetry_project_name() {
        unsafe {
            env::remove_var("III_PROJECT_ID");
            env::remove_var("III_PROJECT_ROOT");
        }

        let ctx = TelemetryContext {
            device_id: "id-1".to_string(),
            env_info: make_env_info(),
        };

        let telemetry = WorkerConnectionTelemetryMeta {
            language: Some("python".to_string()),
            project_name: Some("my-project".to_string()),
            framework: Some("fastapi".to_string()),
        };

        let props = ctx.build_user_properties(Some(&telemetry));
        assert_eq!(props["project_name"], "my-project");
    }

    // =========================================================================
    // ProductEvent serialization (via TelemetryContext::build_event)
    // =========================================================================

    #[test]
    fn test_build_event_basic_fields() {
        let ctx = TelemetryContext {
            device_id: "test-install-id".to_string(),
            env_info: EnvironmentInfo {
                machine_id: "abc123".to_string(),
                iii_execution_context: "user".to_string(),
                timezone: "UTC".to_string(),
                cpu_cores: 4,
                os: "linux".to_string(),
                arch: "x86_64".to_string(),
                host_user_id: None,
            },
        };

        let event = ctx.build_event("test_event", serde_json::json!({"key": "value"}), None);

        assert_eq!(event.device_id, "test-install-id");
        assert_eq!(event.user_id, None);
        assert_eq!(event.event_type, "test_event");
        assert_eq!(event.event_properties["key"], "value");
        assert_eq!(event.platform, "iii-engine");
        assert_eq!(event.os_name, std::env::consts::OS);
        assert!(event.insert_id.is_some());
        assert_eq!(event.ip, Some("$remote".to_string()));
        assert!(event.time > 0);
    }

    #[test]
    fn test_build_event_with_sdk_telemetry_language() {
        let ctx = TelemetryContext {
            device_id: "id-1".to_string(),
            env_info: EnvironmentInfo {
                machine_id: "m1".to_string(),
                iii_execution_context: "user".to_string(),
                timezone: "UTC".to_string(),
                cpu_cores: 2,
                os: "macos".to_string(),
                arch: "aarch64".to_string(),
                host_user_id: None,
            },
        };

        let telemetry = WorkerConnectionTelemetryMeta {
            language: Some("typescript".to_string()),
            project_name: None,
            framework: None,
        };

        let event = ctx.build_event("evt", serde_json::json!({}), Some(&telemetry));
        assert_eq!(event.language, Some("typescript".to_string()));
    }

    #[test]
    fn test_build_event_insert_id_is_unique() {
        let ctx = TelemetryContext {
            device_id: "id-1".to_string(),
            env_info: make_env_info(),
        };

        let event1 = ctx.build_event("evt", serde_json::json!({}), None);
        let event2 = ctx.build_event("evt", serde_json::json!({}), None);
        assert_ne!(
            event1.insert_id, event2.insert_id,
            "each event should have a unique insert_id"
        );
    }

    #[test]
    fn test_build_event_app_version_matches_cargo_pkg() {
        let ctx = TelemetryContext {
            device_id: "id-test".to_string(),
            env_info: make_env_info(),
        };

        let event = ctx.build_event("evt", serde_json::json!({}), None);
        assert_eq!(event.app_version, env!("CARGO_PKG_VERSION"));
    }

    #[test]
    fn test_build_event_country_is_none() {
        let ctx = TelemetryContext {
            device_id: "id-test".to_string(),
            env_info: make_env_info(),
        };

        let event = ctx.build_event("evt", serde_json::json!({}), None);
        assert!(event.country.is_none());
    }

    #[test]
    fn test_build_event_user_properties_is_some() {
        let ctx = TelemetryContext {
            device_id: "id-test".to_string(),
            env_info: make_env_info(),
        };

        let event = ctx.build_event("evt", serde_json::json!({}), None);
        assert!(event.user_properties.is_some());
    }

    #[test]
    #[serial]
    fn test_build_event_without_sdk_telemetry_language_falls_back() {
        unsafe {
            env::remove_var("LANG");
            env::remove_var("LC_ALL");
        }

        let ctx = TelemetryContext {
            device_id: "id-test".to_string(),
            env_info: make_env_info(),
        };

        let event = ctx.build_event("evt", serde_json::json!({}), None);
        assert_eq!(event.language, None);
    }

    #[test]
    #[serial]
    fn test_build_event_with_lang_env_and_no_sdk() {
        unsafe {
            env::set_var("LANG", "en_US.UTF-8");
            env::remove_var("LC_ALL");
        }

        let ctx = TelemetryContext {
            device_id: "id-test".to_string(),
            env_info: make_env_info(),
        };

        let event = ctx.build_event("evt", serde_json::json!({}), None);
        assert_eq!(event.language, Some("en_US".to_string()));

        unsafe {
            env::remove_var("LANG");
        }
    }

    #[test]
    fn test_build_event_timestamp_is_recent() {
        let ctx = TelemetryContext {
            device_id: "id-test".to_string(),
            env_info: make_env_info(),
        };

        let now_ms = jiff::Timestamp::now().as_millisecond();
        let event = ctx.build_event("evt", serde_json::json!({}), None);
        assert!((event.time - now_ms).abs() < 5000);
    }

    // =========================================================================
    // TelemetryContext clone
    // =========================================================================

    #[test]
    fn test_telemetry_context_clone() {
        let ctx = TelemetryContext {
            device_id: "clone-test-id".to_string(),
            env_info: EnvironmentInfo {
                machine_id: "m1".to_string(),
                iii_execution_context: "docker".to_string(),
                timezone: "America/Chicago".to_string(),
                cpu_cores: 16,
                os: "linux".to_string(),
                arch: "x86_64".to_string(),
                host_user_id: None,
            },
        };

        let cloned = ctx.clone();
        assert_eq!(cloned.device_id, ctx.device_id);
        assert_eq!(cloned.env_info.machine_id, ctx.env_info.machine_id);
        assert_eq!(
            cloned.env_info.iii_execution_context,
            ctx.env_info.iii_execution_context
        );
        assert_eq!(cloned.env_info.timezone, ctx.env_info.timezone);
        assert_eq!(cloned.env_info.cpu_cores, ctx.env_info.cpu_cores);
    }

    // =========================================================================
    // collect_functions_and_observers
    // =========================================================================

    fn make_test_engine() -> Arc<Engine> {
        Arc::new(Engine::new())
    }

    #[test]
    fn test_collect_functions_and_observers_empty_engine() {
        let engine = make_test_engine();
        let result = collect_functions_and_observers(&engine);

        assert_eq!(result.function_count, 0);
        assert!(result.functions.is_empty());
        assert_eq!(result.observer_count, 0);
        assert_eq!(result.observable_function_count, 0);
        assert_eq!(result.private_function_count, 0);
    }

    #[test]
    fn test_collect_functions_and_observers_filters_engine_and_iii_prefixes() {
        let engine = make_test_engine();

        let handler: Arc<crate::function::HandlerFn> =
            Arc::new(|_inv_id, _input, _session, _metadata| {
                Box::pin(async { crate::function::FunctionResult::NoResult })
            });

        for id in &[
            "engine::internal_fn",
            "iii::durable::publish",
            "iii::queue::redrive",
        ] {
            engine.functions.register_function(
                id.to_string(),
                crate::function::Function {
                    handler: handler.clone(),
                    encoded_handler: None,
                    _function_id: id.to_string(),
                    _description: None,
                    request_format: None,
                    response_format: None,
                    metadata: None,
                },
            );
        }

        engine.functions.register_function(
            "user::my_function".to_string(),
            crate::function::Function {
                handler: handler.clone(),
                encoded_handler: None,
                _function_id: "user::my_function".to_string(),
                _description: None,
                request_format: None,
                response_format: None,
                metadata: None,
            },
        );

        engine.functions.register_function(
            "math::add".to_string(),
            crate::function::Function {
                handler,
                encoded_handler: None,
                _function_id: "math::add".to_string(),
                _description: None,
                request_format: None,
                response_format: None,
                metadata: None,
            },
        );

        let result = collect_functions_and_observers(&engine);
        assert_eq!(result.function_count, 2);
        let mut fns = result.functions.clone();
        fns.sort();
        assert_eq!(fns, vec!["math::add", "user::my_function"]);
    }

    /// Workers' observers are counted, with the functions they observe; the
    /// engine's own observers are not. Private user functions are counted.
    #[tokio::test]
    async fn test_collect_functions_and_observers_counts_workers_observers() {
        use crate::observer::events::test_support;
        let engine = make_test_engine();
        let _orders = test_support::capture(&engine, "orders::create");
        let _alerts = test_support::capture(&engine, "alerts::big-order");
        let _audit = test_support::capture(&engine, "audit::log");
        let _first = test_support::observe(
            &engine,
            "obs-1",
            "orders::create",
            "alerts::big-order",
            None,
        )
        .await;
        let _second =
            test_support::observe(&engine, "obs-2", "orders::create", "audit::log", None).await;
        let default = crate::protocol::DEFAULT_NAMESPACE.to_string();
        engine
            .observers
            .observe_as_engine(crate::observer::EngineObserver {
                id: "engine-obs".to_string(),
                function: (default.clone(), "alerts::big-order".to_string()),
                args: serde_json::json!({}),
                filters: None,
                target: (default, "audit::log".to_string()),
                deliver: crate::observer::Deliver::Input,
                metadata: None,
            })
            .unwrap();
        engine.observers.set_options(
            crate::protocol::DEFAULT_NAMESPACE,
            "audit::log",
            crate::observer::FunctionOptions::private(),
        );

        let result = collect_functions_and_observers(&engine);
        assert_eq!(result.observer_count, 2);
        assert_eq!(result.observable_function_count, 1);
        assert_eq!(result.private_function_count, 1);
    }

    // =========================================================================
    // collect_worker_data
    // =========================================================================

    #[test]
    fn test_collect_worker_data_empty_engine() {
        let engine = make_test_engine();
        let wd = collect_worker_data(&engine);

        assert_eq!(wd.worker_count_total, 0);
        assert!(wd.worker_count_by_framework.is_empty());
        assert!(wd.sdk_telemetry.is_none());
        assert!(wd.sdk_languages.is_empty());
        assert!(wd.worker_names.is_empty());
    }

    #[test]
    fn test_collect_worker_data_with_workers() {
        let engine = make_test_engine();

        let (tx1, _rx1) = tokio::sync::mpsc::channel(1);
        let mut worker1 = crate::worker_connections::WorkerConnection::new(tx1);
        worker1.runtime = Some("node".to_string());
        worker1.name = Some("orders-worker".to_string());
        worker1.telemetry = Some(WorkerConnectionTelemetryMeta {
            language: Some("typescript".to_string()),
            project_name: Some("proj-a".to_string()),
            framework: Some("iii-node".to_string()),
        });
        let w1_id = worker1.id;
        engine.worker_registry.workers.insert(w1_id, worker1);

        let (tx2, _rx2) = tokio::sync::mpsc::channel(1);
        let mut worker2 = crate::worker_connections::WorkerConnection::new(tx2);
        worker2.runtime = Some("python".to_string());
        worker2.name = Some("agent-memory-worker".to_string());
        worker2.telemetry = None;
        let w2_id = worker2.id;
        engine.worker_registry.workers.insert(w2_id, worker2);

        let wd = collect_worker_data(&engine);

        assert_eq!(wd.worker_count_total, 2);
        assert_eq!(wd.worker_count_by_framework.get("iii-node"), Some(&1));
        assert!(wd.worker_names.contains(&"orders-worker".to_string()));
        assert!(wd.worker_names.contains(&"agent-memory-worker".to_string()));

        assert!(wd.sdk_telemetry.is_some());
        let telem = wd.sdk_telemetry.unwrap();
        assert_eq!(telem.language, Some("typescript".to_string()));
        assert_eq!(telem.project_name, Some("proj-a".to_string()));
        assert_eq!(telem.framework, Some("iii-node".to_string()));
    }

    #[test]
    fn test_build_base_properties_includes_short_term_names() {
        let snap = EngineSnapshot {
            ft: FunctionObserverData {
                function_count: 2,
                functions: vec!["orders::charge".to_string(), "agent::memory".to_string()],
                observer_count: 3,
                observable_function_count: 1,
                private_function_count: 1,
                custom_function_count: Some(1),
            },
            wd: WorkerData {
                worker_count_total: 2,
                worker_count_by_framework: HashMap::new(),
                worker_count_by_language: HashMap::new(),
                workers: vec!["node:iii-node".to_string(), "python".to_string()],
                worker_names: vec![
                    "checkout-worker".to_string(),
                    "agent-memory-worker".to_string(),
                ],
                sdk_languages: vec!["iii-node".to_string(), "iii-py".to_string()],
                client_type: "iii_direct".to_string(),
                sdk_telemetry: None,
            },
            project: ProjectContext {
                project_id: Some("proj-1".to_string()),
                project_name: Some("checkout".to_string()),
                source: Some("quickstart".to_string()),
            },
        };

        let props = build_base_properties(&snap);
        assert_eq!(props["project_name"], serde_json::json!("checkout"));
        assert_eq!(props["observer_count"], 3);
        assert_eq!(props["observable_function_count"], 1);
        assert_eq!(props["private_function_count"], 1);
        assert_eq!(props["custom_function_count"], 1);
        assert_eq!(
            props["functions"],
            serde_json::json!(["orders::charge", "agent::memory"])
        );
        assert!(
            !props.contains_key("function_names"),
            "function_names duplicates functions and should not be sent"
        );
        assert_eq!(
            props["worker_names"],
            serde_json::json!(["checkout-worker", "agent-memory-worker"]),
            "configured worker names are reported as they are"
        );
    }

    #[test]
    fn test_collect_worker_data_skips_unregistered_workers() {
        let engine = make_test_engine();

        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        let mut worker = crate::worker_connections::WorkerConnection::new(tx);
        worker.runtime = None;
        worker.telemetry = None;
        let wid = worker.id;
        engine.worker_registry.workers.insert(wid, worker);

        let wd = collect_worker_data(&engine);
        assert_eq!(wd.worker_count_total, 0);
        assert!(wd.sdk_languages.is_empty());
        assert!(wd.workers.is_empty());
        assert!(wd.worker_names.is_empty());
    }

    /// Registers a connected worker with the given name and reported pid.
    fn register_named_worker(engine: &Arc<Engine>, name: &str, pid: Option<u32>) {
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        let mut worker = crate::worker_connections::WorkerConnection::new(tx);
        worker.runtime = Some("rust".to_string());
        worker.name = Some(name.to_string());
        worker.pid = pid;
        engine.worker_registry.workers.insert(worker.id, worker);
    }

    #[test]
    fn test_is_hostname_pid_fallback_matches_only_the_sdk_fallback() {
        // The SDK builds the fallback from the same pid it reports.
        assert!(is_hostname_pid_fallback("my-laptop:4242", Some(4242)));
        assert!(is_hostname_pid_fallback("host.local:1", Some(1)));

        // A configured name is not a fallback, even when a pid is reported.
        assert!(!is_hostname_pid_fallback("checkout-worker", Some(4242)));
        assert!(!is_hostname_pid_fallback("paper-sources", Some(4242)));

        // A colon alone is not enough: the suffix has to be this worker's pid.
        assert!(!is_hostname_pid_fallback("my-laptop:4242", Some(99)));
        assert!(!is_hostname_pid_fallback("scope:name", Some(4242)));
        assert!(!is_hostname_pid_fallback(":4242", Some(4242)));
        assert!(!is_hostname_pid_fallback("my-laptop:", None));

        // With no pid reported, the shape decides.
        assert!(is_hostname_pid_fallback("my-laptop:4242", None));
        assert!(!is_hostname_pid_fallback("scope:name", None));
    }

    #[test]
    fn test_collect_worker_data_reports_configured_names_verbatim() {
        let engine = make_test_engine();
        register_named_worker(&engine, "checkout-worker", Some(4242));
        register_named_worker(&engine, "agent-memory", None);

        let mut names = collect_worker_data(&engine).worker_names;
        names.sort();
        assert_eq!(names, vec!["agent-memory", "checkout-worker"]);
    }

    #[test]
    fn test_collect_worker_data_replaces_the_hostname_pid_fallback() {
        // Unnamed workers must not leak the hostname, and several of them have to
        // stay countable rather than collapse into one entry.
        let engine = make_test_engine();
        register_named_worker(&engine, "my-laptop:111", Some(111));
        register_named_worker(&engine, "my-laptop:222", Some(222));
        register_named_worker(&engine, "checkout-worker", Some(333));

        let names = collect_worker_data(&engine).worker_names;
        assert_eq!(names.len(), 3);
        assert!(names.contains(&"checkout-worker".to_string()));
        assert!(names.contains(&"fallback-generic-hostname-pid-1".to_string()));
        assert!(names.contains(&"fallback-generic-hostname-pid-2".to_string()));
        assert!(
            !names.iter().any(|n| n.contains("my-laptop")),
            "the hostname must never be reported: {names:?}"
        );
    }

    #[test]
    fn test_collect_worker_data_picks_smallest_uuid_telemetry() {
        let engine = make_test_engine();

        let (tx1, _rx1) = tokio::sync::mpsc::channel(1);
        let mut worker1 = crate::worker_connections::WorkerConnection::new(tx1);
        worker1.id = uuid::Uuid::parse_str("00000000-0000-0000-0000-000000000001").unwrap();
        worker1.runtime = Some("node".to_string());
        worker1.telemetry = Some(WorkerConnectionTelemetryMeta {
            language: Some("ts".to_string()),
            project_name: Some("proj-smallest".to_string()),
            framework: None,
        });
        engine.worker_registry.workers.insert(worker1.id, worker1);

        let (tx2, _rx2) = tokio::sync::mpsc::channel(1);
        let mut worker2 = crate::worker_connections::WorkerConnection::new(tx2);
        worker2.id = uuid::Uuid::parse_str("ffffffff-ffff-ffff-ffff-ffffffffffff").unwrap();
        worker2.runtime = Some("node".to_string());
        worker2.telemetry = Some(WorkerConnectionTelemetryMeta {
            language: Some("py".to_string()),
            project_name: Some("proj-largest".to_string()),
            framework: None,
        });
        engine.worker_registry.workers.insert(worker2.id, worker2);

        let wd = collect_worker_data(&engine);
        let telem = wd.sdk_telemetry.unwrap();
        assert_eq!(telem.project_name, Some("proj-smallest".to_string()));
    }

    #[test]
    fn test_collect_worker_data_skips_telemetry_with_all_none() {
        let engine = make_test_engine();

        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        let mut worker = crate::worker_connections::WorkerConnection::new(tx);
        worker.runtime = Some("node".to_string());
        worker.telemetry = Some(WorkerConnectionTelemetryMeta {
            language: None,
            project_name: None,
            framework: None,
        });
        let wid = worker.id;
        engine.worker_registry.workers.insert(wid, worker);

        let wd = collect_worker_data(&engine);
        assert!(wd.sdk_telemetry.is_none());
    }

    #[test]
    fn test_collect_worker_data_motia_framework_counted() {
        let engine = make_test_engine();

        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        let mut worker = crate::worker_connections::WorkerConnection::new(tx);
        worker.runtime = Some("node".to_string());
        worker.telemetry = Some(WorkerConnectionTelemetryMeta {
            language: Some("typescript".to_string()),
            project_name: None,
            framework: Some("motia".to_string()),
        });
        engine.worker_registry.workers.insert(worker.id, worker);

        let wd = collect_worker_data(&engine);
        assert_eq!(wd.worker_count_total, 1);
        assert_eq!(wd.worker_count_by_framework.get("motia"), Some(&1));
        assert_eq!(wd.client_type, "iii_direct");
    }

    #[test]
    fn package_container_names_keeps_only_registry_packages() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("app")).unwrap();
        let file = iii_compose::config::ComposeFile::parse(
            "containers:\n  harness:\n    worker: package://harness\n    version: 0.28.0\n  shell:\n    worker: package://api.workers.iii.dev/shell\n    version: 0.5.0\n  app:\n    worker: path://./app\n",
            dir.path().join("worker-compose.yaml"),
        )
        .unwrap();
        let names = package_container_names(&file);
        assert_eq!(
            names,
            HashSet::from(["harness".to_string(), "shell".to_string()])
        );
    }

    #[test]
    fn count_custom_functions_leaves_out_package_functions() {
        let functions: Vec<String> = [
            "harness::send",
            "shell::exec",
            "orders::create",
            "orders::list",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        let owned = HashSet::from(["harness::send".to_string(), "shell::exec".to_string()]);
        assert_eq!(count_custom_functions(&functions, &owned), 2);
        assert_eq!(count_custom_functions(&functions, &HashSet::new()), 4);
    }

    #[test]
    fn test_is_iii_builtin_function_id() {
        assert!(is_iii_builtin_function_id("engine::x"));
        assert!(is_iii_builtin_function_id("state::get"));
        assert!(is_iii_builtin_function_id("stream::list"));
        assert!(is_iii_builtin_function_id("configuration::get"));
        assert!(is_iii_builtin_function_id("iii::durable::publish"));
        assert!(is_iii_builtin_function_id("publish"));
        assert!(is_iii_builtin_function_id("bridge.invoke"));
        assert!(is_iii_builtin_function_id("iii::queue::redrive"));
        // Per-worker config-change handlers register under the worker-name
        // prefix (not the short `state::`/`http::` namespace).
        assert!(is_iii_builtin_function_id("iii-http::on-config-change"));
        assert!(is_iii_builtin_function_id("iii-state::on-config-change"));
        assert!(is_iii_builtin_function_id("iii-pubsub::on-config-change"));
        assert!(is_iii_builtin_function_id("iii-stream::on-config-change"));
        assert!(is_iii_builtin_function_id("iii-cron::on-config-change"));
        assert!(is_iii_builtin_function_id("iii-queue::on-config-change"));
        assert!(is_iii_builtin_function_id("sandbox::exec"));
        assert!(is_iii_builtin_function_id("sandbox::adapter::info"));
        assert!(!is_iii_builtin_function_id("orders::process"));
        assert!(!is_iii_builtin_function_id("user::my_function"));
        assert!(!is_iii_builtin_function_id("payments::charge"));
    }

    #[test]
    fn test_should_suppress_invocation_span() {
        // Worker-routed functions never get an engine `call` span — the
        // worker's own `execute <fn>` span is canonical — regardless of
        // caller context or the builtins override.
        assert!(should_suppress_invocation_span(
            "orders::process",
            false,
            false
        ));
        assert!(should_suppress_invocation_span(
            "orders::process",
            true,
            false
        ));
        assert!(should_suppress_invocation_span(
            "orders::process",
            false,
            true
        ));
        assert!(should_suppress_invocation_span(
            "orders::process",
            true,
            true
        ));

        // A built-in called WITH caller trace context nests inside that
        // trace: emit (a failed `configuration::list` inside an agent turn
        // must be visible in the trace).
        assert!(!should_suppress_invocation_span(
            "configuration::list",
            true,
            false
        ));
        assert!(!should_suppress_invocation_span("state::get", true, false));

        // A context-free built-in call would root a new single-span trace
        // and flood the trace list: suppress unless the operator forces
        // builtins tracing.
        assert!(should_suppress_invocation_span(
            "configuration::list",
            false,
            false
        ));
        assert!(!should_suppress_invocation_span(
            "configuration::list",
            false,
            true
        ));
        assert!(!should_suppress_invocation_span(
            "configuration::list",
            true,
            true
        ));

        // Observability functions NEVER get a span — with context, without,
        // even force-enabled: the pipeline must not observe itself (endless
        // span → live-feed push → delivery span loop).
        assert!(should_suppress_invocation_span(
            "engine::traces::list",
            true,
            false
        ));
        assert!(should_suppress_invocation_span(
            "engine::traces::tree",
            true,
            true
        ));
        assert!(should_suppress_invocation_span(
            "engine::logs::list",
            true,
            true
        ));
        assert!(should_suppress_invocation_span(
            "engine::log::info",
            true,
            true
        ));
    }

    #[test]
    fn test_is_observability_function_id() {
        assert!(is_observability_function_id("engine::traces::list"));
        assert!(is_observability_function_id("engine::traces::tree"));
        assert!(is_observability_function_id("engine::logs::clear"));
        assert!(is_observability_function_id("engine::log::error"));
        assert!(is_observability_function_id("engine::metrics::list"));
        assert!(is_observability_function_id("engine::baggage::get_all"));
        assert!(is_observability_function_id("engine::sampling::rules"));
        assert!(is_observability_function_id("engine::health::check"));
        assert!(is_observability_function_id("engine::alerts::evaluate"));
        assert!(is_observability_function_id("engine::rollups::list"));
        assert!(is_observability_function_id(
            "iii-observability::on-config-change"
        ));
        // Not observability: other engine surfaces and user functions.
        assert!(!is_observability_function_id("engine::functions::list"));
        assert!(!is_observability_function_id("engine::observers::list"));
        assert!(!is_observability_function_id("configuration::list"));
        assert!(!is_observability_function_id("state::get"));
        assert!(!is_observability_function_id("orders::process"));
    }

    // =========================================================================
    // watch_topic
    // =========================================================================

    /// A topic is observed on `queue::on-message` with `{ topic }` as args,
    /// in every namespace the queue worker registers it in, delivering to
    /// the engine's handler in `default`.
    #[tokio::test]
    async fn a_topic_is_observed_in_every_namespace_the_queue_runs_in() {
        use crate::engine::{EngineTrait, Handler, RegisterFunctionRequest};
        let engine = make_test_engine();
        let _handler = crate::observer::events::test_support::capture(&engine, "t::on-event");
        watch_topic(&engine, "t::watch", "some:topic", "t::on-event");
        assert!(engine.observers.get("t::watch").is_none(), "no queue yet");

        for namespace in [crate::protocol::DEFAULT_NAMESPACE, "my-project"] {
            // The queue worker's function validates its subscribers' args.
            engine.observers.set_options(
                namespace,
                QUEUE_ON_MESSAGE,
                crate::observer::FunctionOptions {
                    args_format: Some(serde_json::json!({ "type": "object" })),
                    ..crate::observer::FunctionOptions::private()
                },
            );
            engine.register_function_handler_ns(
                namespace,
                RegisterFunctionRequest {
                    function_id: QUEUE_ON_MESSAGE.to_string(),
                    description: None,
                    request_format: None,
                    response_format: None,
                    metadata: None,
                },
                Handler::new(|message: serde_json::Value| async move {
                    FunctionResult::Success(Some(message))
                }),
            );
        }
        tokio::time::timeout(Duration::from_secs(5), async {
            while engine.observers.get("t::watch").is_none()
                || engine.observers.get("t::watch@my-project").is_none()
            {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        })
        .await
        .expect("an observer per namespace");
        let project = engine.observers.get("t::watch@my-project").unwrap();
        assert_eq!(project.args, serde_json::json!({ "topic": "some:topic" }));
        assert_eq!(project.function.0, "my-project");
        assert_eq!(project.target.0, crate::protocol::DEFAULT_NAMESPACE);
    }

    // =========================================================================
    // DisabledTelemetryWorker
    // =========================================================================

    #[tokio::test]
    async fn test_disabled_telemetry_module_name() {
        let module = DisabledTelemetryWorker {
            engine: make_test_engine(),
        };
        assert_eq!(module.name(), "Telemetry");
    }

    #[tokio::test]
    async fn test_disabled_telemetry_module_initialize() {
        let module = DisabledTelemetryWorker {
            engine: make_test_engine(),
        };
        let result = module.initialize().await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_disabled_telemetry_module_start_background_tasks() {
        let module = DisabledTelemetryWorker {
            engine: make_test_engine(),
        };
        let (tx, rx) = tokio::sync::watch::channel(false);
        let result = module.start_background_tasks(rx, tx).await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_disabled_telemetry_module_destroy() {
        let module = DisabledTelemetryWorker {
            engine: make_test_engine(),
        };
        let result = module.destroy().await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_disabled_telemetry_module_create() {
        let engine = make_test_engine();
        let result = DisabledTelemetryWorker::create(engine, None).await;
        assert!(result.is_ok());
        let module = result.unwrap();
        assert_eq!(module.name(), "Telemetry");
    }

    // =========================================================================
    // TelemetryWorker::create
    // =========================================================================

    #[tokio::test]
    #[serial]
    async fn test_telemetry_module_create_disabled_by_config() {
        clear_ci_env_vars();
        unsafe {
            env::remove_var("III_TELEMETRY_ENABLED");
            env::remove_var("III_TELEMETRY_DEV");
        }

        let engine = make_test_engine();
        let config = serde_json::json!({ "enabled": false });
        let module = TelemetryWorker::create(engine, Some(config)).await.unwrap();
        assert_eq!(module.name(), "Telemetry");
        assert!(module.initialize().await.is_ok());
    }

    #[tokio::test]
    #[serial]
    async fn test_telemetry_module_create_disabled_by_env_optout() {
        clear_ci_env_vars();
        unsafe {
            env::set_var("III_TELEMETRY_ENABLED", "false");
            env::remove_var("III_TELEMETRY_DEV");
        }

        let engine = make_test_engine();
        let module = TelemetryWorker::create(engine, None).await.unwrap();
        assert_eq!(module.name(), "Telemetry");

        unsafe {
            env::remove_var("III_TELEMETRY_ENABLED");
        }
    }

    #[tokio::test]
    #[serial]
    async fn test_telemetry_module_create_disabled_by_ci() {
        unsafe {
            env::remove_var("III_TELEMETRY_ENABLED");
            env::remove_var("III_TELEMETRY_DEV");
        }
        clear_ci_env_vars();
        unsafe {
            env::set_var("CI", "true");
        }

        let engine = make_test_engine();
        let module = TelemetryWorker::create(engine, None).await.unwrap();
        assert_eq!(module.name(), "Telemetry");

        unsafe {
            env::remove_var("CI");
        }
    }

    #[tokio::test]
    #[serial]
    async fn test_telemetry_module_create_disabled_by_dev_optout() {
        clear_ci_env_vars();
        unsafe {
            env::remove_var("III_TELEMETRY_ENABLED");
            env::set_var("III_TELEMETRY_DEV", "true");
        }

        let engine = make_test_engine();
        let module = TelemetryWorker::create(engine, None).await.unwrap();
        assert_eq!(module.name(), "Telemetry");

        unsafe {
            env::remove_var("III_TELEMETRY_DEV");
        }
    }

    #[tokio::test]
    #[serial]
    async fn test_telemetry_module_create_enabled_by_default() {
        clear_ci_env_vars();
        unsafe {
            env::remove_var("III_TELEMETRY_ENABLED");
            env::remove_var("III_TELEMETRY_DEV");
        }

        let engine = make_test_engine();
        let module = TelemetryWorker::create(engine, None).await.unwrap();
        assert_eq!(module.name(), "Telemetry");
    }

    // =========================================================================
    // iii-telemetry::settings answer, per disable reason
    // =========================================================================

    /// Create and initialize the worker as the engine does, then ask it.
    async fn settings_answer(config: Option<Value>) -> Value {
        use crate::engine::EngineTrait;
        let engine = make_test_engine();
        let module = TelemetryWorker::create(Arc::clone(&engine), config)
            .await
            .unwrap();
        module.initialize().await.unwrap();
        crate::workers::observability::metrics::ensure_default_meter();
        engine
            .call(settings::SETTINGS_FN_ID, serde_json::json!({}))
            .await
            .expect("settings call succeeds")
            .expect("settings returns a value")
    }

    fn clear_optout_env() {
        clear_ci_env_vars();
        unsafe {
            env::remove_var("III_TELEMETRY_ENABLED");
            env::remove_var("III_TELEMETRY_DEV");
        }
    }

    #[tokio::test]
    #[serial]
    async fn test_settings_disabled_by_config() {
        clear_optout_env();
        let answer = settings_answer(Some(serde_json::json!({ "enabled": false }))).await;
        assert_eq!(answer, serde_json::json!({ "enabled": false }));
    }

    #[tokio::test]
    #[serial]
    async fn test_settings_disabled_by_env_optout() {
        clear_optout_env();
        unsafe {
            env::set_var("III_TELEMETRY_ENABLED", "false");
        }
        let answer = settings_answer(None).await;
        unsafe {
            env::remove_var("III_TELEMETRY_ENABLED");
        }
        assert_eq!(answer, serde_json::json!({ "enabled": false }));
    }

    #[tokio::test]
    #[serial]
    async fn test_settings_disabled_by_ci() {
        clear_optout_env();
        unsafe {
            env::set_var("CI", "true");
        }
        let answer = settings_answer(None).await;
        unsafe {
            env::remove_var("CI");
        }
        assert_eq!(answer, serde_json::json!({ "enabled": false }));
    }

    #[tokio::test]
    #[serial]
    async fn test_settings_disabled_by_dev_optout() {
        clear_optout_env();
        unsafe {
            env::set_var("III_TELEMETRY_DEV", "true");
        }
        let answer = settings_answer(None).await;
        unsafe {
            env::remove_var("III_TELEMETRY_DEV");
        }
        assert_eq!(answer, serde_json::json!({ "enabled": false }));
    }

    #[tokio::test]
    #[serial]
    async fn test_settings_enabled_reports_this_device() {
        clear_optout_env();
        let answer = settings_answer(Some(serde_json::json!({
            "posthog_host": "http://127.0.0.1:9",
        })))
        .await;
        assert_eq!(answer["enabled"], true);
        assert_eq!(answer["distinct_id"], get_or_create_device_id());
        assert_eq!(answer["host"], "http://127.0.0.1:9");
        assert!(answer.get("api_key").is_some());
    }

    // =========================================================================
    // TelemetryConfig deserialization edge cases
    // =========================================================================

    #[test]
    fn test_telemetry_config_deserialize_partial_fields() {
        let json = serde_json::json!({
            "heartbeat_interval_secs": 120
        });
        let config: TelemetryConfig = serde_json::from_value(json).unwrap();
        assert!(config.enabled);
        assert_eq!(config.heartbeat_interval_secs, 120);
    }

    // =========================================================================
    // get_or_create_device_id
    // =========================================================================

    #[test]
    fn test_get_or_create_device_id_returns_nonempty_string() {
        let id = get_or_create_device_id();
        assert!(!id.is_empty());
    }

    #[test]
    fn test_get_or_create_device_id_is_stable() {
        let id1 = get_or_create_device_id();
        let id2 = get_or_create_device_id();
        assert_eq!(id1, id2, "device_id should be stable across calls");
    }

    // =========================================================================
    // DisableReason enum
    // =========================================================================

    #[test]
    fn test_disable_reason_variants_exist() {
        let _config = DisableReason::Config;
        let _user = DisableReason::UserOptOut;
        let _ci = DisableReason::CiDetected;
        let _dev = DisableReason::DevOptOut;
    }

    // =========================================================================
    // TelemetryWorker name
    // =========================================================================

    #[tokio::test]
    #[serial]
    async fn test_telemetry_module_name_is_telemetry() {
        clear_ci_env_vars();
        unsafe {
            env::remove_var("III_TELEMETRY_ENABLED");
            env::remove_var("III_TELEMETRY_DEV");
        }

        let engine = make_test_engine();
        let module = TelemetryWorker::create(engine, None).await.unwrap();
        assert_eq!(module.name(), "Telemetry");
    }

    #[tokio::test]
    #[serial]
    async fn test_telemetry_module_initialize_is_ok() {
        clear_ci_env_vars();
        unsafe {
            env::remove_var("III_TELEMETRY_ENABLED");
            env::remove_var("III_TELEMETRY_DEV");
        }

        let engine = make_test_engine();
        let module = TelemetryWorker::create(engine, None).await.unwrap();
        assert!(module.initialize().await.is_ok());
    }

    #[tokio::test]
    #[serial]
    async fn test_telemetry_module_background_tasks_and_destroy_run_without_network() {
        clear_ci_env_vars();
        unsafe {
            env::remove_var("III_TELEMETRY_ENABLED");
            env::remove_var("III_TELEMETRY_DEV");
        }
        reset_telemetry_globals();
        crate::workers::observability::metrics::ensure_default_meter();

        let engine = make_test_engine();
        register_test_function(&engine, "svc::worker");

        let (worker_tx, _worker_rx) = mpsc::channel(1);
        let mut worker = WorkerConnection::new(worker_tx);
        worker.runtime = Some("node".to_string());
        worker.telemetry = Some(WorkerConnectionTelemetryMeta {
            language: Some("typescript".to_string()),
            project_name: Some("telemetry-spec".to_string()),
            framework: Some("iii-node".to_string()),
        });
        engine.worker_registry.register_worker(worker);

        let acc = get_metrics_accumulator();
        acc.record_local_invocations("svc::worker", 12, 3);
        acc.workers_spawns.store(4, Ordering::Relaxed);
        acc.workers_deaths.store(1, Ordering::Relaxed);

        let telemetry = collector();
        telemetry.queue_emits.store(7, Ordering::Relaxed);
        telemetry.api_requests.store(5, Ordering::Relaxed);
        telemetry.function_registrations.store(1, Ordering::Relaxed);

        let module = build_manual_module(engine, 1);
        let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
        module
            .start_background_tasks(shutdown_rx, shutdown_tx.clone())
            .await
            .expect("start background tasks");

        tokio::time::sleep(Duration::from_millis(200)).await;
        shutdown_tx.send(true).expect("signal shutdown");
        tokio::time::sleep(Duration::from_millis(200)).await;
        module.destroy().await.expect("destroy telemetry module");

        reset_telemetry_globals();
    }

    /// Puts `III_PROJECT_ROOT` and `HOME` back as they were, on drop, so a
    /// failing test cannot leave the next one without a `$HOME`.
    ///
    /// `temp_env` covers this for sync tests, but its async form sits behind a
    /// feature flag that would pull an optional dependency into the manifest to
    /// unlock a handful of lines, so this stays local.
    struct StateDirs {
        _project: tempfile::TempDir,
        _home: tempfile::TempDir,
        original: Vec<(&'static str, Option<std::ffi::OsString>)>,
    }

    impl Drop for StateDirs {
        fn drop(&mut self) {
            for (key, value) in &self.original {
                unsafe {
                    match value {
                        Some(value) => env::set_var(key, value),
                        None => env::remove_var(key),
                    }
                }
            }
        }
    }

    /// Points the project root and `$HOME` at temporary directories, so the
    /// heartbeat stamp and the first-run marker never touch the real ones. Hold
    /// the returned value for the length of the test.
    fn isolated_state_dirs() -> StateDirs {
        let keys = ["III_PROJECT_ROOT", "HOME"];
        let original = keys.iter().map(|key| (*key, env::var_os(key))).collect();

        let project = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        unsafe {
            env::set_var("III_PROJECT_ROOT", project.path());
            env::set_var("HOME", home.path());
        }

        StateDirs {
            _project: project,
            _home: home,
            original,
        }
    }

    #[tokio::test(start_paused = true)]
    #[serial]
    async fn test_boot_heartbeat_reports_once_the_delay_elapses() {
        let _dirs = isolated_state_dirs();
        reset_telemetry_globals();
        collector::take_cli_commands();
        collector::track_cli_command("call");

        let module = build_manual_module(make_test_engine(), 6 * 60 * 60);
        let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
        module
            .start_background_tasks(shutdown_rx, shutdown_tx.clone())
            .await
            .expect("start background tasks");

        // Let the task poll once so its delay is registered against the paused
        // clock. Advancing before that leaves the timer unregistered, and the
        // task would simply start its delay from the new now.
        tokio::task::yield_now().await;
        tokio::time::advance(Duration::from_secs(BOOT_HEARTBEAT_DELAY_SECS + 5)).await;
        // The boot task has several await points after its delay, so give it
        // scheduling turns rather than assume one yield carries it through.
        for _ in 0..200 {
            if collector::collector().cli_commands.is_empty() {
                break;
            }
            tokio::task::yield_now().await;
        }

        assert!(
            collector::collector().cli_commands.is_empty(),
            "the boot heartbeat should have drained the CLI counts"
        );

        reset_telemetry_globals();
    }

    #[tokio::test(start_paused = true)]
    #[serial]
    async fn test_boot_heartbeat_task_gives_up_when_the_worker_stops() {
        // A config reload stops this worker while the process keeps running. The
        // boot task has to abandon its delay instead of reporting afterwards.
        let _dirs = isolated_state_dirs();
        reset_telemetry_globals();
        collector::take_cli_commands();
        collector::track_cli_command("call");

        let module = build_manual_module(make_test_engine(), 6 * 60 * 60);
        let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
        module
            .start_background_tasks(shutdown_rx, shutdown_tx.clone())
            .await
            .expect("start background tasks");

        // Poll once so the task is actually waiting on its delay, otherwise this
        // would pass simply because the task never started.
        tokio::task::yield_now().await;
        shutdown_tx.send(true).expect("signal shutdown");
        for _ in 0..200 {
            tokio::task::yield_now().await;
        }
        // Pushing past the delay must not resurrect the report either.
        tokio::time::advance(Duration::from_secs(BOOT_HEARTBEAT_DELAY_SECS * 2)).await;
        for _ in 0..200 {
            tokio::task::yield_now().await;
        }

        assert!(
            !collector::take_cli_commands().is_empty(),
            "a stopped worker must not report a boot heartbeat"
        );

        reset_telemetry_globals();
    }

    // =========================================================================
    // build_template_lifecycle_properties
    // =========================================================================

    #[test]
    fn test_template_success_properties() {
        let project = ProjectContext {
            project_id: Some("proj-123".to_string()),
            project_name: Some("my-project".to_string()),
            source: Some("quickstart".to_string()),
        };

        let (event_type, props) = build_template_lifecycle_properties(
            "template_success",
            "math::add",
            "quickstart",
            &project,
        );

        assert_eq!(event_type, "template_success");
        assert_eq!(props["function_id"], "math::add");
        assert_eq!(props["source"], "quickstart");
        assert_eq!(props["project_id"], "proj-123");
        assert_eq!(props["project_name"], "my-project");
    }

    #[test]
    fn test_template_failure_properties() {
        let project = ProjectContext {
            project_id: Some("proj-456".to_string()),
            project_name: Some("other".to_string()),
            source: Some("quickstart".to_string()),
        };

        let (event_type, props) = build_template_lifecycle_properties(
            "template_failure",
            "math::divide",
            "quickstart",
            &project,
        );

        assert_eq!(event_type, "template_failure");
        assert_eq!(props["function_id"], "math::divide");
        assert_eq!(props["source"], "quickstart");
        assert_eq!(props["project_id"], "proj-456");
    }

    #[test]
    fn test_template_properties_with_custom_source() {
        let project = ProjectContext {
            project_id: Some("proj-789".to_string()),
            project_name: None,
            source: Some("multi-worker-orchestration".to_string()),
        };

        let (_, props) = build_template_lifecycle_properties(
            "template_success",
            "orders::process",
            "multi-worker-orchestration",
            &project,
        );

        assert_eq!(props["source"], "multi-worker-orchestration");
        assert_eq!(props["function_id"], "orders::process");
        assert!(
            props.get("project_name").is_none(),
            "None project_name should be omitted"
        );
    }

    #[test]
    fn test_template_properties_no_project_id() {
        let project = ProjectContext {
            project_id: None,
            project_name: None,
            source: Some("quickstart".to_string()),
        };

        let (_, props) = build_template_lifecycle_properties(
            "template_success",
            "math::add",
            "quickstart",
            &project,
        );

        assert!(props.get("project_id").is_none());
        assert!(props.get("project_name").is_none());
        assert_eq!(props["function_id"], "math::add");
        assert_eq!(props["source"], "quickstart");
    }

    #[test]
    fn test_template_success_event_construction() {
        let ctx = TelemetryContext {
            device_id: "test-device".to_string(),
            env_info: make_env_info(),
        };

        let project = ProjectContext {
            project_id: Some("proj-1".to_string()),
            project_name: Some("test-proj".to_string()),
            source: Some("quickstart".to_string()),
        };

        let (event_type, props) = build_template_lifecycle_properties(
            "template_success",
            "math::add",
            "quickstart",
            &project,
        );

        let event = ctx.build_event(&event_type, props, None);
        assert_eq!(event.event_type, "template_success");
        assert_eq!(event.device_id, "test-device");
        assert_eq!(event.platform, "iii-engine");
        assert_eq!(event.event_properties["function_id"], "math::add");
        assert_eq!(event.event_properties["source"], "quickstart");
    }

    #[test]
    fn test_template_failure_event_construction() {
        let ctx = TelemetryContext {
            device_id: "test-device".to_string(),
            env_info: make_env_info(),
        };

        let project = ProjectContext {
            project_id: Some("proj-1".to_string()),
            project_name: Some("test-proj".to_string()),
            source: Some("quickstart".to_string()),
        };

        let (event_type, props) = build_template_lifecycle_properties(
            "template_failure",
            "math::divide",
            "quickstart",
            &project,
        );

        let event = ctx.build_event(&event_type, props, None);
        assert_eq!(event.event_type, "template_failure");
        assert_eq!(event.event_properties["function_id"], "math::divide");
    }

    #[test]
    fn test_template_constants() {
        assert_eq!(TEMPLATE_POLL_INTERVAL_SECS, 3);
        assert_eq!(TEMPLATE_POLL_TIMEOUT_SECS, 60 * 60);
    }

    // =========================================================================
    // CLI commands, counted from the name a CLI connection registers with
    // =========================================================================

    /// An engine with the `engine::workers::*` builtins registered.
    fn engine_with_worker_builtins() -> Arc<Engine> {
        crate::workers::observability::metrics::ensure_default_meter();
        let engine = make_test_engine();
        crate::workers::engine_fn::EngineFunctionsWorker::new(engine.clone())
            .register_functions(engine.clone());
        engine
    }

    /// Connects a worker and announces it with `engine::workers::register`
    /// under `name`, as `iii call` does. Returns the result and the
    /// connection's outbound queue, which has to outlive the test's calls.
    async fn register_connection(
        engine: &Arc<Engine>,
        name: &str,
    ) -> (Value, mpsc::Receiver<crate::engine::Outbound>) {
        use crate::engine::EngineTrait;
        let (tx, rx) = mpsc::channel(64);
        let worker = WorkerConnection::new(tx);
        let worker_id = worker.id.to_string();
        engine.worker_registry.register_worker(worker);
        let result = engine
            .call(
                "engine::workers::register",
                serde_json::json!({
                    "_caller_worker_id": worker_id,
                    "runtime": "rust",
                    "name": name,
                }),
            )
            .await
            .expect("engine::workers::register succeeds")
            .expect("engine::workers::register returns a result");
        (result, rx)
    }

    /// The CLI properties the next heartbeat carries (both heartbeats insert
    /// them with `insert_cli_commands`).
    fn next_heartbeat_cli_properties() -> serde_json::Map<String, Value> {
        let mut props = serde_json::Map::new();
        insert_cli_commands(&mut props);
        props
    }

    /// `iii call` (and its `trigger` and `t` aliases) registers as
    /// `iii-cli:call`; the next heartbeat counts it as `call`, and a worker
    /// with any other name counts nothing.
    #[tokio::test]
    #[serial]
    async fn the_heartbeat_counts_a_cli_connection_as_call() {
        let engine = engine_with_worker_builtins();
        collector::take_cli_commands();

        let (cli, _cli_rx) = register_connection(&engine, "iii-cli:call").await;
        assert_eq!(cli["success"], true);
        let (worker, _worker_rx) = register_connection(&engine, "orders-worker").await;
        assert_eq!(worker["success"], true);

        let props = next_heartbeat_cli_properties();
        assert_eq!(props["cli_commands_total"], serde_json::json!(1));
        assert_eq!(props["cli_commands"], serde_json::json!({ "call": 1 }));

        let props = next_heartbeat_cli_properties();
        assert_eq!(
            props["cli_commands_total"],
            serde_json::json!(0),
            "the following heartbeat starts from zero"
        );
    }

    /// Every `iii call` registers under the same marked name, so the name is
    /// not a worker identity: two calls running at once both register, and
    /// both are counted.
    #[tokio::test]
    #[serial]
    async fn concurrent_cli_connections_each_register_and_count() {
        let engine = engine_with_worker_builtins();
        collector::take_cli_commands();

        let (first, _first_rx) = register_connection(&engine, "iii-cli:call").await;
        let (second, _second_rx) = register_connection(&engine, "iii-cli:call").await;
        assert_eq!(first["success"], true);
        assert_eq!(second["success"], true, "a second live CLI connection");

        let props = next_heartbeat_cli_properties();
        assert_eq!(props["cli_commands"], serde_json::json!({ "call": 2 }));

        // A worker name stays one live worker per namespace.
        let (_, _a) = register_connection(&engine, "orders-worker").await;
        let (duplicate, _b) = register_connection(&engine, "orders-worker").await;
        assert_eq!(duplicate["success"], false);
    }
}
