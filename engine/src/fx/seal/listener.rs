// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The private sealed listener. Compose asks for it in the engine bootstrap and
//! grants only this address in a seal, never the main listener: the main
//! listener reaches the operator's functions (`compose::*`, `sandbox::*`).

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::{Request, State};
use axum::http::{HeaderMap, StatusCode, header::AUTHORIZATION};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use iii_sandbox_contract::FX_SEAL_UNBOUND;
use tokio::net::TcpListener;
use tokio::time::Instant;
use uuid::Uuid;

use super::SealBond;
use crate::engine::Engine;
use crate::workers::worker::rbac_config::RbacConfig;
use crate::workers::worker::rbac_session::Session;
use crate::workers::worker::{
    AppState, WorkerManagerConfig, sealed_worker_router, serve_worker_listener,
};

/// The bearer token of `headers`, when there is exactly one.
pub(crate) fn bearer(headers: &HeaderMap) -> Option<&str> {
    let mut values = headers.get_all(AUTHORIZATION).iter();
    let value = values.next()?;
    if values.next().is_some() {
        return None;
    }
    let value = value.to_str().ok()?;
    let (scheme, token) = value.split_once(' ')?;
    (scheme.eq_ignore_ascii_case("bearer") && !token.trim().is_empty()).then(|| token.trim())
}

/// Refuses, before any upgrade, a request whose run token binds no armed or live run.
pub(crate) async fn require_run_token(
    State(engine): State<Arc<Engine>>,
    request: Request,
    next: Next,
) -> Response {
    let bound = bearer(request.headers())
        .is_some_and(|token| engine.fx_seal.bond_for(token, Instant::now()).is_some());
    if !bound {
        engine.record_refused_connection();
        return unbound().into_response();
    }
    next.run(request).await
}

fn unbound() -> (StatusCode, axum::Json<serde_json::Value>) {
    (
        StatusCode::UNAUTHORIZED,
        axum::Json(serde_json::json!({
            "code": FX_SEAL_UNBOUND,
            "message": "this listener accepts only the run token of an armed or live sealed run",
        })),
    )
}

/// The session of a bound connection: no auth function, registration in the bound
/// namespace only, and [`Engine::sealed_allows`] on every function it reaches.
pub(crate) fn sealed_session(
    engine: Arc<Engine>,
    config: Arc<WorkerManagerConfig>,
    peer: SocketAddr,
    bond: Arc<SealBond>,
) -> Session {
    // A seal says who it is, and holds it to its limits itself.
    let standing = crate::identity::Standing::Worker(Arc::new(crate::identity::Identity {
        namespace: bond.namespace.clone(),
        worker: bond.worker.clone(),
        fx: bond.fx.clone(),
        provides: Vec::new(),
        config: bond.config_name.clone(),
    }));
    Session {
        engine,
        config,
        ip_address: peer.ip().to_string(),
        session_id: Uuid::new_v4(),
        namespaces: HashMap::from([(bond.namespace.clone(), vec!["*".to_owned()])]),
        allowed_functions: super::SEALED_ENGINE_FUNCTIONS
            .iter()
            .map(|id| (*id).to_owned())
            .collect(),
        forbidden_functions: Vec::new(),
        allow_function_registration: true,
        context: serde_json::json!({}),
        function_registration_prefix: None,
        fx_seal: Some(bond),
        standing,
    }
}

/// The config of the sealed listener at `address`.
pub(crate) fn sealed_config(address: SocketAddr) -> WorkerManagerConfig {
    WorkerManagerConfig {
        host: address.ip().to_string(),
        port: address.port(),
        // Closed by default: only the grants of the sealed session open a function.
        rbac: Some(RbacConfig {
            auth_function_id: None,
            expose_functions: Vec::new(),
            on_function_registration_function_id: None,
            on_observer_registration_function_id: None,
        }),
        fx_sealed: true,
        // No browser connects here. With `rbac` and no list, every origin would be admitted.
        allowed_origins: Some(Vec::new()),
        ..WorkerManagerConfig::default()
    }
}

/// Another process holds the sealed listener address: a start failure Compose retries on
/// another port.
#[derive(Debug)]
pub struct SealedListenerInUse(pub SocketAddr);

impl std::fmt::Display for SealedListenerInUse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "the sealed listener address {} is already in use",
            self.0
        )
    }
}

impl std::error::Error for SealedListenerInUse {}

/// Binds the sealed listener at `address` (loopback) and serves it until `shutdown_rx`
/// says so. Returns the address it accepts on. Tells Compose on stderr when the step ends,
/// except on [`SealedListenerInUse`], which ends the engine.
pub async fn spawn_sealed_listener(
    engine: Arc<Engine>,
    address: SocketAddr,
    shutdown_rx: tokio::sync::watch::Receiver<bool>,
) -> anyhow::Result<SocketAddr> {
    let bound = bind_sealed_listener(engine, address, shutdown_rx).await;
    let line = iii_compose_base::ENGINE_SEALED_LISTENER_LINE;
    match &bound {
        Ok(_) => eprintln!("{line} accepting"),
        Err(err) if err.is::<SealedListenerInUse>() => {}
        Err(_) => eprintln!("{line} unavailable"),
    }
    bound
}

async fn bind_sealed_listener(
    engine: Arc<Engine>,
    address: SocketAddr,
    mut shutdown_rx: tokio::sync::watch::Receiver<bool>,
) -> anyhow::Result<SocketAddr> {
    anyhow::ensure!(
        address.ip().is_loopback(),
        "the sealed listener must be a loopback address"
    );
    let listener = match TcpListener::bind(address).await {
        Ok(listener) => listener,
        Err(err) if err.kind() == std::io::ErrorKind::AddrInUse => {
            return Err(SealedListenerInUse(address).into());
        }
        Err(err) => {
            return Err(crate::workers::traits::bind_address_error(
                address.to_string(),
                err,
            ));
        }
    };
    let local = listener.local_addr()?;
    let config = Arc::new(sealed_config(local));
    let handshake_timeout = Duration::from_millis(config.handshake_timeout_ms);
    let app = sealed_worker_router(AppState {
        engine: engine.clone(),
        config,
        shutdown_rx: shutdown_rx.clone(),
    });
    engine.fx_seal.set_listener(local);
    tracing::info!(address = %local, "Sealed worker listener accepting");
    iii_compose_base::task::spawn(async move {
        let shutdown = async move {
            while shutdown_rx.changed().await.is_ok() {
                if *shutdown_rx.borrow() {
                    break;
                }
            }
        };
        serve_worker_listener(listener, app, handshake_timeout, shutdown).await;
    });
    Ok(local)
}

#[cfg(test)]
mod tests {
    use axum::http::HeaderValue;

    use super::*;

    /// A port another process holds is a typed failure, so Compose can try another port.
    #[tokio::test]
    async fn a_taken_sealed_port_is_a_typed_failure() {
        let held = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let address = held.local_addr().unwrap();
        crate::workers::observability::metrics::ensure_default_meter();
        let (_tx, rx) = tokio::sync::watch::channel(false);
        let err = spawn_sealed_listener(Arc::new(Engine::new()), address, rx)
            .await
            .unwrap_err();
        let in_use = err.downcast_ref::<SealedListenerInUse>().expect("typed");
        assert_eq!(in_use.0, address);
        drop(held);
    }

    #[test]
    fn bearer_reads_one_token_and_nothing_else() {
        let mut headers = HeaderMap::new();
        assert_eq!(bearer(&headers), None);
        headers.insert(AUTHORIZATION, HeaderValue::from_static("Bearer abc"));
        assert_eq!(bearer(&headers), Some("abc"));
        headers.insert(AUTHORIZATION, HeaderValue::from_static("bearer  abc "));
        assert_eq!(bearer(&headers), Some("abc"));
        headers.insert(AUTHORIZATION, HeaderValue::from_static("Basic abc"));
        assert_eq!(bearer(&headers), None);
        headers.insert(AUTHORIZATION, HeaderValue::from_static("Bearer "));
        assert_eq!(bearer(&headers), None);
        headers.insert(AUTHORIZATION, HeaderValue::from_static("Bearer a"));
        headers.append(AUTHORIZATION, HeaderValue::from_static("Bearer b"));
        assert_eq!(bearer(&headers), None);
    }
}
