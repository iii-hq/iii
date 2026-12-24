// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! An engine with the iii fx bootstrap and a control client that does what Compose does:
//! arm, ready, pages and revoke over the main listener, with the control secret.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use iii::EngineBuilder;
use iii::engine::Engine;
use iii_helpers::observability::OtelConfig;
use iii_sandbox_contract::{ControlSecret, FxBootstrap, TokenHash};
use iii_sdk::iii::WorkerMetadata;
use iii_sdk::protocol::CallRequest;
use iii_sdk::{Dispatch, IIIClient, InitOptions, WorkerIdentityMode, register_worker};
use serde_json::{Value, json};
use uuid::Uuid;

pub const SECRET: [u8; 32] = [0x5d; 32];

/// The token of the check's own connections, in [`SealedEngine::start_check`].
pub const CHECK_TOKEN: &str = "the-token-of-the-check";

pub struct SealedEngine {
    pub builder: EngineBuilder,
    /// The main listener: trusted workers, Compose, the operator.
    pub main: String,
    /// The private sealed listener.
    pub sealed: SocketAddr,
    pub breaches: PathBuf,
    pub dir: tempfile::TempDir,
    sealed_shutdown: tokio::sync::watch::Sender<bool>,
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

impl SealedEngine {
    /// An engine as Compose starts it: bootstrap, main worker listener, sealed listener.
    pub async fn start() -> Self {
        Self::start_at(tempfile::tempdir().unwrap()).await
    }

    /// [`Self::start`] with its breach table in `dir`: a restart of the same project.
    pub async fn start_at(dir: tempfile::TempDir) -> Self {
        Self::start_with(dir, None).await
    }

    /// The engine of an `fx::check`, as the check starts it: with the record of calls and the
    /// sandbox router, and with [`CHECK_TOKEN`] on its main listener.
    pub async fn start_check() -> Self {
        Self::start_with(tempfile::tempdir().unwrap(), Some(CHECK_TOKEN)).await
    }

    async fn start_with(dir: tempfile::TempDir, check: Option<&str>) -> Self {
        let port = free_port();
        let breaches = dir.path().join("fx-breaches.v1.json");
        let bootstrap = FxBootstrap {
            control: ControlSecret::from_bytes(SECRET),
            sealed_listener: format!("127.0.0.1:{}", free_port()).parse().unwrap(),
            breaches: breaches.clone(),
            check_token: check.map(TokenHash::of),
        };
        // The configuration store stays in `dir` too, never in the checkout.
        let configuration =
            json!({"adapter": {"name": "fs", "config": {"directory": dir.path().join("config")}}});
        let mut builder = EngineBuilder::new()
            .with_fx_bootstrap(bootstrap)
            .add_worker("configuration", Some(configuration));
        if check.is_some() {
            builder = builder
                .add_worker("iii-calls-record", None)
                .add_worker("iii-sandbox", Some(json!({"adapter": "sandbox-libkrun"})));
        }
        let mut builder = builder
            .add_worker(
                "iii-worker-manager",
                Some(json!({"host": "127.0.0.1", "port": port})),
            )
            .build()
            .await
            .unwrap();
        for worker in builder.running() {
            worker
                .worker
                .start_background_tasks(worker.shutdown_tx.subscribe(), worker.shutdown_tx.clone())
                .await
                .unwrap();
        }
        let (sealed_shutdown, rx) = tokio::sync::watch::channel(false);
        let sealed = builder
            .start_sealed_listener(rx)
            .await
            .unwrap()
            .expect("the bootstrap names a sealed listener");
        Self {
            builder,
            main: format!("ws://127.0.0.1:{port}"),
            sealed,
            breaches,
            dir,
            sealed_shutdown,
        }
    }

    /// Stops both listeners and the workers, and gives back the project folder: the next
    /// [`Self::start_at`] is a restart, not a second engine on the same table.
    pub async fn stop(self) -> tempfile::TempDir {
        let _ = self.sealed_shutdown.send(true);
        let main = self.main.trim_start_matches("ws://").to_owned();
        let sealed = self.sealed.to_string();
        self.builder.destroy().await.unwrap();
        for address in [main, sealed] {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
            while tokio::net::TcpStream::connect(&address).await.is_ok() {
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "{address} still accepts"
                );
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }
        self.dir
    }

    pub fn engine(&self) -> &Arc<Engine> {
        self.builder.engine()
    }

    pub fn sealed_url(&self) -> String {
        format!("ws://{}", self.sealed)
    }

    /// The connection that registered `function_id` in `namespace`.
    pub async fn owner_of(&self, namespace: &str, function_id: &str) -> Uuid {
        for _ in 0..100 {
            if let Some(owner) = self.engine().function_owner(namespace, function_id) {
                return owner;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("{namespace}/{function_id} was never registered");
    }
}

fn options(name: &str, namespace: Option<&str>, headers: HashMap<String, String>) -> InitOptions {
    InitOptions {
        metadata: Some(WorkerMetadata {
            name: name.to_owned(),
            ..WorkerMetadata::default()
        }),
        headers: Some(headers),
        namespace: namespace.map(str::to_owned),
        identity: WorkerIdentityMode::Explicit,
        otel: Some(OtelConfig {
            enabled: Some(false),
            ..Default::default()
        }),
        ..Default::default()
    }
}

/// A trusted worker on the main listener.
pub fn trusted(url: &str, name: &str) -> IIIClient {
    register_worker(url, options(name, None, HashMap::new()))
}

/// A worker on the main listener in `namespace`, as Compose starts one with no seal.
pub fn plain(url: &str, name: &str, namespace: &str) -> IIIClient {
    register_worker(url, options(name, Some(namespace), HashMap::new()))
}

/// A guest on the sealed listener with `token` as its `III_TOKEN`.
pub fn guest(url: &str, name: &str, namespace: &str, token: &str) -> IIIClient {
    let headers = HashMap::from([("Authorization".to_owned(), format!("Bearer {token}"))]);
    register_worker(url, options(name, Some(namespace), headers))
}

pub async fn call(
    sdk: &IIIClient,
    function_id: &str,
    payload: Value,
) -> Result<Value, iii_sdk::Error> {
    sdk.call(
        CallRequest {
            function_id: function_id.to_owned(),
            payload,
            timeout_ms: Some(5_000),
            action: None,
        }
        .dispatch(Dispatch::Remote),
    )
    .await
}

/// One sealed start, as Compose drives it.
pub struct Start {
    pub namespace: String,
    pub worker: String,
    pub seal_id: String,
    pub token: String,
    pub cursor: u64,
    pub package_pre: String,
    pub package_post: String,
    /// The operator's `config_override` of the arm.
    pub config_override: Option<Value>,
}

pub fn digest(byte: char) -> String {
    format!("sha256:{}", byte.to_string().repeat(64))
}

impl Start {
    pub fn new(namespace: &str, worker: &str) -> Self {
        Self {
            namespace: namespace.to_owned(),
            worker: worker.to_owned(),
            seal_id: Uuid::new_v4().simple().to_string(),
            token: Uuid::new_v4().simple().to_string(),
            cursor: 0,
            package_pre: digest('1'),
            package_post: digest('2'),
            config_override: None,
        }
    }

    fn run(&self) -> Value {
        json!({"vm_id": format!("{}-sandbox", self.worker), "instance": 1, "seal_id": self.seal_id})
    }

    fn secret() -> String {
        ControlSecret::from_bytes(SECRET).as_str().to_owned()
    }

    pub async fn arm(
        &self,
        control: &IIIClient,
        fx: Option<Value>,
    ) -> Result<Value, iii_sdk::Error> {
        self.arm_with(control, fx, None).await
    }

    /// [`Self::arm`] with the operator's `config_references`.
    pub async fn arm_with(
        &self,
        control: &IIIClient,
        fx: Option<Value>,
        config_references: Option<Value>,
    ) -> Result<Value, iii_sdk::Error> {
        let mut request = json!({
            "control_token": Self::secret(),
            "namespace": self.namespace,
            "worker": self.worker,
            "seal_id": self.seal_id,
            "generation": digest('3'),
            "package": self.package_pre,
            "token_hash": TokenHash::of(&self.token),
            "config_name": format!("{}-{}", self.namespace, self.worker),
        });
        if let Some(fx) = fx {
            request["fx"] = fx;
        }
        if let Some(references) = config_references {
            request["config_references"] = references;
        }
        if let Some(config_override) = &self.config_override {
            request["config_override"] = config_override.clone();
        }
        call(control, "engine::fx::seal::arm", request).await
    }

    pub async fn ready(&self, control: &IIIClient) -> Result<Value, iii_sdk::Error> {
        call(
            control,
            "engine::fx::seal::ready",
            json!({
                "control_token": Self::secret(),
                "namespace": self.namespace,
                "worker": self.worker,
                "package": self.package_post,
                "receipt": {"run": self.run(), "boundary": "vm"},
            }),
        )
        .await
    }

    /// What Compose sends for a run whose binary `fx::prove` made: the program of each function.
    #[allow(dead_code, reason = "not every test binary has a proof")]
    pub async fn vouch(
        &self,
        control: &IIIClient,
        programs: Value,
    ) -> Result<Value, iii_sdk::Error> {
        let request = json!({
            "control_token": Self::secret(),
            "namespace": self.namespace,
            "worker": self.worker,
            "seal_id": self.seal_id,
            "package": self.package_pre,
            "programs": programs,
        });
        call(control, "engine::fx::proof::vouch", request).await
    }

    /// One page at the cursor with refusals to `refused` and `dropped` lost events.
    pub async fn page(
        &mut self,
        control: &IIIClient,
        refused: &[(&str, u16)],
        dropped: u64,
        last: bool,
    ) -> Result<Value, iii_sdk::Error> {
        let events: Vec<Value> = refused
            .iter()
            .enumerate()
            .map(|(index, (host, port))| {
                json!({"sequence": self.cursor + 1 + index as u64, "at_ms": 1_700_000_000_000_u64, "host": host, "port": port})
            })
            .collect();
        let next = self.cursor + refused.len() as u64 + dropped;
        let mut request = json!({
            "control_token": Self::secret(),
            "namespace": self.namespace,
            "worker": self.worker,
            "after": self.cursor,
            "page": {"run": self.run(), "events": events, "next": next, "dropped": dropped},
        });
        if last {
            request["final"] = json!(true);
        }
        let answer = call(control, "engine::fx::seal::events", request).await;
        if answer.is_ok() {
            self.cursor = next;
        }
        answer
    }

    pub async fn revoke(&self, control: &IIIClient, reason: &str) -> Result<Value, iii_sdk::Error> {
        call(
            control,
            "engine::fx::seal::revoke",
            json!({
                "control_token": Self::secret(),
                "namespace": self.namespace,
                "worker": self.worker,
                "seal_id": self.seal_id,
                "reason": reason,
            }),
        )
        .await
    }
}
