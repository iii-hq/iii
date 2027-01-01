// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

pub mod channels;
pub(crate) mod inbound;
pub mod origin;
pub mod rbac_config;
pub mod rbac_session;
pub(crate) mod worker_socket;
pub mod ws_handler;

use std::{
    cmp::Ordering,
    io,
    net::SocketAddr,
    sync::{Arc, LazyLock, Mutex as StdMutex},
    time::Duration,
};

use axum::{
    Router,
    extract::{ConnectInfo, State, ws::WebSocketUpgrade},
    http::{HeaderMap, HeaderName, HeaderValue, Uri},
    response::{IntoResponse, Response},
    routing::get,
};
use colored::Colorize;
use hyper::server::conn::http1;
use hyper_util::{
    rt::{TokioIo, TokioTimer},
    service::TowerToHyperService,
};
use iii_sdk::protocol::{ENGINE_CAPABILITIES_HEADER, ENGINE_CAPABILITY_TCP_NODELAY};
use regex::Regex;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::{net::TcpListener, task::AbortHandle};
use tower::Service as _;

use crate::{
    engine::Engine,
    protocol::{DEFAULT_NAMESPACE, StreamChannelRef},
    worker_connections::WorkerFeatures,
    workers::{
        traits::Worker,
        worker::{worker_socket::WorkerSocketUpgrade, ws_handler::channel_ws_upgrade},
    },
};

/// Main worker JSON frame: 16 MiB (16,777,216 bytes), not channel transport.
/// The receive limit of browsers and older SDKs (see [`receive_message_limit`]).
/// The engine itself reads frames up to the listener's
/// [`WorkerManagerConfig::max_message_bytes`].
pub(crate) const MAX_JSON_FRAME_BYTES: usize = 16 * 1024 * 1024;
/// Main worker JSON message: 64 MiB (67,108,864 bytes), not channel transport.
pub(crate) const MAX_JSON_MESSAGE_BYTES: usize = 64 * 1024 * 1024;

/// Read buffer of the engine's axum WebSocket endpoints: channels and
/// `/otel`. Before every socket read tungstenite zero-fills the free part of
/// its read buffer, up to this size (128 KiB by default), so each streamed
/// delta of a few hundred bytes paid a 128 KiB `memset`. A larger frame still
/// grows the buffer to fit; it is read in pieces of this size.
pub(crate) const WS_READ_BUFFER_BYTES: usize = 8 * 1024;

pub use iii_engine_base::DEFAULT_PORT;

/// First SDK release that receives [`MAX_JSON_MESSAGE_BYTES`].
const LARGE_MESSAGE_SDK_RELEASE: [u64; 3] = [0, 24, 5];

/// Selects the outbound JSON envelope limit of a connection from its
/// `engine::workers::register` call, and whether a size rejection should
/// recommend upgrading its SDK.
///
/// - `runtime: "browser"`: one 16 MiB frame, whatever else it sent.
/// - Declared `large-messages.v1`: 64 MiB. `version` is not read: a Rust
///   worker may report its own crate version there (`WorkerMetadata.version`).
/// - Otherwise (SDK 0.24.5 to 0.25.0-rc.5 do not declare it): 64 MiB when
///   `version` is an SDK release of 0.24.5 or later
///   ([`is_large_message_sdk_version`]), otherwise 16 MiB. No other feature
///   counts.
pub(crate) fn receive_message_limit(
    runtime: Option<&str>,
    version: Option<&str>,
    features: &WorkerFeatures,
) -> (usize, bool) {
    if runtime == Some("browser") {
        return (MAX_JSON_FRAME_BYTES, false);
    }
    let receives_large_messages =
        features.large_messages_v1() || version.is_some_and(is_large_message_sdk_version);
    if receives_large_messages {
        (MAX_JSON_MESSAGE_BYTES, false)
    } else {
        (MAX_JSON_FRAME_BYTES, true)
    }
}

/// A PEP 440 version (the `VERSION_PATTERN` of Python's `packaging`), as the
/// Python SDK reports it: `0.25.0rc5`, `0.25.0a3`, `0.25.0.dev1`,
/// `0.24.5.post1`.
static PEP440_VERSION: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?ix)^\s*v?
        (?:(?P<epoch>[0-9]+)!)?
        (?P<release>[0-9]+(?:\.[0-9]+)*)
        (?P<pre>[-_.]?(?:alpha|a|beta|b|preview|pre|c|rc)[-_.]?[0-9]*)?
        (?P<post>-[0-9]+|[-_.]?(?:post|rev|r)[-_.]?[0-9]*)?
        (?P<dev>[-_.]?dev[-_.]?[0-9]*)?
        (?:\+[a-z0-9]+(?:[-_.][a-z0-9]+)*)?
        \s*$",
    )
    .expect("valid PEP 440 pattern")
});

/// Whether `version` is an SDK release of 0.24.5 or later, written as semver
/// (Rust, Node and Go: `0.25.0-rc.5`) or PEP 440 (Python: `0.25.0rc5`).
/// Pre-releases and dev releases of 0.24.5 are below it, post releases above.
fn is_large_message_sdk_version(version: &str) -> bool {
    let [major, minor, patch] = LARGE_MESSAGE_SDK_RELEASE;
    if let Ok(version) = semver::Version::parse(version) {
        return version >= semver::Version::new(major, minor, patch);
    }
    let Some(parts) = PEP440_VERSION.captures(version) else {
        return false;
    };
    // Any epoch above 0 sorts after every release without one.
    if parts
        .name("epoch")
        .is_some_and(|epoch| epoch.as_str().bytes().any(|digit| digit != b'0'))
    {
        return true;
    }
    let Ok(mut release) = parts["release"]
        .split('.')
        .map(str::parse::<u64>)
        .collect::<Result<Vec<_>, _>>()
    else {
        return false;
    };
    // Trailing zeros do not count: 0.24.5.0 is 0.24.5.
    let mut minimum = LARGE_MESSAGE_SDK_RELEASE.to_vec();
    let len = release.len().max(minimum.len());
    release.resize(len, 0);
    minimum.resize(len, 0);
    match release.cmp(&minimum) {
        Ordering::Greater => true,
        Ordering::Less => false,
        // 0.24.5rc1 and 0.24.5.dev1 come before 0.24.5; 0.24.5.post1 (and
        // its own dev releases) after.
        Ordering::Equal => {
            parts.name("pre").is_none()
                && (parts.name("dev").is_none() || parts.name("post").is_some())
        }
    }
}

/// Default deadline for an accepted TCP connection to complete its HTTP
/// request (the WS upgrade). Generous for a handshake that normally takes
/// milliseconds; the point is bounding it at all (MOT-3967).
pub const DEFAULT_HANDSHAKE_TIMEOUT_MS: u64 = 10_000;

/// Default for [`WorkerManagerConfig::idle_timeout_ms`]: the SDKs drop the
/// engine after the same 60 s without a frame.
pub const DEFAULT_IDLE_TIMEOUT_MS: u64 = 60_000;

/// The shortest [`WorkerManagerConfig::idle_timeout_ms`] accepted, `0` aside.
pub const MIN_IDLE_TIMEOUT_MS: u64 = 1_000;

/// The smallest [`WorkerManagerConfig::max_message_bytes`] accepted.
pub const MIN_MAX_MESSAGE_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, Deserialize, Serialize, Default, JsonSchema)]
pub struct CreateChannelInput {
    /// Maximum number of pending messages buffered between writer and reader.
    /// Defaults to an engine-chosen value when omitted.
    #[serde(default)]
    pub buffer_size: Option<usize>,
}

#[derive(Debug, Clone, Deserialize, Serialize, Default, JsonSchema)]
pub struct CreateChannelOutput {
    pub writer: StreamChannelRef,
    pub reader: StreamChannelRef,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct WorkerManagerConfig {
    #[serde(default = "default_port")]
    pub port: u16,
    #[serde(default = "default_host")]
    pub host: String,
    #[serde(default)]
    pub middleware_function_id: Option<String>,
    pub rbac: Option<rbac_config::RbacConfig>,
    /// Deadline in milliseconds for an accepted TCP connection to complete
    /// its HTTP request (the WS upgrade). Sockets that stall pre-upgrade
    /// are closed and logged instead of leaking the fd (MOT-3967).
    #[serde(default = "default_handshake_timeout_ms")]
    pub handshake_timeout_ms: u64,
    /// A worker session that sends no frame (data, ping or pong) for this
    /// many milliseconds is closed and cleaned up like a disconnect, freeing
    /// its worker name and functions. The engine pings a session quiet for a
    /// third of it, so a peer that answers pings stays. `0` turns it off;
    /// otherwise at least [`MIN_IDLE_TIMEOUT_MS`].
    #[serde(default = "default_idle_timeout_ms")]
    pub idle_timeout_ms: u64,
    /// What `engine::workers::register` does when another live connection
    /// holds the same `(namespace, worker_name)`.
    #[serde(default)]
    pub worker_name_conflict: WorkerNameConflict,
    /// The private sealed listener (iii fx): every connection must present the run
    /// token of an armed or live sealed run. Never read from a config file; only the
    /// Compose bootstrap opens this listener.
    #[serde(skip)]
    pub fx_sealed: bool,
    /// Browser origins this listener admits. An upgrade without `Origin`
    /// (every native SDK) is always admitted. Unset, a listener with `rbac`
    /// admits any origin and one without refuses every origin: see
    /// [`origin`].
    #[serde(default)]
    pub allowed_origins: Option<Vec<origin::AllowedOrigin>>,
    /// Largest JSON message, in bytes, a worker may send on this listener,
    /// from [`MIN_MAX_MESSAGE_BYTES`] to the default, 64 MiB. A larger one is
    /// dropped as it arrives, never buffered, and its call answered with
    /// `payload_too_large`. A listener open to callers that are not trusted
    /// sets it to what they need: it bounds what one message takes, not how
    /// many are in flight.
    #[serde(default = "default_max_message_bytes")]
    pub max_message_bytes: usize,
}

/// See [`WorkerManagerConfig::worker_name_conflict`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum WorkerNameConflict {
    /// Refuse the newcomer with `WORKER_NAMESPACE_CONFLICT` and close it.
    #[default]
    Reject,
    /// Keep the newcomer connected and its registrations queued until the
    /// holder's connection ends, then grant it the name: a replacement started
    /// while the old instance still drains (or before a frozen one is dropped
    /// by `idle_timeout_ms`) takes over on its own. A duplicate by mistake
    /// waits silently, so this is opt-in.
    Wait,
}

fn default_port() -> u16 {
    DEFAULT_PORT
}

fn default_host() -> String {
    "0.0.0.0".to_string()
}

fn default_handshake_timeout_ms() -> u64 {
    DEFAULT_HANDSHAKE_TIMEOUT_MS
}

fn default_idle_timeout_ms() -> u64 {
    DEFAULT_IDLE_TIMEOUT_MS
}

fn default_max_message_bytes() -> usize {
    MAX_JSON_MESSAGE_BYTES
}

impl Default for WorkerManagerConfig {
    fn default() -> Self {
        Self {
            port: default_port(),
            host: default_host(),
            middleware_function_id: None,
            rbac: None,
            handshake_timeout_ms: default_handshake_timeout_ms(),
            idle_timeout_ms: default_idle_timeout_ms(),
            worker_name_conflict: WorkerNameConflict::default(),
            fx_sealed: false,
            allowed_origins: None,
            max_message_bytes: default_max_message_bytes(),
        }
    }
}

impl WorkerManagerConfig {
    /// Whether this listener itself calls `function_id` in `namespace`: its
    /// middleware, which resolves in the namespace of each call it wraps, or
    /// its auth function or a registration hook, which resolve in
    /// [`DEFAULT_NAMESPACE`].
    pub(crate) fn calls(&self, namespace: &str, function_id: &str) -> bool {
        let is = |id: &Option<String>| id.as_deref() == Some(function_id);
        is(&self.middleware_function_id)
            || namespace == DEFAULT_NAMESPACE
                && self.rbac.as_ref().is_some_and(|rbac| {
                    is(&rbac.auth_function_id)
                        || is(&rbac.on_function_registration_function_id)
                        || is(&rbac.on_observer_registration_function_id)
                })
    }
}

#[derive(Clone)]
pub struct WorkerManager {
    engine: Arc<Engine>,
    config: Arc<WorkerManagerConfig>,
    server_abort: Arc<StdMutex<Option<AbortHandle>>>,
}

#[async_trait::async_trait]
impl Worker for WorkerManager {
    fn name(&self) -> &'static str {
        "WorkerManager"
    }

    async fn create(engine: Arc<Engine>, config: Option<Value>) -> anyhow::Result<Box<dyn Worker>> {
        if let Some(rbac) = config.as_ref().and_then(|config| config.get("rbac")) {
            rbac_config::warn_removed_keys(rbac)?;
        }
        let config: WorkerManagerConfig = config
            .map(serde_json::from_value)
            .transpose()?
            .unwrap_or_default();
        // Below this a ping cannot round-trip reliably, and every worker would
        // be dropped and reconnect in a loop.
        if config.idle_timeout_ms != 0 && config.idle_timeout_ms < MIN_IDLE_TIMEOUT_MS {
            anyhow::bail!(
                "iii-worker-manager idle_timeout_ms is {}: use 0 (off) or at least {MIN_IDLE_TIMEOUT_MS}",
                config.idle_timeout_ms
            );
        }
        if !(MIN_MAX_MESSAGE_BYTES..=MAX_JSON_MESSAGE_BYTES).contains(&config.max_message_bytes) {
            anyhow::bail!(
                "iii-worker-manager max_message_bytes is {}: use {MIN_MAX_MESSAGE_BYTES} to {MAX_JSON_MESSAGE_BYTES}",
                config.max_message_bytes
            );
        }

        // Here, not when it starts: listeners start one after another, and the
        // clients of the first must find the ids of all of them reserved.
        let config = Arc::new(config);
        engine.add_listener(&config);

        Ok(Box::new(WorkerManager {
            engine,
            config,
            server_abort: Arc::new(StdMutex::new(None)),
        }))
    }

    async fn start_background_tasks(
        &self,
        mut shutdown_rx: tokio::sync::watch::Receiver<bool>,
        shutdown_tx: tokio::sync::watch::Sender<bool>,
    ) -> anyhow::Result<()> {
        let config = self.config.clone();
        let state = AppState {
            engine: self.engine.clone(),
            config: config.clone(),
            shutdown_rx: shutdown_rx.clone(),
        };

        let addr = format!("{}:{}", config.host, config.port);
        // From before the wait for the address until the server ends: a stop must not get lost.
        let mut stop = Box::pin(shutdown_signal());
        let mut stopped = shutdown_tx.subscribe();
        let bound = tokio::select! {
            bound = bind_when_free(&addr, ADDRESS_WAIT) => bound,
            _ = &mut stop => {
                let _ = shutdown_tx.send(true);
                return Ok(());
            }
            _ = stopped.wait_for(|stopped| *stopped) => return Ok(()),
        };
        let listener =
            bound.map_err(|err| crate::workers::traits::bind_address_error(&addr, err))?;
        tracing::info!("Engine listening on address: {}", addr.purple());
        // Anything that reaches the address joins: the user hears it, as a setting that they chose.
        if let Ok(local) = listener.local_addr()
            && !local.ip().is_loopback()
            && !self.engine.identities.is_enforced()
            && !config
                .rbac
                .as_ref()
                .is_some_and(|rbac| rbac.auth_function_id.is_some())
        {
            tracing::warn!(
                "This mesh is open, and other machines reach it at {local}: whatever connects can \
                 call and serve functions. To change that, listen on 127.0.0.1, give the listener an \
                 auth function, or set `policy: strict`"
            );
        }
        // Lets `iii ps` and `iii kill --port` find this engine by its port.
        // Removed when the server task below ends.
        let marker = listener
            .local_addr()
            .ok()
            .and_then(|local| iii_compose_base::running::announce_engine(&format!("ws://{local}")));

        let app = worker_router(state);

        let handshake_timeout = Duration::from_millis(config.handshake_timeout_ms);
        let handle = iii_compose_base::task::spawn(async move {
            let _marker = marker;
            let shutdown = async move {
                tokio::select! {
                    _ = stop => {
                        let _ = shutdown_tx.send(true);
                    }
                    _ = async {
                        while shutdown_rx.changed().await.is_ok() {
                            if *shutdown_rx.borrow() {
                                break;
                            }
                        }
                    } => {}
                }
            };
            serve_worker_listener(listener, app, handshake_timeout, shutdown).await;
        });

        *self
            .server_abort
            .lock()
            .expect("server_abort mutex poisoned") = Some(handle.abort_handle());

        Ok(())
    }

    async fn initialize(&self) -> anyhow::Result<()> {
        tracing::info!("Initializing WorkerManager");
        Ok(())
    }

    async fn destroy(&self) -> anyhow::Result<()> {
        let abort = self
            .server_abort
            .lock()
            .expect("server_abort mutex poisoned")
            .take();
        if let Some(abort) = abort {
            abort.abort();
        }
        Ok(())
    }
}

/// Accepts and serves worker connections on `listener` until `shutdown` completes. Every
/// listener of the engine runs this loop: the main one and the private sealed one.
pub(crate) async fn serve_worker_listener(
    listener: TcpListener,
    app: Router,
    handshake_timeout: Duration,
    shutdown: impl std::future::Future<Output = ()>,
) {
    tokio::pin!(shutdown);
    // Fans shutdown out to every spawned connection task, mirroring
    // what axum::serve did internally: sent when the accept loop
    // exits, and if this task is aborted (`destroy()`), the dropped
    // sender wakes subscribers the same way.
    let (conn_shutdown_tx, _) = tokio::sync::watch::channel(false);

    // Serve connections manually instead of via `axum::serve`:
    // hyper's `header_read_timeout` is the handshake deadline that
    // reaps sockets stalling before the WS upgrade completes
    // (MOT-3967), and axum::serve exposes neither it nor the timer
    // it requires. Established WS sessions are unaffected — the
    // deadline only bounds reading request headers.
    let mut make_service = app.into_make_service_with_connect_info::<SocketAddr>();
    loop {
        let (stream, peer) = tokio::select! {
            // Through accept_worker_connection: it sets TCP_NODELAY (MOT-5377).
            res = accept_worker_connection(&listener) => match res {
                Ok(conn) => conn,
                Err(err) => {
                    // ECONNABORTED/RESET are normal client churn;
                    // anything else (e.g. EMFILE) gets a pause so
                    // the accept loop doesn't spin.
                    if !is_connection_error(&err) {
                        tracing::warn!(error = ?err, "worker listener accept error");
                        tokio::time::sleep(Duration::from_secs(1)).await;
                    }
                    continue;
                }
            },
            _ = &mut shutdown => break,
        };
        let service = match make_service.call(peer).await {
            Ok(service) => service,
            Err(infallible) => match infallible {},
        };
        let mut conn_shutdown_rx = conn_shutdown_tx.subscribe();
        iii_compose_base::task::spawn(async move {
            let conn = http1::Builder::new()
                .timer(TokioTimer::new())
                .header_read_timeout(handshake_timeout)
                .serve_connection(TokioIo::new(stream), TowerToHyperService::new(service))
                .with_upgrades();
            tokio::pin!(conn);
            // Completes on shutdown send or sender drop (abort).
            let conn_shutdown = async move {
                while conn_shutdown_rx.changed().await.is_ok() {
                    if *conn_shutdown_rx.borrow() {
                        break;
                    }
                }
            };
            tokio::pin!(conn_shutdown);
            let mut graceful_sent = false;
            loop {
                tokio::select! {
                    res = conn.as_mut() => {
                        if let Err(err) = res {
                            if err.is_timeout() {
                                tracing::warn!(
                                    peer = %peer,
                                    timeout_ms = handshake_timeout.as_millis() as u64,
                                    "closed worker socket: WS upgrade not completed within handshake deadline"
                                );
                            } else {
                                tracing::debug!(peer = %peer, error = ?err, "worker connection error");
                            }
                        }
                        break;
                    }
                    // Close idle keep-alive connections immediately
                    // and mark in-flight ones close-after-response,
                    // then keep polling the connection to completion.
                    _ = &mut conn_shutdown, if !graceful_sent => {
                        conn.as_mut().graceful_shutdown();
                        graceful_sent = true;
                    }
                }
            }
        });
    }
    let _ = conn_shutdown_tx.send(true);
}

#[derive(Clone)]
pub struct AppState {
    pub engine: Arc<Engine>,
    pub config: Arc<WorkerManagerConfig>,
    pub(crate) shutdown_rx: tokio::sync::watch::Receiver<bool>,
}

/// Accept errors caused by the remote end (mirrors `axum::serve`'s internal
/// accept loop) — these are normal churn and don't warrant a warning or a
/// pause of the accept loop.
fn is_connection_error(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::ConnectionRefused
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::ConnectionReset
    )
}

/// Routes of the worker listener. Every response lists the engine's transport
/// capabilities in [`ENGINE_CAPABILITIES_HEADER`]: the accept loop sets
/// `TCP_NODELAY` on every connection, so workers may disable Nagle on their
/// end too. Workers wait for this before doing so, because Nagle on the
/// engine's end alone is slower than on both ends (MOT-5377).
///
/// The header is static, so this router must only be served through
/// [`accept_worker_connection`], which sets the `TCP_NODELAY` it promises.
///
/// On the engine of an `fx::check`, each request needs the token of the check.
///
/// The token is checked before the `Origin` (the last layer runs first): a check records
/// each connection without its token, and an `Origin` header must not hide one.
fn worker_router(state: AppState) -> Router {
    let engine = state.engine.clone();
    worker_routes(&state)
        .layer(axum::middleware::from_fn_with_state(
            engine,
            crate::fx::seal::check::require_check_token,
        ))
        .layer(axum::middleware::map_response(advertise_capabilities))
        .with_state(state)
}

/// [`worker_router`] for the private sealed listener: a request without the run token of
/// an armed or live sealed run is refused before any upgrade, and before its `Origin` is read.
pub(crate) fn sealed_worker_router(state: AppState) -> Router {
    let engine = state.engine.clone();
    worker_routes(&state)
        .layer(axum::middleware::from_fn_with_state(
            engine,
            crate::fx::seal::listener::require_run_token,
        ))
        .layer(axum::middleware::map_response(advertise_capabilities))
        .with_state(state)
}

/// The routes of every worker listener, behind its [`origin`] check. A new listener starts
/// from here, so none is without the check.
fn worker_routes(state: &AppState) -> Router<AppState> {
    Router::new()
        .route("/", get(ws_handler))
        .route("/otel", get(otel_ws_handler))
        .route("/ws/channels/{channel_id}", get(channel_ws_upgrade))
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            origin::refuse_unlisted_origin,
        ))
}

// `from_static` is a const fn, so an invalid name or value fails the build.
const CAPABILITIES_HEADER: HeaderName = HeaderName::from_static(ENGINE_CAPABILITIES_HEADER);
const CAPABILITIES: HeaderValue = HeaderValue::from_static(ENGINE_CAPABILITY_TCP_NODELAY);

async fn advertise_capabilities(mut response: Response) -> Response {
    response
        .headers_mut()
        .insert(CAPABILITIES_HEADER, CAPABILITIES);
    response
}

/// Accepts a worker, channel or `/otel` connection with `TCP_NODELAY` set:
/// their small frames must not wait for the peer's delayed ACK (MOT-5377).
async fn accept_worker_connection(
    listener: &TcpListener,
) -> io::Result<(tokio::net::TcpStream, SocketAddr)> {
    let (stream, peer) = listener.accept().await?;
    if let Err(err) = stream.set_nodelay(true) {
        tracing::debug!(peer = %peer, error = ?err, "set_nodelay failed; small writes may stall");
    }
    Ok((stream, peer))
}

async fn shutdown_signal() -> anyhow::Result<()> {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};

        let mut sigterm = signal(SignalKind::terminate())?;
        let mut sigint = signal(SignalKind::interrupt())?;

        tokio::select! {
            _ = sigterm.recv() => {},
            _ = sigint.recv() => {},
            _ = tokio::signal::ctrl_c() => {},
        }
    }

    #[cfg(not(unix))]
    {
        tokio::signal::ctrl_c().await?;
    }

    Ok(())
}

async fn ws_handler(
    State(state): State<AppState>,
    ws: WorkerSocketUpgrade,
    uri: Uri,
    headers: HeaderMap,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
) -> impl IntoResponse {
    let engine = state.engine.clone();
    let config = state.config.clone();

    ws.max_message_size(config.max_message_bytes)
        .on_upgrade(move |socket| async move {
            if let Err(err) = engine
                .handle_worker(socket, addr, uri, headers, config, state.shutdown_rx)
                .await
            {
                tracing::error!(addr = %addr, error = ?err, "worker error");
            }
        })
}

/// WS upgrade handler for the OTEL-only endpoint (`/otel`).
///
/// Keeps telemetry traffic off the worker registry. See
/// `Engine::handle_otel` for the rationale.
async fn otel_ws_handler(
    State(state): State<AppState>,
    ws: WebSocketUpgrade,
    uri: Uri,
    headers: HeaderMap,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
) -> impl IntoResponse {
    let engine = state.engine.clone();
    let config = state.config.clone();

    ws.read_buffer_size(WS_READ_BUFFER_BYTES)
        .on_upgrade(move |socket| async move {
            if let Err(err) = engine
                .handle_otel(socket, addr, uri, headers, config, state.shutdown_rx)
                .await
            {
                tracing::error!(addr = %addr, error = ?err, "otel connection error");
            }
        })
}

crate::register_worker!(
    "iii-worker-manager",
    WorkerManager,
    description = "WebSocket listener that SDK workers connect to. Supports RBAC, middleware, registration hooks, and channels.",
    mandatory
);

/// How long an engine waits for an address that another socket holds. The default port is in
/// the range that Linux lends to outgoing connections, so an engine that restarts can find it
/// taken for a moment. Without a second try, the engine would run and never listen.
const ADDRESS_WAIT: Duration = Duration::from_secs(10);

/// Binds `addr`. While the address is in use, it tries again for up to `wait`.
async fn bind_when_free(addr: &str, wait: Duration) -> io::Result<TcpListener> {
    let end = tokio::time::Instant::now() + wait;
    let mut told = false;
    loop {
        match TcpListener::bind(addr).await {
            Err(err)
                if err.kind() == io::ErrorKind::AddrInUse && tokio::time::Instant::now() < end =>
            {
                if !told {
                    tracing::warn!(
                        "address {addr} is in use: trying again for up to {} s",
                        wait.as_secs()
                    );
                    told = true;
                }
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
            bound => return bound,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_listener_takes_its_address_when_another_socket_lets_it_go() {
        let held = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = held.local_addr().unwrap().to_string();
        let release = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(500)).await;
            drop(held);
        });
        let listener = bind_when_free(&addr, ADDRESS_WAIT).await.unwrap();
        assert_eq!(listener.local_addr().unwrap().to_string(), addr);
        release.await.unwrap();
    }

    #[tokio::test]
    async fn a_stop_ends_the_wait_for_an_address() {
        crate::workers::observability::metrics::ensure_default_meter();
        let held = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let config = json!({ "host": "127.0.0.1", "port": held.local_addr().unwrap().port() });
        let worker = WorkerManager::create(Arc::new(Engine::new()), Some(config))
            .await
            .unwrap();
        let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
        let started = std::time::Instant::now();
        let start = worker.start_background_tasks(shutdown_rx, shutdown_tx.clone());
        let stop = async {
            tokio::time::sleep(Duration::from_millis(300)).await;
            shutdown_tx.send(true).unwrap();
        };
        tokio::join!(start, stop).0.unwrap();
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[tokio::test]
    async fn an_address_that_stays_in_use_is_an_error_after_the_wait() {
        let held = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = held.local_addr().unwrap().to_string();
        let started = std::time::Instant::now();
        let err = bind_when_free(&addr, Duration::from_millis(400))
            .await
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AddrInUse);
        assert!(started.elapsed() >= Duration::from_millis(400));
    }

    #[tokio::test]
    async fn an_address_that_cannot_be_bound_is_an_error_at_once() {
        let started = std::time::Instant::now();
        // TEST-NET-1: no computer has this address.
        let err = bind_when_free("192.0.2.1:1", ADDRESS_WAIT)
            .await
            .unwrap_err();
        assert_ne!(err.kind(), io::ErrorKind::AddrInUse);
        assert!(started.elapsed() < Duration::from_secs(5));
    }
    use serde_json::json;
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;

    /// Serves the real worker router on an ephemeral port. Uses `axum::serve`,
    /// not the production hyper loop: `accept_worker_connection` (the
    /// `TCP_NODELAY` half) has its own test.
    async fn serve_worker_router() -> SocketAddr {
        serve_worker_router_with(WorkerManagerConfig::default()).await
    }

    async fn serve_worker_router_with(config: WorkerManagerConfig) -> SocketAddr {
        // Engine::new() and the worker connection handler build metrics, which
        // require GLOBAL_METER. Under nextest each test is its own process, so
        // initialize the default (noop) meter here instead of relying on a
        // sibling test.
        crate::workers::observability::metrics::ensure_default_meter();
        let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
        let state = AppState {
            engine: Arc::new(Engine::new()),
            config: Arc::new(config),
            shutdown_rx,
        };
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _shutdown_tx = shutdown_tx;
            let app = worker_router(state).into_make_service_with_connect_info::<SocketAddr>();
            axum::serve(listener, app).await.unwrap();
        });
        address
    }

    fn advertised(headers: &HeaderMap) -> Option<&str> {
        headers
            .get(ENGINE_CAPABILITIES_HEADER)
            .and_then(|value| value.to_str().ok())
    }

    /// A 0.25 config that sets a removed hook key without its replacement
    /// would boot with the gate off: creation refuses instead. With the
    /// replacement set, the removed key is only a warning.
    #[tokio::test]
    async fn removed_rbac_hook_keys_without_their_replacement_fail_creation() {
        crate::workers::observability::metrics::ensure_default_meter();
        for (removed, replacement) in [
            (
                "on_trigger_registration_function_id",
                "on_observer_registration_function_id",
            ),
            (
                "on_trigger_type_registration_function_id",
                "on_function_registration_function_id",
            ),
        ] {
            let engine = Arc::new(Engine::new());
            let Err(err) = WorkerManager::create(
                engine.clone(),
                Some(json!({ "rbac": { (removed): "hook::x" } })),
            )
            .await
            else {
                panic!("{removed} alone must fail");
            };
            assert!(err.to_string().contains(replacement), "{err}");
            let config = json!({ "rbac": { (removed): "hook::x", (replacement): "hook::y" } });
            assert!(WorkerManager::create(engine, Some(config)).await.is_ok());
        }
    }

    #[tokio::test]
    async fn worker_listener_advertises_tcp_nodelay_on_upgrade() {
        let address = serve_worker_router().await;
        for path in ["/", "/otel"] {
            let (_socket, response) =
                tokio_tungstenite::connect_async(format!("ws://{address}{path}"))
                    .await
                    .unwrap();
            assert_eq!(
                advertised(response.headers()),
                Some(ENGINE_CAPABILITY_TCP_NODELAY),
                "path {path}"
            );
        }
    }

    #[tokio::test]
    async fn worker_listener_advertises_tcp_nodelay_on_rejected_channel_upgrade() {
        let address = serve_worker_router().await;
        let url = format!("ws://{address}/ws/channels/missing?key=bad&dir=read");
        let error = tokio_tungstenite::connect_async(url).await.unwrap_err();
        let tokio_tungstenite::tungstenite::Error::Http(response) = error else {
            panic!("expected an HTTP rejection, got {error:?}");
        };
        assert_eq!(
            advertised(response.headers()),
            Some(ENGINE_CAPABILITY_TCP_NODELAY)
        );
    }

    /// Upgrades `path` on `address` with `origin` as the `Origin` header, if
    /// any, and returns the response status.
    async fn upgrade_status(address: SocketAddr, path: &str, origin: Option<&str>) -> u16 {
        let mut request = format!("ws://{address}{path}")
            .into_client_request()
            .unwrap();
        if let Some(origin) = origin {
            request
                .headers_mut()
                .insert(axum::http::header::ORIGIN, origin.parse().unwrap());
        }
        match tokio_tungstenite::connect_async(request).await {
            Ok((_socket, response)) => response.status().as_u16(),
            Err(tokio_tungstenite::tungstenite::Error::Http(response)) => {
                response.status().as_u16()
            }
            Err(error) => panic!("upgrade of {path} failed: {error:?}"),
        }
    }

    #[tokio::test]
    async fn listener_without_rbac_refuses_a_browser_origin_on_every_route() {
        let address = serve_worker_router().await;
        for path in ["/", "/otel", "/ws/channels/missing?key=bad&dir=read"] {
            for origin in ["http://127.0.0.1:8000", "https://example.com", "null"] {
                assert_eq!(
                    upgrade_status(address, path, Some(origin)).await,
                    403,
                    "{path} from {origin}"
                );
            }
        }
        assert_eq!(upgrade_status(address, "/", None).await, 101);
        assert_eq!(upgrade_status(address, "/otel", None).await, 101);
    }

    #[tokio::test]
    async fn listed_origins_connect_and_the_refusal_keeps_the_capabilities_header() {
        let config: WorkerManagerConfig =
            serde_json::from_value(json!({ "allowed_origins": ["http://localhost:5173"] }))
                .unwrap();
        let address = serve_worker_router_with(config).await;
        assert_eq!(
            upgrade_status(address, "/", Some("http://localhost:5173")).await,
            101
        );
        assert_eq!(
            upgrade_status(address, "/", Some("http://localhost:5174")).await,
            403
        );

        let mut request = format!("ws://{address}/").into_client_request().unwrap();
        request.headers_mut().insert(
            axum::http::header::ORIGIN,
            HeaderValue::from_static("https://example.com"),
        );
        let tokio_tungstenite::tungstenite::Error::Http(response) =
            tokio_tungstenite::connect_async(request).await.unwrap_err()
        else {
            panic!("expected an HTTP rejection");
        };
        assert_eq!(
            advertised(response.headers()),
            Some(ENGINE_CAPABILITY_TCP_NODELAY)
        );
    }

    #[tokio::test]
    async fn listener_with_rbac_still_admits_browser_workers() {
        let config: WorkerManagerConfig = serde_json::from_value(json!({ "rbac": {} })).unwrap();
        let address = serve_worker_router_with(config).await;
        assert_eq!(
            upgrade_status(address, "/otel", Some("https://app.example.com")).await,
            101
        );
    }

    #[tokio::test]
    async fn accept_worker_connection_sets_tcp_nodelay() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = tokio::net::TcpStream::connect(listener.local_addr().unwrap())
            .await
            .unwrap();
        let (stream, _) = accept_worker_connection(&listener).await.unwrap();
        assert!(stream.nodelay().unwrap());
        drop(client);
    }

    #[test]
    fn worker_config_default_values() {
        let config = WorkerManagerConfig::default();

        assert_eq!(config.port, DEFAULT_PORT);
        assert_eq!(config.host, "0.0.0.0");
        assert!(config.middleware_function_id.is_none());
        assert!(config.rbac.is_none());
        assert_eq!(config.handshake_timeout_ms, DEFAULT_HANDSHAKE_TIMEOUT_MS);
    }

    #[test]
    fn worker_config_deserialize_empty_json_uses_defaults() {
        let config: WorkerManagerConfig = serde_json::from_str("{}").unwrap();

        assert_eq!(config.port, DEFAULT_PORT);
        assert_eq!(config.host, "0.0.0.0");
        assert!(config.middleware_function_id.is_none());
        assert!(config.rbac.is_none());
        assert_eq!(config.handshake_timeout_ms, DEFAULT_HANDSHAKE_TIMEOUT_MS);
        assert_eq!(config.max_message_bytes, MAX_JSON_MESSAGE_BYTES);
    }

    #[tokio::test]
    async fn max_message_bytes_outside_its_range_fails_creation() {
        crate::workers::observability::metrics::ensure_default_meter();
        let create = |bytes: usize| {
            WorkerManager::create(
                Arc::new(Engine::new()),
                Some(json!({ "max_message_bytes": bytes })),
            )
        };
        for bytes in [0, MIN_MAX_MESSAGE_BYTES - 1, MAX_JSON_MESSAGE_BYTES + 1] {
            let Err(err) = create(bytes).await else {
                panic!("{bytes} must fail");
            };
            assert!(err.to_string().contains("max_message_bytes"), "{err}");
        }
        for bytes in [MIN_MAX_MESSAGE_BYTES, MAX_JSON_MESSAGE_BYTES] {
            assert!(create(bytes).await.is_ok(), "{bytes}");
        }
    }

    /// The listener's own limit: a call over it is answered with
    /// `payload_too_large` naming that limit, the connection goes on, and a
    /// listener that sets none takes the same call.
    #[tokio::test]
    async fn a_listeners_max_message_bytes_bounds_what_its_workers_send() {
        use futures_util::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::Message as Ws;

        let limited: WorkerManagerConfig =
            serde_json::from_value(json!({ "max_message_bytes": MIN_MAX_MESSAGE_BYTES })).unwrap();
        for (config, over_is_refused) in [(limited, true), (WorkerManagerConfig::default(), false)]
        {
            let address = serve_worker_router_with(config).await;
            let (mut socket, _) = tokio_tungstenite::connect_async(format!("ws://{address}/"))
                .await
                .unwrap();
            let mut codes = Vec::new();
            for size in [MIN_MAX_MESSAGE_BYTES, 1024] {
                let id = uuid::Uuid::new_v4().to_string();
                let call = json!({
                    "type": "invokefunction", "invocation_id": id, "function_id": "test::absent",
                    "data": { "blob": "x".repeat(size) },
                });
                socket
                    .send(Ws::Text(call.to_string().into()))
                    .await
                    .unwrap();
                let answer = tokio::time::timeout(std::time::Duration::from_secs(10), async {
                    loop {
                        let Ws::Text(text) = socket.next().await.unwrap().unwrap() else {
                            continue;
                        };
                        let answer: Value = serde_json::from_str(&text).unwrap();
                        if answer["invocation_id"] == id.as_str() {
                            break answer;
                        }
                    }
                })
                .await
                .expect("an answer");
                codes.push(answer["error"].clone());
            }
            let too_large = |error: &Value| error["code"] == "payload_too_large";
            assert_eq!(too_large(&codes[0]), over_is_refused, "{}", codes[0]);
            assert!(
                !too_large(&codes[1]),
                "the connection goes on: {}",
                codes[1]
            );
            if over_is_refused {
                let message = codes[0]["message"].as_str().unwrap();
                assert!(
                    message.contains(&MIN_MAX_MESSAGE_BYTES.to_string()),
                    "{message}"
                );
            }
        }
    }

    #[test]
    fn worker_config_rejects_registration_namespace_grace() {
        let result = serde_json::from_str::<WorkerManagerConfig>(
            r#"{"registration_namespace_grace_ms":10000}"#,
        );

        assert!(result.is_err());
    }

    #[test]
    fn receive_message_limit_follows_features_runtime_and_sdk_version() {
        const FRAME: (usize, bool) = (MAX_JSON_FRAME_BYTES, true);
        const BROWSER: (usize, bool) = (MAX_JSON_FRAME_BYTES, false);
        const MESSAGE: (usize, bool) = (MAX_JSON_MESSAGE_BYTES, false);
        const LARGE: &[&str] = &["large-messages.v1"];
        const SDK_0_25: &[&str] = &["observe.v1", "local-dispatch.v1", "large-messages.v1"];
        // What SDK 0.25.0-rc.1 to rc.5 declare.
        const RC: &[&str] = &["observe.v1", "local-dispatch.v1"];
        /// Runtime, version and features sent on registration; the expected limit.
        type Case = (
            Option<&'static str>,
            Option<&'static str>,
            &'static [&'static str],
            (usize, bool),
        );
        let cases: &[Case] = &[
            // Before registration, the connection has no SDK metadata.
            (None, None, &[], FRAME),
            // `large-messages.v1`, whatever version it reports (Rust workers
            // report their own crate version).
            (Some("rust"), Some("0.3.0"), SDK_0_25, MESSAGE),
            (Some("rust"), Some("0.1.1"), LARGE, MESSAGE),
            (Some("python"), Some("0.25.0rc5"), SDK_0_25, MESSAGE),
            (Some("go"), Some("garbage"), SDK_0_25, MESSAGE),
            (Some("unknown"), None, LARGE, MESSAGE),
            // No other feature counts: rc.1 to rc.5 go by their version.
            (Some("rust"), Some("0.3.0"), RC, FRAME),
            (Some("rust"), Some("0.3.0"), &["observe.v1"], FRAME),
            (Some("node"), Some("0.22.7"), &["local-dispatch.v1"], FRAME),
            (Some("rust"), Some("0.3.0"), &["telepathy.v9"], FRAME),
            (Some("rust"), Some("0.3.0"), &["large-messages.v2"], FRAME),
            (Some("rust"), Some("0.3.0"), &["Large-Messages.v1"], FRAME),
            (Some("rust"), Some("0.25.0-rc.5"), RC, MESSAGE),
            (Some("python"), Some("0.25.0rc5"), RC, MESSAGE),
            // A browser receives one frame, whatever it declares.
            (Some("browser"), Some("0.25.0"), SDK_0_25, BROWSER),
            (Some("browser"), None, LARGE, BROWSER),
            (Some("browser"), Some("1.0.0"), &[], BROWSER),
            (Some("browser"), None, &[], BROWSER),
            // Without the feature (SDK 0.24.5 to 0.25.0-rc.5): the SDK version,
            // as semver...
            (Some("rust"), Some("0.24.5"), &[], MESSAGE),
            (Some("node"), Some("0.24.6"), &[], MESSAGE),
            (Some("node"), Some("0.25.0-rc.5"), &[], MESSAGE),
            (Some("go"), Some("1.0.0"), &[], MESSAGE),
            (Some("rust"), Some("0.24.5+build.1"), &[], MESSAGE),
            (Some("rust"), Some("0.24.4"), &[], FRAME),
            (Some("rust"), Some("0.24.5-rc.1"), &[], FRAME),
            (Some("rust"), Some("0.3.0"), &[], FRAME),
            // ...or as PEP 440, which the Python SDK reports.
            (Some("python"), Some("0.25.0rc5"), &[], MESSAGE),
            (Some("python"), Some("0.25.0a3"), &[], MESSAGE),
            (Some("python"), Some("0.25.0.dev1"), &[], MESSAGE),
            (Some("python"), Some("0.25.0RC5"), &[], MESSAGE),
            (Some("python"), Some("0.24.5.post1"), &[], MESSAGE),
            (Some("python"), Some("0.24.5.post1.dev0"), &[], MESSAGE),
            (Some("python"), Some("0.24.5.0"), &[], MESSAGE),
            (Some("python"), Some("0.24.6+local.7"), &[], MESSAGE),
            (Some("python"), Some("v0.25"), &[], MESSAGE),
            (Some("python"), Some("1!0.1"), &[], MESSAGE),
            (Some("python"), Some("0.24.5rc1"), &[], FRAME),
            (Some("python"), Some("0.24.5a1.post2"), &[], FRAME),
            (Some("python"), Some("0.24.5.dev3"), &[], FRAME),
            (Some("python"), Some("0.24.4.post9"), &[], FRAME),
            (Some("python"), Some("0!0.24.4"), &[], FRAME),
            (Some("python"), Some("0.24"), &[], FRAME),
            // Missing, or not a version.
            (Some("node"), None, &[], FRAME),
            (Some("python"), Some("unknown"), &[], FRAME),
            (Some("rust"), Some(""), &[], FRAME),
            (Some("rust"), Some("garbage"), &[], FRAME),
            (Some("rust"), Some("0.25.0 beta"), &[], FRAME),
            (Some("rust"), Some("99999999999999999999.0"), &[], FRAME),
        ];

        for (runtime, version, features, expected) in cases {
            let declared = WorkerFeatures::default();
            declared.set(&features.iter().map(|f| f.to_string()).collect::<Vec<_>>());
            assert_eq!(
                receive_message_limit(*runtime, *version, &declared),
                *expected,
                "runtime={runtime:?}, version={version:?}, features={features:?}"
            );
        }
    }
}
