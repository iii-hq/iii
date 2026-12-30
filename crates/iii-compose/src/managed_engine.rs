// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! Lifecycle of the engine process owned by `iii compose --up`.

use std::{
    io::{Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    process::{ExitStatus, Stdio},
    time::Duration,
};

use serde::Serialize;
use tokio::io::AsyncReadExt;

use crate::{
    config::{CONFIGURABLE_ENGINE_WORKERS, EngineSpec},
    error::{ComposeError, Result},
    process::{ChildOutput, DEFAULT_STOP_GRACE, Supervised},
    state::StateStore,
};

/// Maximum size of the active engine log before it rolls into an archive.
const ENGINE_LOG_MAX_BYTES: u64 = 10 * 1024 * 1024;
/// Number of old engine log segments retained beside `engine.log`.
const ENGINE_LOG_ARCHIVES: usize = 3;
const ENGINE_LOCK_FILE: &str = "engine.lock";
const ENGINE_CONFIG_FILE: &str = "engine-config.yaml";
const DEFAULT_WORKER_MANAGER_HOST: &str = "0.0.0.0";

/// Private marker enabling the managed engine's stdin lifeline.
const ENGINE_LIFELINE_STDIN_ENV: &str = "III_COMPOSE_ENGINE_LIFELINE_STDIN";
/// The breach table of a managed engine, in its owner-only state directory.
const FX_BREACHES_FILE: &str = "fx-breaches.v1.json";
const DEFAULT_WORKER_MANAGER_PORT: u16 = 49134;

/// The engine process owned by one foreground compose invocation.
pub struct ManagedEngine {
    process: Supervised,
    logs: LogCapture,
    /// Set once the engine's stderr says its sealed listener step ended without a port race.
    sealed_line: tokio::sync::watch::Receiver<bool>,
    config_path: PathBuf,
    log_path: PathBuf,
    remove_config_on_stop: bool,
    _lifeline: EngineLifeline,
    _namespace_lock: Option<NamespaceLock>,
    #[allow(dead_code)] // the sealed start reads it
    seal_control: Option<SealControl>,
}

/// What Compose holds to seal workers on the engine it manages (iii fx): the control secret
/// of the engine's bootstrap, the private sealed listener, and the breach table. Only in
/// memory: the engine got it on its private stdin.
#[derive(Debug, Clone)]
#[allow(dead_code)] // the sealed start reads it
pub struct SealControl {
    secret: iii_sandbox_contract::ControlSecret,
    sealed_listener: std::net::SocketAddr,
    breaches: PathBuf,
    /// The port of each `iii-worker-manager` listener of the engine's config; `Err` names one
    /// that does not resolve.
    listener_ports: std::result::Result<Vec<u16>, String>,
    /// The engine of `fx::check` only: the token of the check's own connections.
    check_token: Option<iii_sandbox_contract::ControlSecret>,
}

/// 32 random bytes. The Debug of the type does not show them.
fn random_secret() -> std::result::Result<iii_sandbox_contract::ControlSecret, getrandom::Error> {
    let mut bytes = [0_u8; 32];
    getrandom::getrandom(&mut bytes)?;
    Ok(iii_sandbox_contract::ControlSecret::from_bytes(bytes))
}

#[allow(dead_code)] // the sealed start reads it
impl SealControl {
    /// A fresh secret, a free loopback port for the sealed listener that is no port of
    /// `reserved`, and the breach table in `state_dir`. `listener_ports`: [`worker_manager_ports`]
    /// of the engine's config.
    fn mint(
        state_dir: &Path,
        listener_ports: std::result::Result<Vec<u16>, String>,
        reserved: &[u16],
    ) -> Result<Self> {
        Self::mint_with(state_dir, listener_ports, reserved, || {
            std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        })
    }

    /// [`Self::mint`] with `bind` as the port probe.
    fn mint_with(
        state_dir: &Path,
        listener_ports: std::result::Result<Vec<u16>, String>,
        reserved: &[u16],
        bind: impl FnMut() -> std::io::Result<std::net::TcpListener>,
    ) -> Result<Self> {
        let failed = |message: String| ComposeError::EngineSpawnFailed { message };
        let secret = random_secret()
            .map_err(|err| failed(format!("could not make the engine control secret: {err}")))?;
        let probe = pick_sealed_port(reserved, bind).map_err(|err| {
            failed(format!(
                "could not pick a port for the sealed listener: {err}"
            ))
        })?;
        let breaches = std::path::absolute(state_dir.join(FX_BREACHES_FILE)).map_err(|source| {
            ComposeError::Io {
                path: state_dir.to_path_buf(),
                source,
            }
        })?;
        Ok(Self {
            secret,
            sealed_listener: probe,
            breaches,
            listener_ports,
            check_token: None,
        })
    }

    /// The seal control of the engine of a check: its other listeners ask for a new token too.
    fn for_check(mut self) -> Result<Self> {
        let token = random_secret().map_err(|err| ComposeError::EngineSpawnFailed {
            message: format!("could not make the token of the check: {err}"),
        })?;
        self.check_token = Some(token);
        Ok(self)
    }

    /// The token of the check's own connections, on the engine of `fx::check`.
    pub fn check_token(&self) -> Option<&iii_sandbox_contract::ControlSecret> {
        self.check_token.as_ref()
    }

    /// A seal control with no `iii-worker-manager` listener, for a fake engine.
    #[cfg(test)]
    pub(crate) fn for_tests(state_dir: &Path) -> Self {
        Self::mint(state_dir, Ok(Vec::new()), &[]).expect("a seal control")
    }

    /// The control secret: the `control_token` of every `engine::fx::seal::*` call.
    pub fn secret(&self) -> &iii_sandbox_contract::ControlSecret {
        &self.secret
    }

    /// The private sealed listener. A seal grants this address, never the main listener.
    pub fn sealed_listener(&self) -> std::net::SocketAddr {
        self.sealed_listener
    }

    pub fn breaches(&self) -> &Path {
        &self.breaches
    }

    /// The ports no seal grants: each `iii-worker-manager` listener of the engine and the port
    /// of `engine_url`, never the sealed listener's. `Err` when one does not resolve.
    pub fn operator_ports(&self, engine_url: &str) -> std::result::Result<Vec<u16>, String> {
        let mut ports = self.listener_ports.clone()?;
        ports.extend(
            url::Url::parse(engine_url)
                .ok()
                .and_then(|url| url.port_or_known_default()),
        );
        ports.retain(|port| *port != self.sealed_listener.port());
        ports.sort_unstable();
        ports.dedup();
        Ok(ports)
    }

    /// The first line of the engine's stdin, newline included. `Err` when the engine could not
    /// read it: a path that does not encode, or a line over the engine's limit.
    fn bootstrap_line(&self) -> Result<String> {
        let failed = |message: String| ComposeError::EngineSpawnFailed { message };
        let bootstrap = iii_sandbox_contract::EngineBootstrap {
            fx: iii_sandbox_contract::FxBootstrap {
                control: self.secret.clone(),
                sealed_listener: self.sealed_listener,
                breaches: self.breaches.clone(),
                check_token: self
                    .check_token
                    .as_ref()
                    .map(|token| iii_sandbox_contract::TokenHash::of(token.as_str())),
            },
        };
        let mut line = serde_json::to_string(&bootstrap)
            .map_err(|err| failed(format!("the engine bootstrap does not encode: {err}")))?;
        line.push('\n');
        let max = iii_sandbox_contract::ENGINE_BOOTSTRAP_MAX_BYTES;
        if line.len() > max {
            return Err(failed(format!(
                "the engine bootstrap is {} bytes, over the {max} the engine reads; move the \
                 project's state to a shorter path, for example with III_COMPOSE_STATE_DIR",
                line.len()
            )));
        }
        Ok(line)
    }
}

impl ManagedEngine {
    /// Starts the current `iii` executable with output detached from compose's
    /// terminal and captured in the owning project's namespace directory.
    pub async fn start(
        spec: &EngineSpec,
        daemon_namespace: &str,
        compose_path: &Path,
    ) -> Result<Self> {
        ensure_listener_available(spec)?;
        let executable =
            std::env::current_exe().map_err(|err| ComposeError::EngineSpawnFailed {
                message: format!("could not locate the current iii executable: {err}"),
            })?;
        let store = StateStore::for_project(daemon_namespace, compose_path)?;
        let namespace_dir = store.dir();
        let lock_dir = namespace_dir.to_path_buf();
        let namespace = daemon_namespace.to_string();
        let namespace_lock =
            tokio::task::spawn_blocking(move || NamespaceLock::acquire(&lock_dir, &namespace))
                .await
                .map_err(|source| ComposeError::EngineSpawnFailed {
                    message: format!("could not claim the managed engine namespace: {source}"),
                })??;
        let config_path = materialize_engine_config(spec, namespace_dir, daemon_namespace)?;
        let log_path = engine_log_path(namespace_dir);
        // The sealed listener never takes a port another listener of the engine binds.
        let reserved: Vec<u16> = listener_ports_of(spec).into_iter().flatten().collect();
        let mut engine = Self::spawn_sealing(
            &executable,
            &config_path,
            &log_path,
            daemon_namespace,
            None,
            |taken| {
                let reserved = [reserved.as_slice(), taken].concat();
                SealControl::mint(namespace_dir, worker_manager_ports(spec), &reserved)
            },
        )
        .await?;
        engine._namespace_lock = Some(namespace_lock);
        Ok(engine)
    }

    /// Spawns the engine with a seal control from `mint`, and spawns it again with a new one
    /// when another process took the sealed port before the engine bound it, at most
    /// [`SEALED_PORT_RETRIES`] times. `mint` gets the ports taken so far.
    async fn spawn_sealing(
        executable: &Path,
        config_path: &Path,
        log_path: &Path,
        namespace: &str,
        isolated: Option<&Isolated>,
        mut mint: impl FnMut(&[u16]) -> Result<SealControl>,
    ) -> Result<Self> {
        // The configuration of a start that is cancelled before its engine runs.
        struct Pending<'a>(Option<&'a Path>);
        impl Drop for Pending<'_> {
            fn drop(&mut self) {
                if let Some(path) = self.0 {
                    let _ = std::fs::remove_file(path);
                }
            }
        }
        // A start cancelled while it waits for the sealed listener stops the engine first, and
        // its configuration goes after it: an engine that still starts writes a default one
        // where it finds none.
        struct Starting(Option<ManagedEngine>);
        impl Drop for Starting {
            fn drop(&mut self) {
                if let Some(engine) = self.0.take() {
                    engine.stop_blocking(DEFAULT_STOP_GRACE);
                }
            }
        }
        let mut pending = Pending(Some(config_path));
        let mut taken = Vec::new();
        loop {
            let seal_control = mint(&taken)?;
            let port = seal_control.sealed_listener.port();
            let engine = Self::spawn_placed(
                executable,
                config_path,
                log_path,
                namespace,
                isolated,
                Some(seal_control),
            )
            .await?;
            let mut starting = Starting(Some(engine));
            let port_taken = match &starting.0 {
                Some(engine) => engine.sealed_port_taken().await,
                None => false,
            };
            let Some(engine) = starting.0.take() else {
                unreachable!("only a drop takes the engine before this");
            };
            if !port_taken {
                pending.0 = None;
                return Ok(engine);
            }
            // One writer at a time on the log.
            engine.finish_logging().await;
            taken.push(port);
            if taken.len() > SEALED_PORT_RETRIES {
                let _ = std::fs::remove_file(config_path);
                return Err(ComposeError::EngineSpawnFailed {
                    message: format!(
                        "another process took the sealed listener port of the engine before \
                         it bound it, {} times (ports {taken:?}); start the project again",
                        taken.len()
                    ),
                });
            }
        }
    }

    /// Whether the engine ended because another process took its sealed port. Waits for the
    /// end of its sealed listener step: its stderr line, its exit, or [`SEALED_LISTENER_WITHIN`];
    /// past that, the readiness wait of `up` goes on.
    async fn sealed_port_taken(&self) -> bool {
        let mut line = self.sealed_line.clone();
        let told = async {
            // A closed stderr without the line: the exit says what happened.
            if line.wait_for(|told| *told).await.is_err() {
                std::future::pending::<()>().await;
            }
        };
        tokio::select! {
            status = self.process.wait() => {
                status.code() == Some(crate::fx::seal::ENGINE_EXIT_SEALED_PORT_IN_USE)
            }
            () = told => false,
            () = tokio::time::sleep(SEALED_LISTENER_WITHIN) => false,
        }
    }

    /// The engine of `fx::check`, which no compose project owns: its config and
    /// log in `isolated.state_dir`, with no namespace lock, since that
    /// directory is the caller's own. Each of its listeners asks for a token:
    /// [`SealControl::check_token`], or on the sealed one the token of a worker.
    pub(crate) async fn start_isolated(
        spec: &EngineSpec,
        namespace: &str,
        isolated: &Isolated,
    ) -> Result<Self> {
        ensure_listener_available(spec)?;
        let config_path = materialize_engine_config(spec, &isolated.state_dir, namespace)?;
        let log_path = engine_log_path(&isolated.state_dir);
        let reserved: Vec<u16> = listener_ports_of(spec).into_iter().flatten().collect();
        Self::spawn_sealing(
            &isolated.executable,
            &config_path,
            &log_path,
            namespace,
            Some(isolated),
            |taken| {
                let reserved = [reserved.as_slice(), taken].concat();
                SealControl::mint(&isolated.state_dir, worker_manager_ports(spec), &reserved)?
                    .for_check()
            },
        )
        .await
    }

    #[cfg(test)]
    async fn spawn_with_materialized_config(
        executable: &Path,
        config_path: &Path,
        log_path: &Path,
        namespace: &str,
        seal_control: Option<SealControl>,
    ) -> Result<Self> {
        Self::spawn_placed(
            executable,
            config_path,
            log_path,
            namespace,
            None,
            seal_control,
        )
        .await
    }

    async fn spawn_placed(
        executable: &Path,
        config_path: &Path,
        log_path: &Path,
        namespace: &str,
        isolated: Option<&Isolated>,
        seal_control: Option<SealControl>,
    ) -> Result<Self> {
        // Cancellation before spawn must remove the materialized configuration.
        struct PendingConfig(Option<PathBuf>);
        impl Drop for PendingConfig {
            fn drop(&mut self) {
                if let Some(path) = &self.0 {
                    let _ = std::fs::remove_file(path);
                }
            }
        }
        let mut pending = PendingConfig(Some(config_path.to_path_buf()));
        match Self::spawn_at(
            executable,
            config_path,
            log_path,
            namespace,
            isolated,
            seal_control,
        )
        .await
        {
            Ok(mut engine) => {
                pending.0 = None;
                engine.remove_config_on_stop = true;
                Ok(engine)
            }
            Err(error) => {
                let _ = std::fs::remove_file(config_path);
                Err(error)
            }
        }
    }

    #[cfg(test)]
    async fn spawn_with_paths(
        executable: &Path,
        config_path: &Path,
        log_path: &Path,
        namespace: &str,
    ) -> Result<Self> {
        Self::spawn_at(executable, config_path, log_path, namespace, None, None).await
    }

    async fn spawn_at(
        executable: &Path,
        config_path: &Path,
        log_path: &Path,
        namespace: &str,
        isolated: Option<&Isolated>,
        seal_control: Option<SealControl>,
    ) -> Result<Self> {
        let parent = log_path.parent().unwrap_or_else(|| Path::new("."));
        std::fs::create_dir_all(parent).map_err(|source| ComposeError::Io {
            path: parent.to_path_buf(),
            source,
        })?;
        owner_only(parent).map_err(|source| ComposeError::Io {
            path: parent.to_path_buf(),
            source,
        })?;

        let owned_log_path = log_path.to_path_buf();
        let log = tokio::task::spawn_blocking(move || {
            RotatingLog::open(&owned_log_path, ENGINE_LOG_MAX_BYTES, ENGINE_LOG_ARCHIVES)
        })
        .await
        .map_err(|source| ComposeError::EngineSpawnFailed {
            message: format!("could not prepare the engine log: {source}"),
        })?
        .map_err(|source| ComposeError::Io {
            path: log_path.to_path_buf(),
            source,
        })?;

        // Checked before the spawn: an engine never starts with a bootstrap it cannot read.
        let bootstrap = seal_control
            .as_ref()
            .map(SealControl::bootstrap_line)
            .transpose()?;
        let mut command =
            engine_command(executable, config_path, namespace, seal_control.is_some());
        if let Some(isolated) = isolated {
            for name in &isolated.left_out {
                if name != ENGINE_LIFELINE_STDIN_ENV {
                    command.env_remove(name);
                }
            }
            command
                .current_dir(&isolated.cwd)
                .envs(isolated.env.iter().map(|(name, value)| (name, value)));
        }
        let (process, output, mut lifeline) =
            spawn_managed_engine(command).map_err(|err| ComposeError::EngineSpawnFailed {
                message: format!("could not start {}: {err}", executable.display()),
            })?;
        let (logs, sealed_line) = capture_output(output, log);
        if let Some(line) = bootstrap {
            use tokio::io::AsyncWriteExt;
            let written = async {
                lifeline._stdin.write_all(line.as_bytes()).await?;
                lifeline._stdin.flush().await
            };
            if let Err(err) = written.await {
                process.stop(DEFAULT_STOP_GRACE).await;
                return Err(ComposeError::EngineSpawnFailed {
                    message: format!("could not hand the managed engine its bootstrap: {err}"),
                });
            }
        }

        Ok(Self {
            process,
            logs,
            sealed_line,
            config_path: config_path.to_path_buf(),
            log_path: log_path.to_path_buf(),
            remove_config_on_stop: false,
            _lifeline: lifeline,
            _namespace_lock: None,
            seal_control,
        })
    }

    /// The seal control of this engine.
    #[allow(dead_code)] // the sealed start reads it
    pub fn seal_control(&self) -> Option<&SealControl> {
        self.seal_control.as_ref()
    }

    pub fn pid(&self) -> u32 {
        self.process.pid
    }

    pub fn config_path(&self) -> &Path {
        &self.config_path
    }

    pub fn log_path(&self) -> &Path {
        &self.log_path
    }

    pub fn follow_command(&self) -> String {
        follow_command(&self.log_path)
    }

    pub fn log_tail(&self) -> Option<String> {
        log_tail(&self.log_path)
    }

    #[cfg(test)]
    async fn wait(&self) -> ExitStatus {
        let status = self.process.wait().await;
        self.finish_logging().await;
        status
    }

    pub fn poll(&self) -> crate::process::Outcome {
        self.process.poll()
    }

    /// Its exit status once it has exited, recorded on `client` so teardown
    /// stops asking over its bus.
    pub fn poll_exit(&self, client: &crate::engine::EngineClient) -> Option<ExitStatus> {
        let crate::process::Outcome::Exited(status) = self.poll() else {
            return None;
        };
        client.mark_exited();
        Some(status)
    }

    pub async fn stop(&self, grace: Duration) -> ExitStatus {
        let status = self.process.stop(grace).await;
        self.finish_logging().await;
        if self.remove_config_on_stop {
            let _ = std::fs::remove_file(&self.config_path);
        }
        status
    }

    pub async fn stop_with_default_grace(&self) -> ExitStatus {
        self.stop(DEFAULT_STOP_GRACE).await
    }

    /// Stops it with no runtime, for a drop: closes its lifeline, on which it
    /// exits, then stops its group as [`Supervised::stop_blocking`] does. Blocks.
    pub(crate) fn stop_blocking(self, grace: Duration) {
        let ManagedEngine {
            process,
            config_path,
            remove_config_on_stop,
            _lifeline: lifeline,
            ..
        } = self;
        drop(lifeline);
        process.stop_blocking(grace);
        if remove_config_on_stop {
            let _ = std::fs::remove_file(&config_path);
        }
    }

    /// Lets the output readers flush the final bytes after the child exits.
    pub async fn finish_logging(&self) {
        let _ = tokio::time::timeout(Duration::from_secs(2), self.logs.wait()).await;
    }
}

/// Where an engine that no compose project owns runs (see
/// [`ManagedEngine::start_isolated`]).
#[derive(Debug, Clone)]
pub(crate) struct Isolated {
    /// The `iii` binary. Compose's own is the running executable; a test's is not.
    pub executable: PathBuf,
    /// The working directory: the engine writes `./data` there.
    pub cwd: PathBuf,
    /// Holds the engine's config and its log.
    pub state_dir: PathBuf,
    /// The names of compose's environment that it starts without.
    pub left_out: Vec<std::ffi::OsString>,
    /// Set in its environment, over compose's.
    pub env: Vec<(std::ffi::OsString, std::ffi::OsString)>,
}

/// The Compose-owned endpoint whose lifetime governs only the managed engine.
struct EngineLifeline {
    _stdin: tokio::process::ChildStdin,
}

/// The command that starts the managed engine. It inherits Compose's environment, except a
/// registry credential ([`iii_registry::credentials::CREDENTIAL_ENV`]): Compose installs packages
/// itself, and the engine has no use for the token.
/// With `bootstrap`, the engine reads an [`iii_sandbox_contract::EngineBootstrap`] line on its
/// stdin first.
fn engine_command(
    executable: &Path,
    config_path: &Path,
    namespace: &str,
    bootstrap: bool,
) -> tokio::process::Command {
    let marker = if bootstrap {
        iii_sandbox_contract::ENGINE_LIFELINE_BOOTSTRAP
    } else {
        "1"
    };
    let mut command = tokio::process::Command::new(executable);
    command
        .arg("--config")
        .arg(config_path)
        .env(ENGINE_LIFELINE_STDIN_ENV, marker)
        .stdin(Stdio::piped());
    for name in iii_registry::credentials::CREDENTIAL_ENV {
        command.env_remove(name);
    }
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::process::CommandExt;

        command
            .as_std_mut()
            .arg0(crate::process_title::command_name(
                crate::process_title::Role::Engine,
                namespace,
            ));
    }
    #[cfg(not(target_os = "linux"))]
    let _ = namespace;
    command
}

fn spawn_managed_engine(
    command: tokio::process::Command,
) -> std::io::Result<(Supervised, ChildOutput, EngineLifeline)> {
    let (process, output, stdin) = crate::process::spawn_supervised_piped_with_stdin(command)?;
    Ok((process, output, EngineLifeline { _stdin: stdin }))
}

#[derive(Serialize)]
struct MaterializedEngineConfig<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    registration_namespace_grace_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    observers: Option<&'a serde_yaml::Value>,
    workers: Vec<MaterializedWorker<'a>>,
    /// Always written, so the router is bound whether or not the file asks.
    sandbox: MaterializedSandbox<'a>,
}

#[derive(Serialize)]
struct MaterializedSandbox<'a> {
    adapter: &'a str,
    namespace: &'a str,
}

#[derive(Serialize)]
struct MaterializedWorker<'a> {
    name: &'a str,
    config: &'a serde_yaml::Value,
}

/// `owner_namespace` is the project's own: the adapter runs there unless
/// `engine.sandbox.namespace` says otherwise.
fn materialize_engine_config(
    spec: &EngineSpec,
    namespace_dir: &Path,
    owner_namespace: &str,
) -> Result<PathBuf> {
    std::fs::create_dir_all(namespace_dir).map_err(|source| ComposeError::Io {
        path: namespace_dir.to_path_buf(),
        source,
    })?;
    owner_only(namespace_dir).map_err(|source| ComposeError::Io {
        path: namespace_dir.to_path_buf(),
        source,
    })?;

    let inferred_worker_manager = (!spec.workers.contains_key("iii-worker-manager"))
        .then(|| worker_manager_config_from_url(&spec.url))
        .transpose()?;
    let mut workers = Vec::new();
    for worker_type in CONFIGURABLE_ENGINE_WORKERS {
        workers.extend(
            spec.workers
                .iter()
                .filter(|(name, _)| crate::config::engine_worker_type(name) == *worker_type)
                .map(|(name, config)| MaterializedWorker { name, config }),
        );
        if *worker_type == "iii-worker-manager"
            && let Some(config) = inferred_worker_manager.as_ref()
        {
            workers.push(MaterializedWorker {
                name: "iii-worker-manager",
                config,
            });
        }
    }
    let document = MaterializedEngineConfig {
        registration_namespace_grace_ms: spec.registration_namespace_grace_ms,
        observers: spec.observers.as_ref(),
        workers,
        sandbox: MaterializedSandbox {
            adapter: spec
                .sandbox
                .as_ref()
                .map_or(iii_sandbox_contract::DEFAULT_ADAPTER, |sandbox| {
                    sandbox.adapter.as_str()
                }),
            namespace: spec
                .sandbox
                .as_ref()
                .and_then(|sandbox| sandbox.namespace.as_deref())
                .unwrap_or(owner_namespace),
        },
    };
    let text = serde_yaml::to_string(&document).map_err(|err| ComposeError::EngineSpawnFailed {
        message: format!("could not serialize managed engine configuration: {err}"),
    })?;

    let path = namespace_dir.join(ENGINE_CONFIG_FILE);
    let temp = namespace_dir.join(format!("{ENGINE_CONFIG_FILE}.tmp"));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&temp).map_err(|source| ComposeError::Io {
        path: temp.clone(),
        source,
    })?;
    file.write_all(text.as_bytes())
        .and_then(|()| file.sync_all())
        .map_err(|source| ComposeError::Io {
            path: temp.clone(),
            source,
        })?;
    owner_only(&temp).map_err(|source| ComposeError::Io {
        path: temp.clone(),
        source,
    })?;
    std::fs::rename(&temp, &path).map_err(|source| ComposeError::Io {
        path: path.clone(),
        source,
    })?;
    owner_only(&path).map_err(|source| ComposeError::Io {
        path: path.clone(),
        source,
    })?;
    Ok(path)
}

#[derive(Debug)]
struct EngineEndpoint {
    worker_host: String,
    port: u16,
}

fn engine_endpoint(engine_url: &str) -> Result<EngineEndpoint> {
    let url = url::Url::parse(engine_url).map_err(|_| ComposeError::EngineSpawnFailed {
        message: "engine.url must be a valid ws:// or wss:// URL".to_string(),
    })?;
    if !matches!(url.scheme(), "ws" | "wss") {
        return Err(ComposeError::EngineSpawnFailed {
            message: "engine.url must be a valid ws:// or wss:// URL".to_string(),
        });
    }
    let worker_host = match url.host() {
        Some(url::Host::Ipv6(address)) => format!("[{address}]"),
        Some(host) => host.to_string(),
        None => {
            return Err(ComposeError::EngineSpawnFailed {
                message: "engine.url must include a host".to_string(),
            });
        }
    };
    let port = url
        .port_or_known_default()
        .ok_or_else(|| ComposeError::EngineSpawnFailed {
            message: "engine.url must include a port".to_string(),
        })?;
    Ok(EngineEndpoint { worker_host, port })
}

fn effective_listener_endpoint(spec: &EngineSpec) -> Result<EngineEndpoint> {
    let url_endpoint = engine_endpoint(&spec.url)?;
    let Some(config) = spec.workers.get("iii-worker-manager") else {
        return Ok(url_endpoint);
    };
    let mapping = config
        .as_mapping()
        .expect("engine worker mappings are validated while the compose file is parsed");
    let field = |name: &str| mapping.get(serde_yaml::Value::String(name.to_string()));
    let worker_host = match field("host") {
        Some(serde_yaml::Value::String(host)) => expand_engine_env_references(host)?,
        Some(_) => {
            return Err(ComposeError::EngineSpawnFailed {
                message: "iii-worker-manager host must be a string".to_string(),
            });
        }
        None => DEFAULT_WORKER_MANAGER_HOST.to_string(),
    };
    let port = listener_port(mapping)?;

    if port != url_endpoint.port {
        return Err(ComposeError::ManagedEngineEndpointMismatch {
            url_port: url_endpoint.port,
            listener_port: port,
        });
    }

    Ok(EngineEndpoint { worker_host, port })
}

/// The `port` of one `iii-worker-manager` config, as the engine reads it.
fn listener_port(mapping: &serde_yaml::Mapping) -> Result<u16> {
    match mapping.get(serde_yaml::Value::String("port".to_string())) {
        Some(serde_yaml::Value::Number(port)) => {
            port.as_u64().and_then(|port| u16::try_from(port).ok())
        }
        Some(serde_yaml::Value::String(port)) => expand_engine_env_references(port)?.parse().ok(),
        Some(_) => None,
        None => Some(DEFAULT_WORKER_MANAGER_PORT),
    }
    .ok_or_else(|| ComposeError::EngineSpawnFailed {
        message: "iii-worker-manager port must resolve to an integer from 0 to 65535".to_string(),
    })
}

/// iii fx: the port of every `iii-worker-manager` listener of the engine config that `spec`
/// makes, the one inferred from `engine.url` included. No seal grants one.
fn worker_manager_ports(spec: &EngineSpec) -> std::result::Result<Vec<u16>, String> {
    let mut ports = listener_ports_of(spec)
        .into_iter()
        .collect::<std::result::Result<Vec<_>, _>>()?;
    ports.sort_unstable();
    ports.dedup();
    Ok(ports)
}

/// [`worker_manager_ports`], one by one: `Err` names a listener whose port does not resolve,
/// or is 0, which binds a port Compose cannot know.
fn listener_ports_of(spec: &EngineSpec) -> Vec<std::result::Result<u16, String>> {
    let known = |name: &str, port: u16| match port {
        0 => Err(format!(
            "{name}: port 0 binds a port Compose cannot know; give the listener a fixed port"
        )),
        port => Ok(port),
    };
    let mut ports = Vec::new();
    if !spec.workers.contains_key("iii-worker-manager") {
        ports.push(
            engine_endpoint(&spec.url)
                .map_err(|error| error.to_string())
                .and_then(|endpoint| known("engine.url", endpoint.port)),
        );
    }
    for (name, config) in &spec.workers {
        if crate::config::engine_worker_type(name) != "iii-worker-manager" {
            continue;
        }
        let port = config
            .as_mapping()
            .ok_or_else(|| ComposeError::EngineSpawnFailed {
                message: format!("{name} config must be a mapping"),
            })
            .and_then(listener_port)
            .map_err(|error| match error {
                ComposeError::EngineSpawnFailed { message } => format!("{name}: {message}"),
                other => format!("{name}: {other}"),
            })
            .and_then(|port| known(name, port));
        ports.push(port);
    }
    ports
}

/// Most probes for the sealed listener's port.
const SEALED_PORT_PROBES: usize = 16;
/// How many more times Compose starts the engine when another process took its sealed port.
const SEALED_PORT_RETRIES: usize = 2;
/// How long the start waits for the engine's sealed listener step.
const SEALED_LISTENER_WITHIN: Duration = Duration::from_secs(30);

/// A free loopback address from `bind` that is no port of `reserved`. A probe that gives a
/// reserved port stays bound until the end, so the next one gets another port.
fn pick_sealed_port(
    reserved: &[u16],
    mut bind: impl FnMut() -> std::io::Result<std::net::TcpListener>,
) -> std::io::Result<std::net::SocketAddr> {
    let mut held = Vec::new();
    for _ in 0..SEALED_PORT_PROBES {
        let listener = bind()?;
        let address = listener.local_addr()?;
        if !reserved.contains(&address.port()) {
            return Ok(address);
        }
        held.push(listener);
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::AddrInUse,
        "each free port was a port of a listener of the engine",
    ))
}

/// Expands the `${NAME:default}` syntax used by the engine config loader.
fn expand_engine_env_references(text: &str) -> Result<String> {
    let mut output = String::with_capacity(text.len());
    let mut rest = text;

    while let Some(start) = rest.find("${") {
        output.push_str(&rest[..start]);
        let reference = &rest[start + 2..];
        let Some(end) = reference.find('}') else {
            output.push_str(&rest[start..]);
            return Ok(output);
        };
        let body = &reference[..end];
        let (name, default) = body
            .split_once(':')
            .map_or((body, None), |(name, default)| (name, Some(default)));
        let value = std::env::var(name)
            .ok()
            .or_else(|| default.map(str::to_string))
            .ok_or_else(|| ComposeError::EngineSpawnFailed {
                message: format!(
                    "environment variable '{name}' is required by iii-worker-manager config"
                ),
            })?;
        output.push_str(&value);
        rest = &reference[end + 1..];
    }

    output.push_str(rest);
    Ok(output)
}

fn ensure_listener_available(spec: &EngineSpec) -> Result<()> {
    let endpoint = effective_listener_endpoint(spec)?;
    let listener = format!("{}:{}", endpoint.worker_host, endpoint.port);
    std::net::TcpListener::bind(&listener)
        .map(drop)
        .map_err(|source| ComposeError::ManagedEngineListenerUnavailable { listener, source })
}

fn worker_manager_config_from_url(engine_url: &str) -> Result<serde_yaml::Value> {
    let endpoint = engine_endpoint(engine_url)?;
    let config = serde_yaml::Mapping::from_iter([
        (
            serde_yaml::Value::String("host".to_string()),
            serde_yaml::Value::String(endpoint.worker_host),
        ),
        (
            serde_yaml::Value::String("port".to_string()),
            serde_yaml::Value::Number(endpoint.port.into()),
        ),
    ]);

    Ok(serde_yaml::Value::Mapping(config))
}

/// Cross-process ownership of one managed engine in a project and namespace.
///
/// The lock file persists, but the kernel lock is released with this guard or
/// when the process exits, so a crash cannot strand the namespace.
struct NamespaceLock {
    _lock: fslock::LockFile,
}

impl NamespaceLock {
    fn acquire(namespace_dir: &Path, namespace: &str) -> Result<Self> {
        std::fs::create_dir_all(namespace_dir).map_err(|source| ComposeError::Io {
            path: namespace_dir.to_path_buf(),
            source,
        })?;
        owner_only(namespace_dir).map_err(|source| ComposeError::Io {
            path: namespace_dir.to_path_buf(),
            source,
        })?;

        let path = namespace_dir.join(ENGINE_LOCK_FILE);
        let mut options = std::fs::OpenOptions::new();
        options.create(true).read(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        options.open(&path).map_err(|source| ComposeError::Io {
            path: path.clone(),
            source,
        })?;
        owner_only(&path).map_err(|source| ComposeError::Io {
            path: path.clone(),
            source,
        })?;

        let mut lock = fslock::LockFile::open(&path).map_err(|source| ComposeError::Io {
            path: path.clone(),
            source,
        })?;
        match lock.try_lock_with_pid() {
            Ok(true) => Ok(Self { _lock: lock }),
            Ok(false) => Err(ComposeError::DaemonNamespaceTaken {
                namespace: namespace.to_string(),
            }),
            Err(source) => Err(ComposeError::Io { path, source }),
        }
    }
}

struct LogCapture(tokio::sync::watch::Receiver<bool>);

impl LogCapture {
    async fn wait(&self) {
        let mut done = self.0.clone();
        while !*done.borrow_and_update() {
            if done.changed().await.is_err() {
                break;
            }
        }
    }
}

/// One writer owns both child streams, so rotation cannot race stderr against
/// stdout. Readers keep draining even if disk writes fail, avoiding a full pipe
/// that would otherwise stall the engine itself.
/// Copies the engine's output to `log`. The receiver turns true when the engine's stderr says
/// its sealed listener step ended without a port race.
fn capture_output(
    output: ChildOutput,
    log: RotatingLog,
) -> (LogCapture, tokio::sync::watch::Receiver<bool>) {
    let (chunks_tx, mut chunks_rx) = tokio::sync::mpsc::channel::<(usize, Vec<u8>)>(64);
    for (stream_id, stream) in [
        output
            .stdout
            .map(|stream| Box::new(stream) as Box<dyn tokio::io::AsyncRead + Unpin + Send>),
        output
            .stderr
            .map(|stream| Box::new(stream) as Box<dyn tokio::io::AsyncRead + Unpin + Send>),
    ]
    .into_iter()
    .enumerate()
    .filter_map(|(stream_id, stream)| stream.map(|stream| (stream_id, stream)))
    {
        let chunks_tx = chunks_tx.clone();
        iii_compose_base::task::spawn(async move {
            let mut stream = stream;
            let mut buffer = vec![0_u8; 8 * 1024];
            while let Ok(read) = stream.read(&mut buffer).await {
                if read == 0
                    || chunks_tx
                        .send((stream_id, buffer[..read].to_vec()))
                        .await
                        .is_err()
                {
                    break;
                }
            }
        });
    }
    drop(chunks_tx);

    let (done_tx, done_rx) = tokio::sync::watch::channel(false);
    let (sealed_tx, sealed_rx) = tokio::sync::watch::channel(false);
    tokio::task::spawn_blocking(move || {
        let mut log = Some(log);
        let mut sanitizers = [TerminalSanitizer::default(), TerminalSanitizer::default()];
        let mut sealed_line = LineStart::new(crate::fx::seal::ENGINE_SEALED_LISTENER_LINE);
        while let Some((stream_id, chunk)) = chunks_rx.blocking_recv() {
            if stream_id == 1 && sealed_line.feed(&chunk) {
                sealed_tx.send_replace(true);
            }
            let chunk = sanitizers[stream_id].sanitize(&chunk);
            if let Some(sink) = log.as_mut()
                && !chunk.is_empty()
                && sink.write_bounded(&chunk).is_err()
            {
                log = None;
            }
        }
        if let Some(mut sink) = log {
            let _ = sink.file.flush();
        }
        let _ = done_tx.send(true);
    });

    (LogCapture(done_rx), sealed_rx)
}

/// Finds a line that starts with `prefix`, across reads.
struct LineStart {
    prefix: &'static [u8],
    line: Vec<u8>,
    /// The current line already differs from `prefix`.
    other: bool,
}

impl LineStart {
    fn new(prefix: &'static str) -> Self {
        Self {
            prefix: prefix.as_bytes(),
            line: Vec::new(),
            other: false,
        }
    }

    /// Whether `chunk` ends a line that starts with the prefix.
    fn feed(&mut self, chunk: &[u8]) -> bool {
        let mut found = false;
        for &byte in chunk {
            if byte == b'\n' {
                found |= !self.other && self.line.len() == self.prefix.len();
                self.line.clear();
                self.other = false;
            } else if !self.other && self.line.len() < self.prefix.len() {
                self.other = self.prefix[self.line.len()] != byte;
                self.line.push(byte);
            }
        }
        found
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum TerminalState {
    #[default]
    Ground,
    Escape,
    Csi,
    Osc,
    OscEscape,
    ControlString,
    ControlStringEscape,
}

/// Removes terminal control sequences while preserving ordinary UTF-8 output.
///
/// State is retained across pipe reads because an ANSI/OSC sequence or a UTF-8
/// scalar can be split at any byte boundary. Unterminated control strings stay
/// suppressed, which fails closed instead of letting their payload reach a
/// terminal through `tail -f` or an error summary.
#[derive(Debug, Default)]
pub(crate) struct TerminalSanitizer {
    state: TerminalState,
    utf8: Vec<u8>,
    utf8_expected: usize,
}

impl TerminalSanitizer {
    pub(crate) fn sanitize(&mut self, bytes: &[u8]) -> Vec<u8> {
        let mut clean = Vec::with_capacity(bytes.len());

        for &input in bytes {
            let mut pending = Some(input);
            while let Some(byte) = pending.take() {
                if self.state == TerminalState::Ground && !self.utf8.is_empty() {
                    if !(0x80..=0xbf).contains(&byte) {
                        self.utf8.clear();
                        self.utf8_expected = 0;
                        pending = Some(byte);
                        continue;
                    }

                    self.utf8.push(byte);
                    if self.utf8.len() == self.utf8_expected {
                        if let Ok(text) = std::str::from_utf8(&self.utf8)
                            && text.chars().all(is_safe_log_character)
                        {
                            clean.extend_from_slice(&self.utf8);
                        }
                        self.utf8.clear();
                        self.utf8_expected = 0;
                    }
                    continue;
                }

                match self.state {
                    TerminalState::Ground => match byte {
                        0x1b => self.state = TerminalState::Escape,
                        b'\n' | b'\t' | 0x20..=0x7e => clean.push(byte),
                        0xc2..=0xdf => self.start_utf8(byte, 2),
                        0xe0..=0xef => self.start_utf8(byte, 3),
                        0xf0..=0xf4 => self.start_utf8(byte, 4),
                        _ => {}
                    },
                    TerminalState::Escape => {
                        self.state = match byte {
                            0x1b => TerminalState::Escape,
                            b'[' => TerminalState::Csi,
                            b']' => TerminalState::Osc,
                            b'P' | b'X' | b'^' | b'_' => TerminalState::ControlString,
                            _ => TerminalState::Ground,
                        };
                    }
                    TerminalState::Csi => {
                        if byte == 0x1b {
                            self.state = TerminalState::Escape;
                        } else if (0x40..=0x7e).contains(&byte) {
                            self.state = TerminalState::Ground;
                        }
                    }
                    TerminalState::Osc => match byte {
                        0x07 => self.state = TerminalState::Ground,
                        0x1b => self.state = TerminalState::OscEscape,
                        _ => {}
                    },
                    TerminalState::OscEscape => {
                        self.state = match byte {
                            b'\\' => TerminalState::Ground,
                            0x1b => TerminalState::OscEscape,
                            _ => TerminalState::Osc,
                        };
                    }
                    TerminalState::ControlString => {
                        if byte == 0x1b {
                            self.state = TerminalState::ControlStringEscape;
                        }
                    }
                    TerminalState::ControlStringEscape => {
                        self.state = match byte {
                            b'\\' => TerminalState::Ground,
                            0x1b => TerminalState::ControlStringEscape,
                            _ => TerminalState::ControlString,
                        };
                    }
                }
            }
        }

        clean
    }

    fn start_utf8(&mut self, byte: u8, expected: usize) {
        self.utf8.push(byte);
        self.utf8_expected = expected;
    }
}

fn is_safe_log_character(character: char) -> bool {
    !character.is_control()
        && !matches!(
            character,
            '\u{061c}'
                | '\u{200e}'
                | '\u{200f}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202a}'..='\u{202e}'
                | '\u{2066}'..='\u{2069}'
        )
}

fn sanitize_terminal_output(bytes: &[u8]) -> Vec<u8> {
    TerminalSanitizer::default().sanitize(bytes)
}

struct RotatingLog {
    path: PathBuf,
    file: std::fs::File,
    size: u64,
    max_bytes: u64,
    archives: usize,
}

impl RotatingLog {
    fn open(path: &Path, max_bytes: u64, archives: usize) -> std::io::Result<Self> {
        let max_bytes = max_bytes.max(1);
        let mut options = std::fs::OpenOptions::new();
        // Sanitization and rotation truncate this same handle. Windows denies
        // truncation on an append-only handle; one writer owns the log, so a
        // read/write handle positioned at its end preserves existing output.
        options.create(true).read(true).write(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(path)?;
        owner_only(path)?;
        let mut size = file.metadata()?.len();
        if size > 0 && size < max_bytes {
            file.seek(SeekFrom::Start(0))?;
            let mut existing = Vec::with_capacity(size as usize);
            file.read_to_end(&mut existing)?;
            let clean = sanitize_terminal_output(&existing);
            if clean != existing {
                file.set_len(0)?;
                file.seek(SeekFrom::Start(0))?;
                file.write_all(&clean)?;
                file.flush()?;
                size = clean.len() as u64;
            }
        }
        file.seek(SeekFrom::End(0))?;
        let mut log = Self {
            path: path.to_path_buf(),
            file,
            size,
            max_bytes,
            archives,
        };
        if log.size >= log.max_bytes {
            log.rotate()?;
        }
        Ok(log)
    }

    fn write_bounded(&mut self, mut bytes: &[u8]) -> std::io::Result<()> {
        while !bytes.is_empty() {
            if self.size >= self.max_bytes {
                self.rotate()?;
            }
            let available = (self.max_bytes - self.size) as usize;
            let count = available.min(bytes.len());
            self.file.write_all(&bytes[..count])?;
            self.size += count as u64;
            bytes = &bytes[count..];
        }
        Ok(())
    }

    fn rotate(&mut self) -> std::io::Result<()> {
        self.file.flush()?;

        if self.archives > 0 {
            let oldest = archive_path(&self.path, self.archives);
            if oldest.exists() {
                std::fs::remove_file(oldest)?;
            }
            for index in (1..self.archives).rev() {
                let source = archive_path(&self.path, index);
                if source.exists() {
                    std::fs::rename(source, archive_path(&self.path, index + 1))?;
                }
            }

            let archive = archive_path(&self.path, 1);
            let mut options = std::fs::OpenOptions::new();
            options.create(true).write(true).truncate(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            let mut archive_file = options.open(&archive)?;
            owner_only(&archive)?;

            let start = self.size.saturating_sub(self.max_bytes);
            self.file.seek(SeekFrom::Start(start))?;
            let mut remaining = self.max_bytes.min(self.size);
            let mut buffer = [0_u8; 8 * 1024];
            let mut sanitizer = TerminalSanitizer::default();
            while remaining > 0 {
                let limit = remaining.min(buffer.len() as u64) as usize;
                let count = self.file.read(&mut buffer[..limit])?;
                if count == 0 {
                    break;
                }
                archive_file.write_all(&sanitizer.sanitize(&buffer[..count]))?;
                remaining -= count as u64;
            }
            archive_file.flush()?;
        }

        // Keep the active path and inode stable so `tail -f engine.log` keeps
        // following across rotations on Unix and PowerShell keeps its handle.
        self.file.set_len(0)?;
        self.file.seek(SeekFrom::Start(0))?;
        self.size = 0;
        Ok(())
    }
}

fn archive_path(path: &Path, index: usize) -> PathBuf {
    let mut archive = path.as_os_str().to_os_string();
    archive.push(format!(".{index}"));
    PathBuf::from(archive)
}

fn engine_log_path(namespace_dir: &Path) -> PathBuf {
    namespace_dir.join("engine.log")
}

#[cfg(unix)]
fn follow_command(path: &Path) -> String {
    let quoted = path.to_string_lossy().replace('\'', "'\"'\"'");
    format!("tail -f '{quoted}'")
}

#[cfg(windows)]
fn follow_command(path: &Path) -> String {
    let quoted = path.to_string_lossy().replace('\'', "''");
    format!("Get-Content -LiteralPath '{quoted}' -Wait")
}

fn log_tail(path: &Path) -> Option<String> {
    const LINES: usize = 5;
    const WIDTH: usize = 240;
    const MAX_TAIL_BYTES: u64 = 64 * 1024;

    let mut file = std::fs::File::open(path).ok()?;
    let length = file.metadata().ok()?.len();
    let start = length.saturating_sub(MAX_TAIL_BYTES);
    file.seek(SeekFrom::Start(start)).ok()?;
    let mut bytes = Vec::with_capacity((length - start) as usize);
    file.take(MAX_TAIL_BYTES).read_to_end(&mut bytes).ok()?;
    let clean = sanitize_terminal_output(&bytes);
    let text = String::from_utf8_lossy(&clean);
    let text = if start > 0 {
        text.split_once('\n')
            .map_or(text.as_ref(), |(_, rest)| rest)
    } else {
        text.as_ref()
    };
    let tail: Vec<&str> = text
        .lines()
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
            .map(|line| format!("  {}", line.chars().take(WIDTH).collect::<String>()))
            .collect::<Vec<_>>()
            .join("\n"),
    )
}

#[cfg(unix)]
fn owner_only(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;

    std::fs::set_permissions(
        path,
        std::fs::Permissions::from_mode(if path.is_dir() { 0o700 } else { 0o600 }),
    )
}

#[cfg(not(unix))]
fn owner_only(_path: &Path) -> std::io::Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::{path::Path, time::Duration};

    use super::*;

    /// iii fx: no seal grants a port of an `iii-worker-manager` listener of the managed engine's
    /// config, nor the port of `engine_url`; the sealed listener is the one engine grant.
    #[test]
    fn every_worker_manager_port_is_an_operator_port_but_the_sealed_one() {
        let spec = engine_spec();
        assert_eq!(worker_manager_ports(&spec), Ok(vec![50_123, 50_124]));
        let mut inferred = engine_spec();
        inferred.workers.remove("iii-worker-manager");
        assert_eq!(worker_manager_ports(&inferred), Ok(vec![50_123, 50_124]));
        inferred.workers.remove("iii-worker-manager#rbac");
        assert_eq!(worker_manager_ports(&inferred), Ok(vec![50_123]));
        let mut unresolved = engine_spec();
        unresolved.workers.insert(
            "iii-worker-manager#admin".into(),
            serde_yaml::from_str("{port: '${III_TEST_NO_SUCH_PORT_VARIABLE}'}").unwrap(),
        );
        assert!(worker_manager_ports(&unresolved).is_err());

        let state = tempfile::tempdir().unwrap();
        let control = SealControl::mint(state.path(), worker_manager_ports(&spec), &[]).unwrap();
        assert_eq!(
            control.operator_ports("ws://127.0.0.1:49134"),
            Ok(vec![49_134, 50_123, 50_124])
        );
        let sealed = control.sealed_listener().port();
        let with_sealed = SealControl {
            listener_ports: Ok(vec![sealed, 50_124]),
            ..control.clone()
        };
        assert_eq!(
            with_sealed.operator_ports("ws://127.0.0.1:50124"),
            Ok(vec![50_124])
        );
        let unresolved = SealControl {
            listener_ports: worker_manager_ports(&unresolved),
            ..control
        };
        assert!(unresolved.operator_ports("ws://127.0.0.1:49134").is_err());
    }

    /// iii fx: a listener with `port: 0` binds a port Compose cannot know, so no seal can be
    /// checked against it.
    #[test]
    fn a_worker_manager_on_port_zero_does_not_resolve() {
        let mut spec = engine_spec();
        spec.workers.insert(
            "iii-worker-manager#admin".into(),
            serde_yaml::from_str("{port: 0}").unwrap(),
        );
        let error = worker_manager_ports(&spec).unwrap_err();
        assert!(error.contains("iii-worker-manager#admin"), "{error}");
    }

    /// The sealed listener's probe never takes a port of a listener of the engine: the engine
    /// binds the sealed listener first, and its main one would then fail.
    #[test]
    fn the_sealed_port_is_never_a_worker_manager_port() {
        let first = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
        let taken = first.local_addr().unwrap().port();
        let mut first = Some(first);
        let mut probes = 0;
        let picked = pick_sealed_port(&[taken], || {
            probes += 1;
            match first.take() {
                Some(listener) => Ok(listener),
                None => std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)),
            }
        })
        .unwrap();
        assert_ne!(picked.port(), taken);
        assert!(picked.ip().is_loopback());
        assert_eq!(probes, 2);

        let reserved = |port| {
            let state = tempfile::tempdir().unwrap();
            let control = SealControl::mint(state.path(), Ok(vec![port]), &[port]).unwrap();
            control.sealed_listener().port()
        };
        assert_ne!(reserved(taken), taken);
    }

    /// A state path the engine cannot read from its bootstrap line fails before the engine
    /// starts, and never panics.
    #[test]
    fn a_bootstrap_line_the_engine_cannot_read_is_refused() {
        let state = tempfile::tempdir().unwrap();
        let control = SealControl::mint(state.path(), Ok(Vec::new()), &[]).unwrap();
        let component = "\u{1}".repeat(150);
        let deep = (0..5).fold(state.path().to_path_buf(), |path, _| path.join(&component));
        let long = SealControl {
            breaches: deep.join(FX_BREACHES_FILE),
            ..control.clone()
        };
        let error = long.bootstrap_line().unwrap_err().to_string();
        assert!(error.contains("bootstrap"), "{error}");
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            let not_utf8 = SealControl {
                breaches: state
                    .path()
                    .join(std::ffi::OsStr::from_bytes(b"\xff"))
                    .join(FX_BREACHES_FILE),
                ..control.clone()
            };
            assert!(not_utf8.bootstrap_line().is_err());
        }
        control.bootstrap_line().unwrap();
    }

    /// The bootstrap line is checked before the engine is spawned: with no executable to
    /// spawn, the error is the bootstrap's, not the spawn's.
    #[tokio::test]
    async fn an_unreadable_bootstrap_fails_before_the_spawn() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("engine-config.yaml");
        std::fs::write(&config, "workers: []\n").unwrap();
        let control = SealControl::mint(dir.path(), Ok(Vec::new()), &[]).unwrap();
        let control = SealControl {
            breaches: dir.path().join("x".repeat(5_000)),
            ..control
        };
        let error = ManagedEngine::spawn_with_materialized_config(
            &dir.path().join("no-such-iii"),
            &config,
            &dir.path().join("logs/engine.log"),
            "dev",
            Some(control),
        )
        .await
        .err()
        .expect("a refused start");
        assert_eq!(error.code(), "ENGINE_SPAWN_FAILED", "{error}");
        assert!(error.to_string().contains("bootstrap"), "{error}");
    }

    #[test]
    fn the_bootstrap_line_is_one_json_line_with_a_fresh_secret() {
        let state = tempfile::tempdir().unwrap();
        let first = SealControl::mint(state.path(), Ok(Vec::new()), &[]).unwrap();
        let second = SealControl::mint(state.path(), Ok(Vec::new()), &[]).unwrap();
        assert_ne!(first.secret().as_str(), second.secret().as_str());
        assert!(first.sealed_listener().ip().is_loopback());
        assert_eq!(first.breaches(), state.path().join(FX_BREACHES_FILE));

        let line = first.bootstrap_line().unwrap();
        assert!(line.ends_with('\n'));
        assert_eq!(line.matches('\n').count(), 1);
        assert!(line.len() <= iii_sandbox_contract::ENGINE_BOOTSTRAP_MAX_BYTES);
        let bootstrap: iii_sandbox_contract::EngineBootstrap =
            serde_json::from_str(line.trim_end()).unwrap();
        bootstrap.fx.validate().unwrap();
        assert!(bootstrap.fx.control.matches(first.secret().as_str()));
        assert!(!format!("{first:?}").contains(first.secret().as_str()));
    }

    #[test]
    fn only_a_bootstrap_engine_reads_its_first_stdin_line() {
        let marker = |bootstrap| {
            engine_command(
                Path::new("/usr/bin/iii"),
                Path::new("/tmp/engine-config.yaml"),
                "dev",
                bootstrap,
            )
            .as_std()
            .get_envs()
            .find(|(name, _)| *name == ENGINE_LIFELINE_STDIN_ENV)
            .and_then(|(_, value)| value.map(|value| value.to_string_lossy().into_owned()))
        };
        assert_eq!(marker(false).as_deref(), Some("1"));
        assert_eq!(
            marker(true).as_deref(),
            Some(iii_sandbox_contract::ENGINE_LIFELINE_BOOTSTRAP)
        );
    }

    #[test]
    fn the_managed_engine_never_inherits_a_registry_token() {
        let command = engine_command(
            Path::new("/usr/bin/iii"),
            Path::new("/tmp/engine-config.yaml"),
            "dev",
            false,
        );
        let removed: Vec<_> = command
            .as_std()
            .get_envs()
            .filter(|(_, value)| value.is_none())
            .map(|(name, _)| name.to_string_lossy().into_owned())
            .collect();
        for name in iii_registry::credentials::CREDENTIAL_ENV {
            assert!(removed.iter().any(|removed| removed == name), "{name}");
        }
    }

    fn engine_spec() -> crate::config::EngineSpec {
        crate::ComposeFile::parse(
            r#"
engine:
  url: ws://127.0.0.1:50123
  registration_namespace_grace_ms: 2500
  observers:
    max_observe_depth: 4
  workers:
    configuration:
      adapter:
        name: fs
        config:
          directory: ./config
    iii-worker-manager:
      port: ${ENGINE_PORT:50123}
    iii-worker-manager#rbac:
      port: 50124
containers: {}
"#,
            "/srv/app/worker-compose.yaml",
        )
        .unwrap()
        .engine
        .unwrap()
    }

    #[test]
    fn materialized_config_contains_only_engine_fields_in_canonical_worker_order() {
        let dir = tempfile::tempdir().unwrap();
        let path = materialize_engine_config(&engine_spec(), dir.path(), "app").unwrap();
        let document: serde_yaml::Value =
            serde_yaml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();

        assert_eq!(document["registration_namespace_grace_ms"], 2500);
        assert_eq!(document["observers"]["max_observe_depth"], 4);
        assert!(document.get("url").is_none());
        assert!(document.get("containers").is_none());
        let workers = document["workers"].as_sequence().unwrap();
        assert_eq!(
            workers
                .iter()
                .map(|entry| entry["name"].as_str().unwrap())
                .collect::<Vec<_>>(),
            vec![
                "configuration",
                "iii-worker-manager",
                "iii-worker-manager#rbac",
            ]
        );
        assert_eq!(workers[1]["config"]["port"], "${ENGINE_PORT:50123}");
    }

    #[test]
    fn materialized_config_binds_sandbox_libkrun_in_the_owner_namespace() {
        let dir = tempfile::tempdir().unwrap();
        let path = materialize_engine_config(&engine_spec(), dir.path(), "orders").unwrap();
        let document: serde_yaml::Value =
            serde_yaml::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();

        assert_eq!(
            document["sandbox"],
            serde_yaml::from_str::<serde_yaml::Value>(
                "{adapter: sandbox-libkrun, namespace: orders}"
            )
            .unwrap()
        );
    }

    #[test]
    fn materialized_config_uses_the_engine_sandbox_section() {
        for (section, expected) in [
            (
                "{adapter: sandbox-docker}",
                "{adapter: sandbox-docker, namespace: orders}",
            ),
            (
                "{adapter: sandbox-docker, namespace: shared}",
                "{adapter: sandbox-docker, namespace: shared}",
            ),
        ] {
            let spec = crate::ComposeFile::parse(
                &format!("engine:\n  sandbox: {section}\ncontainers: {{}}\n"),
                "/srv/app/worker-compose.yaml",
            )
            .unwrap()
            .engine
            .unwrap();
            let dir = tempfile::tempdir().unwrap();
            let path = materialize_engine_config(&spec, dir.path(), "orders").unwrap();
            let document: serde_yaml::Value =
                serde_yaml::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();

            assert_eq!(
                document["sandbox"],
                serde_yaml::from_str::<serde_yaml::Value>(expected).unwrap()
            );
        }
    }

    #[test]
    fn materialized_config_infers_worker_manager_endpoint_from_engine_url() {
        let spec = crate::ComposeFile::parse(
            r#"
engine:
  url: ws://127.0.0.1:50123
  workers: {}
containers: {}
"#,
            "/srv/app/worker-compose.yaml",
        )
        .unwrap()
        .engine
        .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = materialize_engine_config(&spec, dir.path(), "app").unwrap();
        let document: serde_yaml::Value =
            serde_yaml::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();

        assert_eq!(
            document["workers"],
            serde_yaml::from_str::<serde_yaml::Value>(
                r#"
- name: iii-worker-manager
  config:
    host: 127.0.0.1
    port: 50123
"#,
            )
            .unwrap()
        );
    }

    #[test]
    fn occupied_managed_engine_listener_is_refused() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let mut spec = engine_spec();
        spec.url = format!("ws://127.0.0.1:{port}");
        spec.workers.remove("iii-worker-manager");

        let error = ensure_listener_available(&spec)
            .expect_err("an occupied managed listener must be rejected");

        assert_eq!(error.code(), "MANAGED_ENGINE_LISTENER_UNAVAILABLE");
    }

    #[test]
    fn explicit_worker_manager_port_must_match_the_engine_url() {
        let spec = crate::ComposeFile::parse(
            r#"
engine:
  url: ws://127.0.0.1:50123
  workers:
    iii-worker-manager:
      host: 0.0.0.0
      port: 60123
containers: {}
"#,
            "/srv/app/worker-compose.yaml",
        )
        .unwrap()
        .engine
        .unwrap();

        let error = effective_listener_endpoint(&spec)
            .expect_err("different URL and listener ports must be rejected");

        assert_eq!(error.code(), "MANAGED_ENGINE_ENDPOINT_MISMATCH");
    }

    #[test]
    fn materialized_config_preserves_explicit_worker_manager_config() {
        let spec = crate::ComposeFile::parse(
            r#"
engine:
  url: ws://127.0.0.1:50123
  workers:
    iii-worker-manager:
      host: 0.0.0.0
      port: 60123
containers: {}
"#,
            "/srv/app/worker-compose.yaml",
        )
        .unwrap()
        .engine
        .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = materialize_engine_config(&spec, dir.path(), "app").unwrap();
        let document: serde_yaml::Value =
            serde_yaml::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();

        assert_eq!(
            document["workers"][0]["config"],
            serde_yaml::from_str::<serde_yaml::Value>(
                r#"
host: 0.0.0.0
port: 60123
"#,
            )
            .unwrap()
        );
    }

    #[cfg(unix)]
    #[test]
    fn materialized_config_and_directory_are_owner_only() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let state_dir = dir.path().join("daemon");
        let path = materialize_engine_config(&engine_spec(), &state_dir, "app").unwrap();

        assert_eq!(
            std::fs::metadata(&state_dir).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(
            std::fs::metadata(path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    #[cfg(unix)]
    fn write_executable(path: &Path, contents: &str) {
        use std::{io::Write as _, os::unix::fs::PermissionsExt};

        let staging = path.with_extension("tmp");
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&staging)
            .unwrap();
        file.write_all(contents.as_bytes()).unwrap();
        file.sync_all().unwrap();
        drop(file);
        std::fs::set_permissions(&staging, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::rename(staging, path).unwrap();
    }

    #[test]
    fn engine_log_lives_in_the_project_namespace_directory() {
        assert_eq!(
            engine_log_path(Path::new("/project/.iii/compose/blue-whale")),
            Path::new("/project/.iii/compose/blue-whale/engine.log")
        );
    }

    #[test]
    fn concurrent_managed_engines_cannot_claim_the_same_project_namespace() {
        let dir = tempfile::tempdir().unwrap();
        let namespace_dir = dir.path().join("orders");
        std::fs::create_dir(&namespace_dir).unwrap();
        let start = std::sync::Arc::new(std::sync::Barrier::new(3));
        let attempted = std::sync::Arc::new(std::sync::Barrier::new(3));
        let mut handles = Vec::new();

        for _ in 0..2 {
            let namespace_dir = namespace_dir.clone();
            let start = std::sync::Arc::clone(&start);
            let attempted = std::sync::Arc::clone(&attempted);
            handles.push(std::thread::spawn(move || {
                start.wait();
                let claim = NamespaceLock::acquire(&namespace_dir, "orders");
                let acquired = claim.is_ok();
                attempted.wait();
                acquired
            }));
        }

        start.wait();
        attempted.wait();
        let acquired = handles
            .into_iter()
            .map(|handle| handle.join().unwrap())
            .filter(|acquired| *acquired)
            .count();

        assert_eq!(acquired, 1);
        NamespaceLock::acquire(&namespace_dir, "orders")
            .expect("the namespace lock must be released with its owner");
    }

    #[cfg(unix)]
    #[test]
    fn follow_command_quotes_paths_for_a_shell() {
        assert_eq!(
            follow_command(Path::new("/tmp/my project's/engine.log")),
            "tail -f '/tmp/my project'\"'\"'s/engine.log'"
        );
    }

    #[cfg(windows)]
    #[test]
    fn follow_command_quotes_paths_for_powershell() {
        assert_eq!(
            follow_command(Path::new("C:\\my project's\\engine.log")),
            "Get-Content -LiteralPath 'C:\\my project''s\\engine.log' -Wait"
        );
    }

    #[test]
    fn log_tail_is_bounded_to_the_last_five_non_empty_lines() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("engine.log");
        std::fs::write(&log, "one\n\ntwo\nthree\nfour\nfive\nsix\n").unwrap();

        assert_eq!(
            log_tail(&log).as_deref(),
            Some("  two\n  three\n  four\n  five\n  six")
        );
    }

    #[test]
    fn log_tail_reads_a_bounded_suffix() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("engine.log");
        let mut contents = "x".repeat(70 * 1024);
        contents.push_str("\none\ntwo\nthree\nfour\nfive\nsix\n");
        std::fs::write(&log, contents).unwrap();

        assert_eq!(
            log_tail(&log).as_deref(),
            Some("  two\n  three\n  four\n  five\n  six")
        );
    }

    #[test]
    fn log_tail_keeps_a_bounded_fragment_of_one_long_line() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("engine.log");
        std::fs::write(&log, "x".repeat(70 * 1024)).unwrap();
        let expected = format!("  {}", "x".repeat(240));

        assert_eq!(log_tail(&log).as_deref(), Some(expected.as_str()));
    }

    #[test]
    fn log_tail_strips_terminal_escape_sequences_from_existing_logs() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("engine.log");
        std::fs::write(
            &log,
            "\u{1b}[31mred\u{1b}[0m\n\u{1b}]2;forged title\u{7}visible\n",
        )
        .unwrap();

        assert_eq!(log_tail(&log).as_deref(), Some("  red\n  visible"));
    }

    #[test]
    fn terminal_sanitizer_tracks_escape_and_utf8_state_across_chunks() {
        let mut sanitizer = TerminalSanitizer::default();
        let mut clean = Vec::new();
        for chunk in [
            b"\x1b[3".as_slice(),
            b"1mred\x1b".as_slice(),
            b"[0m \x1b]2;forged".as_slice(),
            b" title\x1b".as_slice(),
            b"\\visible caf\xc3".as_slice(),
            b"\xa9\n".as_slice(),
        ] {
            clean.extend(sanitizer.sanitize(chunk));
        }

        assert_eq!(String::from_utf8(clean).unwrap(), "red visible café\n");
    }

    #[test]
    fn terminal_sanitizer_reprocesses_invalid_utf8_and_strips_bidi_controls() {
        let clean = sanitize_terminal_output(
            b"\xc3\x1b[31mred\x1b[0m \xe2\x80\xaespoof\xe2\x80\xa8forged\xe2\x80\xa9line\n",
        );

        assert_eq!(String::from_utf8(clean).unwrap(), "red spoofforgedline\n");
    }

    #[test]
    fn rotating_log_clamps_a_zero_size_limit() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("engine.log");

        let log = RotatingLog::open(&log, 0, 0).unwrap();

        assert_eq!(log.max_bytes, 1);
    }

    #[test]
    fn rotating_log_appends_to_an_existing_clean_log() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("engine.log");
        std::fs::write(&path, b"previous\n").unwrap();

        let mut log = RotatingLog::open(&path, 64, 2).unwrap();
        log.write_bounded(b"next\n").unwrap();
        log.file.flush().unwrap();

        assert_eq!(std::fs::read(&path).unwrap(), b"previous\nnext\n");
    }

    #[test]
    fn rotating_log_sanitizes_and_appends_to_existing_logs() {
        for existing in [b"previous\r\n".as_slice(), b"\x1b[31mprevious\x1b[0m\n"] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("engine.log");
            std::fs::write(&path, existing).unwrap();

            let mut log = RotatingLog::open(&path, 64, 2).unwrap();
            log.write_bounded(b"next\n").unwrap();
            log.file.flush().unwrap();

            assert_eq!(std::fs::read(&path).unwrap(), b"previous\nnext\n");
        }
    }

    #[test]
    fn rotating_log_archives_an_existing_log_at_the_limit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("engine.log");
        std::fs::write(&path, b"previous").unwrap();

        let mut log = RotatingLog::open(&path, 8, 2).unwrap();
        log.write_bounded(b"next").unwrap();
        log.file.flush().unwrap();

        assert_eq!(std::fs::read(&path).unwrap(), b"next");
        assert_eq!(std::fs::read(archive_path(&path, 1)).unwrap(), b"previous");
    }

    #[test]
    fn rotating_log_rotates_during_writes_and_reopens_without_losing_archives() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("engine.log");
        {
            let mut log = RotatingLog::open(&path, 4, 2).unwrap();
            log.write_bounded(b"abcdefghijkl").unwrap();
            log.file.flush().unwrap();
        }
        assert_eq!(std::fs::read(&path).unwrap(), b"ijkl");
        assert_eq!(std::fs::read(archive_path(&path, 1)).unwrap(), b"efgh");
        assert_eq!(std::fs::read(archive_path(&path, 2)).unwrap(), b"abcd");

        let mut reopened = RotatingLog::open(&path, 4, 2).unwrap();
        reopened.write_bounded(b"mn").unwrap();
        reopened.file.flush().unwrap();

        assert_eq!(std::fs::read(&path).unwrap(), b"mn");
        assert_eq!(std::fs::read(archive_path(&path, 1)).unwrap(), b"ijkl");
        assert_eq!(std::fs::read(archive_path(&path, 2)).unwrap(), b"efgh");
    }

    #[cfg(unix)]
    #[test]
    fn opening_an_existing_log_hardens_its_permissions() {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("engine.log");
        std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .mode(0o644)
            .open(&log)
            .unwrap();
        std::fs::set_permissions(&log, std::fs::Permissions::from_mode(0o644)).unwrap();

        let _log = RotatingLog::open(&log, ENGINE_LOG_MAX_BYTES, ENGINE_LOG_ARCHIVES).unwrap();

        assert_eq!(
            std::fs::metadata(log).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn engine_receives_config_and_captures_both_output_streams() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("fake iii");
        let config = dir.path().join("project config.yaml");
        let log = dir.path().join("engine.log");
        write_executable(
            &script,
            "#!/bin/sh\nprintf 'args:%s\\n' \"$*\"\nprintf '\\033[31mengine stdout\\033[0m\\n'\nprintf '\\033]2;forged title\\007engine stderr\\n' >&2\nexit 7\n",
        );

        let engine = ManagedEngine::spawn_with_paths(&script, &config, &log, "test")
            .await
            .unwrap();
        let status = tokio::time::timeout(Duration::from_secs(5), engine.wait())
            .await
            .expect("fake engine should exit");

        assert_eq!(status.code(), Some(7));
        let output = std::fs::read_to_string(&log).unwrap();
        assert!(
            output.contains(&format!("args:--config {}", config.display())),
            "config argument missing from {output:?}"
        );
        assert!(
            output.contains("engine stderr"),
            "stderr missing from {output:?}"
        );
        assert!(
            output.contains("engine stdout"),
            "stdout missing from {output:?}"
        );
        assert!(
            !output.contains('\u{1b}') && !output.contains("forged title"),
            "terminal escape sequence was persisted in {output:?}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn failed_start_removes_the_materialized_engine_config() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("fake-iii");
        let namespace_dir = dir.path().join("daemon");
        let config = materialize_engine_config(&engine_spec(), &namespace_dir, "app").unwrap();
        let log = namespace_dir.join("engine.log");
        write_executable(&script, "#!/bin/sh\nexit 0\n");
        std::fs::create_dir(&log).unwrap();

        let error = match ManagedEngine::spawn_with_materialized_config(
            &script, &config, &log, "test", None,
        )
        .await
        {
            Ok(_) => panic!("a directory cannot be opened as the engine log"),
            Err(error) => error,
        };

        assert_eq!(error.code(), "IO_ERROR");
        assert!(
            !config.exists(),
            "a failed managed-engine start left its generated config behind"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn engine_log_rotates_before_it_can_grow_without_bound() {
        const EXPECTED_LIMIT: u64 = 10 * 1024 * 1024;

        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("noisy-iii");
        let config = dir.path().join("config.yaml");
        let log = dir.path().join("engine.log");
        write_executable(
            &script,
            "#!/bin/sh\ndd if=/dev/zero bs=1048576 count=11 2>/dev/null | tr '\\000' x\n",
        );

        let engine = ManagedEngine::spawn_with_paths(&script, &config, &log, "test")
            .await
            .unwrap();
        let status = tokio::time::timeout(Duration::from_secs(10), engine.wait())
            .await
            .expect("noisy engine should exit");

        assert!(status.success());
        assert!(
            std::fs::metadata(&log).unwrap().len() <= EXPECTED_LIMIT,
            "current log exceeded its size limit"
        );
        let archive = log.with_file_name("engine.log.1");
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while !archive.exists() && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(
            archive.exists(),
            "the previous log segment was not archived"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stopping_the_engine_stops_its_process_group() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("fake-iii");
        let config = dir.path().join("config.yaml");
        let log = dir.path().join("engine.log");
        write_executable(
            &script,
            "#!/bin/sh\ntrap 'exit 0' TERM INT\nwhile :; do sleep 1; done\n",
        );

        let engine = ManagedEngine::spawn_with_paths(&script, &config, &log, "test")
            .await
            .unwrap();
        let pid = engine.pid();
        assert!(crate::process::is_running(pid));

        let _status = engine.stop(Duration::from_secs(2)).await;

        assert!(!crate::process::is_running(pid));
    }

    /// A fake engine that writes each bootstrap line to `runs`, exits with `taken_exit` on its
    /// first `taken` runs, then says its sealed listener accepts and waits to be stopped.
    #[cfg(unix)]
    fn racing_engine(dir: &Path, taken: usize, taken_exit: i32) -> PathBuf {
        let script = dir.join("fake-iii");
        let runs = dir.join("runs");
        write_executable(
            &script,
            &format!(
                "#!/bin/sh\nread -r line\nprintf '%s\\n' \"$line\" >> '{runs}'\n\
                 if [ $(wc -l < '{runs}') -le {taken} ]; then exit {taken_exit}; fi\n\
                 printf '{line} accepting\\n' >&2\n\
                 trap 'exit 0' TERM INT\nwhile :; do sleep 1; done\n",
                runs = runs.display(),
                line = crate::fx::seal::ENGINE_SEALED_LISTENER_LINE,
            ),
        );
        script
    }

    /// The sealed ports of the bootstrap lines a fake engine got.
    #[cfg(unix)]
    fn sealed_ports(dir: &Path) -> Vec<u16> {
        std::fs::read_to_string(dir.join("runs"))
            .unwrap_or_default()
            .lines()
            .map(|line| {
                let bootstrap: iii_sandbox_contract::EngineBootstrap =
                    serde_json::from_str(line).unwrap();
                bootstrap.fx.sealed_listener.port()
            })
            .collect()
    }

    /// Holds each probed port with a real bound socket, as another process that takes it does.
    #[cfg(unix)]
    async fn spawn_racing(
        dir: &Path,
        script: &Path,
        held: &std::sync::Mutex<Vec<std::net::TcpListener>>,
    ) -> Result<ManagedEngine> {
        let config = dir.join("config.yaml");
        std::fs::write(&config, "workers: []\n").unwrap();
        let log = dir.join("engine.log");
        ManagedEngine::spawn_sealing(script, &config, &log, "test", None, |taken| {
            SealControl::mint_with(dir, Ok(Vec::new()), taken, || {
                let probe = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))?;
                held.lock().unwrap().push(probe.try_clone()?);
                Ok(probe)
            })
        })
        .await
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_sealed_port_taken_before_the_engine_binds_it_is_probed_again() {
        let dir = tempfile::tempdir().unwrap();
        let script = racing_engine(
            dir.path(),
            2,
            crate::fx::seal::ENGINE_EXIT_SEALED_PORT_IN_USE,
        );
        let held = std::sync::Mutex::new(Vec::new());
        let engine = spawn_racing(dir.path(), &script, &held).await.unwrap();

        let ports = sealed_ports(dir.path());
        assert_eq!(ports.len(), 3, "{ports:?}");
        let probed: Vec<u16> = held
            .lock()
            .unwrap()
            .iter()
            .map(|socket| socket.local_addr().unwrap().port())
            .collect();
        assert_eq!(ports, probed);
        assert_eq!(
            engine.seal_control().unwrap().sealed_listener().port(),
            ports[2]
        );
        assert!(matches!(engine.poll(), crate::process::Outcome::Running));
        engine.stop(Duration::from_secs(5)).await;
    }

    /// A start cancelled while the engine boots leaves no configuration: the engine, which writes
    /// a default one when it finds none, ends before the configuration goes. The cancel does not wait
    /// for the grace of the stop, on the one thread that also reaps the engine.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_start_cancelled_while_the_engine_boots_leaves_no_configuration() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("fake-iii");
        let config = dir.path().join("config.yaml");
        let booting = dir.path().join("booting");
        // Ends on the end of its input, as the engine does, and only after its slow boot.
        write_executable(
            &script,
            &format!(
                "#!/bin/sh\ntrap '' TERM\ntouch '{booting}'\ncat > /dev/null\nsleep 0.3\n\
                 [ -e '{config}' ] || echo default > '{config}'\n",
                booting = booting.display(),
                config = config.display(),
            ),
        );
        let held = std::sync::Mutex::new(Vec::new());
        let mut cancelled = std::time::Instant::now();
        tokio::select! {
            started = spawn_racing(dir.path(), &script, &held) => {
                panic!("it started: {:?}", started.is_ok())
            }
            () = async {
                while !booting.exists() {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                cancelled = std::time::Instant::now();
            } => {}
        }
        let took = cancelled.elapsed();
        assert!(took < DEFAULT_STOP_GRACE / 2, "the cancel took {took:?}");

        assert!(!config.exists(), "the configuration stayed");
        tokio::time::sleep(Duration::from_millis(700)).await;
        assert!(!config.exists(), "the engine wrote a new configuration");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_sealed_port_taken_three_times_fails_the_start() {
        let dir = tempfile::tempdir().unwrap();
        let script = racing_engine(
            dir.path(),
            3,
            crate::fx::seal::ENGINE_EXIT_SEALED_PORT_IN_USE,
        );
        let held = std::sync::Mutex::new(Vec::new());
        let Err(err) = spawn_racing(dir.path(), &script, &held).await else {
            panic!("the start must fail");
        };
        assert_eq!(err.code(), "ENGINE_SPAWN_FAILED", "{err}");
        assert!(err.to_string().contains("sealed listener port"), "{err}");
        assert_eq!(sealed_ports(dir.path()).len(), 3);
        assert!(!dir.path().join("config.yaml").exists());
    }

    /// Only the sealed port code starts the engine again; `up` reports any other exit.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_engine_that_exits_for_another_reason_is_not_started_again() {
        let dir = tempfile::tempdir().unwrap();
        let script = racing_engine(dir.path(), 1, 3);
        let held = std::sync::Mutex::new(Vec::new());
        let engine = spawn_racing(dir.path(), &script, &held).await.unwrap();
        assert_eq!(sealed_ports(dir.path()).len(), 1);
        assert_eq!(engine.wait().await.code(), Some(3));
    }

    #[test]
    fn the_sealed_listener_line_is_found_across_reads() {
        let mut line = LineStart::new("iii-fx-sealed-listener:");
        assert!(!line.feed(b"log one\niii-fx-sea"));
        assert!(line.feed(b"led-listener: accepting\n"));
        assert!(!line.feed(b"xiii-fx-sealed-listener: accepting\n"));
        assert!(!line.feed(b"iii-fx-sealed\n"));
        assert!(line.feed(b"iii-fx-sealed-listener: unavailable\r\n"));
    }

    /// Every exit Compose sees, during the initial `--up` or after it, marks
    /// the client: that is what lets teardown skip `worker::stop`.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_engine_exit_is_recorded_on_the_client() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("fake-iii");
        let config = dir.path().join("config.yaml");
        let log = dir.path().join("engine.log");
        write_executable(&script, "#!/bin/sh\nsleep 1\nexit 3\n");
        let engine = ManagedEngine::spawn_with_paths(&script, &config, &log, "test")
            .await
            .unwrap();
        let client = crate::engine::EngineClient::connect("ws://127.0.0.1:1", "t", "t");

        assert!(engine.poll_exit(&client).is_none());
        assert!(!client.has_exited());

        tokio::time::timeout(Duration::from_secs(5), engine.wait())
            .await
            .expect("fake engine should exit");
        assert_eq!(
            engine.poll_exit(&client).and_then(|status| status.code()),
            Some(3)
        );
        assert!(client.has_exited());
    }

    /// An engine that dies while the initial `--up` waits on its bus ends the
    /// command at once, rather than after the call in flight times out.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_engine_exit_during_the_initial_up_ends_it() {
        use futures::{SinkExt, StreamExt};

        // Accepts the daemon and never answers it, so `up` stays in a call.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
                    let hello = crate::sandbox::tests::engine_hello();
                    socket.send(hello).await.unwrap();
                    while socket.next().await.is_some() {}
                });
            }
        });
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("fake-iii");
        write_executable(&script, "#!/bin/sh\nsleep 1\nexit 3\n");
        let engine = ManagedEngine::spawn_with_paths(
            &script,
            &dir.path().join("config.yaml"),
            &dir.path().join("engine.log"),
            "test",
        )
        .await
        .unwrap();
        let file = dir.path().join("worker-compose.yaml");
        std::fs::write(
            &file,
            "containers:\n  worker:\n    worker: path://.\n    scripts: { run: echo ready }\n",
        )
        .unwrap();
        let project = crate::InitialProject {
            progress: crate::report::StartupProgress::start(true, &file),
            file,
            frozen: false,
            take_over: None,
            startup_timeout: Duration::ZERO,
            shape: Default::default(),
            resume: None,
        };

        let (_never, receiver) = tokio::sync::watch::channel(false);
        let error = tokio::time::timeout(
            Duration::from_secs(8),
            crate::serve_daemon(
                url,
                format!("engine-exit-{}", uuid::Uuid::new_v4()),
                None,
                Some(project),
                None,
                Some(&engine),
                crate::daemon::EnginePolicy::External,
                crate::shutdown::ShutdownSignal::from_receiver(receiver),
            ),
        )
        .await
        .expect("the startup must not wait out its call to a dead engine")
        .unwrap_err();

        assert_eq!(error.code(), "ENGINE_EXITED");
    }
}
