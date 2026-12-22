// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! Test helpers: a sealed, suspended, revoked or breached connection without a VM, a
//! socket or Compose. Every helper goes through the real control functions.
//!
//! ```text
//! enable ─► arm ─► connect ─► ready ─► page / suspend / resume / revoke / final_page
//!                                       breach (in memory, any worker)
//! ```

use std::net::SocketAddr;
use std::sync::Arc;

use iii_sandbox_contract::{
    ContentDigest, ControlSecret, SealBoundary, SealControlResponse, SealId, SealRevokeReason,
    SealRun, TokenHash,
};
use serde_json::{Value, json};
use tokio::sync::mpsc;
use uuid::Uuid;

use super::listener::{sealed_config, sealed_session};
use crate::engine::{Engine, Outbound};
use crate::protocol::ErrorBody;
use crate::worker_connections::WorkerConnection;

const SECRET: [u8; 32] = [0x5d; 32];

/// The listener address the helpers record. Nothing accepts on it.
pub(crate) const LISTENER: &str = "127.0.0.1:9";

/// One sealed start of a test.
#[derive(Debug, Clone)]
pub(crate) struct TestSeal {
    pub namespace: String,
    pub worker: String,
    pub seal_id: SealId,
    /// The guest's run token (`III_TOKEN`).
    pub token: String,
    /// The control connection of the last `arm`.
    pub control: Uuid,
    pub run: SealRun,
    pub fx: Option<Value>,
    pub config_name: Option<String>,
    /// The operator's `config_override` references of `arm`.
    pub config_references: Vec<iii_sandbox_contract::ConfigReference>,
    pub config_override: Option<Value>,
    /// The `after` of the next page.
    pub cursor: u64,
    /// The digest character of the package before the start.
    pub package: char,
    /// A worker of `fx::check`: see [`enable_check`].
    pub check: bool,
}

pub(crate) fn secret() -> ControlSecret {
    ControlSecret::from_bytes(SECRET)
}

fn digest(byte: char) -> String {
    format!("sha256:{}", byte.to_string().repeat(64))
}

/// Gives `engine` seal control without the bootstrap: the test secret and [`LISTENER`].
pub(crate) fn enable(engine: &Engine) {
    engine.fx_seal.set_secret(secret());
    engine
        .fx_seal
        .set_listener(LISTENER.parse::<SocketAddr>().unwrap());
}

/// Arms a new start of `worker` in `namespace`, with the operator `fx` (`III_FX`).
pub(crate) fn arm(engine: &Engine, namespace: &str, worker: &str, fx: Option<Value>) -> TestSeal {
    let seal = new_seal(namespace, worker, fx);
    let answer = rearm(engine, &seal).expect("arm");
    assert_eq!(answer.state, iii_sandbox_contract::SealState::Armed);
    seal
}

/// `arm` at the registry, as `arm` does but with no watcher: the test meets the armed
/// deadline itself.
pub(crate) fn arm_unwatched(engine: &Engine, namespace: &str, worker: &str) -> TestSeal {
    let seal = new_seal(namespace, worker, None);
    let arming = super::binding::Arming {
        bond: Arc::new(super::SealBond {
            namespace: seal.namespace.clone(),
            worker: seal.worker.clone(),
            seal_id: seal.seal_id.clone(),
            fx: None,
            config_name: seal.config_name.clone(),
            config_references: seal.config_references.iter().cloned().collect(),
            check: false,
            config_override: None,
        }),
        token_hash: TokenHash::of(&seal.token),
        generation: ContentDigest::try_from(digest('3')).unwrap(),
        package: ContentDigest::try_from(digest('1')).unwrap(),
    };
    let (armed, _) = engine
        .fx_seal
        .arm(arming, Some(seal.control), tokio::time::Instant::now());
    armed.expect("arm");
    seal
}

/// A new start of `worker` in `namespace`, not armed yet: [`rearm`] arms it.
pub(crate) fn new_seal(namespace: &str, worker: &str, fx: Option<Value>) -> TestSeal {
    let id = Uuid::new_v4().simple().to_string();
    TestSeal {
        namespace: namespace.to_owned(),
        worker: worker.to_owned(),
        seal_id: SealId::try_from(id.clone()).unwrap(),
        token: format!("token-{id}"),
        control: Uuid::new_v4(),
        run: SealRun {
            vm_id: format!("{worker}-sandbox"),
            instance: std::num::NonZeroU64::new(1).unwrap(),
            seal_id: SealId::try_from(id).unwrap(),
        },
        fx,
        config_name: Some(format!("{namespace}-{worker}")),
        config_references: Vec::new(),
        config_override: None,
        cursor: 0,
        package: '1',
        check: false,
    }
}

/// [`arm`] with its own package before the start, `sha256:<package x 64>`.
pub(crate) fn arm_with_package(
    engine: &Engine,
    namespace: &str,
    worker: &str,
    package: char,
) -> TestSeal {
    let mut seal = new_seal(namespace, worker, None);
    seal.package = package;
    let answer = rearm(engine, &seal).expect("arm");
    assert_eq!(answer.state, iii_sandbox_contract::SealState::Armed);
    seal
}

/// What Compose sends in `arm` for `seal`.
pub(crate) fn arm_request(seal: &TestSeal) -> Value {
    let mut request = json!({
        "control_token": secret().as_str(),
        "namespace": seal.namespace,
        "worker": seal.worker,
        "seal_id": seal.seal_id,
        "generation": digest('3'),
        "package": digest(seal.package),
        "token_hash": TokenHash::of(&seal.token),
    });
    if let Some(fx) = &seal.fx {
        request["fx"] = fx.clone();
    }
    if let Some(name) = &seal.config_name {
        request["config_name"] = json!(name);
    }
    if !seal.config_references.is_empty() {
        request["config_references"] = json!(seal.config_references);
    }
    if seal.check {
        request["check"] = json!(true);
    }
    if let Some(config_override) = &seal.config_override {
        request["config_override"] = config_override.clone();
    }
    request
}

/// `arm` again with the same start, from the control connection `seal.control`: the
/// re-established control of a run.
pub(crate) fn rearm(engine: &Engine, seal: &TestSeal) -> Result<SealControlResponse, ErrorBody> {
    let mut request = arm_request(seal);
    request["_caller_worker_id"] = json!(seal.control.to_string());
    engine.fx_seal_arm(request)
}

/// The token of the check's own connections, in [`enable_check`].
pub(crate) const CHECK_TOKEN: &str = "the-token-of-the-check";

/// [`enable`], as the engine of an `fx::check`.
pub(crate) fn enable_check(engine: &Engine) {
    enable(engine);
    engine.fx_seal.set_check_token(TokenHash::of(CHECK_TOKEN));
}

/// Arms `worker` as a worker of a check, in `default`, with its name as its entry.
pub(crate) fn arm_check(engine: &Engine, worker: &str) -> TestSeal {
    let mut seal = new_seal("default", worker, None);
    seal.check = true;
    seal.config_name = Some(worker.to_owned());
    rearm(engine, &seal).expect("arm");
    seal
}

/// A guest connection with the run token of `seal`, bound as the sealed listener binds
/// it: sealed session, armed fx, the run's namespace. Registered in `engine`.
pub(crate) async fn connect(
    engine: &Engine,
    seal: &TestSeal,
) -> (WorkerConnection, mpsc::Receiver<Outbound>) {
    let bond = engine
        .fx_seal
        .bond_for(&seal.token, tokio::time::Instant::now())
        .expect("the run accepts its token");
    let session = sealed_session(
        Arc::new(engine.clone()),
        Arc::new(sealed_config(LISTENER.parse().unwrap())),
        "127.0.0.1:50000".parse().unwrap(),
        bond.clone(),
    );
    let (tx, rx) = mpsc::channel(32);
    let mut worker = WorkerConnection::with_session(tx, session);
    assert!(engine.fx_seal_bind(&mut worker, &bond), "the run binds");
    engine.worker_registry.register_worker(worker.clone());
    engine.begin_namespace_resolution(&worker);
    engine
        .resolve_connection_namespace(&worker, &seal.namespace)
        .await;
    (worker, rx)
}

/// `ready` with a `boundary` receipt: the run goes live.
pub(crate) fn ready(
    engine: &Engine,
    seal: &TestSeal,
    boundary: SealBoundary,
) -> SealControlResponse {
    engine
        .fx_seal_ready(json!({
            "control_token": secret().as_str(),
            "namespace": seal.namespace,
            "worker": seal.worker,
            "package": digest('2'),
            "receipt": {"run": seal.run, "boundary": boundary},
        }))
        .expect("ready")
}

/// [`ready`] without the lease watcher: after the lease the views still count the seal, as
/// between the lease end and the watcher's tick.
pub(crate) fn ready_unwatched(engine: &Engine, seal: &TestSeal, boundary: SealBoundary) {
    let request: iii_sandbox_contract::SealReadyRequest = serde_json::from_value(json!({
        "control_token": secret().as_str(),
        "namespace": seal.namespace,
        "worker": seal.worker,
        "package": digest('2'),
        "receipt": {"run": seal.run, "boundary": boundary},
    }))
    .unwrap();
    let now = tokio::time::Instant::now();
    let answer = engine
        .fx_seal
        .with_binding(&seal.namespace, &seal.worker, now, |binding| {
            binding.ready(&request, now)
        });
    engine.settle(answer).expect("ready");
}

/// One continuous page at the cursor, with refused connections to `refused` and `dropped`
/// lost events. `last`: the final page after the end of the run.
pub(crate) fn page(
    engine: &Engine,
    seal: &mut TestSeal,
    refused: &[(&str, u16)],
    dropped: u64,
    last: bool,
) -> Result<SealControlResponse, ErrorBody> {
    let events: Vec<Value> = refused
        .iter()
        .enumerate()
        .map(|(index, (host, port))| {
            json!({
                "sequence": seal.cursor + 1 + index as u64,
                "at_ms": 1_700_000_000_000_u64 + index as u64,
                "host": host,
                "port": port,
            })
        })
        .collect();
    let next = seal.cursor + refused.len() as u64 + dropped;
    let mut request = json!({
        "control_token": secret().as_str(),
        "namespace": seal.namespace,
        "worker": seal.worker,
        "after": seal.cursor,
        "page": {"run": seal.run, "events": events, "next": next, "dropped": dropped},
    });
    if last {
        request["final"] = json!(true);
    }
    let answer = engine.fx_seal_events(request)?;
    seal.cursor = answer.cursor.unwrap_or(next);
    Ok(answer)
}

/// A clean page: the lease of a live run is renewed, a suspended run is live again.
pub(crate) fn renew(engine: &Engine, seal: &mut TestSeal) -> SealControlResponse {
    page(engine, seal, &[], 0, false).expect("a clean page")
}

/// The control connection of `seal` closes: a live run is suspended.
pub(crate) fn suspend(engine: &Engine, seal: &TestSeal) {
    engine.fx_seal_connection_closed(seal.control, None);
}

/// A new control connection re-arms the same start and sends a continuous page: a
/// suspended run is live again.
pub(crate) fn resume(engine: &Engine, seal: &mut TestSeal) -> SealControlResponse {
    seal.control = Uuid::new_v4();
    rearm(engine, seal).expect("re-arm");
    renew(engine, seal)
}

pub(crate) fn revoke(
    engine: &Engine,
    seal: &TestSeal,
    reason: SealRevokeReason,
) -> SealControlResponse {
    engine
        .fx_seal_revoke(json!({
            "control_token": secret().as_str(),
            "namespace": seal.namespace,
            "worker": seal.worker,
            "seal_id": seal.seal_id,
            "reason": reason,
        }))
        .expect("revoke")
}

/// Breaches (`namespace`, `worker`), sealed or not, through the breach intake (in memory
/// without a table path); `false`: the operator clears it.
pub(crate) fn breach(engine: &Engine, namespace: &str, worker: &str, breached: bool) {
    if breached {
        let page = super::breach::PageBreach {
            packages: vec![ContentDigest::try_from(digest('1')).unwrap()],
            events: vec![
                serde_json::from_value(json!({
                    "sequence": 1, "at_ms": 1_700_000_000_000_u64, "host": "203.0.113.9", "port": 443,
                }))
                .unwrap(),
            ],
            dropped: 0,
        };
        engine
            .fx_breach_intake(namespace, worker, &page)
            .expect("in memory");
    } else {
        engine
            .fx_clear_breach(
                namespace.to_owned(),
                worker.to_owned(),
                Some(super::breach::BreachClearer::connection(Uuid::new_v4())),
            )
            .expect("cleared");
    }
}

/// The digest `ready` sends as the package after the start.
pub(crate) fn package_post() -> ContentDigest {
    ContentDigest::try_from(digest('2')).unwrap()
}
