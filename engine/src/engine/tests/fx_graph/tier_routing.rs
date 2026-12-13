// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

use super::*;
use crate::{
    engine::Handler,
    fx::WorkerFx,
    protocol::{CallAction, ErrorBody},
};
use std::sync::atomic::{AtomicUsize, Ordering};

fn set_tier(engine: &Engine, worker: &WorkerConnection, effects: Value) {
    let fx = WorkerFx::parse(&json!({"tiers":[{
        "name":"support-tier", "grade":"declared", "effects": effects
    }]}))
    .unwrap();
    let scope = fx.scope(Some("support"), &worker.id.to_string()).unwrap();
    engine.set_worker_fx(&worker.id, fx, scope);
}

async fn denied(rx: &mut mpsc::Receiver<Outbound>, function_id: &str) -> ErrorBody {
    let Message::InvocationResult {
        error: Some(error),
        function_id: target,
        ..
    } = next_protocol_frame(rx).await
    else {
        panic!("expected a refusal for {function_id}")
    };
    assert_eq!(target, function_id);
    assert_eq!(error.code, "FX_DENIED");
    error
}

#[tokio::test]
async fn the_next_frame_after_a_void_announcement_cannot_overtake_its_tier() {
    use crate::workers::{engine_fn::EngineFunctionsWorker, traits::Worker};

    ensure_default_meter();
    let engine = Arc::new(Engine::new());
    EngineFunctionsWorker::create(engine.clone(), None)
        .await
        .unwrap()
        .register_functions(engine.clone());
    let ns = crate::protocol::DEFAULT_NAMESPACE;
    let (support, mut replies) = connect(&engine, ns).await;
    let (orders, mut delivered) = connect(&engine, ns).await;
    orders
        .features
        .set(&[crate::protocol::FEATURE_FX_CONTEXT_V1.into()]);
    register(
        &engine,
        &orders,
        "orders::create",
        effects(json!([{"kind":"write","name":"orders:Orders"}])),
    )
    .await;

    let registration = serde_json::from_value(json!({
        "type":"invokefunction", "function_id":"engine::workers::register", "action":{"type":"void"},
        "data":{"name":"support", "namespace":ns, "fx":{"tiers":[{
            "name":"read-only", "grade":"declared", "effects":{"read":"all","connects":"all"}
        }]}}
    })).unwrap();
    engine.router_msg(&support, &registration).await.unwrap();
    engine
        .router_msg(&support, &call("orders::create", None, None))
        .await
        .unwrap();
    denied(&mut replies, "orders::create").await;
    assert!(delivered.try_recv().is_err());
}

#[tokio::test]
async fn a_worker_tier_gates_direct_void_and_queue_before_dispatch() {
    ensure_default_meter();
    let engine = Engine::new();
    let ns = "shop";
    let (support, mut replies) = connect(&engine, ns).await;
    let (orders, mut delivered) = connect(&engine, ns).await;
    orders
        .features
        .set(&[crate::protocol::FEATURE_FX_CONTEXT_V1.into()]);
    set_tier(&engine, &support, json!({"read":"all","connects":"all"}));
    register(
        &engine,
        &orders,
        "orders::get",
        effects(json!([{"kind":"read","name":"orders:Orders"}])),
    )
    .await;
    register(
        &engine,
        &orders,
        "orders::create",
        effects(json!([{"kind":"write","name":"orders:Orders"}])),
    )
    .await;

    let admissions = Arc::new(AtomicUsize::new(0));
    let counted = admissions.clone();
    engine.register_function_handler_ns(
        ns,
        make_request(crate::engine::ENQUEUE_PROVIDER_FUNCTION_ID),
        Handler::new(move |_| {
            let counted = counted.clone();
            async move {
                counted.fetch_add(1, Ordering::Relaxed);
                FunctionResult::Success(Some(json!({"queued": true})))
            }
        }),
    );

    let route = |function_id, action| {
        let mut message = call(function_id, Some(ns), None);
        if let Message::InvokeFunction { action: field, .. } = &mut message {
            *field = action;
        }
        message
    };
    let write = route("orders::create", None);
    engine.router_msg(&support, &write).await.unwrap();
    let error = denied(&mut replies, "orders::create").await;
    let details = error.details.unwrap();
    assert_eq!(details["tier_from"], json!({"worker":"support"}));
    assert_eq!(details["path"], json!(["orders::create"]));
    assert_eq!(
        details["missing"],
        json!([{"kind":"write","name":"orders:Orders"}])
    );
    assert!(
        details["graph_version"]
            .as_str()
            .unwrap()
            .starts_with("sha256:")
    );

    let enqueued = || {
        Some(CallAction::Enqueue {
            queue: "orders".into(),
        })
    };
    engine
        .router_msg(&support, &route("orders::create", enqueued()))
        .await
        .unwrap();
    denied(&mut replies, "orders::create").await;
    assert_eq!(admissions.load(Ordering::Relaxed), 0);
    engine
        .router_msg(&support, &route("orders::create", Some(CallAction::Void)))
        .await
        .unwrap();
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(30), delivered.recv())
            .await
            .is_err()
    );
    assert!(replies.try_recv().is_err());

    engine
        .router_msg(&support, &route("orders::get", None))
        .await
        .unwrap();
    let Message::InvokeFunction {
        function_id,
        fx_context: Some(_),
        ..
    } = next_protocol_frame(&mut delivered).await
    else {
        panic!("expected restricted read delivery")
    };
    assert_eq!(function_id, "orders::get");
    engine
        .router_msg(&support, &route("orders::get", enqueued()))
        .await
        .unwrap();
    assert!(matches!(
        next_protocol_frame(&mut replies).await,
        Message::InvocationResult { error: None, .. }
    ));
    assert_eq!(admissions.load(Ordering::Relaxed), 1);
}

#[tokio::test]
async fn an_unlimited_helper_cannot_widen_the_callers_tier() {
    ensure_default_meter();
    let engine = Engine::new();
    let ns = "shop";
    let (support, mut replies) = connect(&engine, ns).await;
    let (helper, mut helper_inbound) = connect(&engine, ns).await;
    let (orders, mut orders_inbound) = connect(&engine, ns).await;
    helper
        .features
        .set(&[crate::protocol::FEATURE_FX_CONTEXT_V1.into()]);
    orders
        .features
        .set(&[crate::protocol::FEATURE_FX_CONTEXT_V1.into()]);
    set_tier(&engine, &support, json!({"read":"all","connects":"all"}));
    register(&engine, &helper, "helper::run", effects(json!([]))).await;
    register(
        &engine,
        &orders,
        "orders::create",
        effects(json!([{"kind":"write","name":"orders:Orders"}])),
    )
    .await;

    engine
        .router_msg(&support, &call("helper::run", Some(ns), None))
        .await
        .unwrap();
    let Message::InvokeFunction {
        invocation_id: Some(delivery),
        fx_context: Some(reference),
        ..
    } = next_protocol_frame(&mut helper_inbound).await
    else {
        panic!("expected first delivery")
    };
    let mut child = call("orders::create", Some(ns), Some(("helper::run", &helper)));
    let Message::InvokeFunction { fx_context, .. } = &mut child else {
        unreachable!()
    };
    *fx_context = Some(reference);
    engine.router_msg(&helper, &child).await.unwrap();
    let error = denied(&mut helper_inbound, "orders::create").await;
    let details = error.details.unwrap();
    assert_eq!(details["tier_from"], json!({"worker":"support"}));
    assert_eq!(details["path"], json!(["helper::run", "orders::create"]));
    assert!(orders_inbound.try_recv().is_err());

    let answer = serde_json::from_value(json!({"type":"invocationresult","function_id":"helper::run","invocation_id":delivery,"result":true})).unwrap();
    engine.router_msg(&helper, &answer).await.unwrap();
    assert!(matches!(
        next_protocol_frame(&mut replies).await,
        Message::InvocationResult { error: None, .. }
    ));

    engine
        .router_msg(&support, &call("helper::run", Some(ns), None))
        .await
        .unwrap();
    let error = denied(&mut replies, "helper::run").await;
    assert_eq!(error.details.unwrap()["path"], json!(["helper::run"]));
    assert!(helper_inbound.try_recv().is_err());
}

#[tokio::test]
async fn observe_checks_source_and_target_then_uses_the_creators_current_limit() {
    use crate::observer::events::test_support::request;
    use crate::protocol::ObserverState;

    ensure_default_meter();
    let engine = Arc::new(Engine::new());
    let ns = crate::protocol::DEFAULT_NAMESPACE;
    let (support, mut replies) = connect(&engine, ns).await;
    let (source, mut source_inbound) = connect(&engine, ns).await;
    let (sink, mut sink_inbound) = connect(&engine, ns).await;
    let (caller, mut caller_inbound) = connect(&engine, ns).await;
    engine
        .worker_registry
        .workers
        .get_mut(&source.id)
        .unwrap()
        .name = Some("orders".into());
    sink.features
        .set(&[crate::protocol::FEATURE_FX_CONTEXT_V1.into()]);
    register(
        &engine,
        &source,
        "orders::get",
        effects(json!([{"kind":"read","name":"orders:Orders"}])),
    )
    .await;
    register(
        &engine,
        &sink,
        "audit::append",
        effects(json!([{"kind":"write","name":"audit:Events"}])),
    )
    .await;

    let obs = |id| request(id, "orders::get", "audit::append", None);
    for (label, effects, denied_function) in [
        (
            "denied-source",
            json!({"read":["orders:Orders"],"write":["audit"],"connects":"all"}),
            "orders::get",
        ),
        (
            "denied-target",
            json!({"read":["orders"],"connects":"all"}),
            "audit::append",
        ),
    ] {
        set_tier(&engine, &support, effects);
        engine
            .observers
            .observe(&engine, &support, obs(label))
            .await;
        let Message::ObserveResult {
            state: ObserverState::Error,
            error: Some(error),
            ..
        } = next_protocol_frame(&mut replies).await
        else {
            panic!("expected rejected observer")
        };
        assert_eq!(error.code, "FX_DENIED");
        assert_eq!(error.details.unwrap()["function_id"], denied_function);
        assert!(engine.observers.get(label).is_none());
    }

    set_tier(
        &engine,
        &support,
        json!({"read":["orders"],"write":["audit"],"connects":"all"}),
    );
    engine
        .observers
        .observe(&engine, &support, obs("tracked"))
        .await;
    assert!(matches!(
        next_protocol_frame(&mut replies).await,
        Message::ObserveResult {
            state: ObserverState::Active,
            ..
        }
    ));
    set_tier(
        &engine,
        &support,
        json!({"read":["orders"],"connects":"all"}),
    );

    engine
        .router_msg(&caller, &call("orders::get", None, None))
        .await
        .unwrap();
    let Message::InvokeFunction {
        invocation_id: Some(id),
        ..
    } = next_protocol_frame(&mut source_inbound).await
    else {
        panic!("expected source delivery")
    };
    let answer = serde_json::from_value(json!({"type":"invocationresult","function_id":"orders::get","invocation_id":id,"result":true})).unwrap();
    engine.router_msg(&source, &answer).await.unwrap();
    next_protocol_frame(&mut caller_inbound).await;
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        loop {
            let info = engine.observers.get_info(&engine, None, "tracked").unwrap();
            if info.activation_failures.get("FX_DENIED") == Some(&1) {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("authorization was checked before delivery");
    assert!(sink_inbound.try_recv().is_err());
}
