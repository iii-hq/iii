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
    config::ComposeFile,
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
pub(crate) const DEFAULT_NAMESPACE: &str = "default";

/// Budget for a single introspection or configuration call.
const CALL_TIMEOUT_MS: u64 = 10_000;

/// Moves a worker's name to a replacement started beside it.
const HANDOVER: &str = "engine::workers::handover";

/// How long a handover stays open: a build and a `pre_run` run inside it. Compose closes the ones
/// it gives up, so this only ends one left by a daemon that died.
const HANDOVER_OPEN_FOR: Duration = Duration::from_secs(3600);

/// A replacement that has registered all it will, as `ready` found it.
#[derive(Default)]
pub(crate) struct Replacement {
    /// The functions it registers.
    pub(crate) functions: Vec<String>,
    /// Those of them a third worker serves, with that worker.
    pub(crate) contested: Vec<(String, Option<String>)>,
}

pub struct EngineClient {
    client: IIIClient,
    /// Namespace this daemon registered in — the same one `compose::*` lands
    /// in. Children live in the *project* namespace, which is separate.
    namespace: String,
    /// The managed engine has exited: no call over this bus can be answered.
    exited: std::sync::atomic::AtomicBool,
    /// iii fx: the seal control of the engine this daemon manages; unset for any other engine.
    seal_control: std::sync::OnceLock<crate::managed_engine::SealControl>,
    /// What `engine::workers::list` shows as this connection's description, unique so it finds
    /// itself among daemons of one name.
    description: String,
    /// When the daemon that took this one over connected: it has this one's name. Zero until then.
    successor_since: std::sync::atomic::AtomicU64,
    /// `(namespace, name)` of the workers the successor had taken when it showed.
    taken: std::sync::Mutex<std::collections::BTreeSet<(String, String)>>,
    took_over: std::sync::atomic::AtomicBool,
    /// The connections a handover of this copy gave a name to.
    own_replacements: std::sync::Mutex<std::collections::BTreeSet<String>>,
    /// The engine was lost while a take-over had nothing moved yet: what was started for it
    /// is stopped at once.
    lost: std::sync::Arc<std::sync::atomic::AtomicBool>,
    lost_signal: std::sync::Arc<crate::shutdown::ShutdownController>,
    /// Whether a take-over has opened a handover: from then on a lost engine ends it.
    handed: std::sync::Arc<std::sync::atomic::AtomicBool>,
    watch: std::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
    /// `--config-function`: what has the last word on a configuration before it is written.
    config_function: std::sync::OnceLock<String>,
    /// Who the workers of this daemon are ([`crate::identity`]).
    pub(crate) issued: crate::identity::Issued,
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

fn millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

/// Whether a handover was refused because no worker holds the name.
pub(crate) fn nobody_holds_it(error: &iii_sdk::Error) -> bool {
    matches!(error, iii_sdk::Error::Remote { code, .. } if code == "HANDOVER_NO_HOLDER")
}

/// Whether the worker is of another principal than this connection, which never replaces it.
pub(crate) fn of_another_principal(error: &iii_sdk::Error) -> bool {
    matches!(error, iii_sdk::Error::Remote { code, .. } if code == "HANDOVER_OTHER_PRINCIPAL")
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
            description: String::new(),
            successor_since: Default::default(),
            taken: Default::default(),
            took_over: Default::default(),
            own_replacements: Default::default(),
            lost: Default::default(),
            lost_signal: Default::default(),
            handed: Default::default(),
            watch: Default::default(),
            config_function: Default::default(),
            issued: Default::default(),
        }
    }

    /// Connects as `daemon_id` in `namespace`, the same one its containers
    /// register in.
    ///
    /// A second daemon on the same pair collides on `(namespace, worker_name)`
    /// and the engine rejects it fatally — see [`EngineClient::fatal_error`].
    /// Two copies of one project are a duplicate, not two projects.
    pub fn connect(address: &str, daemon_id: &str, namespace: &str) -> Self {
        Self::connect_replacing(address, daemon_id, namespace, None)
    }

    /// As [`Self::connect`]; with `token`, for the handover of `daemon_id` opened with it.
    pub(crate) fn connect_replacing(
        address: &str,
        daemon_id: &str,
        namespace: &str,
        token: Option<&str>,
    ) -> Self {
        let id = uuid::Uuid::new_v4().simple().to_string();
        let description = format!("compose daemon {}", &id[..8]);
        let mut metadata = iii_sdk::iii::WorkerMetadata {
            name: daemon_id.to_string(),
            description: Some(description.clone()),
            ..Default::default()
        };
        metadata.namespace = Some(namespace.to_string());
        if let Some(token) = token {
            metadata.isolation = Some(replacement_isolation(token));
        }

        let client = register_worker(
            address,
            InitOptions {
                // Compose is the user: it adds workers, and says who they are.
                headers: iii_compose_base::operator::operator_header(address)
                    .map(|header| [header].into()),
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
            description,
            successor_since: Default::default(),
            taken: Default::default(),
            took_over: Default::default(),
            own_replacements: Default::default(),
            lost: Default::default(),
            lost_signal: Default::default(),
            handed: Default::default(),
            watch: Default::default(),
            config_function: Default::default(),
            issued: Default::default(),
        }
    }

    /// From now on `function` answers [`Self::last_word`].
    pub(crate) fn use_config_function(&self, function: String) {
        let _ = self.config_function.set(function);
    }

    /// Whether `iii compose --up --take-over` moved this daemon's name to a later one. Sticky:
    /// the workers it left behind stay left behind when that one goes.
    pub(crate) fn is_taken_over(&self) -> bool {
        self.successor_since
            .load(std::sync::atomic::Ordering::SeqCst)
            != 0
    }

    /// Asks the engine, and says so once. The replaced connection stays listed beside its
    /// replacement, which connected after it; a daemon still waiting for the name is not listed.
    pub(crate) async fn check_taken_over(&self, daemon_name: &str) -> bool {
        if self.is_taken_over() {
            return true;
        }
        let Ok(workers) = self.worker_entries_now().await else {
            return false;
        };
        let daemons = || {
            workers.iter().filter(|worker| {
                worker["name"] == daemon_name && worker["namespace"] == self.namespace.as_str()
            })
        };
        let since = |worker: &Value| worker["connected_at_ms"].as_u64().unwrap_or_default();
        let Some(own) = daemons().find(|worker| worker["description"] == self.description.as_str())
        else {
            return false;
        };
        // A copy that came back while its successor prepared is the later of the two, and is marked
        // once its name moves: it is told by that, and is no successor of the one that took it.
        let replaced = own["replaced"] == true;
        let successor = daemons()
            .filter(|worker| worker["id"] != own["id"])
            .filter(|worker| {
                let (later, holds) = (since(worker) > since(own), worker["replaced"] != true);
                if replaced {
                    later || holds
                } else {
                    later && holds
                }
            })
            .map(since)
            .min();
        let Some(successor) = successor else {
            return false;
        };
        if self
            .successor_since
            .swap(successor, std::sync::atomic::Ordering::SeqCst)
            == 0
        {
            let taken = workers
                .iter()
                .filter(|worker| worker["replaced"] == true)
                .filter_map(|worker| {
                    let namespace = worker["namespace"].as_str()?;
                    Some((namespace.to_string(), worker["name"].as_str()?.to_string()))
                });
            self.taken().extend(taken);
            crate::report::daemon_line(
                "another copy of compose took this one over; it stops here the workers it \
                 replaced, and what it did not replace stays supervised",
                false,
            );
        }
        true
    }

    /// Whether `container`'s name is the successor's: its workers connected after it did. `None`
    /// when the engine does not say.
    pub(crate) async fn successor_holds(
        &self,
        daemon_name: &str,
        namespace: &str,
        container: &str,
    ) -> Option<bool> {
        if !self.check_taken_over(daemon_name).await {
            return Some(false);
        }
        let since = self
            .successor_since
            .load(std::sync::atomic::Ordering::SeqCst);
        let listed = async || {
            let workers = self.worker_entries_now().await.ok()?;
            Some(workers.iter().any(|worker| {
                worker["name"] == container
                    && worker["namespace"] == namespace
                    && worker["connected_at_ms"].as_u64().unwrap_or_default() > since
            }))
        };
        if !listed().await? {
            return Some(false);
        }
        // Looked at twice, apart: a process that has just exited may still be listed, and one of
        // this copy's that came back is later than the successor too.
        tokio::time::sleep(Duration::from_secs(1)).await;
        listed().await
    }

    fn taken(&self) -> std::sync::MutexGuard<'_, std::collections::BTreeSet<(String, String)>> {
        self.taken
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn own_replacements(&self) -> std::sync::MutexGuard<'_, std::collections::BTreeSet<String>> {
        self.own_replacements
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Whether the successor had taken `container`'s name when it showed.
    pub(crate) fn was_taken(&self, namespace: &str, container: &str) -> bool {
        self.taken()
            .contains(&(namespace.to_string(), container.to_string()))
    }

    /// Whether a handover gave `container`'s name to a worker that is connected and that this copy
    /// did not start. Looked at twice, apart: a process that has just exited may still be listed.
    pub(crate) async fn name_was_handed_on(&self, namespace: &str, container: &str) -> bool {
        let own = self.own_replacements().clone();
        let listed = async || {
            self.worker_entries_now().await.is_ok_and(|workers| {
                workers.iter().any(|worker| {
                    worker["name"] == container
                        && worker["namespace"] == namespace
                        && worker["took_over"] == true
                        && worker["replaced"] != true
                        && !worker["id"].as_str().is_some_and(|id| own.contains(id))
                })
            })
        };
        if !listed().await {
            return false;
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
        listed().await
    }

    /// The functions the worker `container` was refused, with the worker that serves each.
    pub(crate) async fn refused_functions(
        &self,
        namespace: &str,
        container: &str,
    ) -> Vec<(String, Option<String>)> {
        let workers = self.worker_entries().await.unwrap_or_default();
        workers
            .iter()
            .filter(|worker| {
                worker["name"] == container
                    && worker["namespace"] == namespace
                    && worker["replaced"] != true
            })
            .flat_map(|worker| contested_functions(&worker["refused_functions"]))
            .collect()
    }

    /// Waits, within `within`, until the workers `container`'s name was taken from have answered
    /// the calls they are running.
    pub(crate) async fn wait_for_replaced(
        &self,
        namespace: &str,
        container: &str,
        within: Duration,
    ) {
        let deadline = tokio::time::Instant::now() + within;
        while tokio::time::Instant::now() < deadline {
            let busy = self.worker_entries().await.is_ok_and(|workers| {
                workers.iter().any(|worker| {
                    worker["name"] == container
                        && worker["namespace"] == namespace
                        && worker["replaced"] == true
                        && worker["active_invocations"].as_u64().unwrap_or_default() > 0
                })
            });
            if !busy {
                return;
            }
            tokio::time::sleep(READINESS_POLL_INTERVAL).await;
        }
    }

    /// The copy of `file`'s project, in `namespace`, that the daemon answering `compose::list`
    /// runs. Empty when it runs none.
    pub(crate) async fn peer_copy(
        &self,
        namespace: &str,
        file: &ComposeFile,
    ) -> std::result::Result<PeerCopy, Unanswered> {
        let within = Duration::from_millis(CALL_TIMEOUT_MS);
        let listed = self
            .ask_daemon("compose::list", json!({}), within)
            .await
            .map_err(|source| Unanswered {
                silent: source.code() == Some("TIMEOUT"),
                error: Box::new(daemon_call_failed("compose::list", &source)),
            })?;
        let copy = running_copy(&listed, namespace, file).map(|project| PeerCopy {
            file: project["file"].as_str().map(str::to_string),
            containers: containers_of(project),
        });
        Ok(copy.unwrap_or_default())
    }

    /// Whether the daemon here has projects and runs no copy of `file`'s: none is listed, or the
    /// one that is was stopped while another project runs. Its name is not one to take over.
    /// `false` when it does not say.
    pub(crate) async fn runs_only_other_projects(
        &self,
        namespace: &str,
        file: &ComposeFile,
    ) -> bool {
        let listed = self
            .call_daemon(
                "compose::list",
                json!({}),
                Duration::from_millis(CALL_TIMEOUT_MS),
            )
            .await;
        listed.is_ok_and(|listed| {
            let Some(projects) = listed["projects"].as_array() else {
                return false;
            };
            match running_copy(&listed, namespace, file) {
                None => !projects.is_empty(),
                Some(copy) => {
                    !runs_any(copy, |key| file.containers.contains_key(key))
                        && projects.iter().any(|project| runs_any(project, |_| true))
                }
            }
        })
    }

    /// `compose::down-alone`, on the daemon that holds the name `compose` here.
    pub(crate) async fn stop_peer_container(
        &self,
        container: &str,
        file: Option<String>,
        within: Duration,
    ) -> Result<()> {
        let mut payload = json!({ "container": container });
        if let Some(file) = file {
            payload["file"] = json!(file);
        }
        self.call_daemon("compose::down-alone", payload, within)
            .await
            .map(drop)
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

    /// Another connection opened a handover for the take-over this one runs.
    pub(crate) fn mark_handover(&self) {
        self.handed.store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// Notes that this copy took a name from the other.
    pub(crate) fn mark_took_over(&self) {
        self.took_over
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// Whether this copy took a name from another: not one that replaced its own worker.
    pub(crate) fn took_over(&self) -> bool {
        self.took_over.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// The handover of `container` moved its name, and the answer was lost: what
    /// [`Self::complete_handover`] would have noted.
    pub(crate) async fn note_replacement(&self, namespace: &str, container: &str) {
        let workers = self.worker_entries().await.unwrap_or_default();
        let holder = workers.iter().find(|worker| {
            worker["name"] == container
                && worker["namespace"] == namespace
                && worker["took_over"] == true
                && worker["replaced"] != true
        });
        if let Some(id) = holder.and_then(|worker| worker["id"].as_str()) {
            self.own_replacements().insert(id.to_string());
        }
    }

    pub(crate) fn holds_handover(&self) -> bool {
        self.handed.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Until [`Self::disarm_watch`], losing the engine with a handover open drops this
    /// connection for good: whatever comes back would take names before the copy that holds
    /// them does. With none open, it reconnects as ever.
    pub(crate) fn watch_for_loss(&self) {
        use std::sync::atomic::Ordering;
        let (client, lost, handed, signal) = (
            self.client.clone(),
            self.lost.clone(),
            self.handed.clone(),
            self.lost_signal.clone(),
        );
        let task = iii_compose_base::task::spawn(async move {
            let connected = || {
                matches!(
                    client.get_connection_state(),
                    iii_sdk::runtime::IIIConnectionState::Connected
                )
            };
            loop {
                while !connected() {
                    tokio::time::sleep(WATCH_INTERVAL).await;
                }
                while connected() {
                    tokio::time::sleep(WATCH_INTERVAL).await;
                }
                if handed.load(Ordering::SeqCst) {
                    break;
                }
            }
            drop_lost(&client, &lost, &signal).await;
        });
        *self.watch() = Some(task);
    }

    /// Ends the watch: what follows handles a lost engine itself.
    pub(crate) fn disarm_watch(&self) {
        // A watch that has fired is let finish dropping the connection.
        if let Some(task) = self.watch().take()
            && !self.is_lost()
        {
            task.abort();
        }
    }

    fn watch(&self) -> std::sync::MutexGuard<'_, Option<tokio::task::JoinHandle<()>>> {
        self.watch
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Fires when the watch has found the engine lost.
    pub(crate) fn lost_signal(&self) -> crate::shutdown::ShutdownSignal {
        self.lost_signal.signal()
    }

    /// Waits, a moment past the reconnect, for the engine to be back and to say whether it
    /// still takes this daemon.
    async fn reconnected(&self) {
        let deadline = tokio::time::Instant::now() + RECONNECT_WITHIN;
        while !self.is_connected()
            && !self.is_lost()
            && self.fatal_error().is_none()
            && tokio::time::Instant::now() < deadline
        {
            tokio::time::sleep(READINESS_POLL_INTERVAL).await;
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }

    /// Whether this connection holds the daemon name it registered.
    pub(crate) async fn holds_name(&self, daemon_name: &str) -> bool {
        self.worker_entries().await.is_ok_and(|workers| {
            workers.iter().any(|worker| {
                worker["name"] == daemon_name
                    && worker["namespace"] == self.namespace.as_str()
                    && worker["description"] == self.description.as_str()
                    && worker["replaced"] != true
            })
        })
    }

    /// Ends a take-over that lost the engine: the connection does not come back.
    pub(crate) async fn drop_lost(&self) {
        drop_lost(&self.client, &self.lost, &self.lost_signal).await;
    }

    pub(crate) fn is_lost(&self) -> bool {
        self.lost.load(std::sync::atomic::Ordering::SeqCst)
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

    /// What a worker about to start is configured with: what the `--config-function` answers for
    /// `value`, or `value` without one. Asked before the write, because a running copy reads the
    /// same entry and would apply the value without it. iii fx: a sealed worker is not asked: it
    /// may neither read nor decide what another one gets. `sealed` is for an older engine
    /// ([`Self::sealed_server_of`]).
    pub(crate) async fn last_word(
        &self,
        name: &str,
        value: serde_yaml::Value,
        sealed: &[&str],
    ) -> Result<serde_yaml::Value> {
        let Some(function) = self.config_function.get() else {
            return Ok(value);
        };
        let failed = |message: String| ComposeError::ConfigFetchFailed {
            name: name.into(),
            message: format!("the --config-function {function} {message}"),
        };
        let server = self
            .sealed_server_of(function, sealed)
            .await
            .map_err(|err| failed(format!("failed: {err}")))?;
        if let Some(server) = server {
            return Err(failed(format!(
                "is served by '{server}', a sealed worker: the host that runs the project has to \
                 serve it"
            )));
        }
        let value = serde_json::to_value(value).map_err(|err| failed(format!("failed: {err}")))?;
        let mut answer = self
            .client
            .call(
                CallRequest {
                    function_id: function.clone(),
                    payload: json!({"id": name, "value": value}),
                    action: None,
                    timeout_ms: Some(CALL_TIMEOUT_MS),
                }
                .namespace(DEFAULT_NAMESPACE),
            )
            .await
            .map_err(|err| failed(format!("failed: {err}")))?;
        let value = answer
            .get_mut("value")
            .map(Value::take)
            // A null would leave both copies without a configuration.
            .filter(|value| !value.is_null())
            .ok_or_else(|| failed("answered no `value`".into()))?;
        serde_yaml::to_value(value).map_err(|err| failed(format!("answered: {err}")))
    }

    /// iii fx: the sealed worker that serves `function` in `default`, or `None` when the one that
    /// does is not sealed. The engine says so for each project and daemon it has, whatever a file
    /// says now. One older than `sealed` in `engine::functions::info` does not: then it is a worker
    /// in `in_file`, the sealed ones that the file of the project has in `default`.
    async fn sealed_server_of(
        &self,
        function: &str,
        in_file: &[&str],
    ) -> std::result::Result<Option<String>, String> {
        let info = self
            .client
            .call(
                CallRequest {
                    function_id: "engine::functions::info".to_string(),
                    payload: json!({"function_id": function, "namespace": DEFAULT_NAMESPACE}),
                    action: None,
                    timeout_ms: Some(CALL_TIMEOUT_MS),
                }
                .namespace(DEFAULT_NAMESPACE),
            )
            .await
            .map_err(|err| err.to_string())?;
        let Some(server) = info["worker_name"].as_str() else {
            return Err("the engine did not say who serves it".to_string());
        };
        let sealed = info["sealed"].as_bool();
        let sealed = sealed.unwrap_or_else(|| in_file.contains(&server));
        Ok(sealed.then(|| server.to_string()))
    }

    /// Update active configuration before spawn without touching persistent storage.
    pub async fn set_config(&self, name: &str, value: serde_yaml::Value) -> Result<()> {
        let value = serde_json::to_value(value).map_err(|err| ComposeError::ConfigFetchFailed {
            name: name.into(),
            message: err.to_string(),
        })?;
        self.client
            .call(
                CallRequest {
                    function_id: "configuration::set".into(),
                    payload: json!({"id": name, "value": value, "flush": false}),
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
    /// iii fx: `allowed_effects` are the names of its `fx.allowed_effects`. With some, it is ready only once the
    /// engine holds effect sets for it; one that registered without them is
    /// [`ComposeError::FxAllowedEffectsNotApplied`].
    #[allow(clippy::too_many_arguments)]
    pub async fn wait_until_ready(
        &self,
        namespace: &str,
        container: &str,
        child: &Child,
        timeout: Duration,
        baseline: &ReadinessBaseline,
        log_dir: &std::path::Path,
        allowed_effects: &[String],
    ) -> Result<()> {
        match tokio::time::timeout(
            timeout,
            self.wait_until_ready_inner(
                namespace,
                container,
                child,
                timeout,
                baseline,
                log_dir,
                allowed_effects,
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
        allowed_effects: &[String],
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
                // iii fx: the SDK sends the `III_FX` effect sets in the same registration that names
                // the worker, and the engine records them before the name, so a worker listed
                // here without them never had them: its SDK predates iii fx. Asked first, as
                // the worker runs without them until Compose stops it. No answer is a worker
                // gone since the list, as on a reconnect: the next poll asks again.
                let effect_sets_held = if allowed_effects.is_empty() {
                    Some(true)
                } else {
                    self.holds_effect_sets(namespace, container).await?
                };
                if effect_sets_held == Some(false) {
                    return Err(ComposeError::FxAllowedEffectsNotApplied {
                        container: container.to_string(),
                        allowed_effects: allowed_effects.to_vec(),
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
                if effect_sets_held.is_some() {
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

    /// A `compose::*` function, on whichever daemon holds the name in this namespace.
    async fn call_daemon(
        &self,
        function_id: &str,
        payload: Value,
        timeout: Duration,
    ) -> Result<Value> {
        self.ask_daemon(function_id, payload, timeout)
            .await
            .map_err(|source| daemon_call_failed(function_id, &source))
    }

    async fn ask_daemon(
        &self,
        function_id: &str,
        payload: Value,
        timeout: Duration,
    ) -> std::result::Result<Value, iii_sdk::Error> {
        self.client
            .call(
                CallRequest {
                    function_id: function_id.to_string(),
                    payload,
                    action: None,
                    timeout_ms: Some(millis(timeout)),
                }
                .namespace(&self.namespace),
            )
            .await
    }

    async fn handover(
        &self,
        payload: Value,
        timeout: Duration,
    ) -> std::result::Result<Value, iii_sdk::Error> {
        self.client
            .call(
                CallRequest {
                    function_id: HANDOVER.to_string(),
                    payload,
                    action: None,
                    timeout_ms: Some(u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX)),
                }
                .namespace(DEFAULT_NAMESPACE),
            )
            .await
    }

    /// Lets a second worker named `container`, the one that says `token`
    /// ([`replacement_isolation`]), start and wait for the name, or why this engine cannot do it:
    /// it is older, it does not let this daemon, or no worker of that name is connected
    /// ([`nobody_holds_it`]), which `allow_free` lets it be. Opening again with the same token
    /// keeps the handover open longer. Returns its id.
    pub(crate) async fn open_handover_as(
        &self,
        namespace: &str,
        container: &str,
        token: &str,
        allow_free: bool,
    ) -> std::result::Result<String, iii_sdk::Error> {
        let answer = self
            .handover(
                json!({
                    "action": "open",
                    "name": container,
                    "namespace": namespace,
                    "replacement": token,
                    "allow_free": allow_free,
                    "timeout_ms": u64::try_from(HANDOVER_OPEN_FOR.as_millis()).unwrap_or(u64::MAX),
                }),
                Duration::from_millis(CALL_TIMEOUT_MS),
            )
            .await?;
        self.mark_handover();
        answer
            .get("handover_id")
            .and_then(Value::as_str)
            .map(str::to_string)
            .ok_or_else(|| {
                iii_sdk::Error::Handler(format!("{HANDOVER} answered without a handover_id"))
            })
    }

    /// Makes calls to the worker `container` wait for the next one of that name, which starts when
    /// this one has stopped, and returns when it has answered those it runs, or after `drain`.
    /// Gives the id that [`Self::cancel_handover`] ends it with. `None`: this engine cannot, or no
    /// such worker is connected.
    pub(crate) async fn pause_worker(
        &self,
        namespace: &str,
        container: &str,
        drain: Duration,
        start: Duration,
    ) -> Option<String> {
        let payload = json!({
            "action": "pause",
            "name": container,
            "namespace": namespace,
            // The stop has `drain` once more.
            "timeout_ms": millis(start.saturating_add(drain * 2)),
            "drain_timeout_ms": millis(drain),
        });
        let within = drain.saturating_add(Duration::from_millis(CALL_TIMEOUT_MS));
        let answer = self.handover(payload, within).await.ok()?;
        answer["handover_id"].as_str().map(str::to_string)
    }

    /// Waits, within `wait`, until `child` has registered all it will. Nothing moves.
    ///
    /// iii fx: `allowed_effects` are the names of its `fx.allowed_effects`. With some, one that registered without
    /// effect sets is [`ComposeError::FxAllowedEffectsNotApplied`], as in [`Self::wait_until_ready`].
    pub(crate) async fn handover_ready(
        &self,
        id: &str,
        container: &str,
        child: &Child,
        wait: Duration,
        log_dir: &std::path::Path,
        allowed_effects: &[String],
    ) -> Result<Replacement> {
        let payload = json!({ "action": "ready", "handover_id": id, "timeout_ms": millis(wait) });
        let answer = self
            .wait_for_replacement(payload, container, Some(child), wait, wait, log_dir)
            .await?;
        let holds_effect_sets = answer["fx_allowed_effects"]
            .as_array()
            .is_some_and(|allowed_effects| !allowed_effects.is_empty());
        if !allowed_effects.is_empty() && !holds_effect_sets {
            return Err(ComposeError::FxAllowedEffectsNotApplied {
                container: container.to_string(),
                allowed_effects: allowed_effects.to_vec(),
            });
        }
        Ok(Replacement {
            functions: answer["functions"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|function| Some(function.as_str()?.to_string()))
                .collect(),
            contested: contested_functions(&answer["contested_functions"]),
        })
    }

    /// Whether `child`, started without a handover and ready since, still is: running, and
    /// registered, or back within `wait`.
    pub(crate) async fn still_ready(
        &self,
        namespace: &str,
        container: &str,
        child: &Child,
        wait: Duration,
        log_dir: &std::path::Path,
    ) -> Result<()> {
        let deadline = tokio::time::Instant::now() + wait;
        loop {
            if let crate::process::Outcome::Exited(status) = child.poll() {
                return Err(ComposeError::ChildExitedBeforeReady {
                    container: container.to_string(),
                    code: status.code().unwrap_or(-1),
                    tail: log_tail(log_dir, container),
                });
            }
            if self.is_registered(namespace, container).await? {
                return Ok(());
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(ComposeError::ReadinessTimeout {
                    container: container.to_string(),
                    seconds: wait.as_secs(),
                });
            }
            tokio::time::sleep(READINESS_POLL_INTERVAL).await;
        }
    }

    /// Moves the name to `child` once it has registered, within `wait`, and gives the worker it
    /// replaces `drain` to answer the calls it is running. Returns what it left behind. Without a
    /// `child`, the replacement is this connection.
    pub(crate) async fn complete_handover(
        &self,
        id: &str,
        container: &str,
        child: Option<&Child>,
        wait: Duration,
        drain: Duration,
        log_dir: &std::path::Path,
    ) -> Result<HandedOver> {
        let payload = json!({
            "action": "complete",
            "handover_id": id,
            "timeout_ms": millis(wait),
            "drain_timeout_ms": millis(drain),
        });
        let answer = self
            .wait_for_replacement(
                payload,
                container,
                child,
                wait,
                wait.saturating_add(drain),
                log_dir,
            )
            .await?;
        if let Some(worker) = answer["worker_id"].as_str() {
            self.own_replacements().insert(worker.to_string());
        }
        Ok(HandedOver {
            // The same one twice when the holder had left.
            from_a_holder: answer["previous_worker_id"] != answer["worker_id"],
            unfinished_calls: answer["unfinished_calls"].as_u64().unwrap_or_default(),
            functions_left_out: answer["functions_left_out"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|id| id.as_str().map(str::to_string))
                .collect(),
        })
    }

    /// A handover action that waits for the replacement, given up when `child` exits.
    async fn wait_for_replacement(
        &self,
        payload: Value,
        container: &str,
        child: Option<&Child>,
        wait: Duration,
        answered_within: Duration,
        log_dir: &std::path::Path,
    ) -> Result<Value> {
        // Nothing is asked for a process already gone: the engine could move its name before the
        // exit is noticed here.
        if let Some(child) = child
            && let crate::process::Outcome::Exited(status) = child.poll()
        {
            return Err(ComposeError::ChildExitedBeforeReady {
                container: container.to_string(),
                code: status.code().unwrap_or(-1),
                tail: log_tail(log_dir, container),
            });
        }
        // The engine keeps the deadlines; this one is for an engine that does not answer.
        let answer = self.handover(
            payload,
            answered_within.saturating_add(Duration::from_secs(30)),
        );
        let exited = async {
            let Some(child) = child else {
                return std::future::pending().await;
            };
            loop {
                if let crate::process::Outcome::Exited(status) = child.poll() {
                    return status;
                }
                tokio::time::sleep(READINESS_POLL_INTERVAL).await;
            }
        };
        // Nor does one come for a call in flight when the engine restarts.
        let dropped = async {
            while self.is_connected() {
                tokio::time::sleep(READINESS_POLL_INTERVAL).await;
            }
            self.reconnected().await;
        };
        tokio::select! {
            () = dropped => Err(ComposeError::EngineCallFailed {
                function: HANDOVER.to_string(),
                message: "lost the engine".to_string(),
            }),
            answer = answer => match answer {
                Ok(answer) => Ok(answer),
                Err(iii_sdk::Error::Remote { code, .. }) if code == "HANDOVER_TIMEOUT" => {
                    Err(ComposeError::ReadinessTimeout {
                        container: container.to_string(),
                        seconds: wait.as_secs(),
                    })
                }
                Err(iii_sdk::Error::Remote { code, .. }) if code == "HANDOVER_NOT_FOUND" => {
                    Err(ComposeError::HandoverNotOpen {
                        container: container.to_string(),
                    })
                }
                Err(source) => Err(ComposeError::EngineCallFailed {
                    function: HANDOVER.to_string(),
                    message: source.to_string(),
                }),
            },
            status = exited => Err(ComposeError::ChildExitedBeforeReady {
                container: container.to_string(),
                code: status.code().unwrap_or(-1),
                tail: log_tail(log_dir, container),
            }),
        }
    }

    /// Gives up a handover.
    pub(crate) async fn cancel_handover(&self, id: &str) -> Cancelled {
        let answer = self
            .handover(
                json!({ "action": "cancel", "handover_id": id }),
                Duration::from_millis(CALL_TIMEOUT_MS),
            )
            .await;
        match answer {
            Ok(answer) if answer["status"] == "completed" => Cancelled::Moved,
            Ok(_) => Cancelled::NothingMoved,
            Err(iii_sdk::Error::Remote { code, .. }) if code == "HANDOVER_NOT_FOUND" => {
                Cancelled::NotFound
            }
            Err(_) => Cancelled::Unknown,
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

    /// iii fx: whether the engine holds effect sets for the worker named `container` in `namespace`:
    /// the `fx` its SDK sent when it registered, or the one of its sealed run. `None`: no such
    /// worker now.
    async fn holds_effect_sets(&self, namespace: &str, container: &str) -> Result<Option<bool>> {
        let info = self.worker_info(namespace, container).await?;
        Ok(info.as_ref().map(has_effect_sets))
    }

    /// iii fx: whether the worker named `container` runs with other `fx.allowed_effects` than `allowed_effects`, or
    /// with another trust than `ceiling`. An SDK that sends no `fx` says nothing of the trust.
    pub(crate) async fn runs_with_other_fx(
        &self,
        namespace: &str,
        container: &str,
        allowed_effects: &[iii_fx_policy::NamedEffectSet],
        ceiling: &str,
    ) -> Result<bool> {
        let Some(info) = self.worker_info(namespace, container).await? else {
            return Ok(false);
        };
        let fx = &info["worker"]["fx"];
        let held = fx["allowed_effects"]
            .as_array()
            .map_or(&[][..], Vec::as_slice);
        Ok(json!(held) != json!(allowed_effects)
            || fx["ceiling"].as_str().is_some_and(|held| held != ceiling))
    }

    /// What the engine says of the worker named `container` in `namespace`. `None`: no such worker
    /// now.
    async fn worker_info(&self, namespace: &str, container: &str) -> Result<Option<Value>> {
        match self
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
            Ok(response) => Ok(Some(response)),
            Err(source) if is_not_found(&source) => Ok(None),
            Err(source) => Err(ComposeError::EngineCallFailed {
                function: "engine::workers::info".to_string(),
                message: source.to_string(),
            }),
        }
    }

    /// [`Self::is_registered`]; `None` when the engine is away, or goes away before it says.
    pub(crate) async fn is_registered_now(&self, namespace: &str, container: &str) -> Option<bool> {
        tokio::select! {
            biased;
            () = self.until_away() => None,
            found = self.is_registered(namespace, container) => match found {
                Ok(found) => Some(found),
                Err(_) => self.is_connected().then_some(false),
            },
        }
    }

    /// Returns once the engine is away.
    async fn until_away(&self) {
        while self.is_connected() {
            tokio::time::sleep(READINESS_POLL_INTERVAL).await;
        }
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
    pub(crate) async fn registered_namespaces(&self, container: &str) -> Result<Vec<String>> {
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
        let mut found = Vec::new();
        let mut cursor = Value::Null;
        loop {
            let response = self
                .client
                .call(
                    CallRequest {
                        function_id: "engine::functions::list".to_string(),
                        payload: json!({
                            "include_internal": true,
                            "worker": worker_name,
                            "cursor": cursor,
                        }),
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
            let functions = response.get("functions").and_then(|f| f.as_array());
            found.extend(
                functions
                    .into_iter()
                    .flatten()
                    // An engine that does not know `worker` lists all of them.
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
                    }),
            );
            match response.get("next_cursor") {
                Some(next) if next.is_string() => cursor = next.clone(),
                _ => return Ok(found),
            }
        }
    }

    /// Every `(worker name, namespace)` the engine currently holds.
    async fn list_workers(&self) -> Result<Vec<(String, String)>> {
        Ok(self
            .worker_entries()
            .await?
            .iter()
            // One whose name a handover moved on is there only to be stopped.
            .filter(|worker| worker["replaced"] != true)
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

    /// [`Self::worker_entries`] for what supervision asks: an error at once when the engine is
    /// away, or goes away meanwhile, so that no tick waits for it.
    async fn worker_entries_now(&self) -> Result<Vec<Value>> {
        tokio::select! {
            biased;
            () = self.until_away() => Err(ComposeError::EngineCallFailed {
                function: "engine::workers::list".to_string(),
                message: "the engine is away".to_string(),
            }),
            entries = self.worker_entries() => entries,
        }
    }

    /// The entries of `engine::workers::list`.
    async fn worker_entries(&self) -> Result<Vec<Value>> {
        let mut response = self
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

        Ok(match response.get_mut("workers").map(Value::take) {
            Some(Value::Array(workers)) => workers,
            _ => Vec::new(),
        })
    }

    pub async fn shutdown(&self) {
        self.client.shutdown_async().await;
    }
}

/// iii fx: whether an `engine::workers::info` answer shows a nonempty `fx.allowed_effects`.
fn has_effect_sets(info: &Value) -> bool {
    info.pointer("/worker/fx/allowed_effects")
        .and_then(Value::as_array)
        .is_some_and(|allowed_effects| !allowed_effects.is_empty())
}

const WATCH_INTERVAL: Duration = Duration::from_millis(20);
/// How long a call to an engine that was lost waits for it.
const RECONNECT_WITHIN: Duration = Duration::from_secs(30);

/// An open `engine::workers::handover`.
pub(crate) struct Handover {
    pub(crate) id: String,
    /// What its replacement says it is: the running worker that drops and comes back meanwhile
    /// is not taken for it.
    pub(crate) token: String,
    /// What giving it up found, once the engine has said.
    pub(crate) cancelled: std::sync::OnceLock<Cancelled>,
    /// Whether it was opened for a name that can be free: who has the name was not looked at then.
    pub(crate) allow_free: bool,
    /// Whether the engine was asked to complete it: only that moves the name.
    pub(crate) completing: std::sync::atomic::AtomicBool,
}

impl Handover {
    /// Gives it up. What the engine first says for certain stays the answer: asked again, it no
    /// longer knows a handover it gave up.
    pub(crate) async fn cancel(&self, engine: &EngineClient) -> Cancelled {
        if let Some(found) = self.cancelled.get() {
            return *found;
        }
        let found = engine.cancel_handover(&self.id).await;
        if matches!(found, Cancelled::NothingMoved | Cancelled::Moved) {
            let _ = self.cancelled.set(found);
        }
        found
    }

    /// Gives it up, and answers whether the replacement may have the name. One that was never
    /// asked to take over does not, whatever the engine answers, or if it does not.
    pub(crate) async fn may_have_moved(&self, engine: &EngineClient) -> bool {
        let found = self.cancel(engine).await;
        self.completing.load(std::sync::atomic::Ordering::SeqCst)
            && found != Cancelled::NothingMoved
    }
}

/// What a worker declares as its `isolation` (`III_ISOLATION` in its environment) to be the
/// replacement of the handover opened with `token`.
pub(crate) fn replacement_isolation(token: &str) -> String {
    format!("handover:{token}")
}

/// What giving up a handover found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Cancelled {
    NothingMoved,
    /// The engine does not know the handover: it restarted, or the handover ran out. Who holds
    /// the name now is not known.
    NotFound,
    /// The name is the replacement's: `complete` went through and its answer was lost, or the
    /// replacement died before the old worker had answered its calls.
    Moved,
    /// The engine did not answer.
    Unknown,
}

async fn drop_lost(
    client: &IIIClient,
    lost: &std::sync::atomic::AtomicBool,
    signal: &crate::shutdown::ShutdownController,
) {
    lost.store(true, std::sync::atomic::Ordering::SeqCst);
    signal.cancel();
    // Well inside the SDK's wait before it dials again.
    client.shutdown_async().await;
}

fn containers_of(project: &Value) -> Vec<String> {
    project["containers"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|container| Some(container["container"].as_str()?.to_string()))
        .collect()
}

/// The containers of a project of `compose::list` that run, or are on their way to.
fn running_containers(project: &Value) -> impl Iterator<Item = &str> {
    project["containers"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|it| {
            matches!(
                it["state"].as_str(),
                Some("starting" | "ready" | "restarting")
            )
        })
        .filter_map(|it| it["container"].as_str())
}

fn runs_any(project: &Value, of: impl Fn(&str) -> bool) -> bool {
    running_containers(project).any(of)
}

/// The project in the answer of `compose::list` that is a copy of `file`'s: one of `namespace`
/// with a container of the same name. Of several, the one that runs the most of them: a daemon
/// also lists the projects it stopped.
fn running_copy<'a>(listed: &'a Value, namespace: &str, file: &ComposeFile) -> Option<&'a Value> {
    let shared = |project: &Value| {
        containers_of(project)
            .iter()
            .filter(|container| file.containers.contains_key(*container))
            .count()
    };
    let running = |project: &Value| {
        running_containers(project)
            .filter(|key| file.containers.contains_key(*key))
            .count()
    };
    listed["projects"]
        .as_array()?
        .iter()
        .filter(|project| project["namespace"] == namespace && shared(project) > 0)
        .max_by_key(|project| (running(project), shared(project)))
}

fn contested_functions(listed: &Value) -> Vec<(String, Option<String>)> {
    listed
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|function| {
            Some((
                function["function_id"].as_str()?.to_string(),
                function["worker_name"].as_str().map(str::to_string),
            ))
        })
        .collect()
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

/// A project as the daemon being taken over has it.
#[derive(Clone, Default)]
pub(crate) struct PeerCopy {
    /// Its compose file.
    pub(crate) file: Option<String>,
    /// The containers it declares.
    pub(crate) containers: Vec<String>,
}

/// Why the daemon being taken over did not say what it runs.
pub(crate) struct Unanswered {
    pub(crate) error: Box<ComposeError>,
    /// It holds its name and gave no answer in time, as one whose machine was lost. One that left
    /// the engine is refused at once.
    pub(crate) silent: bool,
}

fn daemon_call_failed(function_id: &str, source: &iii_sdk::Error) -> ComposeError {
    ComposeError::EngineCallFailed {
        function: function_id.to_string(),
        message: source.to_string(),
    }
}

/// What completing a handover left behind.
pub(crate) struct HandedOver {
    /// Whether a worker still held the name.
    pub(crate) from_a_holder: bool,
    /// Calls the replaced worker had not answered when its drain ended.
    pub(crate) unfinished_calls: u64,
    /// Functions the replaced worker served and its replacement had not registered.
    pub(crate) functions_left_out: Vec<String>,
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

    /// A client of an engine that answers `function` with what `answer` gives.
    async fn connected_to(
        answer: impl Fn(&str) -> serde_json::Value + Send + Sync + 'static,
    ) -> super::EngineClient {
        use crate::sandbox::tests::{fake_engine_url, not_found};
        let (url, _called) = fake_engine_url(move |function, _| match answer(function) {
            serde_json::Value::Null => not_found(),
            answer => answer,
        })
        .await;
        let engine = super::EngineClient::connect(&url, "t", "shop");
        while !engine.is_connected() {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        engine
    }

    /// A process that has just exited may still be listed: that is no successor's worker, and
    /// the worker is this copy's to restart.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_worker_listed_as_it_exits_is_not_left_to_the_successor() {
        use crate::sandbox::tests::answered;
        let listed = std::sync::atomic::AtomicUsize::new(0);
        let engine = connected_to(move |function| {
            if function != "engine::workers::list" {
                return serde_json::Value::Null;
            }
            let first = listed.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0;
            let row = serde_json::json!(
                { "name": "api", "namespace": "shop", "connected_at_ms": 5 }
            );
            let workers: Vec<_> = first.then_some(row).into_iter().collect();
            answered(serde_json::json!({ "workers": workers }))
        })
        .await;
        engine
            .successor_since
            .store(1, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(
            engine.successor_holds("compose", "shop", "api").await,
            Some(false)
        );
        engine.shutdown().await;
    }

    /// A daemon that stopped a copy of the project and runs another one is not running this one:
    /// its name is not one to take over.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_daemon_with_a_stopped_copy_and_another_project_runs_only_the_other() {
        use crate::sandbox::tests::answered;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("worker-compose.yaml");
        std::fs::write(
            &path,
            "containers:\n  api:\n    worker: path://.\n    scripts: { run: sleep 60 }\n",
        )
        .unwrap();
        let file = crate::ComposeFile::load(&path).unwrap();
        for (ours, others, expected) in [
            ("stopped", "ready", true),
            ("ready", "ready", false),
            // Nothing runs at all: as with no copy running, a plain `--up`.
            ("stopped", "stopped", false),
        ] {
            let engine = connected_to(move |function| {
                if function != "compose::list" {
                    return serde_json::Value::Null;
                }
                answered(serde_json::json!({ "projects": [
                    { "namespace": "shop", "containers": [{ "container": "api", "state": ours }] },
                    { "namespace": "else", "containers": [{ "container": "db", "state": others }] },
                ] }))
            })
            .await;
            assert_eq!(
                engine.runs_only_other_projects("shop", &file).await,
                expected,
                "ours {ours}, the other {others}"
            );
            engine.shutdown().await;
        }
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

    /// iii fx: only a nonempty `fx.allowed_effects` in `engine::workers::info` counts as applied effect sets;
    /// a ceiling alone, or no `fx`, is what an SDK before iii fx leaves.
    #[test]
    fn only_a_nonempty_fx_allowed_effects_counts_as_applied() {
        use serde_json::json;
        let info = |fx: serde_json::Value| json!({ "worker": { "name": "api", "fx": fx } });
        assert!(super::has_effect_sets(&info(json!({
            "ceiling": "confirmed",
            "allowed_effects": [{ "name": "read-only" }]
        }))));
        assert!(!super::has_effect_sets(&info(
            json!({ "ceiling": "confirmed" })
        )));
        assert!(!super::has_effect_sets(&info(
            json!({ "allowed_effects": [] })
        )));
        assert!(!super::has_effect_sets(
            &json!({ "worker": { "name": "api" } })
        ));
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
