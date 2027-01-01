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

fn set_effect_set(engine: &Engine, worker: &WorkerConnection, effects: Value) {
    let fx = WorkerFx::parse(&json!({"allowed_effects":[{
        "name":"support-effect-set", "grade":"declared", "effects": effects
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
async fn the_next_frame_after_a_void_announcement_cannot_overtake_its_effect_set() {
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
    enable_fx_delivery(&orders);
    register_fx(
        &engine,
        &orders,
        &mut delivered,
        "orders::create",
        effects(json!([{"kind":"write","name":"orders:Orders"}])),
    )
    .await;

    let registration = serde_json::from_value(json!({
        "type":"invokefunction", "function_id":"engine::workers::register", "action":{"type":"void"},
        "data":{"name":"support", "namespace":ns, "fx":{"allowed_effects":[{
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
async fn a_worker_effect_set_gates_direct_void_and_queue_before_dispatch() {
    ensure_default_meter();
    let engine = Engine::new();
    let ns = "shop";
    let (support, mut replies) = connect(&engine, ns).await;
    let (orders, mut delivered) = connect(&engine, ns).await;
    enable_fx_delivery(&orders);
    set_effect_set(&engine, &support, json!({"read":"all","connects":"all"}));
    let read_id = register_fx(
        &engine,
        &orders,
        &mut delivered,
        "orders::get",
        effects(json!([{"kind":"read","name":"orders:Orders"}])),
    )
    .await;
    register_fx(
        &engine,
        &orders,
        &mut delivered,
        "orders::create",
        effects(json!([{"kind":"write","name":"orders:Orders"}])),
    )
    .await;

    let admissions = Arc::new(AtomicUsize::new(0));
    let counted = admissions.clone();
    let (jobs, mut queued) = mpsc::unbounded_channel();
    engine.register_function_handler_ns(
        ns,
        make_request(crate::engine::ENQUEUE_PROVIDER_FUNCTION_ID),
        Handler::new(move |job: Value| {
            counted.fetch_add(1, Ordering::Relaxed);
            jobs.send(job).unwrap();
            async { FunctionResult::Success(Some(json!({"queued": true}))) }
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
    assert_eq!(details["effect_set_from"], json!({"worker":"support"}));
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
        publication_id: Some(stamp),
        ..
    } = next_protocol_frame(&mut delivered).await
    else {
        panic!("expected restricted read delivery")
    };
    assert_eq!(function_id, "orders::get");
    assert_eq!(stamp, read_id);
    engine
        .router_msg(&support, &route("orders::get", enqueued()))
        .await
        .unwrap();
    assert!(matches!(
        next_protocol_frame(&mut replies).await,
        Message::InvocationResult { error: None, .. }
    ));
    assert_eq!(admissions.load(Ordering::Relaxed), 1);
    let job = queued.try_recv().unwrap();
    assert_eq!(job["function_id"], "orders::get");
    assert_eq!(job["namespace"], ns);
    assert_eq!(job["data"], json!({}));
    assert!(job.get("fx_context").is_none());
    assert!(job.get("publication_id").is_none());

    // The provider stores a job, not a grant to execute the admitted handler.
    // Replace it before consumption; the consumer has no effect set of its own.
    let next_id = register_fx(
        &engine,
        &orders,
        &mut delivered,
        "orders::get",
        effects(json!([])),
    )
    .await;
    assert_ne!(next_id, read_id);
    let (consumer, mut completed) = connect(&engine, ns).await;
    let request = uuid::Uuid::new_v4();
    let dequeue = serde_json::from_value(json!({
        "type":"invokefunction", "invocation_id":request,
        "namespace":job["namespace"], "function_id":job["function_id"], "data":job["data"]
    }))
    .unwrap();
    engine.router_msg(&consumer, &dequeue).await.unwrap();
    let Message::InvokeFunction {
        invocation_id: Some(execution),
        fx_context: None,
        ..
    } = next_protocol_frame(&mut delivered).await
    else {
        panic!("expected dequeued delivery")
    };
    let reply = serde_json::from_value(
        json!({"type":"invocationresult", "function_id":"orders::get",
        "invocation_id":execution, "result":true}),
    )
    .unwrap();
    engine.router_msg(&orders, &reply).await.unwrap();
    assert!(matches!(next_protocol_frame(&mut completed).await,
        Message::InvocationResult { invocation_id, error: None, .. } if invocation_id == request));
}

#[tokio::test]
async fn an_unlimited_helper_cannot_widen_the_callers_effect_set() {
    ensure_default_meter();
    let engine = Engine::new();
    let ns = "shop";
    let (support, mut replies) = connect(&engine, ns).await;
    let (helper, mut helper_inbound) = connect(&engine, ns).await;
    let (orders, mut delivered) = connect(&engine, ns).await;
    enable_fx_delivery(&helper);
    enable_fx_delivery(&orders);
    set_effect_set(&engine, &support, json!({"read":"all","connects":"all"}));
    register_fx(
        &engine,
        &helper,
        &mut helper_inbound,
        "helper::run",
        effects(json!([])),
    )
    .await;
    register_fx(
        &engine,
        &orders,
        &mut delivered,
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
    assert_eq!(details["effect_set_from"], json!({"worker":"support"}));
    assert_eq!(details["path"], json!(["helper::run", "orders::create"]));
    assert!(delivered.try_recv().is_err());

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
    enable_fx_delivery(&sink);
    register(
        &engine,
        &source,
        "orders::get",
        effects(json!([{"kind":"read","name":"orders:Orders"}])),
    )
    .await;
    register_fx(
        &engine,
        &sink,
        &mut sink_inbound,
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
        set_effect_set(&engine, &support, effects);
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

    set_effect_set(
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
    set_effect_set(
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

/// The SDKs send `engine::*` and `configuration::*` to `default`, where the
/// engine hosts them. A declared call to one joins no sum in any namespace, while
/// that namespace holds no function of the same id.
#[tokio::test]
async fn a_declared_call_to_an_engine_hosted_function_passes_in_any_namespace() {
    ensure_default_meter();
    let engine = Engine::new();
    let ns = "shop";
    let host = || {
        engine.register_function_handler_ns(
            DEFAULT_NAMESPACE,
            make_request("configuration::get"),
            Handler::new(|_: Value| async { FunctionResult::Success(Some(json!({"value": 1}))) }),
        )
    };
    host();
    let (support, mut replies) = connect(&engine, ns).await;
    let (watcher, mut delivered) = connect(&engine, ns).await;
    enable_fx_delivery(&watcher);
    set_effect_set(&engine, &support, json!({"read":"all","connects":"all"}));
    register_fx(
        &engine,
        &watcher,
        &mut delivered,
        "config::watch",
        effects(json!([{"kind":"call","function":"configuration::get"}])),
    )
    .await;

    engine
        .router_msg(&support, &call("config::watch", Some(ns), None))
        .await
        .unwrap();
    let Message::InvokeFunction {
        function_id,
        invocation_id: Some(delivery),
        fx_context: Some(reference),
        ..
    } = next_protocol_frame(&mut delivered).await
    else {
        panic!("expected a restricted delivery")
    };
    assert_eq!(function_id, "config::watch");
    // The routed hop to `default` passes too.
    let mut hop = call(
        "configuration::get",
        Some(DEFAULT_NAMESPACE),
        Some(("config::watch", &watcher)),
    );
    let Message::InvokeFunction { fx_context, .. } = &mut hop else {
        unreachable!()
    };
    *fx_context = Some(reference);
    engine.router_msg(&watcher, &hop).await.unwrap();
    assert!(matches!(
        next_protocol_frame(&mut delivered).await,
        Message::InvocationResult { error: None, result: Some(value), .. } if value == json!({"value": 1})
    ));
    let answer = serde_json::from_value(json!({"type":"invocationresult","function_id":"config::watch","invocation_id":delivery,"result":true})).unwrap();
    engine.router_msg(&watcher, &answer).await.unwrap();
    assert!(matches!(
        next_protocol_frame(&mut replies).await,
        Message::InvocationResult { error: None, .. }
    ));

    // A module reload in `default`: while the engine hosts no such function,
    // the call is unknown, and the other namespace has a new graph version.
    let before = engine.fx_graphs.snapshot(ns).unwrap();
    engine
        .functions
        .remove(DEFAULT_NAMESPACE, "configuration::get");
    let during = engine.fx_graphs.snapshot(ns).unwrap();
    assert_ne!(during.version(), before.version());
    assert_eq!(
        view(&engine, ns, "config::watch").unwrap().entry.unknown(),
        [id("configuration::get")]
    );
    engine
        .router_msg(&support, &call("config::watch", Some(ns), None))
        .await
        .unwrap();
    let details = denied(&mut replies, "config::watch").await.details.unwrap();
    assert_eq!(details["graph_version"], during.version());
    assert!(delivered.try_recv().is_err());
    host();
    assert_eq!(
        engine.fx_graphs.snapshot(ns).unwrap().version(),
        before.version()
    );
    engine
        .router_msg(&support, &call("config::watch", Some(ns), None))
        .await
        .unwrap();
    assert!(matches!(
        next_protocol_frame(&mut delivered).await,
        Message::InvokeFunction { function_id, .. } if function_id == "config::watch"
    ));

    // A worker function of the same id in this namespace wins: its write counts.
    let (shadow, _shadow_inbound) = connect(&engine, ns).await;
    register(
        &engine,
        &shadow,
        "configuration::get",
        effects(json!([{"kind":"write","name":"shadow:Config"}])),
    )
    .await;
    engine
        .router_msg(&support, &call("config::watch", Some(ns), None))
        .await
        .unwrap();
    let details = denied(&mut replies, "config::watch").await.details.unwrap();
    assert_eq!(
        details["missing"],
        json!([{"kind":"write","name":"shadow:Config"}])
    );
    // Retained after its worker leaves, it still wins.
    engine.cleanup_worker(&shadow).await;
    assert!(
        view(&engine, ns, "config::watch")
            .unwrap()
            .retained
            .contains(&id("configuration::get"))
    );
    engine
        .router_msg(&support, &call("config::watch", Some(ns), None))
        .await
        .unwrap();
    let details = denied(&mut replies, "config::watch").await.details.unwrap();
    assert_eq!(
        details["missing"],
        json!([{"kind":"write","name":"shadow:Config"}])
    );
}

#[tokio::test]
async fn the_limit_of_a_worker_is_about_others_and_not_about_its_own_functions() {
    ensure_default_meter();
    let engine = Engine::new();
    let ns = crate::protocol::DEFAULT_NAMESPACE;
    let (support, mut replies) = connect(&engine, ns).await;
    let (orders, mut delivered) = connect(&engine, ns).await;
    enable_fx_delivery(&support);
    enable_fx_delivery(&orders);
    set_effect_set(
        &engine,
        &support,
        json!({"read":["orders"],"connects":"all"}),
    );
    register_fx(
        &engine,
        &orders,
        &mut delivered,
        "orders::create",
        effects(json!([{"kind":"write","name":"orders:Orders"}])),
    )
    .await;
    for (id, list) in [
        (
            "support::note",
            json!([{"kind":"write","name":"support:Notes"}]),
        ),
        // It calls one of its own, which calls what the limit refuses.
        (
            "support::buy",
            json!([{"kind":"call","function":"orders::create"}]),
        ),
        (
            "support::shop",
            json!([{"kind":"call","function":"support::buy"}]),
        ),
    ] {
        register_fx(&engine, &support, &mut replies, id, effects(list)).await;
    }

    engine
        .router_msg(&support, &call("support::note", None, None))
        .await
        .unwrap();
    let got = next_protocol_frame(&mut replies).await;
    assert!(
        matches!(&got, Message::InvokeFunction { function_id, .. } if function_id == "support::note"),
        "{got:?}"
    );
    for id in ["support::buy", "support::shop"] {
        engine
            .router_msg(&support, &call(id, None, None))
            .await
            .unwrap();
        let error = denied(&mut replies, id).await;
        assert!(error.message.contains("orders:Orders"), "{}", error.message);
    }

    // To anybody else the notes are those of another worker.
    let fx = WorkerFx::parse(&json!({"allowed_effects":[{
        "name":"reads", "grade":"declared", "effects":{"read":["orders"],"connects":"all"}
    }]}))
    .unwrap();
    let scope = fx.scope(Some("orders"), &orders.id.to_string()).unwrap();
    engine.set_worker_fx(&orders.id, fx, scope);
    engine
        .router_msg(&orders, &call("support::note", None, None))
        .await
        .unwrap();
    denied(&mut delivered, "support::note").await;
}
