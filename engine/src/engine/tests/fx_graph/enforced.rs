// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The Enforced grade: a trusted Confirmed function earns it only while its
//! connection has a live seal, and the boundary of the seal never changes a
//! decision.

use super::*;
use crate::{
    engine::FX_CHECK,
    fx::WorkerFx,
    workers::{engine_fn::EngineFunctionsWorker, traits::Worker},
};
use iii_sandbox_contract::{ControlSecret, SealState, TokenHash};
use std::time::Duration;
use tokio::time::Instant;
use uuid::Uuid;

const SECRET: [u8; 32] = [7; 32];
const NS: &str = "shop";

async fn sealing_engine() -> Arc<Engine> {
    ensure_default_meter();
    let engine = Arc::new(Engine::new());
    EngineFunctionsWorker::create(engine.clone(), None)
        .await
        .unwrap()
        .register_functions(engine.clone());
    engine.fx_seal.set_secret(ControlSecret::from_bytes(SECRET));
    engine.fx_seal.set_listener("127.0.0.1:9".parse().unwrap());
    engine
}

fn control() -> String {
    ControlSecret::from_bytes(SECRET).as_str().to_owned()
}

fn seal_id(run: u8) -> String {
    format!("00000000000040008000000000000{run:03}")
}

fn token(worker: &str, run: u8) -> String {
    format!("run-token-{worker}-{run}")
}

fn digest(fill: char) -> String {
    format!("sha256:{}", fill.to_string().repeat(64))
}

fn arm(engine: &Engine, worker: &str, run: u8, ceiling: &str) -> SealState {
    engine
        .fx_seal_arm(json!({
            "control_token": control(), "namespace": NS, "worker": worker,
            "seal_id": seal_id(run), "generation": digest('3'), "package": digest('1'),
            "token_hash": TokenHash::of(&token(worker, run)).as_str(),
            "fx": {"ceiling": ceiling},
        }))
        .unwrap()
        .state
}

fn ready(engine: &Engine, worker: &str, run: u8, boundary: &str) -> SealState {
    engine
        .fx_seal_ready(json!({
            "control_token": control(), "namespace": NS, "worker": worker,
            "package": digest('2'),
            "receipt": {"run": {"vm_id": format!("{worker}-sandbox"), "instance": 1,
                "seal_id": seal_id(run)}, "boundary": boundary},
        }))
        .unwrap()
        .state
}

fn revoke(engine: &Engine, worker: &str, run: u8, reason: &str) -> SealState {
    engine
        .fx_seal_revoke(json!({
            "control_token": control(), "namespace": NS, "worker": worker,
            "seal_id": seal_id(run), "reason": reason,
        }))
        .unwrap()
        .state
}

/// A guest connection bound by its run token, as the sealed listener binds it.
async fn connect_sealed(
    engine: &Engine,
    worker: &str,
    run: u8,
    id: Uuid,
) -> (WorkerConnection, mpsc::Receiver<Outbound>) {
    let (tx, rx) = mpsc::channel(32);
    let mut connection = WorkerConnection::new(tx);
    connection.id = id;
    let bond = engine
        .fx_seal
        .bond_for(&token(worker, run), Instant::now())
        .expect("the run is armed or live");
    connection.fx_seal = Some(bond.clone());
    engine
        .worker_registry
        .install_sealed_fx(&mut connection)
        .unwrap();
    assert!(engine.fx_seal.attach(&bond, connection.id, Instant::now()));
    engine.worker_registry.register_worker(connection.clone());
    engine.begin_namespace_resolution(&connection);
    engine.resolve_connection_namespace(&connection, NS).await;
    (connection, rx)
}

fn writes_orders() -> Option<Value> {
    effects(json!([{"kind":"write","name":"orders:Orders"}]))
}

/// The run grade of `name` in the current snapshot.
fn grade(engine: &Engine, name: &str) -> EarnedGrade {
    view(engine, NS, name).expect("in the graph").run_grade()
}

async fn info_grade(engine: &Arc<Engine>, name: &str) -> Value {
    use crate::workers::engine_fn::{FunctionInfoInput, FunctionInfoOutput};
    let module = EngineFunctionsWorker::new(engine.clone());
    let input = FunctionInfoInput {
        function_id: Some(name.to_owned()),
        function_ids: None,
        namespace: Some(NS.to_owned()),
    };
    match module.functions_info(input, None).await {
        FunctionResult::Success(FunctionInfoOutput::Single(detail)) => {
            serde_json::to_value(*detail).unwrap()["grade"].clone()
        }
        _ => panic!("no info for {name}"),
    }
}

/// A caller in `NS`, `<grade>::run`, under one tier that requires `grade` for everything.
async fn caller_requiring(
    engine: &Engine,
    grade: &str,
    id: Uuid,
) -> (WorkerConnection, mpsc::Receiver<Outbound>) {
    let (tx, rx) = mpsc::channel(32);
    let mut caller = WorkerConnection::new(tx);
    caller.id = id;
    engine.worker_registry.register_worker(caller.clone());
    engine.begin_namespace_resolution(&caller);
    engine.resolve_connection_namespace(&caller, NS).await;
    let fx = WorkerFx::parse(&json!({"tiers":[{"name":"strict","grade":grade,
        "effects":{"read":"all","write":"all","delete":"all","io":true,"connects":"all"}}]}))
    .unwrap();
    let scope = fx.scope(Some("agent"), &caller.id.to_string()).unwrap();
    engine.set_worker_fx(&caller.id, fx, scope);
    register(
        engine,
        &caller,
        &format!("{grade}::run"),
        effects(json!([])),
    )
    .await;
    (caller, rx)
}

/// The `engine::fx::check` decision for one call of `orders::create` from `source`.
async fn preview(
    engine: &Engine,
    caller: &WorkerConnection,
    source: &str,
    replies: &mut mpsc::Receiver<Outbound>,
) -> Value {
    let mut frame = call(FX_CHECK, Some(DEFAULT_NAMESPACE), Some((source, caller)));
    if let Message::InvokeFunction { data, .. } = &mut frame {
        *data = json!({"calls": [{"function_id": "orders::create", "namespace": NS}]});
    }
    engine.router_msg(caller, &frame).await.unwrap();
    match next_protocol_frame(replies).await {
        Message::InvocationResult {
            result: Some(value),
            error: None,
            ..
        } => value["decisions"][0].clone(),
        other => panic!("expected a preview, got {other:?}"),
    }
}

#[tokio::test]
async fn a_trusted_confirmed_function_is_enforced_only_while_its_seal_is_live() {
    let engine = sealing_engine().await;
    assert_eq!(arm(&engine, "orders", 1, "confirmed"), SealState::Armed);
    let (orders, mut delivered) = connect_sealed(&engine, "orders", 1, Uuid::new_v4()).await;
    enable_fx_delivery(&orders);
    register_fx(
        &engine,
        &orders,
        &mut delivered,
        "orders::create",
        writes_orders(),
    )
    .await;
    let (agent, mut replies) = caller_requiring(&engine, "enforced", Uuid::new_v4()).await;

    // Armed: bound, but no live evidence yet.
    assert_eq!(grade(&engine, "orders::create"), EarnedGrade::Confirmed);
    assert_eq!(info_grade(&engine, "orders::create").await, "confirmed");
    let refused = preview(&engine, &agent, "enforced::run", &mut replies).await;
    assert_eq!(refused["error"]["details"]["grade_found"], "confirmed");
    assert!(
        refused["error"]["message"]
            .as_str()
            .unwrap()
            .contains("does not run under a live seal"),
        "{refused}"
    );

    assert_eq!(ready(&engine, "orders", 1, "vm"), SealState::Live);
    assert_eq!(grade(&engine, "orders::create"), EarnedGrade::Enforced);
    assert_eq!(info_grade(&engine, "orders::create").await, "enforced");
    assert_eq!(
        preview(&engine, &agent, "enforced::run", &mut replies).await["allowed"],
        true
    );
    engine
        .router_msg(
            &agent,
            &call("orders::create", Some(NS), Some(("enforced::run", &agent))),
        )
        .await
        .unwrap();
    assert!(matches!(
        next_protocol_frame(&mut delivered).await,
        Message::InvokeFunction { function_id, .. } if function_id == "orders::create"
    ));

    // A lost seal lowers the grade at once, before any other change.
    assert_eq!(revoke(&engine, "orders", 1, "lost"), SealState::Invalid);
    assert_eq!(grade(&engine, "orders::create"), EarnedGrade::Confirmed);
    assert_eq!(info_grade(&engine, "orders::create").await, "confirmed");
    assert_eq!(
        preview(&engine, &agent, "enforced::run", &mut replies).await["error"]["code"],
        "FX_DENIED"
    );
}

#[tokio::test]
async fn untrusted_or_declared_functions_are_never_promoted() {
    let engine = sealing_engine().await;
    arm(&engine, "vendor", 1, "self-declared");
    let (vendor, _vendor_rx) = connect_sealed(&engine, "vendor", 1, Uuid::new_v4()).await;
    register(&engine, &vendor, "vendor::run", writes_orders()).await;
    ready(&engine, "vendor", 1, "vm");
    assert_eq!(grade(&engine, "vendor::run"), EarnedGrade::SelfDeclared);
    assert_eq!(info_grade(&engine, "vendor::run").await, "self-declared");

    arm(&engine, "notes", 2, "confirmed");
    let (notes, _notes_rx) = connect_sealed(&engine, "notes", 2, Uuid::new_v4()).await;
    let declared = Some(json!({"list": [], "grade": "declared"}));
    register(&engine, &notes, "notes::run", declared).await;
    register(&engine, &notes, "notes::none", None).await;
    ready(&engine, "notes", 2, "jail");
    assert_eq!(grade(&engine, "notes::run"), EarnedGrade::Declared);
    assert_eq!(grade(&engine, "notes::none"), EarnedGrade::Unknown);
}

#[tokio::test]
async fn an_unsealed_connection_and_a_new_connection_of_a_live_run() {
    let engine = sealing_engine().await;
    let (plain, _plain_rx) = connect(&engine, NS).await;
    register(&engine, &plain, "plain::run", writes_orders()).await;
    arm(&engine, "orders", 1, "confirmed");
    ready(&engine, "orders", 1, "vm");
    assert_eq!(grade(&engine, "plain::run"), EarnedGrade::Confirmed);

    // A connection that binds while the run is live registers Enforced at once.
    let (late, _late_rx) = connect_sealed(&engine, "orders", 1, Uuid::new_v4()).await;
    register(&engine, &late, "orders::late", writes_orders()).await;
    assert_eq!(grade(&engine, "orders::late"), EarnedGrade::Enforced);

    // A stopped run gives no live evidence, whatever its connections do next.
    revoke(&engine, "orders", 1, "stop");
    assert_eq!(grade(&engine, "orders::late"), EarnedGrade::Confirmed);
}

#[tokio::test(start_paused = true)]
async fn a_lapsed_lease_lowers_and_a_continuous_page_restores() {
    let engine = sealing_engine().await;
    arm(&engine, "orders", 1, "confirmed");
    let (orders, _rx) = connect_sealed(&engine, "orders", 1, Uuid::new_v4()).await;
    register(&engine, &orders, "orders::create", writes_orders()).await;
    ready(&engine, "orders", 1, "jail");
    assert_eq!(grade(&engine, "orders::create"), EarnedGrade::Enforced);

    tokio::time::advance(Duration::from_millis(
        iii_sandbox_contract::SEAL_LEASE_MS + 50,
    ))
    .await;
    for _ in 0..8 {
        tokio::task::yield_now().await;
    }
    assert_eq!(
        engine.fx_seal.state(NS, "orders"),
        Some(SealState::Suspended)
    );
    assert_eq!(grade(&engine, "orders::create"), EarnedGrade::Confirmed);

    let page = json!({"run": {"vm_id": "orders-sandbox", "instance": 1, "seal_id": seal_id(1)},
        "events": [], "next": 0, "dropped": 0});
    let resumed = engine
        .fx_seal_events(json!({"control_token": control(), "namespace": NS,
            "worker": "orders", "after": 0, "page": page}))
        .unwrap();
    assert_eq!(resumed.state, SealState::Live);
    assert_eq!(grade(&engine, "orders::create"), EarnedGrade::Enforced);
}

/// One engine with one sealed `orders` run on `boundary`, fixed connection ids,
/// and the facts a caller can see.
async fn decisions_on(boundary: &str) -> (String, Value, Value, Value) {
    let engine = sealing_engine().await;
    arm(&engine, "orders", 1, "confirmed");
    let id = Uuid::from_u128(0x0e1);
    let (orders, mut delivered) = connect_sealed(&engine, "orders", 1, id).await;
    enable_fx_delivery(&orders);
    register_fx(
        &engine,
        &orders,
        &mut delivered,
        "orders::create",
        writes_orders(),
    )
    .await;
    ready(&engine, "orders", 1, boundary);
    let (enforced, mut replies) =
        caller_requiring(&engine, "enforced", Uuid::from_u128(0xa1)).await;
    let allowed = preview(&engine, &enforced, "enforced::run", &mut replies).await;
    let (proven, mut replies) = caller_requiring(&engine, "proven", Uuid::from_u128(0xa2)).await;
    let refused = preview(&engine, &proven, "proven::run", &mut replies).await;
    let version = engine.fx_graphs.snapshot(NS).unwrap().version().to_owned();
    (
        version,
        info_grade(&engine, "orders::create").await,
        allowed,
        refused,
    )
}

#[tokio::test]
async fn the_same_tier_and_call_get_the_same_decision_on_vm_and_jail() {
    let vm = decisions_on("vm").await;
    let jail = decisions_on("jail").await;
    assert_eq!(vm.1, "enforced");
    assert_eq!(vm.2["allowed"], true);
    assert_eq!(vm.3["error"]["details"]["grade_found"], "enforced");
    assert_eq!(vm, jail);
    let text = serde_json::to_string(&vm.3).unwrap().to_lowercase();
    for word in ["\"vm\"", "jail", "microvm", "boundary", "backend"] {
        assert!(!text.contains(word), "{text}");
    }
}
