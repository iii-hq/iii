// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The Enforced grade: a trusted Confirmed function earns it only while its
//! connection has a live seal, a breach makes its worker's functions unknown, and
//! the boundary of the seal never changes a decision.

use super::*;
use crate::{
    engine::FX_CHECK,
    fx::{
        WorkerFx,
        enforced::{breached_now, ceiling_now},
        seal::{
            listener::{sealed_config, sealed_session},
            testing::{self, TestSeal},
        },
    },
    workers::{
        engine_fn::{EngineFunctionsWorker, FunctionInfoInput, FunctionInfoOutput},
        traits::Worker,
    },
};
use iii_sandbox_contract::{SealBoundary, SealRevokeReason, SealState};
use std::time::Duration;
use uuid::Uuid;

const NS: &str = "shop";

async fn sealing_engine() -> Arc<Engine> {
    ensure_default_meter();
    let engine = Arc::new(Engine::new());
    EngineFunctionsWorker::create(engine.clone(), None)
        .await
        .unwrap()
        .register_functions(engine.clone());
    testing::enable(&engine);
    engine
}

fn arm(engine: &Engine, worker: &str, ceiling: &str) -> TestSeal {
    testing::arm(engine, NS, worker, Some(json!({"ceiling": ceiling})))
}

/// `testing::connect` with a fixed connection id, so that two engines build the
/// same graph version.
async fn connect_as(
    engine: &Arc<Engine>,
    seal: &TestSeal,
    id: Uuid,
) -> (WorkerConnection, mpsc::Receiver<Outbound>) {
    let bond = engine
        .fx_seal
        .bond_for(&seal.token, tokio::time::Instant::now())
        .expect("the run accepts its token");
    let listener = testing::LISTENER.parse().unwrap();
    let session = sealed_session(
        engine.clone(),
        Arc::new(sealed_config(listener)),
        "127.0.0.1:50000".parse().unwrap(),
        bond.clone(),
    );
    let (tx, rx) = mpsc::channel(32);
    let mut worker = WorkerConnection::with_session(tx, session);
    worker.id = id;
    assert!(engine.fx_seal_bind(&mut worker, &bond), "the run binds");
    engine.worker_registry.register_worker(worker.clone());
    engine.begin_namespace_resolution(&worker);
    engine.resolve_connection_namespace(&worker, NS).await;
    (worker, rx)
}

/// An unsealed connection in `NS` that registered with the worker name `name`.
async fn connect_named(
    engine: &Engine,
    name: &str,
) -> (WorkerConnection, mpsc::Receiver<Outbound>) {
    let (worker, rx) = connect(engine, NS).await;
    let registration = serde_json::from_value(json!({
        "type": "invokefunction", "function_id": "engine::workers::register",
        "action": {"type": "void"}, "data": {"name": name, "namespace": NS},
    }))
    .unwrap();
    engine.router_msg(&worker, &registration).await.unwrap();
    // A void call runs on its own task.
    for _ in 0..200 {
        if engine.worker_registry.fx_worker_of(&worker.id).is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(
        engine.worker_registry.fx_worker_of(&worker.id),
        Some((NS.to_owned(), name.to_owned()))
    );
    (worker, rx)
}

fn writes_orders() -> Option<Value> {
    effects(json!([{"kind":"write","name":"orders:Orders"}]))
}

/// The run grade of `name` in the current snapshot.
fn grade(engine: &Engine, name: &str) -> EarnedGrade {
    view(engine, NS, name).expect("in the graph").run_grade()
}

async fn info_grade(engine: &Arc<Engine>, name: &str) -> Value {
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

/// A caller in `NS`, `<grade>::run`, under one effect set that requires `grade` for everything.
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
    let fx = WorkerFx::parse(&json!({"allowed_effects":[{"name":"strict","grade":grade,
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

/// The `engine::fx::check` decision for one call of `target` from `source`.
async fn preview(
    engine: &Engine,
    caller: &WorkerConnection,
    source: &str,
    target: &str,
    replies: &mut mpsc::Receiver<Outbound>,
) -> Value {
    let mut frame = call(FX_CHECK, Some(DEFAULT_NAMESPACE), Some((source, caller)));
    if let Message::InvokeFunction { data, .. } = &mut frame {
        *data = json!({"calls": [{"function_id": target, "namespace": NS}]});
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

/// No word of a refusal names how the seal is made.
fn assert_names_no_boundary(value: &Value) {
    let text = value.to_string().to_lowercase();
    for word in [
        "vm", "jail", "microvm", "kvm", "libkrun", "boundary", "backend",
    ] {
        assert!(
            !text
                .split(|c: char| !c.is_ascii_alphanumeric())
                .any(|w| w == word),
            "{text}"
        );
    }
}

#[tokio::test]
async fn a_trusted_confirmed_function_is_enforced_only_while_its_seal_is_live() {
    let engine = sealing_engine().await;
    let seal = arm(&engine, "orders", "confirmed");
    let (orders, mut delivered) = testing::connect(&engine, &seal).await;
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
    let refused = preview(
        &engine,
        &agent,
        "enforced::run",
        "orders::create",
        &mut replies,
    )
    .await;
    assert_eq!(refused["error"]["details"]["grade_found"], "confirmed");
    assert!(
        refused["error"]["message"]
            .as_str()
            .unwrap()
            .contains("does not run under a live seal"),
        "{refused}"
    );
    assert_names_no_boundary(&refused);

    assert_eq!(
        testing::ready(&engine, &seal, SealBoundary::Vm).state,
        SealState::Live
    );
    assert_eq!(grade(&engine, "orders::create"), EarnedGrade::Enforced);
    assert_eq!(info_grade(&engine, "orders::create").await, "enforced");
    let allowed = preview(
        &engine,
        &agent,
        "enforced::run",
        "orders::create",
        &mut replies,
    )
    .await;
    assert_eq!(allowed["allowed"], true, "{allowed}");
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

    // A lost seal lowers the grade at once.
    assert_eq!(
        testing::revoke(&engine, &seal, SealRevokeReason::Lost).state,
        SealState::Invalid
    );
    assert_eq!(grade(&engine, "orders::create"), EarnedGrade::Confirmed);
    assert_eq!(info_grade(&engine, "orders::create").await, "confirmed");
    let refused = preview(
        &engine,
        &agent,
        "enforced::run",
        "orders::create",
        &mut replies,
    )
    .await;
    assert_eq!(refused["error"]["code"], "FX_DENIED");
}

#[tokio::test]
async fn untrusted_or_declared_functions_are_never_promoted() {
    let engine = sealing_engine().await;
    let vendor_seal = arm(&engine, "vendor", "self-declared");
    let (vendor, _vendor_rx) = testing::connect(&engine, &vendor_seal).await;
    register(&engine, &vendor, "vendor::run", writes_orders()).await;
    testing::ready(&engine, &vendor_seal, SealBoundary::Vm);
    assert_eq!(grade(&engine, "vendor::run"), EarnedGrade::SelfDeclared);
    assert_eq!(info_grade(&engine, "vendor::run").await, "self-declared");

    let notes_seal = arm(&engine, "notes", "confirmed");
    let (notes, _notes_rx) = testing::connect(&engine, &notes_seal).await;
    let declared = Some(
        json!({"list": [], "grade": "declared", "earned_by": { "tool": "test", "method": "compiled", "gaps": [] }}),
    );
    register(&engine, &notes, "notes::run", declared).await;
    register(&engine, &notes, "notes::none", None).await;
    testing::ready(&engine, &notes_seal, SealBoundary::Jail);
    assert_eq!(grade(&engine, "notes::run"), EarnedGrade::Declared);
    assert_eq!(grade(&engine, "notes::none"), EarnedGrade::Unknown);
}

#[tokio::test]
async fn an_unsealed_connection_and_a_new_connection_of_a_live_run() {
    let engine = sealing_engine().await;
    let (plain, _plain_rx) = connect(&engine, NS).await;
    register(&engine, &plain, "plain::run", writes_orders()).await;
    let seal = arm(&engine, "orders", "confirmed");
    testing::ready(&engine, &seal, SealBoundary::Vm);
    assert_eq!(grade(&engine, "plain::run"), EarnedGrade::Confirmed);

    // A connection that binds while the run is live registers Enforced at once.
    let (late, _late_rx) = testing::connect(&engine, &seal).await;
    register(&engine, &late, "orders::late", writes_orders()).await;
    assert_eq!(grade(&engine, "orders::late"), EarnedGrade::Enforced);

    // A stopped run gives no live evidence, whatever its connections do next.
    testing::revoke(&engine, &seal, SealRevokeReason::Stop);
    assert_eq!(grade(&engine, "orders::late"), EarnedGrade::Confirmed);
}

#[tokio::test(start_paused = true)]
async fn a_lapsed_lease_or_a_lost_control_lowers_and_a_continuous_page_restores() {
    let engine = sealing_engine().await;
    let mut seal = arm(&engine, "orders", "confirmed");
    let (orders, _rx) = testing::connect(&engine, &seal).await;
    register(&engine, &orders, "orders::create", writes_orders()).await;
    testing::ready(&engine, &seal, SealBoundary::Jail);
    assert_eq!(grade(&engine, "orders::create"), EarnedGrade::Enforced);

    tokio::time::advance(Duration::from_millis(10_001)).await;
    for _ in 0..8 {
        tokio::task::yield_now().await;
    }
    assert_eq!(
        engine.fx_seal.state(NS, "orders"),
        Some(SealState::Suspended)
    );
    assert_eq!(grade(&engine, "orders::create"), EarnedGrade::Confirmed);

    assert_eq!(testing::renew(&engine, &mut seal).state, SealState::Live);
    assert_eq!(grade(&engine, "orders::create"), EarnedGrade::Enforced);

    testing::suspend(&engine, &seal);
    assert_eq!(grade(&engine, "orders::create"), EarnedGrade::Confirmed);
    assert_eq!(testing::resume(&engine, &mut seal).state, SealState::Live);
    assert_eq!(grade(&engine, "orders::create"), EarnedGrade::Enforced);
}

#[tokio::test]
async fn a_breach_makes_every_function_of_the_worker_unknown_until_cleared() {
    let engine = sealing_engine().await;
    let seal = arm(&engine, "orders", "confirmed");
    let (sealed, _sealed_rx) = testing::connect(&engine, &seal).await;
    register(&engine, &sealed, "orders::create", writes_orders()).await;
    testing::ready(&engine, &seal, SealBoundary::Vm);
    let (host, _host_rx) = connect_named(&engine, "orders").await;
    register(&engine, &host, "orders::list", writes_orders()).await;
    let (agent, mut replies) = caller_requiring(&engine, "declared", Uuid::new_v4()).await;
    assert_eq!(grade(&engine, "orders::create"), EarnedGrade::Enforced);
    assert_eq!(grade(&engine, "orders::list"), EarnedGrade::Confirmed);

    testing::breach(&engine, NS, "orders", true);
    assert_eq!(grade(&engine, "orders::create"), EarnedGrade::Unknown);
    assert_eq!(grade(&engine, "orders::list"), EarnedGrade::Unknown);
    assert_eq!(info_grade(&engine, "orders::create").await, "unknown");
    let refused = preview(
        &engine,
        &agent,
        "declared::run",
        "orders::list",
        &mut replies,
    )
    .await;
    let message = refused["error"]["message"].as_str().unwrap();
    assert!(
        message
            .ends_with("orders::list counts as unknown because its worker has a recorded breach."),
        "{refused}"
    );
    assert_names_no_boundary(&refused);

    // A function the breached worker registers now is unknown at once.
    register(&engine, &host, "orders::count", writes_orders()).await;
    assert_eq!(grade(&engine, "orders::count"), EarnedGrade::Unknown);

    testing::breach(&engine, NS, "orders", false);
    assert_eq!(grade(&engine, "orders::create"), EarnedGrade::Enforced);
    assert_eq!(grade(&engine, "orders::list"), EarnedGrade::Confirmed);
    assert_eq!(grade(&engine, "orders::count"), EarnedGrade::Confirmed);
}

#[tokio::test]
async fn the_graph_reads_the_same_ceiling_and_breach_as_the_engine() {
    let engine = sealing_engine().await;
    let seal = arm(&engine, "orders", "self-declared");
    let (sealed, _sealed_rx) = testing::connect(&engine, &seal).await;
    let (plain, _plain_rx) = connect_named(&engine, "orders").await;
    let (other, _other_rx) = connect_named(&engine, "notes").await;
    let fx = WorkerFx::parse(&json!({"ceiling": "declared"})).unwrap();
    engine.set_worker_fx(&other.id, fx, None);
    let check = |engine: &Engine| {
        for id in [sealed.id, plain.id, other.id, Uuid::new_v4()] {
            assert_eq!(
                ceiling_now(&engine.fx_seal, &engine.worker_registry, &id),
                engine.effective_ceiling(&id)
            );
            assert_eq!(
                breached_now(&engine.fx_seal, &engine.worker_registry, &id),
                engine.fx_breached(&id)
            );
        }
    };
    check(&engine);
    assert_eq!(
        engine.effective_ceiling(&sealed.id),
        EarnedGrade::SelfDeclared
    );
    assert_eq!(engine.effective_ceiling(&other.id), EarnedGrade::Declared);
    testing::breach(&engine, NS, "orders", true);
    check(&engine);
    assert_eq!(engine.effective_ceiling(&plain.id), EarnedGrade::Unknown);
}

/// One engine with one sealed `orders` run on `boundary`, fixed connection ids,
/// and the facts a caller can see.
async fn decisions_on(boundary: SealBoundary) -> (String, Value, Value, Value) {
    let engine = sealing_engine().await;
    let seal = arm(&engine, "orders", "confirmed");
    let (orders, mut delivered) = connect_as(&engine, &seal, Uuid::from_u128(0xe1)).await;
    enable_fx_delivery(&orders);
    register_fx(
        &engine,
        &orders,
        &mut delivered,
        "orders::create",
        writes_orders(),
    )
    .await;
    testing::ready(&engine, &seal, boundary);
    let (enforced, mut replies) =
        caller_requiring(&engine, "enforced", Uuid::from_u128(0xa1)).await;
    let allowed = preview(
        &engine,
        &enforced,
        "enforced::run",
        "orders::create",
        &mut replies,
    )
    .await;
    let (proven, mut replies) = caller_requiring(&engine, "proven", Uuid::from_u128(0xa2)).await;
    let refused = preview(
        &engine,
        &proven,
        "proven::run",
        "orders::create",
        &mut replies,
    )
    .await;
    let version = engine.fx_graphs.snapshot(NS).unwrap().version().to_owned();
    (
        version,
        info_grade(&engine, "orders::create").await,
        allowed,
        refused,
    )
}

#[tokio::test]
async fn the_same_effect_set_and_call_get_the_same_decision_on_vm_and_jail() {
    let vm = decisions_on(SealBoundary::Vm).await;
    let jail = decisions_on(SealBoundary::Jail).await;
    assert_eq!(vm.1, "enforced");
    assert_eq!(vm.2["allowed"], true);
    assert_eq!(vm.3["error"]["details"]["grade_found"], "enforced");
    assert_eq!(vm, jail);
    assert_names_no_boundary(&vm.3);
}

/// The refusal of `front::order`, which calls `orders::create`, for a caller whose
/// effect set requires `declared`.
async fn front_order_refusal(engine: &Arc<Engine>) -> Value {
    let (agent, mut replies) = caller_requiring(engine, "declared", Uuid::new_v4()).await;
    preview(
        engine,
        &agent,
        "declared::run",
        "front::order",
        &mut replies,
    )
    .await
}

async fn register_front(engine: &Engine) -> (WorkerConnection, mpsc::Receiver<Outbound>) {
    let (front, rx) = connect(engine, NS).await;
    register(
        engine,
        &front,
        "front::order",
        effects(json!([{"kind":"call", "function":"orders::create"}])),
    )
    .await;
    (front, rx)
}

const CREATE_BREACHED: &str =
    "orders::create counts as unknown because its worker has a recorded breach.";

#[tokio::test]
async fn a_breached_callee_explains_the_refusal_of_its_caller() {
    let engine = sealing_engine().await;
    let _front = register_front(&engine).await;
    let (orders, _orders_rx) = connect_named(&engine, "orders").await;
    register(&engine, &orders, "orders::create", writes_orders()).await;
    testing::breach(&engine, NS, "orders", true);

    let refused = front_order_refusal(&engine).await;
    let message = refused["error"]["message"].as_str().unwrap();
    assert_eq!(refused["error"]["details"]["grade_found"], "unknown");
    assert!(message.ends_with(CREATE_BREACHED), "{refused}");
    assert_names_no_boundary(&refused);
}

#[tokio::test]
async fn a_retained_breached_callee_explains_the_refusal_of_its_caller() {
    let engine = sealing_engine().await;
    let _front = register_front(&engine).await;
    let mut seal = arm(&engine, "orders", "confirmed");
    let (orders, _orders_rx) = testing::connect(&engine, &seal).await;
    register(&engine, &orders, "orders::create", writes_orders()).await;
    testing::ready(&engine, &seal, SealBoundary::Vm);
    testing::revoke(&engine, &seal, SealRevokeReason::Stop);
    engine.cleanup_worker(&orders).await;
    assert!(!view(&engine, NS, "orders::create").unwrap().live);
    // The final page after the revoke records a breach of the worker that left.
    let page = testing::page(&engine, &mut seal, &[("203.0.113.9", 443)], 0, true);
    assert!(page.unwrap().breached);

    let refused = front_order_refusal(&engine).await;
    let message = refused["error"]["message"].as_str().unwrap();
    assert!(message.ends_with(CREATE_BREACHED), "{refused}");
    assert_names_no_boundary(&refused);
}

/// `engine::workers::register` of `worker` as `name` in `NS`, awaited.
async fn register_worker_as(engine: &Arc<Engine>, worker: &WorkerConnection, name: &str) {
    let module = EngineFunctionsWorker::new(engine.clone());
    let input = serde_json::from_value(json!({
        "_caller_worker_id": worker.id.to_string(), "name": name, "namespace": NS,
    }))
    .unwrap();
    match module.register_worker(input).await {
        FunctionResult::Success(result) => assert!(result.success, "{name} is refused"),
        _ => panic!("{name} is refused"),
    }
}

#[tokio::test]
async fn a_connection_that_takes_a_breached_worker_name_lowers_what_it_registered() {
    let engine = sealing_engine().await;
    testing::breach(&engine, NS, "orders", true);
    testing::breach(&engine, NS, "billing", true);

    // Functions registered before the connection names its worker.
    let (plain, _plain_rx) = connect(&engine, NS).await;
    register(&engine, &plain, "orders::list", writes_orders()).await;
    assert_eq!(grade(&engine, "orders::list"), EarnedGrade::Confirmed);
    register_worker_as(&engine, &plain, "orders").await;
    assert_eq!(grade(&engine, "orders::list"), EarnedGrade::Unknown);
    assert_eq!(info_grade(&engine, "orders::list").await, "unknown");

    // A connection that registers again under a breached name.
    let (renamed, _renamed_rx) = connect(&engine, NS).await;
    register_worker_as(&engine, &renamed, "notes").await;
    register(&engine, &renamed, "notes::save", writes_orders()).await;
    assert_eq!(grade(&engine, "notes::save"), EarnedGrade::Confirmed);
    register_worker_as(&engine, &renamed, "billing").await;
    assert_eq!(grade(&engine, "notes::save"), EarnedGrade::Unknown);
}

#[tokio::test]
async fn info_shows_the_grade_that_the_graph_counts() {
    let engine = sealing_engine().await;
    let seal = arm(&engine, "orders", "confirmed");
    let (orders, _rx) = testing::connect(&engine, &seal).await;
    // No list, and an item the check cannot read: the graph counts both as unknown.
    let no_list = Some(json!({"list": null, "grade": "confirmed"}));
    register(&engine, &orders, "orders::none", no_list).await;
    let unreadable = effects(json!([{"kind":"write","name":"orders"}]));
    register(&engine, &orders, "orders::odd", unreadable).await;
    register(&engine, &orders, "orders::create", writes_orders()).await;
    testing::ready(&engine, &seal, SealBoundary::Vm);
    for name in ["orders::none", "orders::odd"] {
        assert_eq!(grade(&engine, name), EarnedGrade::Unknown, "{name}");
        assert_eq!(info_grade(&engine, name).await, "unknown", "{name}");
    }
    assert_eq!(info_grade(&engine, "orders::create").await, "enforced");
}

#[tokio::test]
async fn an_enforced_effect_set_routes_to_a_sealed_guest_and_is_refused_after_revoke() {
    let engine = sealing_engine().await;
    let seal = arm(&engine, "orders", "confirmed");
    let (orders, mut delivered) = testing::connect(&engine, &seal).await;
    enable_fx_delivery(&orders);
    register_fx(
        &engine,
        &orders,
        &mut delivered,
        "orders::create",
        writes_orders(),
    )
    .await;
    testing::ready(&engine, &seal, SealBoundary::Jail);
    let (agent, mut replies) = caller_requiring(&engine, "enforced", Uuid::new_v4()).await;
    let routed = || call("orders::create", Some(NS), Some(("enforced::run", &agent)));

    engine.router_msg(&agent, &routed()).await.unwrap();
    assert!(matches!(
        next_protocol_frame(&mut delivered).await,
        Message::InvokeFunction { function_id, .. } if function_id == "orders::create"
    ));

    testing::revoke(&engine, &seal, SealRevokeReason::Stop);
    engine.router_msg(&agent, &routed()).await.unwrap();
    let Message::InvocationResult {
        error: Some(error),
        function_id,
        ..
    } = next_protocol_frame(&mut replies).await
    else {
        panic!("expected a refusal after the revoke");
    };
    assert_eq!(function_id, "orders::create");
    assert_eq!(error.code, "FX_DENIED");
    let error = serde_json::to_value(&error).unwrap();
    assert_eq!(error["details"]["grade_found"], "confirmed");
    assert_names_no_boundary(&error);
    while let Ok(frame) = delivered.try_recv() {
        assert!(
            !matches!(frame.into_message(), Some(Message::InvokeFunction { .. })),
            "nothing is delivered after the revoke"
        );
    }
}

#[tokio::test]
async fn observers_under_an_enforced_effect_set_follow_the_seal() {
    use crate::observer::events::test_support::{CAPTURE_ONLY, request, worker_with};
    use crate::observer::events::{ON_WORKERS_CHANGED, register_engine_event_sources};
    use crate::protocol::ObserverState;
    const OBSERVER: &str = "sealed-target";

    let engine = sealing_engine().await;
    register_engine_event_sources(&engine);
    let (creator, mut replies) = worker_with(&engine, CAPTURE_ONLY);
    let fx = WorkerFx::parse(
        &json!({"allowed_effects":[{"name":"strict","grade":"enforced",
        "effects":{"read":"all","write":"all","delete":"all","io":true,"connects":"all"}}]}),
    )
    .unwrap();
    let scope = fx.scope(Some("viewer"), &creator.id.to_string()).unwrap();
    engine.set_worker_fx(&creator.id, fx, scope);
    let mut observe = request(OBSERVER, ON_WORKERS_CHANGED, "orders::create", None);
    observe.target.namespace = Some(NS.to_owned());
    engine.observers.observe(&engine, &creator, observe).await;
    assert!(matches!(
        next_protocol_frame(&mut replies).await,
        Message::ObserveResult {
            state: ObserverState::Pending,
            error: None,
            ..
        }
    ));
    let state = || engine.observers.get(OBSERVER).unwrap().state();

    // Armed: the target is confirmed, below the effect set.
    let seal = arm(&engine, "orders", "confirmed");
    let (orders, mut delivered) = testing::connect(&engine, &seal).await;
    enable_fx_delivery(&orders);
    register_fx(
        &engine,
        &orders,
        &mut delivered,
        "orders::create",
        writes_orders(),
    )
    .await;
    assert_eq!(state(), ObserverState::Pending);
    assert!(matches!(
        next_protocol_frame(&mut replies).await,
        Message::ObserverStateChanged { state: ObserverState::Pending, reason: Some(reason), .. }
            if reason.code == "FX_DENIED"
    ));

    // A live seal raises the target at once, and the observer starts.
    testing::ready(&engine, &seal, SealBoundary::Vm);
    assert_eq!(state(), ObserverState::Active);

    // A lost seal lowers it at once: the next fire is refused, and nothing is delivered.
    testing::revoke(&engine, &seal, SealRevokeReason::Lost);
    engine
        .observers
        .emit(DEFAULT_NAMESPACE, ON_WORKERS_CHANGED, || {
            Some(json!({"event":"worker_connected", "worker_id":"test"}))
        });
    tokio::time::timeout(Duration::from_secs(5), async {
        while engine
            .observers
            .get(OBSERVER)
            .unwrap()
            .failure_snapshot()
            .get("FX_DENIED")
            != Some(&1)
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the fire after the lost seal is refused");
    assert!(delivered.try_recv().is_err(), "nothing is delivered");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_registration_racing_ready_ends_enforced() {
    for round in 0..24 {
        let engine = sealing_engine().await;
        let seal = arm(&engine, "orders", "confirmed");
        let (orders, _rx) = testing::connect(&engine, &seal).await;
        let ready = {
            let (engine, seal) = (engine.clone(), seal.clone());
            tokio::task::spawn_blocking(move || testing::ready(&engine, &seal, SealBoundary::Vm))
        };
        register(&engine, &orders, "orders::create", writes_orders()).await;
        assert_eq!(ready.await.unwrap().state, SealState::Live);
        assert_eq!(
            grade(&engine, "orders::create"),
            EarnedGrade::Enforced,
            "round {round}"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn info_never_shows_enforced_once_the_lease_has_ended() {
    let engine = sealing_engine().await;
    let seal = arm(&engine, "orders", "confirmed");
    let (orders, _rx) = testing::connect(&engine, &seal).await;
    register(&engine, &orders, "orders::create", writes_orders()).await;
    testing::ready_unwatched(&engine, &seal, SealBoundary::Vm);
    assert_eq!(info_grade(&engine, "orders::create").await, "enforced");

    tokio::time::advance(Duration::from_millis(10_001)).await;
    // No watcher ran: the graph still counts the seal.
    assert_eq!(grade(&engine, "orders::create"), EarnedGrade::Enforced);
    assert!(engine.live_seal(&orders.id).is_none());
    assert_eq!(info_grade(&engine, "orders::create").await, "confirmed");
}

#[tokio::test]
async fn info_never_grades_a_handler_by_a_seal_the_graph_does_not_tie_to_it() {
    let engine = sealing_engine().await;
    let seal = arm(&engine, "orders", "confirmed");
    let (orders, _rx) = testing::connect(&engine, &seal).await;
    register(&engine, &orders, "orders::create", writes_orders()).await;
    testing::ready(&engine, &seal, SealBoundary::Vm);
    assert_eq!(info_grade(&engine, "orders::create").await, "enforced");

    // Another handler under the id, as `info` can hold across a replacement: no
    // publication ties it to the live seal of the owner.
    let mut other = engine.functions.get(NS, "orders::create").unwrap();
    other.handler = Arc::new(|_, _, _, _| Box::pin(async { FunctionResult::NoResult }));
    other.encoded_handler = None;
    engine
        .functions
        .register_function_ns(NS, "orders::create".into(), other);
    assert_eq!(engine.function_owner(NS, "orders::create"), Some(orders.id));
    assert!(engine.live_seal(&orders.id).is_some());
    assert_eq!(info_grade(&engine, "orders::create").await, "confirmed");
}

#[tokio::test]
async fn info_shows_no_grade_for_a_handler_whose_id_another_owner_now_runs() {
    let engine = sealing_engine().await;
    let seal = arm(&engine, "orders", "confirmed");
    let (orders, _rx) = testing::connect(&engine, &seal).await;
    register(&engine, &orders, "orders::create", writes_orders()).await;
    // The function as `info` cloned it, before another owner replaced it.
    let stale = engine.functions.get(NS, "orders::create").unwrap();
    let mut other = stale.clone();
    other.handler = Arc::new(|_, _, _, _| Box::pin(async { FunctionResult::NoResult }));
    other.encoded_handler = None;
    engine
        .functions
        .register_function_ns(NS, "orders::create".into(), other);
    engine
        .function_owners
        .get_mut(&(NS.to_string(), "orders::create".to_string()))
        .unwrap()
        .0 = Uuid::new_v4();
    assert_eq!(engine.fx_info_grade(NS, "orders::create", &stale), None);
}

/// A registration holds the key's publication gate from its claim to its handler: `info` never
/// reads the new owner with the old handler in between.
#[tokio::test]
async fn info_reads_the_owner_and_the_handler_of_one_publication() {
    let engine = sealing_engine().await;
    let seal = arm(&engine, "orders", "confirmed");
    let (orders, _rx) = testing::connect(&engine, &seal).await;
    register(&engine, &orders, "orders::create", writes_orders()).await;
    let stale = engine.functions.get(NS, "orders::create").unwrap();
    let key = (NS.to_string(), "orders::create".to_string());

    // Another owner's registration, past its claim and before its handler.
    let request = crate::engine::PublicationRequest::new(&engine.publication_gates, key.clone());
    let mutation = request.gate.mutation.lock().unwrap();
    engine
        .fx_graphs
        .disconnect(NS, "orders::create", &orders.id);
    engine.function_owners.get_mut(&key).unwrap().0 = Uuid::new_v4();
    let (sent, grade) = std::sync::mpsc::channel();
    let reader = {
        let (engine, stale) = (engine.clone(), stale.clone());
        std::thread::spawn(move || {
            sent.send(engine.fx_info_grade(NS, "orders::create", &stale))
                .unwrap()
        })
    };
    // The reader waits on the gate before it reads the owner.
    let since = std::time::Instant::now();
    while request
        .gate
        .waiters
        .load(std::sync::atomic::Ordering::SeqCst)
        == 0
    {
        assert!(
            since.elapsed() < Duration::from_secs(5),
            "info never waited on the publication gate"
        );
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(
        grade.try_recv().is_err(),
        "info read the new owner with the old handler"
    );
    let mut other = stale.clone();
    other.handler = Arc::new(|_, _, _, _| Box::pin(async { FunctionResult::NoResult }));
    other.encoded_handler = None;
    engine
        .functions
        .register_function_ns(NS, "orders::create".into(), other);
    drop(mutation);

    assert_eq!(grade.recv_timeout(Duration::from_secs(5)).unwrap(), None);
    reader.join().unwrap();
}

/// `info` shows no grade for a handler that left the registry.
#[tokio::test]
async fn info_shows_no_grade_for_a_removed_handler() {
    let engine = sealing_engine().await;
    let seal = arm(&engine, "orders", "confirmed");
    let (orders, _rx) = testing::connect(&engine, &seal).await;
    register(&engine, &orders, "orders::create", writes_orders()).await;
    let stale = engine.functions.get(NS, "orders::create").unwrap();
    engine
        .fx_graphs
        .disconnect(NS, "orders::create", &orders.id);
    engine
        .function_owners
        .remove(&(NS.to_string(), "orders::create".to_string()));
    engine.functions.remove(NS, "orders::create");
    assert_eq!(engine.fx_info_grade(NS, "orders::create", &stale), None);
}
