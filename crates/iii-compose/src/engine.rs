// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The daemon's own connection to the engine.
//!
//! The daemon is an ordinary worker: it connects with the SDK, registers in
//! `default` as `compose`, and exposes `compose::*` there — where a call
//! with no namespace flag lands. One connection serves every project it holds,
//! whatever namespaces those declare.
//!
//! It is also the daemon's window into the engine: readiness is "the child
//! showed up in `engine::workers::list` under `(namespace, container)`", and
//! configuration is fetched here before any child is spawned.

use std::time::Duration;

use iii_sdk::{IIIClient, InitOptions, protocol::CallRequest, register_worker};

use serde_json::{Value, json};

use crate::{
    error::{ComposeError, Result},
    lifecycle::Child,
};

/// How often readiness is re-checked. Short enough that a fast worker is not
/// held back, long enough not to hammer the engine for a minute.
const READINESS_POLL_INTERVAL: Duration = Duration::from_millis(200);

/// Where a worker lands when it does not know about namespaces, and where the
/// engine serves its own functions.
///
/// The daemon lives in its own namespace, and the SDK sends a worker's calls
/// there unless told otherwise. `configuration::*` and `engine::*` are compiled
/// into the engine and exist only here, so every call the daemon makes to one
/// names this namespace. Unqualified, they would look for the engine's
/// functions in the daemon's own and find nothing.
const DEFAULT_NAMESPACE: &str = "default";

/// Budget for a single introspection or configuration call.
const CALL_TIMEOUT_MS: u64 = 10_000;

pub struct EngineClient {
    client: IIIClient,
    /// Namespace this daemon registered in — the same one `compose::*` lands
    /// in. Children live in the *project* namespace, which is separate.
    namespace: String,
    /// The managed engine has exited: no call over this bus can be answered.
    exited: std::sync::atomic::AtomicBool,
    /// iii fx: the seal control of the engine this daemon manages; unset for any other engine.
    seal_control: std::sync::OnceLock<crate::managed_engine::SealControl>,
}

/// The last few lines a container printed, for an error that would otherwise
/// carry only an exit code.
///
/// Bounded on both axes — a handful of lines, and each one cut — because this
/// travels inside an error message that a caller will see on one terminal
/// line. The whole log stays on disk; `compose::status` says where.
pub(crate) fn log_tail(log_dir: &std::path::Path, container: &str) -> Option<String> {
    const LINES: usize = 5;
    const WIDTH: usize = 200;

    let text = std::fs::read_to_string(log_dir.join(format!("{container}.log"))).ok()?;
    // What the container said: the file's header and each record's stream tag are the log's.
    let tail: Vec<&str> = text
        .lines()
        .filter_map(crate::logs::message_of)
        .filter(|line| !line.trim().is_empty())
        .rev()
        .take(LINES)
        .collect();
    if tail.is_empty() {
        return None;
    }
    Some(
        tail.into_iter()
            .rev()
            .map(|line| {
                let trimmed: String = line.chars().take(WIDTH).collect();
                format!("  {trimmed}")
            })
            .collect::<Vec<_>>()
            .join("\n"),
    )
}

/// Whether a call failure is the configuration worker reporting an
/// unregistered id, as opposed to anything that went wrong reaching it.
///
/// The distinction is the whole of fetch-or-fail: one means "nothing stored
/// yet", the other means "we do not know what is stored", and only the second
/// is a reason to refuse to start.
fn is_not_found(error: &iii_sdk::Error) -> bool {
    matches!(error, iii_sdk::Error::Remote { code, .. } if code == "NOT_FOUND")
}

/// What the engine showed for one container before compose started it.
///
/// Readiness reports differences, so it needs a "before" that predates the
/// child. See [`EngineClient::readiness_baseline`].
#[derive(Debug, Clone, Default)]
pub struct ReadinessBaseline {
    /// Workers already in the project namespace.
    present: Vec<String>,
    /// `(function id, namespace)` already owned by this container name.
    functions: Vec<(String, String)>,
    /// A worker of this name was already in `default`, so one showing up there
    /// is not evidence that ours ignored `III_NAMESPACE`.
    stray: bool,
}

impl EngineClient {
    /// A client that never starts a connection thread, for isolated unit tests.
    #[cfg(test)]
    pub(crate) fn disconnected() -> Self {
        Self {
            client: IIIClient::new("ws://127.0.0.1:1/ws"),
            namespace: "status-test".to_string(),
            exited: Default::default(),
            seal_control: Default::default(),
        }
    }

    /// Connects as `daemon_id` in `namespace`, the same one its containers
    /// register in.
    ///
    /// A second daemon on the same pair collides on `(namespace, worker_name)`
    /// and the engine rejects it fatally — see [`EngineClient::fatal_error`].
    /// Two copies of one project are a duplicate, not two projects.
    pub fn connect(address: &str, daemon_id: &str, namespace: &str) -> Self {
        let mut metadata = iii_sdk::iii::WorkerMetadata {
            name: daemon_id.to_string(),
            description: Some("compose daemon".to_string()),
            ..Default::default()
        };
        metadata.namespace = Some(namespace.to_string());

        let client = register_worker(
            address,
            InitOptions {
                metadata: Some(metadata),
                namespace: Some(namespace.to_string()),
                ..Default::default()
            },
        );

        Self {
            client,
            namespace: namespace.to_string(),
            exited: Default::default(),
            seal_control: Default::default(),
        }
    }

    /// iii fx: the seal control of the managed engine, set once before any project starts.
    pub(crate) fn set_seal_control(&self, control: crate::managed_engine::SealControl) {
        let _ = self.seal_control.set(control);
    }

    /// iii fx: `None` when Compose does not manage the engine: no sealed start there.
    pub(crate) fn seal_control(&self) -> Option<&crate::managed_engine::SealControl> {
        self.seal_control.get()
    }

    pub fn client(&self) -> &IIIClient {
        &self.client
    }

    /// Records that the managed engine exited, so teardown stops asking it.
    pub fn mark_exited(&self) {
        self.exited.store(true, std::sync::atomic::Ordering::SeqCst);
    }

    pub fn has_exited(&self) -> bool {
        self.exited.load(std::sync::atomic::Ordering::SeqCst)
    }

    pub fn namespace(&self) -> &str {
        &self.namespace
    }

    /// Whether the socket is up right now.
    ///
    /// The SDK reconnects on its own and replays the daemon's registrations,
    /// but says nothing about the children — so the daemon polls this to notice
    /// the connection coming back and re-check the project against the engine.
    pub fn is_connected(&self) -> bool {
        matches!(
            self.client.get_connection_state(),
            iii_sdk::runtime::IIIConnectionState::Connected
        )
    }

    /// The registration rejection that stopped this daemon, if any. Populated
    /// when another daemon already holds this `--id`.
    pub fn fatal_error(&self) -> Option<iii_sdk::Error> {
        self.client.fatal_error()
    }

    /// Fetches a configuration entry from the configuration worker.
    ///
    /// Fetch-or-fail, with one deliberate exception. A configuration worker
    /// that errors or cannot be reached fails the container: starting it on
    /// defaults it did not ask for is a silent downgrade, and an http worker on
    /// the wrong port is worse than no http worker.
    ///
    /// An entry that simply *does not exist yet* is not that. The worker is
    /// what registers its own id, with its own schema, on the boot compose
    /// would be refusing — so treating a first boot as a fetch failure
    /// deadlocks every project that names a configuration before it has ever
    /// run. Absent resolves to `None`: the layer contributes nothing, and what
    /// the compose file declares still reaches the child.
    pub async fn fetch_config(&self, name: &str) -> Result<Option<serde_yaml::Value>> {
        let response = match self
            .client
            .call(
                CallRequest {
                    function_id: "configuration::get".to_string(),
                    // Use the current configuration, preserving raw env placeholders.
                    payload: json!({ "id": name, "raw": true }),
                    action: None,
                    timeout_ms: Some(CALL_TIMEOUT_MS),
                }
                .namespace(DEFAULT_NAMESPACE),
            )
            .await
        {
            Ok(response) => response,
            Err(source) if is_not_found(&source) => return Ok(None),
            Err(source) => {
                return Err(ComposeError::ConfigFetchFailed {
                    name: name.to_string(),
                    message: source.to_string(),
                });
            }
        };

        let value = response.get("value").cloned().unwrap_or(response);
        // Absence is NOT_FOUND; explicit null is a stored value, including
        // during migration. Never replace it with package defaults implicitly.
        serde_yaml::to_value(value)
            .map(Some)
            .map_err(|err| ComposeError::ConfigFetchFailed {
                name: name.to_string(),
                message: err.to_string(),
            })
    }

    /// Update active configuration before spawn without touching persistent storage.
    ///
    /// `sealed_override`: for a sealed start, its `config_override` or null. The engine merges it
    /// again over a stored value that changes during the run (iii fx). An engine that does not
    /// know the field ignores it.
    pub async fn set_config(
        &self,
        name: &str,
        value: serde_yaml::Value,
        sealed_override: Option<serde_yaml::Value>,
    ) -> Result<()> {
        let json = |value| {
            serde_json::to_value(value).map_err(|err| ComposeError::ConfigFetchFailed {
                name: name.into(),
                message: err.to_string(),
            })
        };
        let mut payload = json!({"id": name, "value": json(value)?, "flush": false});
        if let (Some(config_override), Some(control)) = (sealed_override, self.seal_control()) {
            payload["sealed_start"] = json!({
                "control_token": control.secret(),
                "config_override": json(config_override)?,
            });
        }
        self.client
            .call(
                CallRequest {
                    function_id: "configuration::set".into(),
                    payload,
                    action: None,
                    timeout_ms: Some(CALL_TIMEOUT_MS),
                }
                .namespace(DEFAULT_NAMESPACE),
            )
            .await
            .map_err(|err| ComposeError::ConfigFetchFailed {
                name: name.into(),
                message: format!("runtime configuration injection failed: {err}"),
            })?;
        Ok(())
    }

    /// Ask the configuration authority to migrate the exact previous default.
    /// Returns true only when both source and destination are missing.
    /// A missing function is an upgrade error, never permission to reset defaults.
    pub async fn migrate_config(&self, from_id: &str, to_id: &str) -> Result<bool> {
        let capabilities = self.client.call(CallRequest {
            function_id: "configuration::migration-capabilities".into(),
            payload: json!({}),
            action: None,
            timeout_ms: Some(CALL_TIMEOUT_MS),
        }.namespace(DEFAULT_NAMESPACE)).await.map_err(|source| ComposeError::ConfigMigrationFailed {
            from_id: from_id.into(), to_id: to_id.into(),
            message: format!("upgrade the configuration authority: migration capabilities unavailable: {source}"),
        })?;
        if capabilities
            .get("source_priority_archive_revision")
            .and_then(Value::as_u64)
            != Some(1)
        {
            return Err(ComposeError::ConfigMigrationFailed {
                from_id: from_id.into(), to_id: to_id.into(),
                message: "upgrade the configuration authority: source-priority archival contract is unknown".into(),
            });
        }
        let response = self
            .client
            .call(
                CallRequest {
                    function_id: "configuration::migrate".to_string(),
                    payload: json!({ "from_id": from_id, "to_id": to_id }),
                    action: None,
                    timeout_ms: Some(CALL_TIMEOUT_MS),
                }
                .namespace(DEFAULT_NAMESPACE),
            )
            .await
            .map_err(|source| ComposeError::ConfigMigrationFailed {
                from_id: from_id.to_string(),
                to_id: to_id.to_string(),
                message: source.to_string(),
            })?;
        if !matches!(
            response.get("action").and_then(Value::as_str),
            Some("migrated" | "preserved" | "missing")
        ) {
            return Err(ComposeError::ConfigMigrationFailed {
                from_id: from_id.to_string(),
                to_id: to_id.to_string(),
                message: "invalid migration response".into(),
            });
        }
        Ok(response.get("action").and_then(Value::as_str) == Some("missing"))
    }

    /// What the engine already showed for this container, captured *before*
    /// compose starts anything for it.
    ///
    /// Every question readiness asks is a difference: did this worker, this
    /// function, this stray registration appear *because of the child we
    /// started? A snapshot taken once the child is already running answers
    /// that with the child's own registration, so the caller takes this before
    /// the spawn — before the package install, even, since a download is
    /// seconds during which anything may arrive.
    pub async fn readiness_baseline(
        &self,
        namespace: &str,
        container: &str,
    ) -> Result<ReadinessBaseline> {
        Ok(ReadinessBaseline {
            // Anything that appears while the child is starting and is not this
            // container is a candidate for having named itself — the registry
            // `state` worker does exactly that, and under a container called
            // `store` it would otherwise be a bare timeout over a healthy
            // process.
            present: self.workers_in(namespace).await.unwrap_or_default(),
            // Two projects may each declare a container called `api`, and the
            // engine reports both under that one name — so only an entry that
            // appears while this child is starting can be attributed to it.
            functions: self.functions_of(container).await.unwrap_or_default(),
            // A worker of this name already in `default` is not ours: an
            // unrelated one was there before we spawned, and blaming the child
            // for it would turn a healthy neighbour into our failure.
            stray: namespace != DEFAULT_NAMESPACE
                && self
                    .registered_namespaces(container)
                    .await?
                    .contains(&DEFAULT_NAMESPACE.to_string()),
        })
    }

    /// Waits until `container` is registered in `namespace`, or the budget runs
    /// out.
    ///
    /// A child that exits while we wait short-circuits: reporting a readiness
    /// timeout for a process that is already gone sends the operator looking in
    /// the wrong place.
    ///
    /// iii fx: `tiers` are the names of its `fx.tiers`. With some, it is ready only once the
    /// engine holds tiers for it; one that registered without them is
    /// [`ComposeError::FxTiersNotApplied`].
    #[allow(clippy::too_many_arguments)]
    pub async fn wait_until_ready(
        &self,
        namespace: &str,
        container: &str,
        child: &Child,
        timeout: Duration,
        baseline: &ReadinessBaseline,
        log_dir: &std::path::Path,
        tiers: &[String],
    ) -> Result<()> {
        match tokio::time::timeout(
            timeout,
            self.wait_until_ready_inner(
                namespace, container, child, timeout, baseline, log_dir, tiers,
            ),
        )
        .await
        {
            Ok(result) => result,
            Err(_) => Err(ComposeError::ReadinessTimeout {
                container: container.to_string(),
                seconds: timeout.as_secs(),
            }),
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn wait_until_ready_inner(
        &self,
        namespace: &str,
        container: &str,
        child: &Child,
        timeout: Duration,
        baseline: &ReadinessBaseline,
        log_dir: &std::path::Path,
        tiers: &[String],
    ) -> Result<()> {
        let deadline = tokio::time::Instant::now() + timeout;
        let ReadinessBaseline {
            present: present_before,
            functions: functions_before,
            stray: stray_before,
        } = baseline;
        let stray_before = *stray_before;

        loop {
            if let crate::process::Outcome::Exited(status) = child.poll() {
                return Err(ComposeError::ChildExitedBeforeReady {
                    container: container.to_string(),
                    code: status.code().unwrap_or(-1),
                    tail: log_tail(log_dir, container),
                });
            }

            let namespaces = self.registered_namespaces(container).await?;
            let here = namespaces.iter().any(|found| found == namespace);

            if here {
                // iii fx: the SDK sends the `III_FX` tiers in the same registration that names
                // the worker, and the engine records them before the name, so a worker listed
                // here without them never had them: its SDK predates iii fx. Asked first, as
                // the worker runs without them until Compose stops it. No answer is a worker
                // gone since the list, as on a reconnect: the next poll asks again.
                let tiers_held = if tiers.is_empty() {
                    Some(true)
                } else {
                    self.holds_tiers(namespace, container).await?
                };
                if tiers_held == Some(false) {
                    return Err(ComposeError::FxTiersNotApplied {
                        container: container.to_string(),
                        tiers: tiers.to_vec(),
                    });
                }
                // The worker is where it should be. Its functions are a
                // separate fact: they travel as their own messages, and the
                // engine can only file them once it knows the connection's
                // namespace — which arrives inside `engine::workers::register`,
                // a call whose latency is unbounded. Under load that call is
                // processed after the engine gives up waiting, and the queued
                // registrations are filed in `default` while the worker itself
                // still lands here. Checking only the worker would call that
                // ready, and the first invocation would find nothing.
                if let Some((function, found_in)) = self
                    .misplaced_function(container, namespace, functions_before, &namespaces)
                    .await?
                {
                    return Err(ComposeError::FunctionsInWrongNamespace {
                        container: container.to_string(),
                        function,
                        found_in,
                        expected: namespace.to_string(),
                    });
                }
                if tiers_held.is_some() {
                    return Ok(());
                }
            }

            // A worker built against an SDK older than namespace routing never
            // reads III_NAMESPACE: it connects, registers in `default`, and is
            // perfectly healthy — just not where this project can see it. Once it
            // shows up there, waiting out the timeout only delays a verdict we
            // already have; it will never register where we are watching.
            if !here && !stray_before && namespaces.iter().any(|found| found == DEFAULT_NAMESPACE) {
                return Err(ComposeError::WorkerIgnoredNamespace {
                    container: container.to_string(),
                    found_in: DEFAULT_NAMESPACE.to_string(),
                    expected: namespace.to_string(),
                });
            }

            if tokio::time::Instant::now() >= deadline {
                // A worker that arrived under a different name is alive and in
                // the right namespace — only unreachable through the name the
                // project uses. Saying which name it took is the difference
                // between a fix and a hunt.
                if let Some(name) = self
                    .workers_in(namespace)
                    .await
                    .unwrap_or_default()
                    .into_iter()
                    .find(|name| name != container && !present_before.contains(name))
                {
                    return Err(ComposeError::WorkerNameMismatch {
                        container: container.to_string(),
                        registered_as: name,
                        namespace: namespace.to_string(),
                    });
                }

                return Err(ComposeError::ReadinessTimeout {
                    container: container.to_string(),
                    seconds: timeout.as_secs(),
                });
            }

            tokio::time::sleep(READINESS_POLL_INTERVAL).await;
        }
    }

    /// Whether a worker named `container` is connected in `namespace`.
    ///
    /// The pair is matched, never the name alone: that would accept another
    /// project's worker of the same name.
    pub async fn is_registered(&self, namespace: &str, container: &str) -> Result<bool> {
        Ok(self
            .registered_namespaces(container)
            .await?
            .iter()
            .any(|found| found == namespace))
    }

    /// iii fx: whether the engine holds tiers for the worker named `container` in `namespace`:
    /// the `fx` its SDK sent when it registered, or the one of its sealed run. `None`: no such
    /// worker now.
    async fn holds_tiers(&self, namespace: &str, container: &str) -> Result<Option<bool>> {
        let response = match self
            .client
            .call(
                CallRequest {
                    function_id: "engine::workers::info".to_string(),
                    payload: json!({ "name": container, "namespace": namespace }),
                    action: None,
                    timeout_ms: Some(CALL_TIMEOUT_MS),
                }
                .namespace(DEFAULT_NAMESPACE),
            )
            .await
        {
            Ok(response) => response,
            Err(source) if is_not_found(&source) => return Ok(None),
            Err(source) => {
                return Err(ComposeError::EngineCallFailed {
                    function: "engine::workers::info".to_string(),
                    message: source.to_string(),
                });
            }
        };
        Ok(Some(has_tiers(&response)))
    }

    /// Every worker name currently connected in `namespace`.
    pub async fn workers_in(&self, namespace: &str) -> Result<Vec<String>> {
        Ok(self
            .list_workers()
            .await?
            .into_iter()
            .filter(|(_, worker_namespace)| worker_namespace == namespace)
            .map(|(name, _)| name)
            .collect())
    }

    /// Every namespace where a worker named `container` is connected.
    ///
    /// `engine::workers::list` has no namespace filter, so the grouping happens
    /// here. One call answers both questions readiness asks — is it here yet,
    /// and did it land somewhere else — so polling costs no more than before.
    async fn registered_namespaces(&self, container: &str) -> Result<Vec<String>> {
        Ok(self
            .list_workers()
            .await?
            .into_iter()
            .filter(|(name, _)| name == container)
            .map(|(_, namespace)| namespace)
            .collect())
    }

    /// The ids of `functions` that worker `container` has not registered in `namespace`.
    pub(crate) async fn unregistered(
        &self,
        namespace: &str,
        container: &str,
        functions: &[String],
    ) -> Result<Vec<String>> {
        let registered = self.functions_of(container).await?;
        Ok(functions
            .iter()
            .filter(|id| {
                !registered
                    .iter()
                    .any(|(found, found_in)| found == *id && found_in == namespace)
            })
            .cloned()
            .collect())
    }

    /// A function owned by `container` that is registered somewhere other than
    /// `namespace`, if there is one.
    ///
    /// A worker with no functions at all answers `None`: exporting nothing is
    /// legitimate for a worker that only calls and observes functions.
    async fn misplaced_function(
        &self,
        container: &str,
        namespace: &str,
        before: &[(String, String)],
        occupied: &[String],
    ) -> Result<Option<(String, String)>> {
        let functions = self.functions_of(container).await?;
        Ok(first_misplaced(&functions, namespace, before, occupied))
    }

    /// Every `(function id, namespace)` owned by `worker_name`.
    async fn functions_of(&self, worker_name: &str) -> Result<Vec<(String, String)>> {
        let response = self
            .client
            .call(
                CallRequest {
                    function_id: "engine::functions::list".to_string(),
                    payload: json!({ "include_internal": true }),
                    action: None,
                    timeout_ms: Some(CALL_TIMEOUT_MS),
                }
                .namespace(DEFAULT_NAMESPACE),
            )
            .await
            .map_err(|source| ComposeError::EngineCallFailed {
                function: "engine::functions::list".to_string(),
                message: source.to_string(),
            })?;

        let Some(functions) = response.get("functions").and_then(|f| f.as_array()) else {
            return Ok(Vec::new());
        };

        Ok(functions
            .iter()
            .filter(|function| {
                function.get("worker_name").and_then(|n| n.as_str()) == Some(worker_name)
            })
            .filter_map(|function| {
                let id = function.get("function_id").and_then(|i| i.as_str())?;
                let namespace = function
                    .get("namespace")
                    .and_then(|n| n.as_str())
                    .unwrap_or(DEFAULT_NAMESPACE);
                Some((id.to_string(), namespace.to_string()))
            })
            .collect())
    }

    /// Every `(worker name, namespace)` the engine currently holds.
    async fn list_workers(&self) -> Result<Vec<(String, String)>> {
        let response = self
            .client
            .call(
                CallRequest {
                    function_id: "engine::workers::list".to_string(),
                    payload: json!({}),
                    action: None,
                    timeout_ms: Some(CALL_TIMEOUT_MS),
                }
                .namespace(DEFAULT_NAMESPACE),
            )
            .await
            .map_err(|source| ComposeError::EngineCallFailed {
                function: "engine::workers::list".to_string(),
                message: source.to_string(),
            })?;

        let Some(workers) = response.get("workers").and_then(|w| w.as_array()) else {
            return Ok(Vec::new());
        };

        Ok(workers
            .iter()
            .filter_map(|worker| {
                let name = worker.get("name").and_then(|n| n.as_str())?;
                let namespace = worker
                    .get("namespace")
                    .and_then(|n| n.as_str())
                    .unwrap_or(DEFAULT_NAMESPACE);
                Some((name.to_string(), namespace.to_string()))
            })
            .collect())
    }

    pub async fn shutdown(&self) {
        self.client.shutdown_async().await;
    }
}

/// iii fx: whether an `engine::workers::info` answer shows a nonempty `fx.tiers`.
fn has_tiers(info: &Value) -> bool {
    info.pointer("/worker/fx/tiers")
        .and_then(Value::as_array)
        .is_some_and(|tiers| !tiers.is_empty())
}

/// First function that appeared outside `expected` while this container was
/// starting.
///
/// `before` is what the engine already held under this worker name. Without it
/// the rule would accuse another project: two compose projects may each run a
/// container called `api`, and the engine lists both under that name. Only a
/// newcomer can belong to the child we just spawned.
///
/// Kept separate from the engine call so the decision is testable without one:
/// it is the rule that matters, not the transport.
fn first_misplaced(
    functions: &[(String, String)],
    expected: &str,
    before: &[(String, String)],
    occupied: &[String],
) -> Option<(String, String)> {
    functions
        .iter()
        .find(|entry| {
            let namespace = &entry.1;
            namespace != expected
                // A namespace holding a live worker of this name owns what is
                // filed under it. Two projects each running `state` list their
                // functions under one name, and the neighbour's arrive whenever
                // it happens to register them — including in the window between
                // our snapshot and our spawn. Without this, its timing becomes
                // our failure.
                && !occupied.iter().any(|held| held == namespace)
                && !before.contains(entry)
        })
        .cloned()
}

#[cfg(test)]
mod tests {
    use super::first_misplaced;

    /// A worker that died on its first run left a log of a header and a few records: the tail
    /// quoted in its error is what it said, not the log's own lines.
    #[test]
    fn a_log_tail_quotes_the_messages_without_the_header_or_the_stream_tags() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("api.log"),
            "# iii-compose-worker-log-v1 56fdf68a-8871-46e8-87a4-0bf936788a29\n\
             stdout\tapi: loading settings\n\
             stderr\tapi: DATABASE_URL is not set\n",
        )
        .unwrap();
        assert_eq!(
            super::log_tail(dir.path(), "api").as_deref(),
            Some("  api: loading settings\n  api: DATABASE_URL is not set")
        );
    }

    fn functions(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(id, ns)| (id.to_string(), ns.to_string()))
            .collect()
    }

    #[test]
    fn a_namespace_with_a_live_worker_of_that_name_owns_its_own_functions() {
        // Two projects each running `state`. The neighbour registers a function
        // late — after our snapshot and before our child is up — and it lands
        // where it belongs, in the neighbour's namespace. Attributing it to us
        // turns its timing into our failure, which is what happened the first
        // time a project took long enough to make the window visible.
        let listed = functions(&[
            ("state::get", "shop-a"),
            ("state::barrier", "shop-a"),
            ("state::get", "shop-b"),
        ]);
        let occupied = vec!["shop-a".to_string(), "shop-b".to_string()];

        assert_eq!(
            first_misplaced(&listed, "shop-b", &[], &occupied),
            None,
            "a namespace holding a worker of this name owns what is filed there"
        );

        // The failure it exists for is still caught: registrations that landed
        // where no worker of that name lives are nobody else's.
        let orphaned = functions(&[("state::get", "default")]);
        assert!(first_misplaced(&orphaned, "shop-b", &[], &occupied).is_some());
    }

    /// iii fx: only a nonempty `fx.tiers` in `engine::workers::info` counts as applied tiers;
    /// a ceiling alone, or no `fx`, is what an SDK before iii fx leaves.
    #[test]
    fn only_a_nonempty_fx_tiers_counts_as_applied() {
        use serde_json::json;
        let info = |fx: serde_json::Value| json!({ "worker": { "name": "api", "fx": fx } });
        assert!(super::has_tiers(&info(json!({
            "ceiling": "confirmed",
            "tiers": [{ "name": "read-only" }]
        }))));
        assert!(!super::has_tiers(&info(json!({ "ceiling": "confirmed" }))));
        assert!(!super::has_tiers(&info(json!({ "tiers": [] }))));
        assert!(!super::has_tiers(&json!({ "worker": { "name": "api" } })));
    }

    #[test]
    fn functions_in_the_expected_namespace_are_fine() {
        let listed = functions(&[("api::ping", "orders"), ("api::echo", "orders")]);
        assert_eq!(first_misplaced(&listed, "orders", &[], &[]), None);
    }

    #[test]
    fn a_worker_with_no_functions_is_fine() {
        // Registering no functions is legitimate; silence is not a symptom.
        assert_eq!(first_misplaced(&[], "orders", &[], &[]), None);
    }

    #[test]
    fn one_function_left_behind_is_enough_to_report() {
        // The split the engine's registration grace produces: the worker landed
        // in the project namespace, some of its functions did not.
        let listed = functions(&[("api::ping", "orders"), ("api::echo", "default")]);
        assert_eq!(
            first_misplaced(&listed, "orders", &[], &[]),
            Some(("api::echo".to_string(), "default".to_string()))
        );
    }

    #[test]
    fn the_report_names_the_namespace_they_landed_in() {
        let listed = functions(&[("api::ping", "somewhere-else")]);
        let (function, found_in) = first_misplaced(&listed, "orders", &[], &[]).expect("misplaced");
        assert_eq!(function, "api::ping");
        assert_eq!(found_in, "somewhere-else", "not assumed to be `default`");
    }

    #[test]
    fn another_project_running_the_same_container_name_is_not_accused() {
        // Two projects, each with an `api`. The engine lists both under that
        // one name, so B's readiness sees A's functions in A's namespace —
        // which is exactly where they belong.
        let already_there = functions(&[("api::ping", "shop-aaaaaaaa")]);
        let listed = functions(&[
            ("api::ping", "shop-aaaaaaaa"),
            ("api::ping", "shop-bbbbbbbb"),
        ]);

        assert_eq!(
            first_misplaced(&listed, "shop-bbbbbbbb", &already_there, &[]),
            None
        );
    }

    #[test]
    fn a_newcomer_outside_the_namespace_is_still_caught() {
        // Same two projects, but this time B's own function landed in
        // `default`. It was not there before B started, so it is B's.
        let already_there = functions(&[("api::ping", "shop-aaaaaaaa")]);
        let listed = functions(&[("api::ping", "shop-aaaaaaaa"), ("api::ping", "default")]);

        assert_eq!(
            first_misplaced(&listed, "shop-bbbbbbbb", &already_there, &[]),
            Some(("api::ping".to_string(), "default".to_string()))
        );
    }
}
