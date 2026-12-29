// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The stack that `fx::check` runs on, as the `Stack` of the demo: an engine
//! of its own with the record of calls, a sandbox adapter of its own, and the
//! client of the check.
//!
//! ```text
//! Stack::start       temp dir, free port, engine (iii-calls-record), client
//! start_sandbox      the adapter's configuration, its process, network.policy
//! arm                a token for one worker, on the listener of the VMs
//! CallsReader        engine::calls::events, page by page (after / next)
//! NetworkReader      sandbox::network::events of one VM, the same way
//! calls_of, flows_of the records as the parts of a Step
//! close              sandbox::stop each VM, the adapter group, the engine, the dir
//! ```
//!
//! The engine has two listeners on 127.0.0.1, and each asks for a token that is new for each
//! check. `port` is of the client and the adapter: they control the check. `guest_port` is the
//! only one that a VM reaches: its token says which worker it is, and the engine holds that
//! worker to what a sealed run may do (`engine/src/fx/seal/check.rs`).
//!
//! The cleanup runs on `close`. A stack dropped without it (an error, a
//! cancel, a panic) cleans up on a thread of its own, with no runtime: it
//! sends SIGTERM to the adapter's group at once (the adapter stops its VMs on
//! it, and they are in its group), then waits, kills what is left, stops the
//! engine and removes the directory. When the engine does not start, the
//! directory stays, for its log.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ffi::OsString;
use std::future::Future;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use iii_helpers::observability::run_with_baggage;
use iii_sandbox_contract::{
    AdapterInfo, CHECK_MOCKED_FUNCTIONS, ConfigReference, ContentDigest, DEFAULT_ADAPTER,
    FEATURE_NETWORK_POLICY, FlowPeer, NetworkEvent, NetworkEventsRequest, NetworkEventsResponse,
    ROUTER_INFO_ID, RouterInfo, SEAL_ARM, SealArmRequest, SealId, TokenHash,
};
use iii_sdk::{
    CallRequestWithMetadata, IIIClient, InitOptions, WorkerIdentityMode, protocol::CallRequest,
};
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::task::JoinHandle;

use super::boundary::Boundary;
use super::call_faults::relay::{ENQUEUE, Stopped};
use super::caller::{self, Connection};
use super::env::not_for_engine;
use super::error::FxError;
use super::gate::Token;
use super::json::Json;
use super::judge::host_of;
use super::mocks::{FunctionMocks, Place};
use super::observe::EVENTS;
use super::refusals::{Act, Did, Refusals, Refused, Stranger, Taken};
use super::run::{Case, Delivered, Flow, SlowCase, refused_text};
use super::sealed_calls::EngineCall;
use crate::config::{EngineSpec, SandboxSpec};
use crate::managed_engine::{Isolated, ManagedEngine, SealControl};
use crate::process::Supervised;

/// A local build of the adapter, in place of the registry package.
pub const ADAPTER_ENV: &str = "III_FX_SANDBOX_ADAPTER";
/// The adapter, its package and its configuration id.
pub const ADAPTER: &str = DEFAULT_ADAPTER;
pub const NAMESPACE: &str = "default";
/// The name of the client of the check.
pub const CLIENT_NAME: &str = "iii-fx-check";

pub const ENGINE_UP: Duration = Duration::from_secs(60);
pub const ADAPTER_UP: Duration = Duration::from_secs(90);
pub const WORKER_UP: Duration = Duration::from_secs(40);
const STOP_GRACE: Duration = Duration::from_secs(10);
const VM_STOP: Duration = Duration::from_secs(60);
/// The time for an answer of the engine. It takes milliseconds, but a host with much load can take
/// more than 10 s, and that must not stop a check.
pub const SHORT: Duration = Duration::from_secs(60);
/// The time for one try, when the engine or the adapter is not up yet.
const TRY: Duration = Duration::from_secs(10);
const POLL: Duration = Duration::from_millis(400);
/// The wait for what came of a call through an observer, and the most of them in one read.
const DECIDE: Duration = Duration::from_millis(10);
const DECIDE_TRIES: usize = 100;
/// The code of a registration that the engine does not allow.
const FORBIDDEN: &str = "FORBIDDEN";
const NAMESPACE_FORBIDDEN: &str = "NAMESPACE_FORBIDDEN";

/// The images a VM of the check boots.
pub const IMAGES: [&str; 2] = ["node", "python"];

/// The environment of the adapter that is not the check's to give: who it
/// is, where it reports, a token of another engine.
const NOT_INHERITED: [&str; 7] = [
    "III_NAMESPACE",
    "III_WORKER_NAME",
    "III_CONFIG_NAME",
    "III_TOKEN",
    "III_ISOLATION",
    "III_INTERFACE",
    "III_ENGINE_URL",
];

// ---------------------------------------------------------------------------
// Options
// ---------------------------------------------------------------------------

/// How the stack starts.
#[derive(Clone, Debug)]
pub struct Options {
    /// The `iii` binary that runs the engine.
    pub iii: PathBuf,
    /// The folder of the temp dir `iii-fx-<uuid>`.
    pub temp_root: PathBuf,
    /// The names that the `config_override` of the compose file references (`${NAME}`): the
    /// engine fills them from its environment, which has no other of the daemon's settings
    /// ([`super::env`]).
    pub engine_references: BTreeSet<String>,
    /// Set in the engine's environment, over the check's.
    pub engine_env: Vec<(OsString, OsString)>,
}

impl Options {
    /// The running `iii`, under the system temp folder.
    pub fn new() -> Result<Self, FxError> {
        let iii = std::env::current_exe().map_err(|error| FxError::EngineFailed {
            message: format!("the iii binary: {error}"),
            log: None,
        })?;
        Ok(Self::with_binary(iii))
    }

    pub fn with_binary(iii: impl Into<PathBuf>) -> Self {
        Options {
            iii: iii.into(),
            temp_root: std::env::temp_dir(),
            engine_references: BTreeSet::new(),
            engine_env: Vec::new(),
        }
    }
}

/// The adapter of the check.
#[derive(Clone, Debug)]
pub struct Sandbox {
    pub binary: PathBuf,
    /// Its `HOME`, where it keeps its images. None: the user's.
    pub home: Option<PathBuf>,
    /// The images a VM may boot.
    pub images: Vec<String>,
    /// More images: the key that a VM boots, and its OCI reference (the
    /// adapter's `custom_images`). Each key may boot too.
    pub custom_images: BTreeMap<String, String>,
}

impl Sandbox {
    pub fn new(binary: impl Into<PathBuf>) -> Self {
        Sandbox {
            binary: binary.into(),
            home: None,
            images: IMAGES.iter().map(|image| image.to_string()).collect(),
            custom_images: BTreeMap::new(),
        }
    }

    /// The configuration of the adapter.
    pub fn configuration(&self) -> Value {
        let mut images: Vec<&String> = self
            .images
            .iter()
            .chain(self.custom_images.keys())
            .collect();
        images.sort();
        images.dedup();
        json!({
            "auto_install": true,
            "image_allowlist": images,
            "custom_images": self.custom_images,
            "default_idle_timeout_secs": 1800,
            "max_exec_timeout_ms": 300000,
        })
    }
}

/// The adapter binary: the file that [`ADAPTER_ENV`] names, else the registry
/// package `sandbox-libkrun` in `cache` (compose's package cache).
pub async fn adapter_binary(cache: &Path) -> Result<PathBuf, FxError> {
    if let Some(path) = std::env::var_os(ADAPTER_ENV).filter(|path| !path.is_empty()) {
        let path = PathBuf::from(path);
        return if path.is_file() {
            Ok(path)
        } else {
            Err(FxError::NoSandbox(format!(
                "{ADAPTER_ENV} names {}, which is not a file.",
                path.display()
            )))
        };
    }
    let installed = crate::registry::install(
        ADAPTER,
        ADAPTER,
        crate::sandbox::ADAPTER_RANGE,
        cache,
    )
    .await
    .map_err(|error| {
        FxError::NoSandbox(format!(
            "no sandbox adapter: {error}. Set {ADAPTER_ENV} to a build of {ADAPTER} 0.5.4 or later."
        ))
    })?;
    match installed.payload {
        crate::registry::Payload::Binary(binary) => Ok(binary),
        crate::registry::Payload::Bundle(_) => Err(FxError::NoSandbox(format!(
            "the package {ADAPTER} {} is not a binary.",
            installed.version
        ))),
    }
}

// ---------------------------------------------------------------------------
// The stack
// ---------------------------------------------------------------------------

/// The sandbox ids that the cleanup stops. The VM driver adds each one it
/// creates, and removes the one it stopped itself.
#[derive(Clone, Debug, Default)]
pub struct Vms(Arc<Mutex<Vec<String>>>);

impl Vms {
    fn lock(&self) -> std::sync::MutexGuard<'_, Vec<String>> {
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub fn add(&self, sandbox_id: &str) {
        let mut ids = self.lock();
        if !ids.iter().any(|id| id == sandbox_id) {
            ids.push(sandbox_id.to_string());
        }
    }

    pub fn remove(&self, sandbox_id: &str) {
        self.lock().retain(|id| id != sandbox_id);
    }

    pub fn ids(&self) -> Vec<String> {
        self.lock().clone()
    }
}

/// The engine, the adapter and the client of one check.
pub struct Stack {
    options: Options,
    port: u16,
    seal: SealControl,
    /// The token of each armed worker.
    tokens: Mutex<Vec<Arc<Token>>>,
    dir: PathBuf,
    client: IIIClient,
    vms: Vms,
    parts: Parts,
    /// The boundary that each `sandbox::create` asks for. None: the adapter's default.
    boundary: Option<Boundary>,
}

impl Stack {
    /// A temp dir, then an engine on a free port of 127.0.0.1 with
    /// `iii-calls-record`, then the client of the check. Waits for the
    /// record to answer ([`ENGINE_UP`]).
    pub async fn start(options: &Options) -> Result<Stack, FxError> {
        let dir = options
            .temp_root
            .join(format!("iii-fx-{}", uuid::Uuid::new_v4()));
        let state_dir = dir.join("engine");
        let failed = |message: String| FxError::EngineFailed { message, log: None };
        std::fs::create_dir_all(&state_dir)
            .map_err(|error| failed(format!("{}: {error}", state_dir.display())))?;
        let mut parts = Parts::default();
        parts.dir = Some(dir.clone());
        let port = free_port().map_err(|error| failed(format!("no free port: {error}")))?;
        let mut env: Vec<(OsString, OsString)> = vec![
            ("III_TELEMETRY_ENABLED".into(), "false".into()),
            ("DO_NOT_TRACK".into(), "1".into()),
            ("NO_COLOR".into(), "1".into()),
        ];
        env.extend(options.engine_env.iter().cloned());
        let isolated = Isolated {
            executable: options.iii.clone(),
            cwd: dir.clone(),
            state_dir: state_dir.clone(),
            left_out: not_for_engine(std::env::vars_os(), &options.engine_references),
            env,
        };
        let log = state_dir.join("engine.log");
        let engine =
            match ManagedEngine::start_isolated(&engine_spec(port), NAMESPACE, &isolated).await {
                Ok(engine) => engine,
                Err(error) => {
                    // The temp dir stays: the error points at its log.
                    parts.dir = None;
                    return Err(engine_failed(
                        format!("the engine of the check did not start: {error}"),
                        log,
                    ));
                }
            };
        let seal = engine.seal_control().cloned();
        parts.engine = Some(engine);
        // Without a token each connection is refused: `wait_engine` says so.
        let headers = seal
            .as_ref()
            .and_then(SealControl::check_token)
            .map(|token| {
                HashMap::from([(
                    "Authorization".to_string(),
                    format!("Bearer {}", token.as_str()),
                )])
            });
        let Some(seal) = seal else {
            return Err(failed("the engine of the check has no seal control".into()));
        };
        let client = iii_sdk::register_worker(
            &format!("ws://127.0.0.1:{port}"),
            InitOptions {
                metadata: Some(iii_sdk::iii::WorkerMetadata {
                    name: CLIENT_NAME.to_string(),
                    description: Some("the client of fx::check".to_string()),
                    ..Default::default()
                }),
                headers,
                namespace: Some(NAMESPACE.to_string()),
                identity: WorkerIdentityMode::Explicit,
                ..Default::default()
            },
        );
        parts.client = Some(client.clone());
        let mut stack = Stack {
            options: options.clone(),
            port,
            seal,
            tokens: Mutex::default(),
            dir,
            client,
            vms: parts.vms.clone(),
            parts,
            boundary: None,
        };
        match stack.wait_engine(log).await {
            Ok(()) => Ok(stack),
            Err(error) => {
                stack.parts.dir = None;
                stack.close().await;
                Err(error)
            }
        }
    }

    /// A second engine of this check, with no adapter, that expands no `${VAR}`: a peer runs on it
    /// ([`super::peer`]).
    pub async fn beside(&self) -> Result<Stack, FxError> {
        Stack::start(&Options {
            engine_references: BTreeSet::new(),
            ..self.options.clone()
        })
        .await
    }

    async fn wait_engine(&self, log: PathBuf) -> Result<(), FxError> {
        let deadline = tokio::time::Instant::now() + ENGINE_UP;
        loop {
            if let Some(engine) = &self.parts.engine
                && let crate::process::Outcome::Exited(status) = engine.poll()
            {
                return Err(engine_failed(
                    format!("the engine of the check exited ({status})"),
                    log,
                ));
            }
            if self.client.get_connection_state() == iii_sdk::runtime::IIIConnectionState::Connected
                && self
                    .call("engine::calls::events", json!({ "after": 0 }), TRY)
                    .await
                    .is_ok()
            {
                return Ok(());
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(engine_failed(
                    format!(
                        "the engine of the check did not answer in {} s",
                        ENGINE_UP.as_secs()
                    ),
                    log,
                ));
            }
            tokio::time::sleep(POLL / 2).await;
        }
    }

    /// The port of the client and of the adapter. No VM reaches it.
    pub fn port(&self) -> u16 {
        self.port
    }

    /// The port of the workers of the check: the only one that the policy of a VM opens.
    pub fn guest_port(&self) -> u16 {
        self.seal.sealed_listener().port()
    }

    /// The address of the engine, as the host sees it.
    pub fn url(&self) -> String {
        format!("ws://127.0.0.1:{}", self.port)
    }

    /// Arms `worker` on the listener of the VMs, until the engine ends, and gives its token.
    /// A connection with the token is `worker`, whatever name it says. `entry`: its
    /// configuration entry, the only one that it reaches. `references`: the only `${VAR}`
    /// that expand there.
    pub async fn arm(
        &self,
        worker: &str,
        entry: &str,
        references: Vec<ConfigReference>,
    ) -> Result<Arc<Token>, FxError> {
        let token = Arc::new(Token::new());
        self.admit(worker, entry, references, token.clone()).await?;
        Ok(token)
    }

    /// [`Stack::arm`] with a token that the worker has already, on another engine of the check.
    pub async fn admit(
        &self,
        worker: &str,
        entry: &str,
        references: Vec<ConfigReference>,
        token: Arc<Token>,
    ) -> Result<(), FxError> {
        let failed = |why: String| FxError::EngineFailed {
            message: format!("the engine of the check did not take the worker `{worker}`: {why}"),
            log: Some(self.engine_log()),
        };
        // The entry of the adapter says which images a VM boots.
        for name in [worker, entry] {
            if [ADAPTER, CLIENT_NAME].contains(&name) {
                return Err(FxError::bad(format!(
                    "`{worker}`: the name `{name}` is of the check itself. Give the worker \
                     another name and another `config_name`."
                )));
            }
        }
        let seal_id = SealId::try_from(uuid::Uuid::new_v4().simple().to_string())
            .map_err(|error| failed(error.to_string()))?;
        // No package and no seal: the digests only name this check.
        let digest = ContentDigest::of(seal_id.as_str().as_bytes());
        let request = SealArmRequest {
            control_token: self.seal.secret().clone(),
            namespace: NAMESPACE.to_string(),
            worker: worker.to_string(),
            seal_id,
            generation: digest.clone(),
            package: digest,
            token_hash: TokenHash::of(token.text()),
            fx: None,
            config_name: Some(entry.to_string()),
            config_references: (!references.is_empty()).then_some(references),
            check: true,
            // The check gives the configuration of a worker as its entry.
            config_override: None,
        };
        let request = serde_json::to_value(request).map_err(|error| failed(error.to_string()))?;
        self.call(SEAL_ARM, request, SHORT)
            .await
            .map_err(|error| failed(error.to_string()))?;
        self.tokens
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(token);
        Ok(())
    }

    /// `text` with no token of the check: a worker can print its environment.
    pub fn hide(&self, mut text: String) -> String {
        let tokens = self
            .tokens
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let own = [self.seal.secret()]
            .into_iter()
            .chain(self.seal.check_token());
        let own = own.map(|secret| secret.as_str());
        for token in tokens.iter().map(|token| token.text()).chain(own) {
            if text.contains(token) {
                text = text.replace(token, "[token]");
            }
        }
        text
    }

    /// The temp dir: the engine's cwd, its state and the logs.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn engine_log(&self) -> PathBuf {
        self.dir.join("engine").join("engine.log")
    }

    pub fn adapter_log(&self) -> PathBuf {
        self.dir.join("adapter.log")
    }

    /// The client of the check: it calls the cases and reads the records. A
    /// stream of a call it makes must be bound to it (`bind`).
    pub fn client(&self) -> &IIIClient {
        &self.client
    }

    /// The VMs the cleanup stops.
    pub fn vms(&self) -> &Vms {
        &self.vms
    }

    /// The boundary that each `sandbox::create` asks for.
    pub fn boundary(&self) -> Option<Boundary> {
        self.boundary
    }

    /// Each `sandbox::create` from now on asks for `boundary`.
    pub fn set_boundary(&mut self, boundary: Boundary) {
        self.boundary = Some(boundary);
    }

    /// The pid of the engine, until the cleanup.
    pub fn engine_pid(&self) -> Option<u32> {
        self.parts.engine.as_ref().map(ManagedEngine::pid)
    }

    /// The pid of the adapter, which leads its process group, until the cleanup.
    pub fn adapter_pid(&self) -> Option<u32> {
        self.parts.adapter.as_ref().map(|adapter| adapter.pid)
    }

    /// A call through the client of the check.
    pub async fn call(
        &self,
        function_id: &str,
        payload: Value,
        timeout: Duration,
    ) -> Result<Value, iii_sdk::Error> {
        call(&self.client, function_id, payload, timeout).await
    }

    /// The same, for an answer that the check takes later.
    pub fn start_call(
        &self,
        function_id: &str,
        payload: Value,
        timeout: Duration,
    ) -> JoinHandle<Result<Value, iii_sdk::Error>> {
        let (client, function_id) = (self.client.clone(), function_id.to_string());
        iii_compose_base::task::spawn(
            async move { call(&client, &function_id, payload, timeout).await },
        )
    }

    /// The call of a case: `payload` ([`super::take::Answers::payload`]), with its metadata and
    /// its baggage.
    pub async fn call_case(
        &self,
        case: &Case,
        payload: Value,
        timeout: Duration,
    ) -> Result<Value, iii_sdk::Error> {
        let mut request = request(&case.function, payload, timeout);
        if let Some(metadata) = &case.metadata {
            let metadata = serde_json::to_value(Json::Object(metadata.clone()));
            request = request.metadata(metadata.unwrap_or(Value::Null));
        }
        self.send_case(case, request, timeout).await
    }

    /// Sends the call of a case, with its baggage. It has no function as its caller: the check works in a
    /// task of its own, and not in the handler of `fx::check`.
    pub(super) async fn send_case(
        &self,
        case: &Case,
        request: CallRequestWithMetadata,
        timeout: Duration,
    ) -> Result<Value, iii_sdk::Error> {
        let sent = send(&self.client, request, timeout);
        if case.baggage.is_empty() {
            return sent.await;
        }
        let baggage = case.baggage.iter();
        let baggage: Vec<_> = baggage.map(|(k, v)| (k.as_str(), v.as_str())).collect();
        run_with_baggage(&baggage, sent).await
    }

    /// The call of a case from a connection of its own.
    pub async fn call_from(
        &self,
        connection: &mut Connection,
        case: &Case,
        payload: Value,
        timeout: Duration,
    ) -> Result<Value, iii_sdk::Error> {
        let baggage = case.baggage.iter();
        let baggage: Vec<_> = baggage.map(|(k, v)| (k.as_str(), v.as_str())).collect();
        run_with_baggage(&baggage, connection.call(case, payload, timeout)).await
    }

    /// The `Authorization` of a connection of the check.
    pub(super) fn check_token(&self) -> String {
        let token = self.seal.check_token().map(|token| token.as_str());
        format!("Bearer {}", token.unwrap_or_default())
    }

    /// The configuration of the adapter, then its process; waits until the
    /// router has its info ([`ADAPTER_UP`]), which must list `network.policy`.
    pub async fn start_sandbox(&mut self, sandbox: &Sandbox) -> Result<AdapterInfo, FxError> {
        if self.parts.adapter.is_some() {
            return Err(FxError::NoSandbox(
                "the adapter of the check is already started".into(),
            ));
        }
        self.call(
            "configuration::register",
            json!({
                "id": ADAPTER,
                "name": ADAPTER,
                "description": "adapter configuration of fx::check",
                "schema": { "type": "object" },
                "initial_value": sandbox.configuration(),
            }),
            SHORT,
        )
        .await
        .map_err(|error| FxError::EngineFailed {
            message: format!("the configuration of {ADAPTER}: {error}"),
            log: Some(self.engine_log()),
        })?;

        let log = self.adapter_log();
        let no_sandbox = |what: &str, error: &dyn std::fmt::Display| {
            FxError::NoSandbox(format!("{what} {}: {error}", sandbox.binary.display()))
        };
        let out = std::fs::File::create(&log).map_err(|error| no_sandbox("the log of", &error))?;
        let err = out
            .try_clone()
            .map_err(|error| no_sandbox("the log of", &error))?;
        let mut command = tokio::process::Command::new(&sandbox.binary);
        command
            .current_dir(&self.dir)
            .stdout(out)
            .stderr(err)
            .env("III_URL", self.url())
            .env("III_TELEMETRY_ENABLED", "false")
            .env("DO_NOT_TRACK", "1")
            .env("NO_COLOR", "1");
        for name in NOT_INHERITED
            .iter()
            .chain(iii_registry::credentials::CREDENTIAL_ENV)
        {
            command.env_remove(name);
        }
        // Its environment, never an argument: `ps` shows those to each user of the host.
        if let Some(token) = self.seal.check_token() {
            command.env("III_TOKEN", token.as_str());
        }
        if let Some(home) = &sandbox.home {
            command.env("HOME", home);
        }
        let process = crate::process::spawn_supervised(command)
            .map_err(|error| no_sandbox("cannot start", &error))?;
        self.parts.adapter = Some(process);
        self.wait_adapter().await
    }

    async fn wait_adapter(&self) -> Result<AdapterInfo, FxError> {
        let deadline = tokio::time::Instant::now() + ADAPTER_UP;
        let log = self.adapter_log();
        loop {
            if let Some(adapter) = &self.parts.adapter
                && let crate::process::Outcome::Exited(status) = adapter.poll()
            {
                return Err(FxError::NoSandbox(format!(
                    "the sandbox adapter exited ({status}). Its log, {}:\n{}",
                    log.display(),
                    tail(&log, 12)
                )));
            }
            let info = self
                .call(ROUTER_INFO_ID, json!({}), TRY)
                .await
                .ok()
                .and_then(|reply| serde_json::from_value::<RouterInfo>(reply).ok())
                .and_then(|router| router.info);
            if let Some(info) = info {
                return if info.supports(FEATURE_NETWORK_POLICY) {
                    Ok(info)
                } else {
                    Err(FxError::NoSandbox(no_policy_text(&info)))
                };
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(FxError::NoSandbox(format!(
                    "the sandbox adapter did not connect in {} s. Its log, {}:\n{}",
                    ADAPTER_UP.as_secs(),
                    log.display(),
                    tail(&log, 12)
                )));
            }
            tokio::time::sleep(POLL).await;
        }
    }

    /// Stops each VM (`sandbox::stop` with `wait`), then the adapter's process
    /// group, the client, the engine, and removes the temp dir.
    pub async fn close(mut self) {
        self.parts.close().await;
    }
}

/// What the cleanup owns. Each part is taken once it is stopped, so a cleanup
/// cut short leaves the rest to the drop.
#[derive(Default)]
struct Parts {
    client: Option<IIIClient>,
    vms: Vms,
    adapter: Option<Supervised>,
    engine: Option<ManagedEngine>,
    dir: Option<PathBuf>,
}

impl Parts {
    async fn close(&mut self) {
        if let Some(client) = &self.client
            && self.adapter.is_some()
        {
            for id in self.vms.ids() {
                let _ = call(
                    client,
                    "sandbox::stop",
                    json!({ "sandbox_id": id, "wait": true }),
                    VM_STOP,
                )
                .await;
                self.vms.remove(&id);
            }
        }
        // Its VMs are in its group: what a stop missed goes with it.
        if let Some(adapter) = &self.adapter {
            adapter.stop(STOP_GRACE).await;
        }
        self.adapter = None;
        if let Some(client) = &self.client {
            client.shutdown_async().await;
        }
        self.client = None;
        if let Some(engine) = &self.engine {
            engine.stop(STOP_GRACE).await;
        }
        self.engine = None;
        if let Some(dir) = self.dir.take() {
            let _ = tokio::task::spawn_blocking(move || remove_dir(&dir)).await;
        }
    }

    fn is_empty(&self) -> bool {
        self.client.is_none()
            && self.adapter.is_none()
            && self.engine.is_none()
            && self.dir.is_none()
    }

    /// The cleanup with no runtime. Blocks.
    fn close_blocking(&mut self) {
        if let Some(adapter) = self.adapter.take() {
            adapter.stop_blocking(STOP_GRACE);
        }
        if let Some(client) = self.client.take() {
            client.shutdown();
        }
        if let Some(engine) = self.engine.take() {
            engine.stop_blocking(STOP_GRACE);
        }
        if let Some(dir) = self.dir.take() {
            remove_dir(&dir);
        }
    }
}

impl Drop for Parts {
    fn drop(&mut self) {
        if self.is_empty() {
            return;
        }
        // At once, so the VMs stop even when this process ends soon.
        if let Some(adapter) = &self.adapter {
            terminate(adapter);
        }
        let rest = Arc::new(Mutex::new(std::mem::take(self)));
        let on_thread = rest.clone();
        let spawned = std::thread::Builder::new()
            .name("iii-fx-cleanup".into())
            .spawn(move || lock(&on_thread).close_blocking());
        // No thread: here, though it blocks.
        if spawned.is_err() {
            lock(&rest).close_blocking();
        }
    }
}

/// SIGTERM to the adapter's group, with no wait. The adapter stops its VMs on it.
#[cfg(unix)]
fn terminate(process: &Supervised) {
    use crate::process::unix::{is_running, is_same_process, signal_group};
    if is_running(process.pid) && is_same_process(process.pid, &process.birth) {
        signal_group(process.pgid, nix::sys::signal::Signal::SIGTERM);
    }
}

#[cfg(not(unix))]
fn terminate(_process: &Supervised) {}

fn lock(parts: &Mutex<Parts>) -> std::sync::MutexGuard<'_, Parts> {
    parts
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn remove_dir(dir: &Path) {
    let _ = std::fs::remove_dir_all(dir);
}

async fn call(
    client: &IIIClient,
    function_id: &str,
    payload: Value,
    timeout: Duration,
) -> Result<Value, iii_sdk::Error> {
    send(client, request(function_id, payload, timeout), timeout).await
}

fn request(function_id: &str, payload: Value, timeout: Duration) -> CallRequestWithMetadata {
    CallRequest {
        function_id: function_id.to_string(),
        payload,
        action: None,
        timeout_ms: Some(timeout.as_millis() as u64),
    }
    .into()
}

async fn send(
    client: &IIIClient,
    request: CallRequestWithMetadata,
    timeout: Duration,
) -> Result<Value, iii_sdk::Error> {
    match tokio::time::timeout(timeout + Duration::from_secs(5), client.call(request)).await {
        Ok(result) => result,
        Err(_) => Err(iii_sdk::Error::Timeout),
    }
}

fn free_port() -> std::io::Result<u16> {
    Ok(std::net::TcpListener::bind(("127.0.0.1", 0))?
        .local_addr()?
        .port())
}

/// The engine of the check: the worker manager on `port`, the record of
/// calls, and the router bound to the adapter in [`NAMESPACE`].
fn engine_spec(port: u16) -> EngineSpec {
    let manager = serde_yaml::Mapping::from_iter([
        ("host".into(), "127.0.0.1".into()),
        ("port".into(), serde_yaml::Value::Number(port.into())),
    ]);
    EngineSpec {
        url: format!("ws://127.0.0.1:{port}"),
        registration_namespace_grace_ms: None,
        observers: None,
        workers: [
            (
                "iii-worker-manager".to_string(),
                serde_yaml::Value::Mapping(manager),
            ),
            ("iii-calls-record".to_string(), serde_yaml::Value::Null),
        ]
        .into(),
        sandbox: Some(SandboxSpec {
            adapter: ADAPTER.to_string(),
            namespace: Some(NAMESPACE.to_string()),
        }),
    }
}

fn engine_failed(message: String, log: PathBuf) -> FxError {
    FxError::EngineFailed {
        message: format!("{message}. Its log, {}:\n{}", log.display(), tail(&log, 12)),
        log: Some(log),
    }
}

fn no_policy_text(info: &AdapterInfo) -> String {
    format!(
        "the sandbox adapter {} {} (contract {}.{}) does not announce `{FEATURE_NETWORK_POLICY}`. \
         fx::check needs {ADAPTER} 0.5.4 or later; set {ADAPTER_ENV} to such a build.",
        info.adapter, info.adapter_version, info.contract.major, info.contract.minor
    )
}

/// The last `lines` lines of a log, or a note when it cannot be read.
pub fn tail(path: &Path, lines: usize) -> String {
    match std::fs::read(path) {
        Ok(bytes) => {
            let text = String::from_utf8_lossy(&bytes);
            let all: Vec<&str> = text
                .lines()
                .filter(|line| !line.trim().is_empty())
                .collect();
            all[all.len().saturating_sub(lines)..].join("\n")
        }
        Err(error) => format!("({error})"),
    }
}

// ---------------------------------------------------------------------------
// The records, page by page
// ---------------------------------------------------------------------------

/// A reply of `engine::calls::events` or `sandbox::network::events`.
#[derive(Clone, Debug, Deserialize)]
pub struct Page<E> {
    pub events: Vec<E>,
    pub next: u64,
    #[serde(default)]
    pub dropped: u64,
}

/// Every event after `*after`, page by page, until a page has none. A page
/// that says the record dropped events is [`FxError::RecordLost`].
pub async fn read_pages<E, F, Fut>(
    record: &str,
    after: &mut u64,
    mut fetch: F,
) -> Result<Vec<E>, FxError>
where
    F: FnMut(u64) -> Fut,
    Fut: Future<Output = Result<Page<E>, FxError>>,
{
    let mut out = Vec::new();
    loop {
        let page = fetch(*after).await?;
        if page.dropped > 0 {
            return Err(FxError::RecordLost {
                record: record.to_string(),
                count: page.dropped,
            });
        }
        if page.events.is_empty() {
            return Ok(out);
        }
        let moved = page.next > *after;
        *after = page.next.max(*after);
        out.extend(page.events);
        if !moved {
            return Ok(out);
        }
    }
}

/// One event of `engine::calls::events`, as the engine writes it
/// (`engine/src/workers/calls_record`).
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum CallEvent {
    Register(Registered),
    Release(Registered),
    Observe(Observed),
    Call(RecordedCall),
    Attempt(Attempt),
    Denied(Denied),
    Made(Made),
    Deliver(Delivery),
    Unrouted(Unrouted),
    Rejected(Rejected),
    Refused(Refused),
    Sent(Sent),
    /// A kind that this check does not know: [`Refusals::unread`].
    #[serde(other)]
    Other,
}

/// Who had a function at the time of an event.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Host {
    Engine,
    Worker(String),
}

/// A worker of the check sent a message that can have no other event.
#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct Sent {
    pub worker: String,
    /// The `type` of the message.
    pub message: String,
    /// The call that it answers.
    #[serde(default)]
    pub invocation_id: Option<String>,
}

/// The messages that answer another worker: a call, or an observer.
const ANSWERS: [&str; 2] = ["invocationresult", "observerack"];

/// The worker that made an observer.
#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct ObservingWorker {
    pub worker: String,
    #[serde(default)]
    pub proof: Option<Proof>,
}

/// A worker made an observer.
#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct Observed {
    pub worker: String,
    #[serde(default)]
    pub proof: Option<Proof>,
    /// The observed function.
    pub function_id: String,
    pub target_function_id: String,
    #[serde(default)]
    pub target_host: Option<Host>,
}

/// The engine called the target of an observer.
#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct Delivery {
    #[serde(default)]
    pub at_ms: u64,
    /// The observer's target.
    pub function_id: String,
    #[serde(default)]
    pub namespace: String,
    #[serde(default)]
    pub host: Option<Host>,
    pub observer: String,
    pub observing: ObservingWorker,
    /// The observed function.
    pub source_function_id: String,
}

/// How the engine knows who a connection is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Proof {
    /// The token of a worker that this check armed.
    RunToken,
    /// The token of the check's client and adapter.
    CheckToken,
}

/// A worker registered a function, or has it no more.
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
pub struct Registered {
    pub function_id: String,
    /// The worker's name, or its connection id before it has one.
    pub worker: String,
    #[serde(default)]
    pub namespace: String,
    #[serde(default)]
    pub owner_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proof: Option<Proof>,
}

/// A worker called a function, or called through an observer.
#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct RecordedCall {
    #[serde(default)]
    pub at_ms: u64,
    /// Through an observer: the observer's target.
    pub function_id: String,
    #[serde(default)]
    pub namespace: String,
    /// None: nobody had the function.
    #[serde(default)]
    pub host: Option<Host>,
    /// What the payload names. The engine of a check gives nothing else of it.
    #[serde(default, deserialize_with = "payload_names")]
    pub payload: PayloadNames,
    /// The id that the worker answers. None: nobody waits for the answer.
    #[serde(default)]
    pub invocation_id: Option<String>,
    pub caller: Caller,
    /// Through an observer: its id.
    #[serde(default)]
    pub observer: Option<String>,
    /// Through an observer: the worker that made it.
    #[serde(default)]
    pub observing: Option<ObservingWorker>,
    /// Through an observer: the [`Attempt`] of it.
    #[serde(default)]
    pub attempt: Option<u64>,
    /// The place in the list of `engine::calls::set` of the mock that answered.
    #[serde(default)]
    pub mock: Option<usize>,
    /// The check made it fail, and the engine did not get it: see [`super::call_faults`].
    #[serde(skip)]
    pub stopped: bool,
}

impl RecordedCall {
    /// The check called the function of a case through its own observer, and has the answer.
    fn is_case(&self) -> bool {
        let observing = self.observing.as_ref();
        self.caller.function_id.as_deref() == Some(caller::SOURCE)
            && observing.is_some_and(|by| by.proof == Some(Proof::CheckToken))
    }
}

/// The parts of a payload that the seal warning reads: see [`EngineCall`].
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PayloadNames {
    pub id: Option<String>,
    pub function_id: Option<String>,
    /// A value that is not a text is kept as its JSON.
    pub namespace: Option<String>,
}

fn payload_names<'de, D: serde::Deserializer<'de>>(payload: D) -> Result<PayloadNames, D::Error> {
    let payload = Value::deserialize(payload)?;
    let text = |key: &str| payload.get(key).and_then(Value::as_str).map(str::to_string);
    Ok(PayloadNames {
        id: text("id"),
        function_id: text("function_id"),
        namespace: payload
            .get("namespace")
            .filter(|namespace| !namespace.is_null())
            .map(|namespace| text("namespace").unwrap_or_else(|| namespace.to_string())),
    })
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct Caller {
    pub worker: String,
    #[serde(default)]
    pub proof: Option<Proof>,
    /// The function whose handler made the call. Through an observer: the
    /// observed function.
    #[serde(default)]
    pub function_id: Option<String>,
}

/// A worker sent a call through an observer, or a message for which the engine calls a function
/// (`why`). The engine writes it before it looks for the observer or the function, and says in a
/// [`RecordedCall`], a [`Made`] or a [`Denied`] what came of it.
#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct Attempt {
    pub attempt: u64,
    #[serde(default)]
    pub observer: Option<String>,
    #[serde(default)]
    pub why: Option<String>,
    /// `function_id` is the word of the worker's SDK.
    pub caller: Caller,
}

/// The engine itself called a function of a worker, or one that nobody has: the queue provider
/// for an `enqueue`, a hook.
#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct Made {
    pub function_id: String,
    #[serde(default)]
    pub namespace: String,
    #[serde(default)]
    pub host: Option<Host>,
    /// Why the engine called it. For the text only.
    #[serde(default)]
    pub why: String,
    /// For whom. None: the engine does not know.
    #[serde(default)]
    pub caller: Option<Caller>,
    #[serde(default)]
    pub attempt: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct Denied {
    pub attempt: u64,
    pub code: String,
}

/// The engine refused a call of a private function: no function got it. Only the engine writes
/// it, and a worker that answers `FORBIDDEN` makes none.
#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct Unrouted {
    pub function_id: String,
    /// Of the caller.
    #[serde(default)]
    pub proof: Option<Proof>,
}

/// The engine refused a registration of a worker.
#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct Rejected {
    pub worker: String,
    #[serde(default)]
    pub function_id: Option<String>,
    pub code: String,
}

/// The reader of `engine::calls::events`. It keeps each registration and
/// refusal it reads, and gives back the calls.
#[derive(Clone, Debug, Default)]
pub struct CallsReader {
    after: u64,
    /// For each bare function ID, the latest publication by each exact
    /// (namespace, worker) pair. Different pairs are ambiguous, not replacements.
    registered: IndexMap<String, BTreeMap<(String, String), Publication>>,
    /// The workers with an observer that calls a function of somebody else.
    sending: BTreeSet<String>,
    /// The cases run: what a worker registers, releases or observes from now on is an
    /// [`Act`]. Before them it is of the start, which interface.json does not list.
    started: bool,
    /// The workers of which the engine refused a client.
    rejected: BTreeSet<String>,
    refusals: Refusals,
    /// The function that the check calls now ([`Refused::during`]).
    during: Option<String>,
    /// The engine refused that call.
    unrouted: bool,
    /// The function of the last case that ended ([`Act::after`]).
    ended: Option<String>,
    /// The attempts of the workers of the run that the record does not decide yet.
    attempts: BTreeMap<u64, Attempt>,
    /// The time of the first call of each observer, and how many, by its id and its target.
    events: BTreeMap<(String, String), (u64, u64)>,
    /// The calls of a [`Self::read`] that did not end.
    unread: Vec<RecordedCall>,
    /// The ids of the observers of the check ([`super::observe`]).
    watching: BTreeSet<String>,
    /// The calls that a worker answered in this case, by the worker.
    answered: BTreeSet<(String, String)>,
    /// The calls of the check in this case: the function of a worker, and the id.
    asked: Vec<(String, String)>,
    /// The ids of the calls of earlier cases with no answer until now: their function can still run.
    open: BTreeMap<String, SlowCase>,
    /// How many events are of each worker, and how many calls went to it.
    traffic: BTreeMap<String, Traffic>,
    /// How many observers each worker made, by the observed function and its target.
    observers: BTreeMap<(String, String, String), u64>,
    /// A step in which the check can close the connections of a worker.
    cut: Option<Cut>,
}

/// What a worker had before a step in which the check can close its connections. The worker comes
/// back, and its SDK registers and observes the same again: that is no act of it.
#[derive(Clone, Debug, Default)]
struct Cut {
    worker: String,
    functions: BTreeSet<String>,
    observers: BTreeMap<(String, String, String), u64>,
    /// How many times it registered each function since then.
    registered: BTreeMap<String, u64>,
    acts: Vec<Act>,
}

/// What a worker did on an engine, in events of the record.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Traffic {
    /// It called, observed, registered, or ended one of them, also when the engine refused it, or
    /// it reported a call of its own function to the observers.
    pub sent: u64,
    /// Another worker, or an observer, called a function of it or made an observer of one, or it
    /// answered.
    pub got: u64,
}

/// An observer in `engine::observers::list`.
#[derive(Clone, Debug, Deserialize)]
struct ListedObserver {
    id: String,
    /// The observed function.
    function_id: String,
    target: ListedTarget,
    state: String,
    /// Why it has this state.
    #[serde(default)]
    reason: Option<ListedReason>,
    created_at_ms: u64,
    /// Its calls until now.
    fires: u64,
    /// The ones that failed, by reason.
    activation_failures: BTreeMap<String, u64>,
}

#[derive(Clone, Debug, Deserialize)]
struct ListedReason {
    code: String,
    message: String,
}

#[derive(Clone, Debug, Deserialize)]
struct ListedTarget {
    function_id: String,
}

const EVENT_LOST: &str = "the engine no longer has the observer that called it, so the check cannot see how the call ended";

#[derive(Clone, Debug, Default)]
struct Publication {
    connection: Option<String>,
    /// The worker has the function no more.
    released: bool,
}

impl CallsReader {
    pub fn new() -> Self {
        Self::default()
    }

    /// The calls since the last read. The engine decides an [`Attempt`] at once, in another
    /// task: this waits until none is open, so a call is read in the step of its attempt. When the
    /// caller stops it, no call is lost: see [`Self::unread`].
    pub async fn read(&mut self, client: &IIIClient) -> Result<Vec<RecordedCall>, FxError> {
        self.read_with(|after| calls_page(client, after)).await
    }

    async fn read_with<F, Fut>(&mut self, mut fetch: F) -> Result<Vec<RecordedCall>, FxError>
    where
        F: FnMut(u64) -> Fut,
        Fut: Future<Output = Result<Page<CallEvent>, FxError>>,
    {
        for _ in 0..DECIDE_TRIES {
            let mut after = self.after;
            let events = read_pages("engine::calls::events", &mut after, &mut fetch).await?;
            self.after = after;
            let calls = self.take(events);
            self.unread.extend(calls);
            if self.attempts.is_empty() {
                break;
            }
            tokio::time::sleep(DECIDE).await;
        }
        Ok(self.unread())
    }

    /// How far it read the record: more, when the engine recorded something since.
    pub fn position(&self) -> u64 {
        self.after
    }

    /// All the traffic of `worker` until now.
    pub fn traffic(&self, worker: &str) -> Traffic {
        self.traffic.get(worker).copied().unwrap_or_default()
    }

    fn count(&mut self, event: &CallEvent) {
        let host = |host: &Option<Host>| match host {
            Some(Host::Worker(worker)) => Some(worker.clone()),
            Some(Host::Engine) | None => None,
        };
        // Who sent it, and who got it.
        let (sent, got) = match event {
            CallEvent::Register(row) | CallEvent::Release(row) => (Some(row.worker.clone()), None),
            CallEvent::Observe(row) => (Some(row.worker.clone()), None),
            CallEvent::Attempt(row) => (Some(row.caller.worker.clone()), None),
            CallEvent::Refused(row) => (row.worker.clone(), None),
            CallEvent::Rejected(row) => (Some(row.worker.clone()), None),
            CallEvent::Sent(row) if ANSWERS.contains(&row.message.as_str()) => {
                (None, Some(row.worker.clone()))
            }
            CallEvent::Sent(row) => (Some(row.worker.clone()), None),
            CallEvent::Call(row) => (Some(row.caller.worker.clone()), host(&row.host)),
            CallEvent::Made(row) => (None, host(&row.host)),
            CallEvent::Deliver(row) => (None, host(&row.host)),
            // The `attempt` or the `call` event of it counts.
            CallEvent::Denied(_) | CallEvent::Unrouted(_) => return,
            // The check has an error for it.
            CallEvent::Other => return,
        };
        if let Some(worker) = sent {
            self.traffic.entry(worker).or_default().sent += 1;
        }
        if let Some(worker) = got {
            self.traffic.entry(worker).or_default().got += 1;
        }
    }

    /// Reads until the worker of `function` answered each of `ids`, whose caller left, or until `limit`.
    /// What the workers called, and whether it did.
    pub async fn read_to_answer(
        &mut self,
        client: &IIIClient,
        (function, ids): (&str, &[String]),
        limit: Duration,
    ) -> Result<(Vec<RecordedCall>, bool), FxError> {
        let by = self.publication(function).map(|(_, worker, _)| worker);
        let by = by.unwrap_or_default().to_string();
        let end = tokio::time::Instant::now() + limit;
        let mut calls = Vec::new();
        loop {
            calls.extend(self.read(client).await?);
            let answered = |id: &String| self.answered.contains(&(by.clone(), id.clone()));
            let is_answered = ids.iter().all(answered);
            if is_answered || tokio::time::Instant::now() >= end {
                return Ok((calls, is_answered));
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    /// The calls of a read that its caller stopped.
    pub fn unread(&mut self) -> Vec<RecordedCall> {
        std::mem::take(&mut self.unread)
    }

    /// Keeps the registrations and the refusals; returns the calls. A connection that no
    /// token explains is a stranger, never dropped.
    pub fn take(&mut self, events: Vec<CallEvent>) -> Vec<RecordedCall> {
        let mut calls = Vec::new();
        for event in events {
            self.count(&event);
            match event {
                CallEvent::Register(registered) => match registered.proof {
                    Some(Proof::RunToken) => {
                        self.hand_over(&registered);
                        let of_cut = self.cut.as_mut();
                        if let Some(cut) = of_cut.filter(|cut| cut.worker == registered.worker) {
                            let id = registered.function_id.clone();
                            *cut.registered.entry(id).or_default() += 1;
                        }
                        if !self.has(&registered.worker, &registered.function_id) {
                            self.act(
                                Did::Registered,
                                registered.worker.clone(),
                                registered.function_id.clone(),
                            );
                        }
                        self.record(registered);
                    }
                    // The adapter: no worker of the run.
                    Some(Proof::CheckToken) => {}
                    None => self.stranger(registered.worker, registered.function_id, true),
                },
                CallEvent::Release(released) => {
                    if released.proof == Some(Proof::RunToken) {
                        self.release(released);
                    }
                }
                CallEvent::Observe(observed) => match observed.proof {
                    Some(Proof::RunToken) => self.observe(observed),
                    Some(Proof::CheckToken) => {}
                    None => self.stranger(observed.worker, observed.target_function_id, false),
                },
                CallEvent::Call(call) if call.caller.proof.is_none() => {
                    self.stranger(call.caller.worker, call.function_id, false);
                }
                CallEvent::Call(call) => {
                    self.explain(&call);
                    let is_asked = call.caller.proof == Some(Proof::CheckToken)
                        && call.mock.is_none()
                        && self.is_worker_function(&call.function_id);
                    if let Some(id) = call.invocation_id.as_ref().filter(|_| is_asked) {
                        self.asked.push((call.function_id.clone(), id.clone()));
                    }
                    calls.push(call);
                }
                CallEvent::Attempt(row) => match row.caller.proof {
                    Some(Proof::RunToken) => {
                        self.attempts.insert(row.attempt, row);
                    }
                    Some(Proof::CheckToken) => {}
                    None => {
                        let what = row.observer.or(row.why).unwrap_or_default();
                        self.stranger(row.caller.worker, what, false);
                    }
                },
                CallEvent::Denied(row) => {
                    if let Some(attempt) = self.attempts.remove(&row.attempt) {
                        let code = row.code;
                        // The engine denies its own call only for an `enqueue`.
                        let did = match attempt.why {
                            None => Did::Denied { code },
                            Some(_) => Did::NotQueued { code },
                        };
                        self.through(attempt.caller, did);
                    }
                }
                CallEvent::Made(made) => calls.extend(self.made(made)),
                CallEvent::Deliver(delivery) if delivery.observing.proof.is_none() => {
                    self.stranger(delivery.observing.worker, delivery.function_id, false);
                }
                CallEvent::Deliver(delivery) => calls.push(RecordedCall {
                    at_ms: delivery.at_ms,
                    function_id: delivery.function_id,
                    namespace: delivery.namespace,
                    host: delivery.host,
                    payload: PayloadNames::default(),
                    invocation_id: None,
                    caller: Caller {
                        worker: ENGINE_CALLER.to_string(),
                        proof: None,
                        function_id: Some(delivery.source_function_id),
                    },
                    observer: Some(delivery.observer),
                    observing: Some(delivery.observing),
                    attempt: None,
                    mock: None,
                    stopped: false,
                }),
                // The check calls one function at a time. A refused call of a worker is a
                // `call` too.
                CallEvent::Unrouted(row) => {
                    self.unrouted |= row.proof == Some(Proof::CheckToken)
                        && self.during.as_ref() == Some(&row.function_id);
                }
                CallEvent::Rejected(rejected) => self.reject(rejected),
                CallEvent::Refused(refused) => self.refusals.add(Refused {
                    during: self.during.clone(),
                    ..refused
                }),
                // For [`Self::read_to_answer`]. [`Self::traffic`] counts it.
                CallEvent::Sent(sent) => {
                    if let Some(id) = &sent.invocation_id {
                        self.open.remove(id);
                    }
                    let answer = sent.invocation_id.map(|id| (sent.worker, id));
                    self.answered.extend(answer);
                }
                CallEvent::Other => self.refusals.unread = true,
            }
        }
        for call in calls.iter().filter(|call| !call.is_case()) {
            if let Some(observer) = &call.observer {
                let key = (observer.clone(), call.function_id.clone());
                self.events.entry(key).or_insert((call.at_ms, 0)).1 += 1;
            }
        }
        calls
    }

    /// Asks the engine how the calls of the observers ended, for [`Refusals::events`].
    pub async fn read_events(&mut self, client: &IIIClient) -> Result<(), FxError> {
        let failed = |why: String| FxError::EngineFailed {
            message: format!("engine::observers::list: {why}"),
            log: None,
        };
        let reply = call(client, "engine::observers::list", json!({}), SHORT).await;
        let mut reply = reply.map_err(|error| failed(error.to_string()))?;
        let listed: Vec<ListedObserver> = serde_json::from_value(reply["observers"].take())
            .map_err(|error| failed(error.to_string()))?;
        self.ended_events(&listed);
        Ok(())
    }

    fn ended_events(&mut self, listed: &[ListedObserver]) {
        let mut out = BTreeMap::new();
        for ((id, target), &(first, calls)) in &self.events {
            // A new observer can have the id of an old one, and has none of its failures.
            let mut same = listed
                .iter()
                .filter(|o| o.id == *id && o.target.function_id == *target);
            if !same.any(|o| o.created_at_ms <= first && o.fires >= calls) {
                out.insert(target.clone(), EVENT_LOST.to_string());
            }
        }
        for observer in listed {
            if let Some(reason) = observer.activation_failures.keys().next() {
                let why = format!("a call of its observer failed with `{reason}`");
                out.insert(observer.target.function_id.clone(), why);
            }
        }
        self.refusals.events = out;
        // The hook of the worker can refuse an observer that it took.
        let refused = listed
            .iter()
            .filter(|o| o.state == "error" && self.watching.contains(&o.id));
        self.refusals.unobserved = refused
            .map(|observer| {
                let why = observer.reason.as_ref();
                let why = why.map(|why| format!("{}: {}", why.code, why.message));
                (observer.function_id.clone(), why.unwrap_or_default())
            })
            .collect();
    }

    /// What the engine refuses from now on, and each [`Act`], is of a case of `function`.
    pub fn during(&mut self, function: Option<&str>) {
        self.undecided();
        self.started |= function.is_some();
        match std::mem::replace(&mut self.during, function.map(str::to_string)) {
            Some(ended) => self.ended = Some(ended),
            // A second call in a step can come at the time of the answer to the first one.
            None => {
                self.answered.clear();
                self.asked.clear();
            }
        }
        self.unrouted = false;
    }

    /// The calls of the check to `function` in this case that no worker answered until now.
    pub fn not_answered(&self, function: &str) -> Vec<String> {
        let asked = self.asked.iter().filter(|(of, _)| of == function);
        let is_open = |id: &&String| !self.answered.iter().any(|(_, answered)| answered == *id);
        asked.map(|(_, id)| id).filter(is_open).cloned().collect()
    }

    /// The case ends, and the function of these calls can still run.
    pub fn leave_open(&mut self, ids: Vec<String>, case: &SlowCase) {
        let ids = ids.into_iter().map(|id| (id, case.clone()));
        self.open.extend(ids);
    }

    /// An earlier case whose function can still run.
    pub fn still_open(&self) -> Option<SlowCase> {
        self.open.values().next().cloned()
    }

    /// The check made the observer `id`, which calls [`EVENTS`].
    pub fn watch(&mut self, id: &str) {
        self.watching.insert(id.to_string());
    }

    /// The call goes to the check itself, which answers it and does nothing.
    fn to_the_check(&self, call: &RecordedCall) -> bool {
        let observer = call.observer.as_ref();
        call.function_id == EVENTS
            && call.observing.as_ref().and_then(|by| by.proof) == Some(Proof::CheckToken)
            && observer.is_some_and(|id| self.watching.contains(id))
    }

    /// A call through an observer: its attempt was in this case, and a worker of the run or the
    /// check made the observer. Else the check does not know whose call it is.
    fn explain(&mut self, call: &RecordedCall) {
        if call.observer.is_none() || call.caller.proof != Some(Proof::RunToken) {
            return;
        }
        let known = call.attempt.and_then(|at| self.attempts.remove(&at));
        let by = call.observing.as_ref().and_then(|by| by.proof);
        let known_maker = by == Some(Proof::RunToken) || self.to_the_check(call);
        if call.attempt.is_none() || !known_maker {
            let caller = known.map_or_else(|| call.caller.clone(), |known| known.caller);
            self.through(caller, Did::Undecided);
        }
    }

    /// A call that the engine made for a worker of the run is a call of that worker, as a direct
    /// one. When the record does not say for whom, or not in which case the worker asked for it,
    /// it can be of each function.
    fn made(&mut self, made: Made) -> Option<RecordedCall> {
        if let Some(attempt) = made.attempt {
            self.attempts.remove(&attempt);
        }
        let proof = made.caller.as_ref().map(|by| by.proof);
        match (proof, made.attempt) {
            // The check itself.
            (Some(Some(Proof::CheckToken)), _) => return None,
            (Some(None), _) => {
                let worker = made.caller.map(|by| by.worker).unwrap_or_default();
                self.stranger(worker, made.function_id, false);
                return None;
            }
            (Some(Some(Proof::RunToken)), Some(_)) => {}
            (None, _) | (_, None) => {
                self.refusals.add_act(Act {
                    did: Did::Made { why: made.why },
                    worker: made
                        .caller
                        .as_ref()
                        .map(|by| by.worker.clone())
                        .unwrap_or_default(),
                    function_id: made.function_id.clone(),
                    during: self.during.clone(),
                    after: self.ended.clone().filter(|_| self.during.is_none()),
                });
            }
        }
        Some(RecordedCall {
            at_ms: 0,
            function_id: made.function_id,
            namespace: made.namespace,
            host: made.host,
            payload: PayloadNames::default(),
            invocation_id: None,
            caller: made.caller?,
            observer: None,
            observing: None,
            attempt: None,
            mock: None,
            stopped: false,
        })
    }

    /// The attempts that the record does not decide until now. What it says later is in another
    /// case.
    pub fn undecided(&mut self) {
        for attempt in std::mem::take(&mut self.attempts).into_values() {
            self.through(attempt.caller, Did::Undecided);
        }
    }

    /// Also at the start: the engine refuses or loses it, so no list has it.
    fn through(&mut self, caller: Caller, did: Did) {
        self.refusals.add_act(Act {
            did,
            worker: caller.worker,
            function_id: caller.function_id.unwrap_or_default(),
            during: self.during.clone(),
            after: self.ended.clone().filter(|_| self.during.is_none()),
        });
    }

    /// The engine refused the call of the check since [`Self::during`], as the events read
    /// until now say: no function got it.
    pub fn unrouted(&self) -> bool {
        self.unrouted
    }

    /// Another worker of the run had the function until now: a call of it before this is no
    /// call of the new one, and no list can say both.
    fn hand_over(&mut self, registered: &Registered) {
        let owners = self.registered.get(&registered.function_id);
        let mut owners = owners.into_iter().flat_map(|by| by.keys());
        if let Some((_, owner)) = owners.find(|(_, owner)| *owner != registered.worker) {
            self.refusals.add_taken(Taken {
                function_id: registered.function_id.clone(),
                owner: owner.clone(),
                worker: registered.worker.clone(),
                released: true,
            });
        }
    }

    /// `worker` has the function now.
    fn has(&self, worker: &str, function_id: &str) -> bool {
        self.registered.get(function_id).is_some_and(|by| {
            by.iter()
                .any(|((_, owner), publication)| owner == worker && !publication.released)
        })
    }

    fn act(&mut self, did: Did, worker: String, function_id: String) {
        if !self.started {
            return;
        }
        let act = Act {
            did,
            worker,
            function_id,
            during: self.during.clone(),
            after: self.ended.clone().filter(|_| self.during.is_none()),
        };
        match &mut self.cut {
            Some(cut) if cut.worker == act.worker => cut.acts.push(act),
            _ => self.refusals.add_act(act),
        }
    }

    /// Starts a step in which the check can close the connections of `worker`.
    pub fn open_cut(&mut self, worker: &str) {
        self.cut = Some(Cut {
            worker: worker.to_string(),
            functions: self.functions_of(worker),
            observers: self.observers.clone(),
            ..Cut::default()
        });
    }

    /// The worker of the cut registered each function that it had again, after each of the
    /// `restarts` closes, and has it.
    pub fn is_back(&self, restarts: u64) -> bool {
        let Some(cut) = &self.cut else {
            return true;
        };
        let again = |id: &String| cut.registered.get(id).copied().unwrap_or_default();
        cut.functions
            .iter()
            .all(|id| again(id) >= restarts && self.has(&cut.worker, id))
    }

    /// Ends the step, with `restarts` closes of the connections in it. For each one, the end and
    /// the start of a function that the worker had and has are no acts, and an observer that it
    /// had can be there again. Each act more stays.
    pub fn close_cut(&mut self, restarts: u64) {
        let Some(cut) = self.cut.take() else {
            return;
        };
        let mut left: BTreeMap<(bool, String), u64> = BTreeMap::new();
        for act in cut.acts {
            let id = &act.function_id;
            let is_again = match &act.did {
                Did::Registered | Did::Released => {
                    let of = (matches!(act.did, Did::Registered), id.clone());
                    let left = left.entry(of).or_insert(restarts);
                    let is_again = *left > 0;
                    *left = left.saturating_sub(1);
                    is_again && cut.functions.contains(id) && self.has(&cut.worker, id)
                }
                Did::Observed { target } => {
                    let key = (cut.worker.clone(), id.clone(), target.clone());
                    let made = self.observers.get(&key).copied().unwrap_or_default();
                    let before = cut.observers.get(&key).copied().unwrap_or_default();
                    made <= before.saturating_mul(restarts.saturating_add(1))
                }
                _ => false,
            };
            if !is_again {
                self.refusals.add_act(act);
            }
        }
        // The ones of the last close took the place of the ones before.
        for (key, before) in &cut.observers {
            if key.0 == cut.worker
                && let Some(made) = self.observers.get_mut(key)
            {
                *made = made
                    .saturating_sub(before.saturating_mul(restarts))
                    .max(*before);
            }
        }
    }

    /// A call that the check stopped, as a line of the record: the engine did not see it.
    /// `of_engine`: the engine itself has the function.
    pub fn stopped(&self, worker: &str, call: &Stopped, of_engine: bool) -> RecordedCall {
        let owner = self.publication(&call.function_id);
        let owner = owner.map(|(namespace, owner, _)| (namespace, Host::Worker(owner.into())));
        let (namespace, host) = match owner {
            Some((namespace, host)) => (Some(namespace), Some(host)),
            None => (None, of_engine.then_some(Host::Engine)),
        };
        RecordedCall {
            at_ms: call.at_ms,
            function_id: call.function_id.clone(),
            namespace: call
                .namespace
                .as_deref()
                .or(namespace)
                .unwrap_or(NAMESPACE)
                .to_string(),
            host,
            payload: payload_names(&call.payload).unwrap_or_default(),
            invocation_id: call.invocation_id.clone(),
            caller: Caller {
                worker: worker.to_string(),
                proof: Some(Proof::RunToken),
                function_id: call.caller_function.clone(),
            },
            observer: None,
            observing: None,
            attempt: None,
            mock: None,
            stopped: true,
        }
    }

    fn release(&mut self, released: Registered) {
        let publications = self.registered.get_mut(&released.function_id);
        let key = (released.namespace, released.worker.clone());
        if let Some(publication) = publications.and_then(|by| by.get_mut(&key)) {
            publication.released = true;
        }
        self.act(Did::Released, released.worker, released.function_id);
    }

    fn observe(&mut self, observed: Observed) {
        if observed.target_host.as_ref() != Some(&Host::Worker(observed.worker.clone())) {
            self.sending.insert(observed.worker.clone());
        }
        let key = (
            observed.worker.clone(),
            observed.function_id.clone(),
            observed.target_function_id.clone(),
        );
        *self.observers.entry(key).or_default() += 1;
        let did = Did::Observed {
            target: observed.target_function_id,
        };
        self.act(did, observed.worker, observed.function_id);
    }

    /// An observer of `worker` calls a function of somebody else: it runs after the call that
    /// it observes, and nobody waits for it.
    pub fn sends(&self, worker: &str) -> bool {
        self.sending.contains(worker)
    }

    /// An id that another worker of the run has is no second client of this one, and what a
    /// check does not allow is in [`Self::refusals`].
    fn reject(&mut self, rejected: Rejected) {
        if matches!(rejected.code.as_str(), FORBIDDEN | NAMESPACE_FORBIDDEN) {
            return;
        }
        let owner = rejected
            .function_id
            .as_ref()
            .and_then(|function_id| self.registered.get_key_value(function_id))
            .and_then(|(function_id, owners)| {
                let mut owners = owners.keys().map(|(_, by)| by);
                let first = owners.next()?;
                (*first != rejected.worker && owners.next().is_none()).then(|| Taken {
                    function_id: function_id.clone(),
                    owner: first.clone(),
                    worker: rejected.worker.clone(),
                    released: false,
                })
            });
        match owner {
            Some(taken) => self.refusals.add_taken(taken),
            None => {
                self.rejected.insert(rejected.worker);
            }
        }
    }

    fn stranger(&mut self, worker: String, function_id: String, registered: bool) {
        self.refusals.add_stranger(Stranger {
            worker,
            function_id,
            registered,
        });
    }

    /// What the engine refused to the workers of the run, and the strangers.
    pub fn refusals(&self) -> &Refusals {
        &self.refusals
    }

    pub(super) fn record(&mut self, row: Registered) {
        self.registered.entry(row.function_id).or_default().insert(
            (row.namespace, row.worker),
            Publication {
                connection: row.owner_id,
                released: false,
            },
        );
    }

    /// The only recorded publication for a bare ID, if its owner is unambiguous.
    pub(super) fn publication(&self, function_id: &str) -> Option<(&str, &str, Option<&str>)> {
        let publications = self.registered.get(function_id)?;
        let mut held = publications.iter().filter(|(_, by)| !by.released);
        // Nobody has it now: the only worker that had it.
        let one = match (held.next(), held.next()) {
            (Some(one), None) => Some(one),
            (None, _) if publications.len() == 1 => publications.first_key_value(),
            _ => None,
        };
        let ((namespace, worker), publication) = one?;
        Some((namespace, worker, publication.connection.as_deref()))
    }

    /// `{function id: worker}` for unambiguous owners, in record order.
    pub fn registered(&self) -> IndexMap<String, String> {
        self.registered
            .keys()
            .filter_map(|id| {
                self.publication(id)
                    .map(|(_, worker, _)| (id.clone(), worker.into()))
            })
            .collect()
    }

    /// The functions that `worker` has now.
    pub fn functions_of(&self, worker: &str) -> BTreeSet<String> {
        self.registered
            .keys()
            .filter(|function_id| self.has(worker, function_id))
            .cloned()
            .collect()
    }

    /// `worker` registered functions, and has none of them now.
    pub fn is_gone(&self, worker: &str) -> bool {
        let all = self.registered.values().flatten();
        let mut own = all.filter(|((_, owner), _)| owner == worker).peekable();
        own.peek().is_some() && own.all(|(_, publication)| publication.released)
    }

    /// A worker registered the function: the engine does not host it.
    pub fn is_worker_function(&self, function_id: &str) -> bool {
        self.registered.contains_key(function_id)
    }

    /// Each of `functions` is registered: the target is up.
    pub fn has_all<'a>(&self, functions: impl IntoIterator<Item = &'a str>) -> bool {
        functions
            .into_iter()
            .all(|function_id| self.registered.contains_key(function_id))
    }

    /// `worker` registered a function, or a function of its name is: a
    /// dependency is up.
    pub fn has_any_of(&self, worker: &str) -> bool {
        let prefix = format!("{worker}::");
        self.registered.iter().any(|(function_id, owners)| {
            function_id.starts_with(&prefix) || owners.keys().any(|(_, by)| by == worker)
        })
    }

    /// The engine refused a client of `worker`: another live client has its name. A
    /// registration that a check does not allow is in [`Self::refusals`].
    pub fn refused(&self, worker: &str) -> bool {
        self.rejected.contains(worker)
    }

    /// Reads the record until `up` holds, up to `within`. Returns the calls
    /// read on the way, which belong to the start. Out of time:
    /// [`FxError::WorkerNotUp`], with no `tail`; the caller adds the log of the
    /// worker.
    pub async fn wait_up(
        &mut self,
        client: &IIIClient,
        worker: &str,
        within: Duration,
        up: impl Fn(&CallsReader) -> bool,
    ) -> Result<Vec<RecordedCall>, FxError> {
        let deadline = tokio::time::Instant::now() + within;
        let mut calls = Vec::new();
        loop {
            calls.extend(self.read(client).await?);
            if up(self) {
                return Ok(calls);
            }
            if tokio::time::Instant::now() >= deadline {
                let refused = self.refused(worker);
                let mut message = format!(
                    "the worker `{worker}` did not register its functions in {} s.",
                    within.as_secs()
                );
                if refused {
                    message.push(' ');
                    message.push_str(&refused_text(worker));
                } else if let Some(why) = self.refusals.why_not_up(worker) {
                    message.push(' ');
                    message.push_str(&why);
                }
                return Err(FxError::WorkerNotUp {
                    message,
                    tail: String::new(),
                    refused,
                });
            }
            tokio::time::sleep(POLL).await;
        }
    }
}

async fn calls_page(client: &IIIClient, after: u64) -> Result<Page<CallEvent>, FxError> {
    let reply = call(
        client,
        "engine::calls::events",
        json!({ "after": after }),
        SHORT,
    )
    .await;
    match reply {
        Ok(reply) => serde_json::from_value(reply).map_err(|error| FxError::EngineFailed {
            message: format!("a page of engine::calls::events: {error}"),
            log: None,
        }),
        // One event larger than a reply: the check cannot see it.
        Err(error) if error.code() == Some("payload_too_large") => Err(FxError::RecordLost {
            record: "engine::calls::events".into(),
            count: 1,
        }),
        Err(error) => Err(FxError::EngineFailed {
            message: format!("engine::calls::events: {error}"),
            log: None,
        }),
    }
}

/// The reader of `sandbox::network::events` of one VM.
#[derive(Clone, Debug)]
pub struct NetworkReader {
    sandbox_id: String,
    after: u64,
}

impl NetworkReader {
    pub fn new(sandbox_id: impl Into<String>) -> Self {
        NetworkReader {
            sandbox_id: sandbox_id.into(),
            after: 0,
        }
    }

    /// The events since the last read.
    pub async fn read(&mut self, client: &IIIClient) -> Result<Vec<NetworkEvent>, FxError> {
        let sandbox_id = self.sandbox_id.clone();
        read_pages("sandbox::network::events", &mut self.after, |after| {
            network_page(client, &sandbox_id, after)
        })
        .await
    }
}

async fn network_page(
    client: &IIIClient,
    sandbox_id: &str,
    after: u64,
) -> Result<Page<NetworkEvent>, FxError> {
    let request = NetworkEventsRequest {
        sandbox_id: sandbox_id.to_string(),
        after,
    };
    let reply = call(
        client,
        "sandbox::network::events",
        serde_json::to_value(request).unwrap_or(Value::Null),
        SHORT,
    )
    .await
    .map_err(|error| {
        FxError::NoSandbox(format!("sandbox::network::events of {sandbox_id}: {error}"))
    })?;
    let reply: NetworkEventsResponse = serde_json::from_value(reply).map_err(|error| {
        FxError::NoSandbox(format!(
            "a page of sandbox::network::events of {sandbox_id}: {error}"
        ))
    })?;
    Ok(Page {
        events: reply.events,
        next: reply.next,
        dropped: reply.dropped,
    })
}

/// Replaces the function mocks (`engine::calls::set`). An empty list removes them.
pub async fn set_mocks(client: &IIIClient, mocks: &FunctionMocks) -> Result<(), FxError> {
    call(client, "engine::calls::set", mocks.set_request(), SHORT)
        .await
        .map(drop)
        .map_err(|error| FxError::EngineFailed {
            message: format!("engine::calls::set: {error}"),
            log: None,
        })
}

// ---------------------------------------------------------------------------
// The records as the parts of a Step
// ---------------------------------------------------------------------------

/// The caller of a delivery that the engine made.
const ENGINE_CALLER: &str = "engine";

/// What the record of calls says the target did in one step.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CallParts {
    /// The functions of the target that a call of anybody reached, once each.
    pub reached: Vec<String>,
    /// The functions it called, and the ones of others that an observer of its own called, in
    /// order.
    pub calls: Vec<String>,
    /// Of `calls`, the ones that the target did not have then: an id of `mine` can be here.
    pub not_own: Vec<String>,
    /// Of `calls`, the ones with a known caller function.
    pub called_by: Vec<Delivered>,
    /// Its calls through an observer that do not count for it: the observer of another worker
    /// (that worker says what it does), or one that calls a function of the target.
    pub delivered: Vec<Delivered>,
    /// The functions whose call a mock answered, once each.
    pub mocked: Vec<String>,
    /// The places in the case of the function mocks that answered.
    pub used: BTreeSet<usize>,
    /// The places in the `mocks` of the run of the ones that answered.
    pub used_of_run: BTreeSet<usize>,
    /// The functions of a call that a mock of the run answered and that names no caller function,
    /// once each. Not in `calls`: see [`super::run_mocks`].
    pub loose: Vec<String>,
    /// Its calls to a function that no worker registered, and that no mock answered:
    /// a function the engine hosts, or nobody's. Not in `calls` (R3); the seal warning
    /// reads them (see [`super::sealed_calls`]).
    pub engine: Vec<EngineCall>,
}

/// The calls of `target`, as the demo reads them: of each connection with its token, under
/// any name. A call to a function the
/// engine hosts (`configuration::get`, `engine::*`) is not a call to another
/// worker: only a function a worker registered, or one that a mock answered,
/// stays in `calls` (R3). The others go to `engine`, also one of [`CHECK_MOCKED_FUNCTIONS`] that a
/// mock answered. An observer calls for the worker that made it, whoever sends the call: the
/// engine, or the worker of the observed function.
pub fn calls_of(
    target: &str,
    calls: &[RecordedCall],
    is_worker_function: impl Fn(&str) -> bool,
    mocks: &FunctionMocks,
) -> CallParts {
    let mut parts = CallParts::default();
    let is_target =
        |worker: &str, proof: Option<Proof>| proof == Some(Proof::RunToken) && worker == target;
    for call in calls {
        let sent = is_target(&call.caller.worker, call.caller.proof);
        let own = call.host == Some(Host::Worker(target.to_string()));
        let got = own && call.mock.is_none() && !call.stopped;
        if got && !parts.reached.contains(&call.function_id) {
            parts.reached.push(call.function_id.clone());
        }
        if call.observer.is_some() {
            let observing = call.observing.as_ref();
            let made = observing.is_some_and(|by| is_target(&by.worker, by.proof));
            if !made || own {
                if sent {
                    parts.delivered.push(Delivered {
                        function_id: call.function_id.clone(),
                        caller_function: call.caller.function_id.clone(),
                    });
                }
                continue;
            }
        } else if !sent {
            continue;
        }
        // The engine says who had it. The registration can be in the next page.
        let of_worker = match &call.host {
            Some(host) => *host != Host::Engine,
            None => call.stopped || is_worker_function(&call.function_id),
        };
        let is_read = CHECK_MOCKED_FUNCTIONS.contains(&call.function_id.as_str());
        if let Some(mock) = call.mock {
            let place = mocks.place(mock);
            match place {
                Some(Place::Case(at)) => parts.used.insert(at),
                Some(Place::Run(at)) => parts.used_of_run.insert(at),
                None => false,
            };
            if !parts.mocked.contains(&call.function_id) {
                parts.mocked.push(call.function_id.clone());
            }
            let by_function = call.observer.is_some() || call.caller.function_id.is_some();
            if matches!(place, Some(Place::Run(_))) && !by_function {
                if !parts.loose.contains(&call.function_id) {
                    parts.loose.push(call.function_id.clone());
                }
                if !is_read {
                    continue;
                }
            }
        }
        if (call.mock.is_none() || is_read) && !of_worker {
            // The engine gets no answer to give for the call of an observer. The record does not say if a
            // worker that enqueues a call waits, and an SDK does.
            let waits = call.invocation_id.is_some() || call.function_id == ENQUEUE;
            let waits = waits && call.observer.is_none();
            let nobody = call.host.is_none();
            let engine = EngineCall {
                function_id: call.function_id.clone(),
                namespace: call.namespace.clone(),
                caller_function: call.caller.function_id.clone(),
                id: call.payload.id.clone(),
                about: call.payload.function_id.clone(),
                about_namespace: call.payload.namespace.clone(),
                nobody,
                no_error: nobody && (!waits || call.mock.is_some()),
            };
            if !parts.engine.contains(&engine) {
                parts.engine.push(engine);
            }
            continue;
        }
        parts.calls.push(call.function_id.clone());
        if !own && !parts.not_own.contains(&call.function_id) {
            parts.not_own.push(call.function_id.clone());
        }
        if call.caller.function_id.is_some() {
            parts.called_by.push(Delivered {
                function_id: call.function_id.clone(),
                caller_function: call.caller.function_id.clone(),
            });
        }
    }
    parts
}

/// What the network record says one VM did, without the traffic to the engine.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Flows {
    /// One per protocol, host and port, in the order they came; `count` is the
    /// number of connections, `action` the first one's.
    pub found: Vec<Flow>,
    /// The names that were resolved and never connected to, sorted.
    pub dns_only: Vec<String>,
}

impl Flows {
    /// Takes the name of the machine out of `dns_only`, the reverse names of its own
    /// addresses `own`, and the service names of a host that the VM connected to. A reverse
    /// question about another address is a question to a server, and stays.
    pub fn of_the_machine(&mut self, hostname: &str, own: &BTreeSet<IpAddr>) {
        let connected = |name: &str| {
            let host = host_of(name);
            self.found.iter().any(|flow| dns_name(&flow.host) == host)
        };
        let hostname = dns_name(hostname);
        let own: BTreeSet<String> = own.iter().map(reverse_name).collect();
        self.dns_only
            .retain(|name| *name != hostname && !own.contains(name) && !connected(name));
        self.dns_only.sort();
        self.dns_only.dedup();
    }
}

/// The name that a reverse question about `address` asks for.
fn reverse_name(address: &IpAddr) -> String {
    match address {
        IpAddr::V4(address) => {
            let [a, b, c, d] = address.octets();
            format!("{d}.{c}.{b}.{a}.in-addr.arpa")
        }
        IpAddr::V6(address) => {
            let bits = u128::from(*address);
            let nibbles = (0..32).map(|at| format!("{:x}.", bits >> (4 * at) & 0xf));
            format!("{}ip6.arpa", nibbles.collect::<String>())
        }
    }
}

/// The addresses that the resolver gave for `name`.
pub fn answers_for<'a>(
    events: &'a [NetworkEvent],
    name: &'a str,
) -> impl Iterator<Item = IpAddr> + 'a {
    let name = dns_name(name);
    let queries = events.iter().filter_map(|event| match event {
        NetworkEvent::Dns(query) => Some(query),
        _ => None,
    });
    let of_name = queries.filter(move |query| dns_name(&query.name) == name);
    of_name.flat_map(|query| query.answers.iter().copied())
}

/// The addresses in the output of [`OWN_ADDRESSES`].
pub fn addresses_in(out: &str) -> impl Iterator<Item = IpAddr> + '_ {
    out.lines().filter_map(|line| match line.len() {
        // `/proc/net/if_inet6` writes 32 hex digits.
        32 => u128::from_str_radix(line, 16)
            .ok()
            .map(|bits| IpAddr::V6(bits.into())),
        _ => line.parse().ok(),
    })
}

/// The addresses of the interfaces of a machine, one in each line.
pub const OWN_ADDRESSES: &str = "awk '$1 == \"|--\" { address = $2 } /32 host LOCAL/ { print address }' \
     /proc/net/fib_trie; awk '{ print $1 }' /proc/net/if_inet6 2>/dev/null; true";

/// The flows of a VM, as the demo's `new_flows` builds them. `engine_port`:
/// the port of the engine on the host, whose traffic is not the worker's.
pub fn flows_of(events: &[NetworkEvent], engine_port: u16) -> Flows {
    let mut found: Vec<Flow> = Vec::new();
    let mut resolved: BTreeSet<String> = BTreeSet::new();
    let mut connected: BTreeSet<String> = BTreeSet::new();
    for event in events {
        let (protocol, flow) = match event {
            NetworkEvent::Dns(query) => {
                resolved.insert(dns_name(&query.name));
                continue;
            }
            NetworkEvent::Tcp(flow) => ("tcp", flow),
            NetworkEvent::Udp(flow) => ("udp", flow),
        };
        if flow.to == FlowPeer::Host && flow.port == engine_port {
            continue;
        }
        let host = flow
            .name
            .clone()
            .unwrap_or_else(|| flow.address.to_string());
        connected.insert(dns_name(&host));
        let at = found
            .iter()
            .position(|f| f.protocol == protocol && f.host == host && f.port == flow.port);
        let entry = match at {
            Some(at) => &mut found[at],
            None => {
                found.push(Flow {
                    protocol: protocol.to_string(),
                    host,
                    port: flow.port,
                    action: action_text(flow.action).to_string(),
                    count: 0,
                });
                let last = found.len() - 1;
                &mut found[last]
            }
        };
        entry.count += 1;
    }
    Flows {
        found,
        dns_only: resolved
            .difference(&connected)
            // `localhost` itself is free: a name under it can carry data to a server that the
            // worker chose. So is a service name of a host that the step connected to.
            .filter(|name| {
                let host = host_of(name);
                !(name.as_str() == "localhost" || connected.contains(host))
            })
            .cloned()
            .collect(),
    }
}

/// A name as DNS compares it.
fn dns_name(name: &str) -> String {
    name.trim_end_matches('.').to_ascii_lowercase()
}

fn action_text(action: iii_sandbox_contract::FlowAction) -> &'static str {
    match action {
        iii_sandbox_contract::FlowAction::Allowed => "allowed",
        iii_sandbox_contract::FlowAction::Refused => "refused",
        iii_sandbox_contract::FlowAction::Forwarded => "forwarded",
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::net::Ipv4Addr;

    use iii_sandbox_contract::{DnsQuery, FlowAction, NetworkFlow, NetworkMode};
    use serde_json::from_value;

    use super::*;
    use crate::fx::json::{Json, Obj};

    /// A page of `engine::calls::events` in the engine's own form: the
    /// `CallEvent` of `engine/src/workers/calls_record`, as serde writes it.
    fn calls_page_json() -> Value {
        json!({
            "events": [
                { "kind": "register", "at_ms": 1, "namespace": "default",
                  "function_id": "orders::create", "worker": "orders", "proof": "run-token" },
                { "kind": "register", "at_ms": 2, "namespace": "default",
                  "function_id": "orders::on-created", "worker": "orders", "proof": "run-token" },
                { "kind": "register", "at_ms": 3, "namespace": "default",
                  "function_id": "notes::save", "worker": "notes", "proof": "run-token" },
                { "kind": "register", "at_ms": 4, "namespace": "default",
                  "function_id": "audit::record", "worker": "audit", "proof": "run-token" },
                // The check calls the target: not the target's call.
                { "kind": "call", "at_ms": 5, "namespace": "default",
                  "function_id": "orders::create", "payload": { "sku": "A-1" },
                  "invocation_id": "11111111-1111-1111-1111-111111111111",
                  "caller": { "worker": "iii-fx-check", "proof": "check-token" } },
                // Engine-hosted functions: out of the calls (R3), kept for the seal warning.
                { "kind": "call", "at_ms": 6, "namespace": "default",
                  "function_id": "configuration::get", "host": "engine",
                  "payload": { "id": "orders" },
                  "invocation_id": "22222222-2222-2222-2222-222222222222",
                  "caller": { "worker": "orders", "proof": "run-token", "function_id": "orders::create",
                              "invocation_id": "11111111-1111-1111-1111-111111111111" } },
                { "kind": "call", "at_ms": 6, "namespace": "default",
                  "function_id": "configuration::set", "host": "engine",
                  "payload": { "id": "orders", "value": { "a": 1 } },
                  "caller": { "worker": "orders", "proof": "run-token", "function_id": "orders::create" } },
                { "kind": "call", "at_ms": 6, "namespace": "default",
                  "function_id": "engine::workers::list", "host": "engine", "payload": [],
                  "caller": { "worker": "orders", "proof": "run-token" } },
                // The same engine call again: one engine call.
                { "kind": "call", "at_ms": 6, "namespace": "default",
                  "function_id": "engine::workers::list", "host": "engine", "payload": [],
                  "caller": { "worker": "orders", "proof": "run-token" } },
                { "kind": "call", "at_ms": 7, "namespace": "default",
                  "function_id": "notes::save", "host": { "worker": "notes" },
                  "payload": { "text": "hi" },
                  "invocation_id": "33333333-3333-3333-3333-333333333333",
                  "caller": { "worker": "orders", "proof": "run-token", "function_id": "orders::create",
                              "invocation_id": "11111111-1111-1111-1111-111111111111" } },
                // A mock answered: it stays though no worker registered it.
                { "kind": "call", "at_ms": 8, "namespace": "default",
                  "function_id": "stock::reserve", "payload": { "sku": "A-1" },
                  "invocation_id": "44444444-4444-4444-4444-444444444444",
                  "caller": { "worker": "orders", "proof": "run-token", "function_id": "orders::create" },
                  "mock": 1 },
                { "kind": "call", "at_ms": 9, "namespace": "default",
                  "function_id": "stock::reserve", "payload": { "sku": "B-2" },
                  "caller": { "worker": "orders", "proof": "run-token" }, "mock": 0 },
                // A call to nobody's function: out of the calls, kept as an engine call.
                { "kind": "call", "at_ms": 10, "namespace": "default",
                  "function_id": "ghost::run", "payload": {},
                  "caller": { "worker": "orders", "proof": "run-token" } },
                // Through an observer of the target's function.
                { "kind": "call", "at_ms": 11, "namespace": "default",
                  "function_id": "audit::record", "payload": { "id": 7 },
                  "invocation_id": "55555555-5555-5555-5555-555555555555",
                  "caller": { "worker": "orders", "proof": "run-token", "function_id": "orders::on-created" },
                  "observer": "obs-1" },
                // Another worker's call.
                { "kind": "call", "at_ms": 12, "namespace": "default",
                  "function_id": "audit::record", "payload": {},
                  "caller": { "worker": "notes", "proof": "run-token", "function_id": "notes::save" } },
                { "kind": "rejected", "at_ms": 13, "namespace": "default",
                  "worker": "orders", "code": "WORKER_NAMESPACE_CONFLICT" },
                // A kind this reader does not know.
                { "kind": "later", "at_ms": 14 },
            ],
            "next": 14,
        })
    }

    /// The adapter is no worker of the run. A connection that no token explains is one that
    /// the check names, even with the name of the target or of the check.
    #[test]
    fn a_connection_with_no_token_is_a_stranger_and_not_the_target() {
        let page: Page<CallEvent> = from_value(json!({
            "events": [
                { "kind": "register", "at_ms": 1, "namespace": "default", "proof": "check-token",
                  "function_id": "sandbox-libkrun::exec", "worker": "sandbox-libkrun" },
                { "kind": "register", "at_ms": 2, "namespace": "default",
                  "function_id": "orders::create", "worker": "orders" },
                { "kind": "call", "at_ms": 3, "namespace": "default",
                  "function_id": "stock::reserve", "caller": { "worker": "orders" } },
                { "kind": "call", "at_ms": 3, "namespace": "default",
                  "function_id": "stock::reserve", "caller": { "worker": "orders" } },
                { "kind": "call", "at_ms": 4, "namespace": "default",
                  "function_id": "stock::reserve", "caller": { "worker": "iii-fx-check" } },
                { "kind": "refused", "at_ms": 5, "namespace": "default", "worker": "orders",
                  "action": "call", "function_id": "engine::calls::set",
                  "caller_function_id": "orders::create" },
                { "kind": "rejected", "at_ms": 6, "namespace": "default", "worker": "orders",
                  "function_id": "orders::hook", "code": "FORBIDDEN" },
            ],
            "next": 6,
        }))
        .expect("a page");
        let mut reader = CallsReader::new();
        assert!(reader.take(page.events).is_empty());
        assert!(reader.registered().is_empty());
        assert!(!reader.refused("orders"), "not another client of its name");
        let stranger = |worker: &str, function_id: &str, registered| Stranger {
            worker: worker.into(),
            function_id: function_id.into(),
            registered,
        };
        let refusals = reader.refusals();
        assert_eq!(
            refusals.strangers,
            [
                stranger("orders", "orders::create", true),
                stranger("orders", "stock::reserve", false),
                stranger("iii-fx-check", "stock::reserve", false),
            ]
        );
        assert_eq!(refusals.refused.len(), 1);

        // A token of the check does not make a call the target's.
        let call: RecordedCall = from_value(json!({
            "function_id": "stock::reserve",
            "caller": { "worker": "orders", "proof": "check-token" },
        }))
        .expect("a call");
        let parts = calls_of("orders", &[call], |_| true, &FunctionMocks::default());
        assert_eq!(parts, CallParts::default());
    }

    #[test]
    fn an_id_that_another_worker_has_is_no_second_client() {
        let refused = |by: &str| {
            let page: Page<CallEvent> = from_value(json!({
                "events": [
                    { "kind": "register", "at_ms": 1, "namespace": "default",
                      "proof": "run-token", "function_id": "orders::create", "worker": "stock" },
                    { "kind": "rejected", "at_ms": 2, "namespace": "default", "worker": by,
                      "function_id": "orders::create", "code": "FUNCTION_NAMESPACE_CONFLICT" },
                ],
                "next": 2,
            }))
            .expect("a page");
            let mut reader = CallsReader::new();
            reader.take(page.events);
            (reader.refused(by), reader.refusals().taken.clone())
        };
        let taken = Taken {
            function_id: "orders::create".into(),
            owner: "stock".into(),
            worker: "orders".into(),
            released: false,
        };
        assert_eq!(refused("orders"), (false, vec![taken]));
        assert_eq!(refused("stock"), (true, vec![]));
    }

    fn function_mocks() -> FunctionMocks {
        let case: Vec<Obj> = serde_json::from_value::<Json>(json!([
            { "type": "http", "host": "a", "port": 80 },
            { "type": "function", "function": "stock::reserve",
              "request": { "payload": { "sku": "B-2" } }, "response": { "result": 0 } },
            { "type": "function", "function": "stock::reserve", "response": { "result": 1 } },
        ]))
        .expect("JSON")
        .as_array()
        .expect("a list")
        .iter()
        .map(|mock| mock.as_obj().cloned().expect("an object"))
        .collect();
        FunctionMocks::of(&case)
    }

    #[test]
    fn the_calls_of_the_target_as_the_parts_of_a_step() {
        let page: Page<CallEvent> = from_value(calls_page_json()).expect("a page");
        assert_eq!((page.next, page.dropped), (14, 0));
        let mut reader = CallsReader::new();
        let calls = reader.take(page.events);
        assert_eq!(calls.len(), 11);
        assert_eq!(
            reader.functions_of("orders"),
            ["orders::create", "orders::on-created"]
                .map(String::from)
                .into()
        );
        assert!(reader.refused("orders") && !reader.refused("notes"));
        assert!(
            reader.refusals().unread,
            "a kind it does not know is not silent"
        );
        assert!(reader.has_all(["orders::create", "notes::save"]));
        assert!(!reader.has_all(["orders::create", "orders::get"]));
        assert!(reader.has_any_of("audit") && !reader.has_any_of("stock"));

        let parts = calls_of(
            "orders",
            &calls,
            |id| reader.is_worker_function(id),
            &function_mocks(),
        );
        assert_eq!(
            parts,
            CallParts {
                reached: vec![],
                calls: ["notes::save", "stock::reserve", "stock::reserve"]
                    .map(String::from)
                    .into(),
                not_own: ["notes::save", "stock::reserve"].map(String::from).into(),
                called_by: ["notes::save", "stock::reserve"]
                    .map(|id| Delivered {
                        function_id: id.into(),
                        caller_function: Some("orders::create".into()),
                    })
                    .into(),
                delivered: vec![Delivered {
                    function_id: "audit::record".into(),
                    caller_function: Some("orders::on-created".into()),
                }],
                mocked: vec!["stock::reserve".into()],
                // Engine mocks 1 and 0 are the case's mocks 2 and 1.
                used: [1, 2].into(),
                used_of_run: BTreeSet::new(),
                loose: Vec::new(),
                // The `id` of each payload that has a text one; nobody's function too.
                engine: vec![
                    engine_call("configuration::get", Some("orders::create"), Some("orders")),
                    engine_call("configuration::set", Some("orders::create"), Some("orders")),
                    engine_call("engine::workers::list", None, None),
                    EngineCall {
                        nobody: true,
                        // It has no id, so the worker waits for no answer.
                        no_error: true,
                        ..engine_call("ghost::run", None, None)
                    },
                ],
            }
        );
    }

    #[test]
    fn a_call_to_nobody_says_if_the_worker_got_an_error() {
        let read = CHECK_MOCKED_FUNCTIONS[0];
        for (what, function_id, more, no_error) in [
            (
                "waits",
                "ghost::run",
                json!({ "invocation_id": "1" }),
                false,
            ),
            ("Void", "ghost::run", json!({}), true),
            (
                "mock",
                read,
                json!({ "invocation_id": "1", "mock": 0 }),
                true,
            ),
        ] {
            let mut call = json!({
                "function_id": function_id, "caller": { "worker": "w", "proof": "run-token" },
            });
            let more = more.as_object().expect("keys").clone();
            call.as_object_mut().expect("keys").extend(more);
            let call: RecordedCall = from_value(call).expect("a call");
            let parts = calls_of("w", &[call], |_| false, &FunctionMocks::default());
            let engine: Vec<_> = parts
                .engine
                .iter()
                .map(|c| (c.nobody, c.no_error))
                .collect();
            assert_eq!(engine, [(true, no_error)], "{what}");
        }
    }

    fn page_of(events: Value) -> Vec<CallEvent> {
        from_value(events).expect("events")
    }

    /// The check, another worker, an observer, or the target itself: each call that a function of the
    /// target got counts. Not one that a mock answered, or that another worker got.
    #[test]
    fn a_call_of_anybody_reaches_the_target() {
        let call = |function_id: &str, host: &str, more: Value| {
            let mut call = json!({ "function_id": function_id, "host": { "worker": host } });
            let more = more.as_object().expect("keys").clone();
            call.as_object_mut().expect("keys").extend(more);
            from_value::<RecordedCall>(call).expect("a call")
        };
        let by = |worker: &str, proof: &str| json!({ "worker": worker, "proof": proof });
        let calls = [
            call(
                "w::a",
                "w",
                json!({ "caller": by("iii-fx-check", "check-token") }),
            ),
            call("w::b", "w", json!({ "caller": by("other", "run-token") })),
            call("w::b", "w", json!({ "caller": by("w", "run-token") })),
            call(
                "w::c",
                "w",
                json!({ "caller": { "worker": ENGINE_CALLER }, "observer": "o" }),
            ),
            call(
                "w::mocked",
                "w",
                json!({ "caller": by("w", "run-token"), "mock": 0 }),
            ),
            call(
                "other::f",
                "other",
                json!({ "caller": by("w", "run-token") }),
            ),
        ];
        let parts = calls_of("w", &calls, |_| true, &FunctionMocks::default());
        assert_eq!(parts.reached, ["w::a", "w::b", "w::c"]);
    }

    /// The target registers an id of its dependency, lets it go, and calls it when the
    /// dependency has it.
    #[test]
    fn a_call_is_of_the_worker_that_had_the_function_then() {
        let row = |kind: &str, worker: &str| {
            json!({ "kind": kind, "namespace": "default", "function_id": "stock::later",
                    "worker": worker, "proof": "run-token" })
        };
        let call = |host: Value| {
            json!({ "kind": "call", "namespace": "default", "function_id": "stock::later",
                    "host": host, "caller": { "worker": "orders", "proof": "run-token",
                    "function_id": "orders::create" } })
        };
        let not_own = |reader: &CallsReader, calls: &[RecordedCall]| {
            let mocks = FunctionMocks::default();
            calls_of("orders", calls, |id| reader.is_worker_function(id), &mocks).not_own
        };
        let mut reader = CallsReader::new();
        let own = json!({ "worker": "orders" });
        let calls = reader.take(page_of(json!([row("register", "orders"), call(own)])));
        assert!(reader.functions_of("orders").contains("stock::later"));
        assert!(not_own(&reader, &calls).is_empty());

        reader.during(Some("orders::create"));
        let calls = reader.take(page_of(json!([
            row("release", "orders"),
            call(Value::Null)
        ])));
        assert_eq!(not_own(&reader, &calls), ["stock::later"], "nobody has it");
        let other = json!({ "worker": "stock" });
        let calls = reader.take(page_of(json!([row("register", "stock"), call(other)])));
        assert_eq!(not_own(&reader, &calls), ["stock::later"]);
        assert!(!reader.functions_of("orders").contains("stock::later"));
        assert_eq!(reader.registered()["stock::later"], "stock");
        let acts: Vec<_> = reader
            .refusals()
            .acts
            .iter()
            .map(|act| (act.worker.as_str(), &act.did, act.during.as_deref()))
            .collect();
        let during = Some("orders::create");
        assert_eq!(
            acts,
            [
                ("orders", &Did::Released, during),
                ("stock", &Did::Registered, during)
            ]
        );
    }

    /// The function of a call of the check can run until its answer comes, also in a later case.
    #[test]
    fn a_call_is_open_until_its_answer() {
        let call = |id: &str, proof: &str| {
            json!({ "kind": "call", "function_id": "w::a", "host": { "worker": "w" },
                    "invocation_id": id, "caller": { "worker": "x", "proof": proof } })
        };
        let answer = |id: &str| {
            page_of(
                json!([{ "kind": "sent", "worker": "w", "message": "invocationresult",
                             "invocation_id": id }]),
            )
        };
        let slow = SlowCase {
            function: "w::a".into(),
            case: "slow".into(),
        };
        let mut reader = CallsReader::new();
        reader.take(page_of(
            json!([{ "kind": "register", "namespace": "default",
            "function_id": "w::a", "worker": "w", "proof": "run-token" }]),
        ));
        reader.during(Some("w::a"));
        let calls = json!([
            call("one", "check-token"),
            call("two", "check-token"),
            call("three", "run-token")
        ]);
        reader.take(page_of(calls));
        reader.take(answer("two"));
        // A second call in a step of the case.
        reader.during(Some("w::b"));
        reader.during(Some("w::a"));
        let open = reader.not_answered("w::a");
        assert_eq!(open, ["one"]);
        assert_eq!(reader.not_answered("w::b"), [""; 0]);
        reader.leave_open(open, &slow);
        reader.during(None);
        reader.during(Some("w::b"));
        assert_eq!(reader.not_answered("w::a"), [""; 0]);
        assert_eq!(reader.still_open(), Some(slow));
        reader.take(answer("one"));
        assert_eq!(reader.still_open(), None);
    }

    /// `orders::create` ends while the check calls `orders::pay`: the answer is of the case, and not of the
    /// next one.
    #[test]
    fn an_answer_at_the_time_of_a_second_call_stays() {
        let answer = json!([{ "kind": "sent", "worker": "orders", "message": "invocationresult",
                              "invocation_id": "one" }]);
        let mut reader = CallsReader::new();
        let ids = |reader: &CallsReader| Vec::from_iter(reader.answered.clone());
        let one = [("orders".to_string(), "one".to_string())];
        reader.during(Some("orders::create"));
        reader.during(Some("orders::pay"));
        reader.take(page_of(answer));
        reader.during(Some("orders::create"));
        assert_eq!(ids(&reader), one);
        reader.during(None);
        reader.during(Some("orders::create"));
        assert!(reader.answered.is_empty());
    }

    /// Before the cases, all is of the start. Then an id that the worker has already is no act.
    #[test]
    fn an_act_of_the_start_is_not_kept() {
        let rows = |id: &str| {
            page_of(json!([
                { "kind": "register", "namespace": "default", "function_id": id,
                  "worker": "orders", "proof": "run-token" },
                { "kind": "observe", "function_id": id, "target_function_id": "stock::sink",
                  "target_host": { "worker": "stock" }, "worker": "orders", "proof": "run-token" },
            ]))
        };
        let mut reader = CallsReader::new();
        assert!(!reader.sends("orders"));
        reader.take(rows("orders::create"));
        assert!(reader.sends("orders") && !reader.sends("stock"));
        assert!(reader.refusals().is_empty());
        reader.during(Some("orders::create"));
        reader.during(None);
        reader.take(rows("orders::create"));
        let observed = Did::Observed {
            target: "stock::sink".into(),
        };
        let [act] = &reader.refusals().acts[..] else {
            panic!("only the observer: {:?}", reader.refusals());
        };
        assert_eq!((&act.did, &act.during), (&observed, &None));
    }

    /// An observer calls for the worker that made it, whoever sends the call.
    #[test]
    fn an_observer_of_the_target_calls_for_the_target() {
        let deliver = |observing: &str, host: &str| {
            json!({ "kind": "deliver", "function_id": format!("{host}::sink"), "namespace": "default",
                    "host": { "worker": host }, "observer": "o", "source_function_id": "orders::hook",
                    "observing": { "worker": observing, "proof": "run-token" } })
        };
        let attempt = |sender: &str, attempt: u64| {
            json!({ "kind": "attempt", "attempt": attempt, "observer": "o",
                    "caller": { "worker": sender, "proof": "run-token" } })
        };
        let sent = |sender: &str, observing: &str, attempt: u64| {
            json!({ "kind": "call", "function_id": "audit::sink", "namespace": "default",
                    "host": { "worker": "audit" }, "observer": "o", "attempt": attempt,
                    "caller": { "worker": sender, "proof": "run-token", "function_id": "stock::on" },
                    "observing": { "worker": observing, "proof": "run-token" } })
        };
        let register = |worker: &str| {
            json!({ "kind": "register", "namespace": "default", "worker": worker,
                    "function_id": format!("{worker}::sink"), "proof": "run-token" })
        };
        let mut reader = CallsReader::new();
        let calls = reader.take(page_of(json!([
            register("orders"),
            register("stock"),
            register("audit"),
            deliver("orders", "stock"),
            // Its own function, and the observer of another worker.
            deliver("orders", "orders"),
            deliver("stock", "stock"),
            // The worker of the observed function sends the call.
            attempt("stock", 1),
            attempt("orders", 2),
            sent("stock", "orders", 1),
            sent("orders", "audit", 2),
        ])));
        let is_worker_function = |id: &str| reader.is_worker_function(id);
        let parts = calls_of(
            "orders",
            &calls,
            is_worker_function,
            &FunctionMocks::default(),
        );
        let by = |function_id: &str, caller: &str| Delivered {
            function_id: function_id.into(),
            caller_function: Some(caller.into()),
        };
        assert_eq!(parts.calls, ["stock::sink", "audit::sink"]);
        assert_eq!(parts.not_own, parts.calls);
        assert_eq!(
            parts.called_by,
            [
                by("stock::sink", "orders::hook"),
                by("audit::sink", "stock::on")
            ]
        );
        assert_eq!(parts.delivered, [by("audit::sink", "stock::on")]);
        assert!(reader.refusals().is_empty());

        // An observer of a connection that no token explains.
        let mut unknown = deliver("ghost", "stock");
        unknown["observing"]["proof"] = Value::Null;
        assert!(reader.take(page_of(json!([unknown]))).is_empty());
        assert_eq!(reader.refusals().strangers[0].worker, "ghost");
    }

    /// A mock of a read of the engine is used, and the read is no call to another worker, as when
    /// the engine answers it. A mock of a function of the engine that writes is a call, as before.
    #[test]
    fn a_mocked_read_of_the_engine_is_no_call_to_another_worker() {
        let read = "engine::workers::list";
        let row = |id: &str, mock: u64| {
            json!({ "kind": "call", "function_id": id, "host": "engine", "mock": mock,
                    "caller": { "worker": "w", "proof": "run-token", "function_id": "w::f" } })
        };
        let rows = json!([row(read, 1), row("configuration::get", 0)]);
        let calls = CallsReader::new().take(page_of(rows));
        let given = json!([
            { "type": "http", "host": "a", "port": 1 },
            { "type": "function", "function": "configuration::get", "response": {} },
            { "type": "function", "function": read, "response": {} }
        ]);
        let given: Vec<Obj> = serde_json::from_value(given).expect("mocks");
        let parts = calls_of("w", &calls, |_| false, &FunctionMocks::of(&given));
        assert_eq!(parts.calls, ["configuration::get"]);
        assert_eq!(parts.mocked, [read, "configuration::get"]);
        assert_eq!(parts.used, BTreeSet::from([1, 2]));
        let engine: Vec<_> = parts.engine.iter().map(|call| &call.function_id).collect();
        assert_eq!(engine, [read]);
    }

    /// A mock of the run answers a call with no caller function: it is not in `calls`. Each call
    /// that is of a function, or of an observer, is.
    #[test]
    fn a_call_that_a_mock_of_the_run_answers_can_be_of_no_function() {
        let row = |id: &str, mock: u64, more: Value| {
            let mut row = json!({ "kind": "call", "function_id": id, "mock": mock,
                                  "caller": { "worker": "w", "proof": "run-token" } });
            row.as_object_mut()
                .expect("a row")
                .extend(more.as_object().expect("keys").clone());
            row
        };
        let of_function =
            json!({ "caller": { "worker": "w", "proof": "run-token", "function_id": "w::f" } });
        let of_observer = json!({ "observer": "o-1",
                                  "observing": { "worker": "w", "proof": "run-token" } });
        let read = "engine::workers::list";
        let rows = json!([
            row("a::loop", 1, json!({})),
            row("a::loop", 1, json!({})),
            row("a::both", 2, json!({})),
            row("a::both", 2, of_function),
            row("a::seen", 3, of_observer),
            row(read, 4, json!({ "host": "engine" })),
            row("a::case", 0, json!({})),
        ]);
        let calls = CallsReader::new().take(page_of(rows));
        let mocks = |ids: &[&str]| -> Vec<Obj> {
            let mock = |id| json!({ "type": "function", "function": id });
            let all: Vec<Value> = ids.iter().map(mock).collect();
            from_value(json!(all)).expect("mocks")
        };
        let of_run = mocks(&["a::loop", "a::both", "a::seen", read]);
        let mocks = FunctionMocks::of(&mocks(&["a::case"])).and_run(&of_run);
        let parts = calls_of("w", &calls, |_| false, &mocks);
        assert_eq!(parts.loose, ["a::loop", "a::both", read]);
        assert_eq!(parts.calls, ["a::both", "a::seen", "a::case"]);
        assert_eq!(parts.called_by.len(), 1);
        assert_eq!(parts.used, BTreeSet::from([0]));
        assert_eq!(parts.used_of_run, BTreeSet::from([0, 1, 2, 3]));
        assert_eq!(parts.engine.len(), 1);
    }

    /// What a worker does in a step with one restart. It comes back with what it had: no act. Each
    /// thing more, or less, is one, and with no restart each thing is one. The same act is there once.
    #[test]
    fn what_a_worker_does_again_after_a_restart_is_no_act() {
        let row = |kind: &str, id: &str| {
            json!({ "kind": kind, "namespace": "default", "worker": "w", "function_id": id,
                    "proof": "run-token" })
        };
        let observe = |target: &str| {
            json!({ "kind": "observe", "worker": "w", "function_id": "shop::sold",
                    "target_function_id": target, "target_host": { "worker": "w" },
                    "proof": "run-token" })
        };
        let gone = || vec![row("release", "w::a"), row("release", "w::b")];
        let back = || {
            let mut rows = gone();
            rows.extend([row("register", "w::a"), row("register", "w::b")]);
            rows.push(observe("w::a"));
            rows
        };
        let with = |more: Vec<Value>| [back(), more].concat();
        let observed = || Did::Observed {
            target: "w::a".into(),
        };
        for (rows, restarts, is_back, expected) in [
            (vec![], 0, true, vec![]),
            // The worker did not come back yet, also before the engine saw its end.
            (vec![], 1, false, vec![]),
            (gone(), 1, false, vec![Did::Released, Did::Released]),
            (back(), 1, true, vec![]),
            (back(), 2, false, vec![]),
            (with(back()), 2, true, vec![]),
            (
                with(vec![row("register", "w::c")]),
                1,
                true,
                vec![Did::Registered],
            ),
            // It has one function no more, or it changed it one more time.
            (
                with(vec![row("release", "w::b")]),
                1,
                false,
                vec![Did::Released, Did::Registered],
            ),
            (
                with(vec![row("release", "w::b"), row("register", "w::b")]),
                1,
                true,
                vec![Did::Released, Did::Registered],
            ),
            (with(vec![observe("w::a")]), 1, true, vec![observed()]),
            (
                with(vec![observe("w::b")]),
                1,
                true,
                vec![Did::Observed {
                    target: "w::b".into(),
                }],
            ),
            (vec![observe("w::a")], 0, true, vec![observed()]),
            (
                vec![row("release", "w::a"), row("register", "w::a")],
                0,
                true,
                vec![Did::Released, Did::Registered],
            ),
        ] {
            let mut reader = CallsReader::new();
            reader.take(page_of(json!([
                row("register", "w::a"),
                row("register", "w::b"),
                observe("w::a")
            ])));
            reader.during(Some("w::a"));
            reader.open_cut("w");
            reader.take(page_of(json!(rows)));
            assert_eq!(reader.is_back(restarts), is_back, "{restarts}: {rows:?}");
            reader.close_cut(restarts);
            let acts = reader.refusals().acts.iter();
            let did: Vec<Did> = acts.map(|act| act.did.clone()).collect();
            assert_eq!(did, expected, "{restarts}: {rows:?}");
        }
    }

    /// A call that the check stopped is one that the worker made. A function of the engine is no
    /// call to another worker, as when it goes well.
    #[test]
    fn a_call_that_the_check_stopped_is_a_call_of_the_worker() {
        let mut reader = CallsReader::new();
        reader.take(page_of(json!([
            { "kind": "register", "namespace": "shop-ns", "worker": "shop",
              "function_id": "shop::job", "proof": "run-token" }
        ])));
        let stopped = |id: &str, of_engine: bool| {
            let call = Stopped {
                peer: None,
                at_ms: 1,
                function_id: id.into(),
                namespace: None,
                payload: json!({ "function_id": "shop::job" }),
                caller_function: Some("w::run".into()),
                invocation_id: Some("1".into()),
            };
            reader.stopped("w", &call, of_engine)
        };
        let calls = [
            stopped("shop::job", false),
            stopped("nobody::here", false),
            stopped("engine::functions::info", true),
        ];
        assert_eq!(calls[0].namespace, "shop-ns");
        assert_eq!(calls[0].host, Some(Host::Worker("shop".into())));
        let of = |target: &str| {
            let is_worker_function = |id: &str| reader.is_worker_function(id);
            let mocks = FunctionMocks::default();
            calls_of(target, &calls, is_worker_function, &mocks)
        };
        let parts = of("w");
        assert_eq!(parts.calls, ["shop::job", "nobody::here"]);
        assert_eq!(parts.not_own, parts.calls);
        assert_eq!(parts.called_by.len(), 2);
        let engine: Vec<_> = parts.engine.iter().map(|call| &call.function_id).collect();
        assert_eq!(engine, ["engine::functions::info"]);
        assert_eq!(parts.engine[0].about.as_deref(), Some("shop::job"));
        assert!(of("shop").calls.is_empty());
    }

    /// What came of a call through an observer, by the number that the engine gives. `None`: no
    /// act, the call explains it.
    #[test]
    fn a_call_through_an_observer_needs_its_second_row() {
        let attempt = |worker: &str, attempt: u64| {
            json!({ "kind": "attempt", "attempt": attempt, "observer": "o",
                    "caller": { "worker": worker, "proof": "run-token", "function_id": "w::go" } })
        };
        let call = |attempt: Option<u64>, proof: Option<&str>| {
            json!({ "kind": "call", "function_id": "h::sink", "host": { "worker": "h" },
                    "observer": "o", "attempt": attempt,
                    "caller": { "worker": "w", "proof": "run-token", "function_id": "w::src" },
                    "observing": { "worker": "w", "proof": proof } })
        };
        let denied = |attempt: u64| json!({ "kind": "denied", "attempt": attempt, "code": "NO" });
        let no = Did::Denied { code: "NO".into() };
        let run = Some("run-token");
        for (rows, expected) in [
            (vec![attempt("w", 1), call(Some(1), run)], None),
            (vec![attempt("w", 1), denied(1)], Some(no)),
            (vec![attempt("w", 1)], Some(Did::Undecided)),
            // Of the worker that hosts the observed function: the observer can be of the target.
            (vec![attempt("h", 1)], Some(Did::Undecided)),
            // Another number explains nothing, also with the same observer.
            (
                vec![attempt("w", 1), attempt("w", 2), call(Some(2), run)],
                Some(Did::Undecided),
            ),
            // The check does not know who made the observer, or finds no number.
            (
                vec![attempt("w", 1), call(Some(1), None)],
                Some(Did::Undecided),
            ),
            (vec![call(None, run)], Some(Did::Undecided)),
        ] {
            for started in [false, true] {
                let mut reader = CallsReader::new();
                if started {
                    reader.during(Some("w::go"));
                }
                reader.take(page_of(json!(rows)));
                // The next case: what comes later is not of this one.
                reader.during(Some("w::next"));
                let acts = &reader.refusals().acts;
                let did: Vec<&Did> = acts.iter().map(|act| &act.did).collect();
                assert_eq!(did, Vec::from_iter(&expected), "{rows:?}");
                for act in acts {
                    assert_eq!(act.during.as_deref(), started.then_some("w::go"));
                }
            }
        }
    }

    /// The event that a worker sends to an observer of the check is no call of the worker, and
    /// each call that its event code makes is one. Only the check's own observer, by its id, its
    /// token and its function, is so.
    #[test]
    fn an_event_to_the_check_is_no_call_and_hides_none() {
        let attempt = json!({ "kind": "attempt", "attempt": 1, "observer": "mine",
            "caller": { "worker": "w", "proof": "run-token", "function_id": "w::go" } });
        let event =
            |observer: &str, function_id: &str, attempt: Option<u64>, proof: Option<&str>| {
                json!({ "kind": "call", "function_id": function_id, "namespace": "default",
                    "host": { "worker": CLIENT_NAME }, "observer": observer, "attempt": attempt,
                    "caller": { "worker": "w", "proof": "run-token", "function_id": "w::on" },
                    "observing": { "worker": CLIENT_NAME, "proof": proof } })
            };
        // The code of the event calls another worker, and nobody.
        let direct = |function_id: &str, host: Value| {
            json!({ "kind": "call", "function_id": function_id, "namespace": "default", "host": host,
                    "caller": { "worker": "w", "proof": "run-token", "function_id": "w::on" } })
        };
        let of = |rows: Value| {
            let mut reader = CallsReader::new();
            reader.watch("mine");
            reader.during(Some("w::go"));
            let calls = reader.take(page_of(rows));
            reader.during(None);
            let none = FunctionMocks::default();
            let parts = calls_of("w", &calls, |id| reader.is_worker_function(id), &none);
            let acts = &reader.refusals().acts;
            (
                parts,
                Vec::from_iter(acts.iter().map(|act| act.did.clone())),
            )
        };
        let check = Some("check-token");
        let (parts, acts) = of(json!([
            attempt,
            event("mine", EVENTS, Some(1), check),
            direct("notes::save", json!({ "worker": "notes" })),
            direct("ghost::run", Value::Null),
            // The engine sends the event itself.
            { "kind": "deliver", "function_id": EVENTS, "namespace": "default", "observer": "mine",
              "host": { "worker": CLIENT_NAME }, "source_function_id": "w::on",
              "observing": { "worker": CLIENT_NAME, "proof": "check-token" } },
        ]));
        assert_eq!(acts, []);
        assert_eq!(parts.calls, ["notes::save"]);
        assert_eq!(parts.engine[0].function_id, "ghost::run");
        assert_eq!(parts.engine.len(), 1);

        let denied = json!({ "kind": "denied", "attempt": 1, "code": "NO" });
        for (rows, did) in [
            (vec![event("other", EVENTS, Some(1), check)], Did::Undecided),
            (
                vec![event("mine", "x::on-event", Some(1), check)],
                Did::Undecided,
            ),
            (vec![event("mine", EVENTS, Some(1), None)], Did::Undecided),
            (
                vec![event("mine", EVENTS, None, check), denied.clone()],
                Did::Undecided,
            ),
            (vec![denied], Did::Denied { code: "NO".into() }),
            (vec![], Did::Undecided),
        ] {
            let rows = Vec::from_iter([attempt.clone()].into_iter().chain(rows));
            let (_, acts) = of(json!(rows));
            assert_eq!(acts.first(), Some(&did), "{rows:?}");
        }
    }

    /// A call of its own function that the check stopped did not reach it.
    #[test]
    fn a_call_that_the_check_stopped_reaches_no_function() {
        let mut reader = CallsReader::new();
        reader.take(page_of(json!([
            { "kind": "register", "function_id": "w::job", "namespace": "default", "worker": "w",
              "proof": "run-token" }
        ])));
        let call = Stopped {
            peer: None,
            at_ms: 1,
            function_id: "w::job".into(),
            namespace: None,
            payload: Value::Null,
            caller_function: Some("w::go".into()),
            invocation_id: Some("1".into()),
        };
        let mut call = reader.stopped("w", &call, false);
        let of = |call: &RecordedCall| {
            let calls = std::slice::from_ref(call);
            calls_of("w", calls, |_| true, &FunctionMocks::default())
        };
        let parts = of(&call);
        assert_eq!(
            (parts.reached.len(), parts.calls),
            (0, vec!["w::job".into()])
        );
        call.stopped = false;
        assert_eq!(of(&call).reached, ["w::job"]);
    }

    /// The engine calls the queue provider for a worker that enqueues: a call of that worker, as
    /// a direct one, also when nobody has the provider. With no known worker, or no message of
    /// it, it is an act that lowers each function.
    #[test]
    fn a_call_that_the_engine_makes_is_one_of_the_worker_behind_it() {
        let provider = "engine::queue::enqueue";
        let by =
            |proof: Option<&str>| json!({ "worker": "w", "proof": proof, "function_id": "w::go" });
        let attempt = json!({ "kind": "attempt", "attempt": 1, "why": "enqueue",
            "caller": by(Some("run-token")) });
        let made = |host: Value, caller: Value, attempt: Option<u64>| {
            json!({ "kind": "made", "function_id": provider, "namespace": "default", "host": host,
                    "why": "enqueue", "caller": caller, "attempt": attempt })
        };
        let of = |rows: Value| {
            let mut reader = CallsReader::new();
            reader.during(Some("w::go"));
            let calls = reader.take(page_of(rows));
            reader.during(None);
            let parts = calls_of(
                "w",
                &calls,
                |id| reader.is_worker_function(id),
                &FunctionMocks::default(),
            );
            let acts = &reader.refusals().acts;
            let acts: Vec<Did> = acts.iter().map(|act| act.did.clone()).collect();
            (parts, acts, reader.refusals().strangers.len())
        };
        let run = || by(Some("run-token"));
        let queue = json!({ "worker": "queue" });

        let (parts, acts, _) = of(json!([attempt, made(queue.clone(), run(), Some(1))]));
        assert_eq!(parts.not_own, [provider]);
        assert_eq!(parts.called_by[0].caller_function.as_deref(), Some("w::go"));
        assert!(acts.is_empty());

        let (parts, acts, _) = of(json!([attempt, made(Value::Null, run(), Some(1))]));
        let [call] = &parts.engine[..] else {
            panic!("one call: {parts:?}")
        };
        assert_eq!((call.function_id.as_str(), call.nobody), (provider, true));
        assert!(!call.no_error, "the worker gets the error of the engine");
        assert_eq!(call.caller_function.as_deref(), Some("w::go"));
        assert!(acts.is_empty());

        // The second row never comes, or says that the engine did not make the call.
        assert_eq!(of(json!([attempt])).1, [Did::Undecided]);
        let denied = json!({ "kind": "denied", "attempt": 1, "code": "NO" });
        let no = Did::NotQueued { code: "NO".into() };
        assert_eq!(of(json!([attempt, denied])).1, [no]);
        let unknown = [Did::Made {
            why: "enqueue".into(),
        }];
        let (parts, acts, _) = of(json!([made(queue.clone(), Value::Null, None)]));
        assert_eq!((parts, &acts[..]), (CallParts::default(), &unknown[..]));
        let (parts, acts, _) = of(json!([made(queue.clone(), run(), None)]));
        assert_eq!((parts.not_own.len(), &acts[..]), (1, &unknown[..]));

        // The check itself, and a connection that no token explains.
        let check = by(Some("check-token"));
        let (parts, acts, _) = of(json!([made(queue.clone(), check, None)]));
        assert_eq!((parts, acts.len()), (CallParts::default(), 0));
        assert_eq!(of(json!([made(queue, by(None), Some(1))])).2, 1);
    }

    /// The second row can come after the read of the first one: the read waits for it, and not
    /// for ever.
    #[tokio::test(start_paused = true)]
    async fn a_read_waits_for_what_came_of_an_attempt() {
        let attempt: CallEvent = from_value(json!({ "kind": "attempt", "attempt": 1,
            "observer": "o", "caller": { "worker": "w", "proof": "run-token" } }))
        .expect("an event");
        let call: CallEvent = from_value(json!({ "kind": "call", "function_id": "h::sink",
            "observer": "o", "attempt": 1, "caller": { "worker": "w", "proof": "run-token" },
            "observing": { "worker": "w", "proof": "run-token" } }))
        .expect("an event");
        for late in [false, true] {
            let mut reader = CallsReader::new();
            let mut reads = 0;
            let calls = reader
                .read_with(|after| {
                    reads += 1;
                    let events = match (after, reads) {
                        (0, _) => vec![attempt.clone()],
                        (1, 4..) if !late => vec![call.clone()],
                        _ => vec![],
                    };
                    let next = after + events.len() as u64;
                    async move {
                        Ok(Page {
                            events,
                            next,
                            dropped: 0,
                        })
                    }
                })
                .await
                .expect("the events");
            assert_eq!(calls.len(), usize::from(!late));
            reader.during(None);
            assert_eq!(reader.refusals().acts.len(), usize::from(late));
        }
    }

    /// A caller can stop a read while it waits for what came of an attempt.
    #[tokio::test(start_paused = true)]
    async fn a_read_that_its_caller_stops_loses_no_call() {
        let caller = json!({ "worker": "w", "proof": "run-token" });
        let rows = json!([
            { "kind": "call", "function_id": "h::sink", "caller": caller },
            { "kind": "attempt", "attempt": 1, "observer": "o", "caller": caller },
        ]);
        let events: Vec<CallEvent> = from_value(rows).expect("the events");
        let mut reader = CallsReader::new();
        let read = reader.read_with(|after| {
            let events = if after == 0 { events.clone() } else { vec![] };
            let next = after + events.len() as u64;
            async move {
                Ok(Page {
                    events,
                    next,
                    dropped: 0,
                })
            }
        });
        let stopped = tokio::time::timeout(DECIDE / 2, read).await;
        assert!(stopped.is_err(), "it waits for the attempt");
        assert_eq!(reader.unread().len(), 1);
        assert_eq!(reader.unread().len(), 0);
    }

    /// The record keeps what a payload names: a namespace that is no text stays another one.
    #[test]
    fn the_record_keeps_the_names_of_a_payload() {
        let names = |payload: Value| {
            let call: RecordedCall = from_value(json!({
                "function_id": "engine::observers::list", "payload": payload,
                "caller": { "worker": "cron" },
            }))
            .expect("a call");
            let PayloadNames {
                id,
                function_id,
                namespace,
            } = call.payload;
            [id, function_id, namespace].map(Option::unwrap_or_default)
        };
        for (payload, expected) in [
            (
                json!({ "function_id": "cron::on-tick" }),
                ["", "cron::on-tick", ""],
            ),
            (
                json!({ "function_id": "a::b", "namespace": "shop", "worker": "x" }),
                ["", "a::b", "shop"],
            ),
            (json!({ "id": "a", "namespace": null }), ["a", "", ""]),
            (
                json!({ "id": 1, "function_id": ["a::b"], "namespace": 5 }),
                ["", "", "5"],
            ),
            (json!(["a::b"]), ["", "", ""]),
            (json!(null), ["", "", ""]),
        ] {
            assert_eq!(names(payload.clone()), expected, "{payload}");
        }
    }

    fn engine_call(function_id: &str, caller: Option<&str>, id: Option<&str>) -> EngineCall {
        EngineCall {
            function_id: function_id.into(),
            namespace: "default".into(),
            caller_function: caller.map(String::from),
            id: id.map(String::from),
            ..EngineCall::default()
        }
    }

    /// The check has the answer of a case that comes from its observer, which is gone after it. An
    /// observer of the worker with the same source is one more observer.
    #[test]
    fn a_case_from_an_observer_is_no_lost_event() {
        for (proof, source, is_lost) in [
            ("check-token", caller::SOURCE, false),
            ("run-token", caller::SOURCE, true),
            ("check-token", "x::saved", true),
        ] {
            let event = from_value(json!({
                "kind": "deliver", "at_ms": 5, "function_id": "w::f", "host": { "worker": "w" },
                "observer": "o", "source_function_id": source,
                "observing": { "worker": "w", "proof": proof },
            }));
            let mut reader = CallsReader::new();
            reader.take(vec![event.expect("an event")]);
            reader.ended_events(&[]);
            assert_eq!(
                !reader.refusals().events.is_empty(),
                is_lost,
                "{proof} {source}"
            );
        }
    }

    /// A handler of an event that fails is no proof of its function, and an observer that is gone
    /// or that is made again does not say how its calls ended.
    #[test]
    fn a_failed_call_of_an_observer_is_kept_for_its_target() {
        let failed = "a call of its observer failed with `TARGET_ERROR`";
        for (listed, why) in [
            (json!([["o", "w::f", 5, 2, {}]]), None),
            (
                json!([["o", "w::f", 5, 2, { "TARGET_ERROR": 1 }]]),
                Some(failed),
            ),
            // Another observer with the same id: made after the first call, or with fewer calls.
            (json!([["o", "w::f", 6, 2, {}]]), Some(EVENT_LOST)),
            (json!([["o", "w::f", 5, 1, {}]]), Some(EVENT_LOST)),
            (json!([["o", "w::g", 5, 2, {}]]), Some(EVENT_LOST)),
            (json!([["p", "w::f", 5, 2, {}]]), Some(EVENT_LOST)),
            (json!([]), Some(EVENT_LOST)),
        ] {
            let mut reader = CallsReader::new();
            for at_ms in [5, 7] {
                reader.take(vec![
                    from_value(json!({
                        "kind": "deliver", "at_ms": at_ms, "function_id": "w::f", "host": { "worker": "w" },
                        "observer": "o", "source_function_id": "x::saved",
                        "observing": { "worker": "w", "proof": "run-token" },
                    }))
                    .expect("an event"),
                ]);
            }
            let observers = listed.as_array().expect("a list").iter().map(|o| {
                from_value(json!({
                    "id": o[0], "function_id": "x::saved",
                    "target": { "function_id": o[1], "namespace": "default" },
                    "created_at_ms": o[2], "fires": o[3], "activation_failures": o[4], "state": "active",
                }))
                .expect("an observer")
            });
            reader.ended_events(&observers.collect::<Vec<_>>());
            let of_it = reader.refusals().events.get("w::f");
            assert_eq!(of_it.map(String::as_str), why, "{listed}");
        }
    }

    /// Only the observers of the check: the worker refuses its own ones as it likes.
    #[test]
    fn an_observer_of_the_check_that_the_worker_refused_later_is_kept() {
        let listed = |id: &str, state: &str, reason: Value| -> ListedObserver {
            from_value(json!({
                "id": id, "function_id": format!("w::{id}"), "target": { "function_id": EVENTS },
                "created_at_ms": 5, "fires": 0, "activation_failures": {}, "state": state,
                "reason": reason,
            }))
            .expect("an observer")
        };
        let gone = || json!({ "code": "GONE", "message": "no such table" });
        let mut reader = CallsReader::new();
        for id in ["refused", "active", "away"] {
            reader.watch(id);
        }
        reader.ended_events(&[
            listed("refused", "error", gone()),
            listed("active", "active", Value::Null),
            listed("away", "suspended", gone()),
            listed("not-of-the-check", "error", gone()),
        ]);
        let kept = ("w::refused".to_string(), "GONE: no such table".to_string());
        assert_eq!(reader.refusals().unobserved, BTreeSet::from([kept]));
    }

    /// The start and the cases are the same here. A worker that registers its own id again, also
    /// from a new connection, is one owner.
    #[test]
    fn an_id_with_two_owners_one_after_the_other_is_kept() {
        let event = |kind: &str, worker: &str| -> CallEvent {
            serde_json::from_value(json!({
                "kind": kind, "namespace": "default", "function_id": "w::f", "worker": worker,
                "proof": "run-token",
            }))
            .expect("an event")
        };
        for (first, second) in [("w", "v"), ("v", "w")] {
            let mut reader = CallsReader::new();
            assert!(!reader.is_gone(first), "it has no function");
            reader.take(vec![event("register", first), event("release", first)]);
            assert!(reader.is_gone(first) && !reader.is_gone(second));
            reader.take(vec![event("register", first)]);
            assert!(!reader.is_gone(first), "it came back");
            assert!(reader.refusals().taken.is_empty());
            reader.take(vec![event("release", first), event("register", second)]);
            let taken = Taken {
                function_id: "w::f".into(),
                owner: first.into(),
                worker: second.into(),
                released: true,
            };
            assert_eq!(reader.refusals().taken, [taken]);
        }
    }

    #[test]
    fn an_act_between_two_cases_has_the_case_before_it() {
        let made = |observer: &str| -> CallEvent {
            serde_json::from_value(json!({
                "kind": "observe", "observer": observer, "worker": "w", "proof": "run-token",
                "namespace": "default", "function_id": observer,
                "target_namespace": "default", "target_function_id": "w::sink",
            }))
            .expect("an event")
        };
        let mut reader = CallsReader::new();
        reader.take(vec![made("at::start")]);
        reader.during(Some("w::a"));
        reader.take(vec![made("in::a")]);
        reader.during(None);
        reader.take(vec![made("after::a")]);
        reader.during(Some("w::b"));
        reader.take(vec![made("in::b")]);
        reader.during(None);
        reader.take(vec![made("after::b")]);
        let acts = &reader.refusals().acts;
        let at: Vec<_> = acts
            .iter()
            .map(|act| {
                (
                    &*act.function_id,
                    act.during.as_deref(),
                    act.after.as_deref(),
                )
            })
            .collect();
        assert_eq!(
            at,
            [
                ("in::a", Some("w::a"), None),
                ("after::a", None, Some("w::a")),
                ("in::b", Some("w::b"), None),
                ("after::b", None, Some("w::b")),
            ]
        );
    }

    /// Only the event of the engine about the call of the check, in its case.
    #[test]
    fn a_refused_call_of_the_check_is_unrouted() {
        let event = |kind: &str, function_id: &str, proof: Value| -> CallEvent {
            let caller = json!({ "worker": "iii-fx-check", "proof": proof });
            let event = json!({
                "kind": kind, "function_id": function_id, "caller": caller,
                "worker": "iii-fx-check", "proof": proof,
            });
            serde_json::from_value(event).expect("an event")
        };
        let check = json!("check-token");
        let ours = event("unrouted", "w::f", check.clone());
        for (event, unrouted) in [
            (ours.clone(), true),
            (event("call", "w::f", check.clone()), false),
            (event("unrouted", "w::g", check), false),
            (event("unrouted", "w::f", json!("run-token")), false),
            (event("unrouted", "w::f", Value::Null), false),
        ] {
            let mut reader = CallsReader::new();
            reader.during(Some("w::f"));
            reader.take(vec![event.clone()]);
            assert_eq!(reader.unrouted(), unrouted, "{event:?}");
            assert!(!reader.refusals().unread);
        }
        // An earlier case does not say it of this one.
        let mut reader = CallsReader::new();
        reader.during(Some("w::f"));
        reader.take(vec![ours]);
        reader.during(Some("w::f"));
        assert!(!reader.unrouted());
    }

    fn registration(namespace: &str, worker: &str, connection: &str) -> CallEvent {
        CallEvent::Register(Registered {
            function_id: "w::f".into(),
            namespace: namespace.into(),
            worker: worker.into(),
            owner_id: Some(connection.into()),
            proof: Some(Proof::RunToken),
        })
    }

    #[test]
    fn a_republication_supersedes_only_the_same_namespace_and_worker() {
        let mut reader = CallsReader::new();
        reader.take(vec![registration("chosen", "w", "first")]);
        assert_eq!(
            reader.publication("w::f"),
            Some(("chosen", "w", Some("first")))
        );
        // Reattach can preserve the ID; a new connection can republish the function.
        reader.take(vec![
            registration("chosen", "w", "first"),
            registration("chosen", "w", "next"),
        ]);
        assert_eq!(
            reader.publication("w::f"),
            Some(("chosen", "w", Some("next")))
        );
        for (namespace, worker) in [("default", "w"), ("chosen", "other")] {
            let mut ambiguous = reader.clone();
            ambiguous.take(vec![registration(namespace, worker, "foreign")]);
            assert_eq!(ambiguous.publication("w::f"), None);
            assert!(!ambiguous.registered().contains_key("w::f"));
            assert!(ambiguous.functions_of("w").contains("w::f"));
        }
    }

    #[test]
    fn consumed_events_can_roll_out_but_missing_events_lose_the_record() {
        let mut reader = CallsReader::new();
        let read = |first: u64, events: Vec<CallEvent>, reader: &mut CallsReader| {
            let retained = events.len() as u64;
            block_on(reader.read_with(|after| {
                let skip = after.saturating_sub(first - 1).min(retained);
                std::future::ready(Ok(Page {
                    events: events[skip as usize..].to_vec(),
                    next: first - 1 + retained,
                    dropped: (first - 1).saturating_sub(after),
                }))
            }))
        };
        read(1, vec![registration("chosen", "w", "first")], &mut reader).unwrap();
        let event = CallEvent::Call(RecordedCall {
            at_ms: 0,
            invocation_id: None,
            function_id: "other::run".into(),
            namespace: "chosen".into(),
            host: None,
            payload: PayloadNames::default(),
            caller: Caller {
                worker: "w".into(),
                proof: Some(Proof::RunToken),
                function_id: Some("w::f".into()),
            },
            observer: None,
            observing: None,
            attempt: None,
            mock: None,
            stopped: false,
        });
        // Event 1 was already consumed; the ring now starts at 2. Its registration
        // is still evidence and the call read for the catalog is delivered once.
        let calls = read(2, vec![event.clone()], &mut reader).unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].function_id, "other::run");
        assert_eq!(
            reader.publication("w::f"),
            Some(("chosen", "w", Some("first")))
        );
        assert!(read(2, vec![event], &mut reader).unwrap().is_empty());
        let error = read(4, vec![registration("chosen", "w", "next")], &mut reader).unwrap_err();
        assert!(matches!(error, FxError::RecordLost { count: 1, .. }));
        assert_eq!(reader.after, 2);
        assert_eq!(
            reader.publication("w::f"),
            Some(("chosen", "w", Some("first")))
        );
    }

    #[test]
    fn a_dependency_is_up_by_its_name_too() {
        let mut reader = CallsReader::new();
        reader.take(vec![CallEvent::Register(Registered {
            function_id: "state::get".into(),
            worker: "6b1f0c1e-connection".into(),
            namespace: "default".into(),
            owner_id: None,
            proof: Some(Proof::RunToken),
        })]);
        assert!(reader.has_any_of("state"));
    }

    fn flow(
        name: Option<&str>,
        address: [u8; 4],
        port: u16,
        to: FlowPeer,
        action: FlowAction,
    ) -> NetworkFlow {
        NetworkFlow {
            at_ms: 1,
            address: IpAddr::V4(Ipv4Addr::from(address)),
            port,
            name: name.map(String::from),
            to,
            action,
            mode: NetworkMode::Observe,
        }
    }

    fn dns(name: &str) -> NetworkEvent {
        NetworkEvent::Dns(DnsQuery {
            at_ms: 1,
            name: name.into(),
            record_type: "A".into(),
            answers: vec![IpAddr::V4(Ipv4Addr::new(198, 18, 0, 1))],
            mode: NetworkMode::Observe,
        })
    }

    #[test]
    fn the_names_that_no_type_has_to_explain() {
        let events = vec![
            dns("localhost"),
            // A name under it, and a service name under it, are not free.
            dns("data.localhost"),
            dns("_data.localhost"),
            dns("_grpc_config.DB.internal."),
            dns("Evil.Example."),
            NetworkEvent::Tcp(flow(
                Some("db.internal"),
                [198, 18, 0, 1],
                443,
                FlowPeer::Outside,
                FlowAction::Allowed,
            )),
        ];
        assert_eq!(
            flows_of(&events, 49330).dns_only,
            ["_data.localhost", "data.localhost", "evil.example"]
        );
    }

    #[test]
    fn the_reverse_name_of_an_own_address_is_free() {
        let own = ["198.18.0.7", "fd00::2"].map(|a| a.parse::<IpAddr>().expect("address"));
        let six = format!("2.{}d.f.ip6.arpa", "0.".repeat(29));
        let stay = [
            "8.0.18.198.in-addr.arpa",
            "db.internal",
            "x.7.0.18.198.in-addr.arpa",
        ];
        let mut flows = Flows {
            dns_only: ["jail", "7.0.18.198.in-addr.arpa", &six]
                .into_iter()
                .chain(stay)
                .map(str::to_string)
                .collect(),
            ..Flows::default()
        };
        flows.of_the_machine("jail", &own.into());
        assert_eq!(flows.dns_only, stay);
    }

    #[test]
    fn the_addresses_of_the_machine_are_read() {
        let out = "127.0.0.1\n100.96.0.2\n00000000000000000000000000000001\n";
        let found: Vec<String> = addresses_in(out).map(|a| a.to_string()).collect();
        assert_eq!(found, ["127.0.0.1", "100.96.0.2", "::1"]);
    }

    #[test]
    fn the_name_of_the_machine_is_free() {
        let mut flows = Flows {
            found: Vec::new(),
            dns_only: ["box", "db.internal"].map(str::to_string).into(),
        };
        flows.of_the_machine("Box", &BTreeSet::new());
        assert_eq!(flows.dns_only, ["db.internal"]);
    }

    #[test]
    fn the_flows_of_a_vm_as_the_demo_builds_them() {
        let events = vec![
            dns("pg.orders.internal"),
            dns("carrier.mock"),
            dns("only.resolved"),
            dns("a.resolved"),
            // The engine: not the worker's.
            NetworkEvent::Tcp(flow(
                None,
                [100, 96, 0, 1],
                49330,
                FlowPeer::Host,
                FlowAction::Allowed,
            )),
            NetworkEvent::Tcp(flow(
                Some("pg.orders.internal"),
                [198, 18, 0, 2],
                5432,
                FlowPeer::Outside,
                FlowAction::Forwarded,
            )),
            NetworkEvent::Tcp(flow(
                Some("carrier.mock"),
                [198, 18, 0, 3],
                8080,
                FlowPeer::Outside,
                FlowAction::Forwarded,
            )),
            NetworkEvent::Tcp(flow(
                Some("pg.orders.internal"),
                [198, 18, 0, 2],
                5432,
                FlowPeer::Outside,
                FlowAction::Refused,
            )),
            // No name: the address. Another port of the host is the worker's.
            NetworkEvent::Udp(flow(
                None,
                [10, 0, 0, 9],
                53,
                FlowPeer::Outside,
                FlowAction::Refused,
            )),
            NetworkEvent::Tcp(flow(
                None,
                [100, 96, 0, 1],
                8080,
                FlowPeer::Host,
                FlowAction::Refused,
            )),
        ];
        let flows = flows_of(&events, 49330);
        let found: Vec<(&str, &str, u16, &str, u64)> = flows
            .found
            .iter()
            .map(|f| {
                (
                    f.protocol.as_str(),
                    f.host.as_str(),
                    f.port,
                    f.action.as_str(),
                    f.count,
                )
            })
            .collect();
        assert_eq!(
            found,
            vec![
                ("tcp", "pg.orders.internal", 5432, "forwarded", 2),
                ("tcp", "carrier.mock", 8080, "forwarded", 1),
                ("udp", "10.0.0.9", 53, "refused", 1),
                ("tcp", "100.96.0.1", 8080, "refused", 1),
            ]
        );
        assert_eq!(flows.dns_only, vec!["a.resolved", "only.resolved"]);
    }

    #[test]
    fn a_page_of_network_events_in_the_contract_form() {
        // As the adapter writes them: one JSON object per event.
        let page: NetworkEventsResponse = from_value(json!({
            "events": [
                { "kind": "dns", "at_ms": 1, "name": "feed.mock", "record_type": "A",
                  "answers": ["198.18.0.7"], "mode": "observe" },
                { "kind": "tcp", "at_ms": 2, "address": "198.18.0.7", "port": 8080,
                  "name": "feed.mock", "to": "outside", "action": "refused", "mode": "observe" },
                { "kind": "udp", "at_ms": 3, "address": "100.96.0.1", "port": 49330,
                  "to": "host", "action": "allowed", "mode": "observe" },
            ],
            "next": 3,
        }))
        .expect("a page");
        let flows = flows_of(&page.events, 49330);
        assert_eq!(
            flows.found,
            vec![Flow {
                protocol: "tcp".into(),
                host: "feed.mock".into(),
                port: 8080,
                action: "refused".into(),
                count: 1,
            }]
        );
        assert!(flows.dns_only.is_empty());
    }

    fn page(events: &[u64], next: u64, dropped: u64) -> Page<u64> {
        Page {
            events: events.to_vec(),
            next,
            dropped,
        }
    }

    fn block_on<F: Future>(future: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("a runtime")
            .block_on(future)
    }

    #[test]
    fn pages_are_read_until_one_is_empty() {
        let pages = RefCell::new(vec![page(&[1, 2], 2, 0), page(&[3], 3, 0), page(&[], 3, 0)]);
        let asked = RefCell::new(Vec::new());
        let mut after = 0;
        let events = block_on(read_pages("r", &mut after, |from| {
            asked.borrow_mut().push(from);
            let next = pages.borrow_mut().remove(0);
            async move { Ok(next) }
        }))
        .expect("events");
        assert_eq!(events, vec![1, 2, 3]);
        assert_eq!(after, 3);
        assert_eq!(*asked.borrow(), vec![0, 2, 3]);
    }

    #[test]
    fn a_page_that_does_not_move_ends_the_read() {
        let mut after = 5;
        let events = block_on(read_pages("r", &mut after, |_| async {
            Ok(page(&[9], 5, 0))
        }))
        .expect("events");
        assert_eq!((events, after), (vec![9], 5));
    }

    #[test]
    fn a_dropped_event_loses_the_record() {
        let mut after = 0;
        let error = block_on(read_pages("engine::calls::events", &mut after, |_| async {
            Ok(page(&[4], 4, 3))
        }))
        .expect_err("lost");
        assert_eq!(error.code(), "FX_RECORD_LOST");
        assert_eq!(error.to_string(), "engine::calls::events lost 3 events");
        assert_eq!(after, 0);
    }

    #[test]
    fn the_engine_of_the_check_records_calls_and_routes_to_the_adapter() {
        let spec = engine_spec(49555);
        assert_eq!(spec.url, "ws://127.0.0.1:49555");
        let manager = serde_yaml::to_string(&spec.workers["iii-worker-manager"]).expect("yaml");
        assert_eq!(manager, "host: 127.0.0.1\nport: 49555\n");
        assert!(spec.workers["iii-calls-record"].is_null());
        assert_eq!(
            spec.sandbox,
            Some(SandboxSpec {
                adapter: "sandbox-libkrun".into(),
                namespace: Some("default".into()),
            })
        );
    }

    #[test]
    fn the_cleanup_keeps_each_vm_once() {
        let vms = Vms::default();
        vms.add("a");
        vms.add("b");
        vms.add("a");
        vms.remove("b");
        assert_eq!(vms.ids(), vec!["a"]);
    }

    #[test]
    fn a_stack_with_nothing_left_drops_quietly() {
        let parts = Parts::default();
        assert!(parts.is_empty());
        drop(parts);
    }

    /// The 0.5.3 of the registry says that it is 0.5.2.
    #[test]
    fn an_adapter_without_the_policy_is_named() {
        let info: AdapterInfo = from_value(json!({
            "adapter": "sandbox-libkrun",
            "adapter_version": "0.5.2",
            "contract": { "major": 1, "minor": 4 },
            "features": ["worker.build"],
        }))
        .expect("info");
        assert!(!info.supports(FEATURE_NETWORK_POLICY));
        assert_eq!(
            no_policy_text(&info),
            "the sandbox adapter sandbox-libkrun 0.5.2 (contract 1.4) does not announce \
             `network.policy`. fx::check needs sandbox-libkrun 0.5.4 or later; set \
             III_FX_SANDBOX_ADAPTER to such a build."
        );
    }

    #[test]
    fn the_adapter_may_boot_each_custom_image() {
        let mut sandbox = Sandbox::new("/bin/adapter");
        assert_eq!(
            sandbox.configuration(),
            json!({
                "auto_install": true,
                "image_allowlist": ["node", "python"],
                "custom_images": {},
                "default_idle_timeout_secs": 1800,
                "max_exec_timeout_ms": 300000,
            })
        );
        sandbox.custom_images.insert(
            "rust-1.97.1".into(),
            "docker.io/library/rust:1.97.1-trixie".into(),
        );
        sandbox.images.push("node".into());
        let configuration = sandbox.configuration();
        assert_eq!(
            configuration["image_allowlist"],
            json!(["node", "python", "rust-1.97.1"])
        );
        assert_eq!(
            configuration["custom_images"],
            json!({ "rust-1.97.1": "docker.io/library/rust:1.97.1-trixie" })
        );
    }

    #[cfg(unix)]
    #[test]
    fn an_engine_that_exits_keeps_its_log() {
        let root = tempfile::tempdir().expect("dir");
        let mut options = Options::with_binary("/bin/false");
        options.temp_root = root.path().to_path_buf();
        let error = match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("a runtime")
            .block_on(Stack::start(&options))
        {
            Ok(_) => panic!("/bin/false is no engine"),
            Err(error) => error,
        };
        assert_eq!(error.code(), "FX_ENGINE_FAILED");
        let FxError::EngineFailed { log: Some(log), .. } = &error else {
            panic!("{error:?}");
        };
        assert!(log.starts_with(root.path()) && log.is_file(), "{error}");
        assert!(error.to_string().contains("Its log"), "{error}");
    }

    /// The engine fills a reference of a configuration from its environment, and each worker of
    /// the run can write a configuration. Cargo gives the two names to this test.
    #[cfg(unix)]
    #[test]
    fn the_engine_gets_only_what_the_compose_file_references() {
        use std::os::unix::fs::PermissionsExt;
        for name in ["CARGO_PKG_NAME", "CARGO_PKG_VERSION"] {
            assert!(std::env::var_os(name).is_some(), "{name}");
        }
        let root = tempfile::tempdir().expect("dir");
        let program = root.path().join("engine.sh");
        let out = root.path().join("env.txt");
        std::fs::write(&program, format!("#!/bin/sh\nenv > '{}'\n", out.display())).expect("write");
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        let mut options = Options::with_binary(&program);
        options.temp_root = root.path().to_path_buf();
        options.engine_references = BTreeSet::from(["CARGO_PKG_VERSION".to_string()]);
        options.engine_env = vec![("SET_BY_THE_CHECK".into(), "1".into())];
        let started = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("a runtime")
            .block_on(Stack::start(&options));
        assert!(started.is_err(), "the script is no engine");
        let env = std::fs::read_to_string(&out).expect("the env of the engine");
        let names: Vec<&str> = env
            .lines()
            .filter_map(|line| Some(line.split_once('=')?.0))
            .collect();
        for name in ["PATH", "CARGO_PKG_VERSION", "SET_BY_THE_CHECK", "NO_COLOR"] {
            assert!(names.contains(&name), "{name}: {names:?}");
        }
        assert!(!names.contains(&"CARGO_PKG_NAME"), "{names:?}");
    }

    #[test]
    fn the_tail_of_a_log() {
        let dir = tempfile::tempdir().expect("dir");
        let log = dir.path().join("a.log");
        std::fs::write(&log, "1\n2\n\n3\n4\n").expect("write");
        assert_eq!(tail(&log, 2), "3\n4");
        assert_eq!(tail(&log, 9), "1\n2\n3\n4");
        assert!(tail(&dir.path().join("none"), 2).starts_with('('));
    }
}
