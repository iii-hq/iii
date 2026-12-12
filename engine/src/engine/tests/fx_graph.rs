// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

use super::*;
use crate::{fx::graph::FunctionView, protocol::Caller};
use iii_fx_policy::{EarnedGrade, FunctionId, Level};
use serde_json::Value;

async fn connect(engine: &Engine, ns: &str) -> (WorkerConnection, mpsc::Receiver<Outbound>) {
    let (tx, rx) = mpsc::channel(32);
    let worker = WorkerConnection::new(tx);
    engine.worker_registry.register_worker(worker.clone());
    engine.begin_namespace_resolution(&worker);
    engine.resolve_connection_namespace(&worker, ns).await;
    (worker, rx)
}

fn effects(list: Value) -> Option<Value> {
    Some(json!({"list":list, "grade":"confirmed"}))
}

fn id(s: &str) -> FunctionId {
    FunctionId::new(s).unwrap()
}

fn view(engine: &Engine, ns: &str, name: &str) -> Option<Arc<FunctionView>> {
    engine.fx_graphs.snapshot(ns)?.function(&id(name)).cloned()
}

async fn register(engine: &Engine, worker: &WorkerConnection, name: &str, evidence: Option<Value>) {
    let mut msg = register_function_msg(name);
    if let Message::RegisterFunction { effects, .. } = &mut msg {
        *effects = evidence;
    }
    engine.router_msg(worker, &msg).await.unwrap();
}

fn call(
    target: &str,
    namespace: Option<&str>,
    caller: Option<(&str, &WorkerConnection)>,
) -> Message {
    Message::InvokeFunction {
        invocation_id: Some(uuid::Uuid::new_v4()),
        function_id: target.into(),
        data: json!({}),
        traceparent: None,
        baggage: None,
        action: None,
        metadata: None,
        namespace: namespace.map(str::to_owned),
        observe_depth: None,
        activation: None,
        caller: caller.map(|(f, claimed)| {
            Box::new(Caller {
                function_id: Some(f.into()),
                worker_id: Some(claimed.id.to_string()),
                invocation_id: Some(uuid::Uuid::new_v4().to_string()),
                ..Default::default()
            })
        }),
    }
}

#[tokio::test]
async fn publication_distinguishes_absence_and_empty_and_applies_a_late_ceiling() {
    ensure_default_meter();
    let engine = Arc::new(Engine::new());
    let (worker, _rx) = connect(&engine, "notes").await;
    for (name, data) in [
        ("notes::empty", effects(json!([]))),
        ("notes::absent", None),
        ("notes::null", effects(Value::Null)),
        ("notes::bad", Some(json!({"bogus": true}))),
    ] {
        register(&engine, &worker, name, data).await;
        let f = view(&engine, "notes", name).unwrap();
        assert!(f.live);
        assert_eq!(f.owner, worker.id.to_string());
        assert!(view(&engine, DEFAULT_NAMESPACE, name).is_none());
        if name == "notes::empty" {
            assert_eq!(f.entry.effective_grade(), EarnedGrade::Confirmed);
            assert!(f.entry.unknown().is_empty());
        } else {
            assert_eq!(f.entry.effective_grade(), EarnedGrade::Unknown);
            assert_eq!(f.entry.unknown(), &[id(name)]);
        }
    }
    let module = crate::workers::engine_fn::EngineFunctionsWorker::new(engine.clone());
    let input = serde_json::from_value(json!({"_caller_worker_id":worker.id, "namespace":"notes",
        "fx":{"ceiling":"declared"}}))
    .unwrap();
    assert!(matches!(
        module.register_worker(input).await,
        FunctionResult::Success(_)
    ));
    register(&engine, &worker, "notes::next", effects(json!([]))).await;
    for name in ["notes::empty", "notes::next"] {
        let f = view(&engine, "notes", name).unwrap();
        assert_eq!(f.hop.effective_grade(), EarnedGrade::Declared);
        assert_eq!(f.entry.effective_grade(), EarnedGrade::Declared);
    }
}

#[tokio::test]
async fn restart_and_stale_unregister_do_not_change_the_replacement() {
    ensure_default_meter();
    let engine = Engine::new();
    let (old, _old_rx) = connect(&engine, DEFAULT_NAMESPACE).await;
    let (new, mut new_rx) = connect(&engine, DEFAULT_NAMESPACE).await;
    let name = "engine::worker-export";
    register(&engine, &old, name, None).await;
    register(&engine, &new, name, effects(json!([]))).await;
    assert!(matches!(
        next_protocol_frame(&mut new_rx).await,
        Message::RegistrationRejected { .. }
    ));
    assert_eq!(
        view(&engine, DEFAULT_NAMESPACE, name).unwrap().owner,
        old.id.to_string()
    );
    engine.abort_namespace_resolution(&old);
    register(&engine, &new, name, effects(json!([]))).await;
    engine.set_worker_fx(
        &old.id,
        crate::fx::WorkerFx {
            ceiling: crate::fx::Grade::Unknown,
        },
    );
    let unregister = Message::UnregisterFunction { id: name.into() };
    engine.router_msg(&old, &unregister).await.unwrap();
    engine.cleanup_worker(&old).await;
    let f = view(&engine, DEFAULT_NAMESPACE, name).unwrap();
    assert!(f.live);
    assert_eq!(f.owner, new.id.to_string());
    assert_eq!(f.entry.effective_grade(), EarnedGrade::Confirmed);
    engine.router_msg(&new, &unregister).await.unwrap();
    assert!(!view(&engine, DEFAULT_NAMESPACE, name).unwrap().live);
}

#[tokio::test]
async fn only_a_worker_publication_counts_even_when_its_handler_is_http() {
    ensure_default_meter();
    let engine = Arc::new(Engine::new());
    let (worker, _rx) = connect(&engine, DEFAULT_NAMESPACE).await;
    let mut msg = register_function_msg("remote::http");
    if let Message::RegisterFunction {
        invocation,
        effects: data,
        ..
    } = &mut msg
    {
        *invocation =
            Some(serde_json::from_value(json!({"url":"http://127.0.0.1:1234/test"})).unwrap());
        *data = effects(json!([{"kind":"read", "name":"remote:Table"}]));
    }
    engine.router_msg(&worker, &msg).await.unwrap(); // module not loaded
    assert!(view(&engine, DEFAULT_NAMESPACE, "remote::http").is_none());
    let module = HttpFunctionsWorker::create(
        engine.clone(),
        Some(
            serde_json::to_value(HttpFunctionsConfig {
                security: SecurityConfig {
                    require_https: false,
                    block_private_ips: false,
                    url_allowlist: vec!["*".into()],
                },
            })
            .unwrap(),
        ),
    )
    .await
    .unwrap();
    module.initialize().await.unwrap();
    engine.router_msg(&worker, &msg).await.unwrap();
    let f = view(&engine, DEFAULT_NAMESPACE, "remote::http").unwrap();
    assert!(f.live);
    assert_eq!(f.owner, worker.id.to_string());
    assert_eq!(f.entry.effects(Level::Read)[0].as_str(), "remote:Table");
    register_hook(&engine, "plain::hosted", Value::Null);
    register(
        &engine,
        &worker,
        "remote::caller",
        effects(json!([{"kind":"call", "function":"plain::hosted"}])),
    )
    .await;
    assert_eq!(
        view(&engine, DEFAULT_NAMESPACE, "remote::caller")
            .unwrap()
            .entry
            .effective_grade(),
        EarnedGrade::Confirmed
    );
    assert!(view(&engine, DEFAULT_NAMESPACE, "plain::hosted").is_none());
    engine.cleanup_worker(&worker).await;
    assert!(
        !view(&engine, DEFAULT_NAMESPACE, "remote::http")
            .unwrap()
            .live
    );
}

#[tokio::test]
async fn learns_only_calls_attributed_to_the_connection_and_the_addressed_namespace() {
    ensure_default_meter();
    let engine = Engine::new();
    let (caller, _rx) = connect(&engine, "orders").await;
    let (local, mut local_rx) = connect(&engine, "orders").await;
    let (foreign, mut foreign_rx) = connect(&engine, DEFAULT_NAMESPACE).await;
    let root = "orders::submit";
    let target = "store::lookup";
    register(&engine, &caller, root, effects(json!([]))).await;
    register(
        &engine,
        &local,
        target,
        effects(json!([{"kind":"write","name":"local:Table"}])),
    )
    .await;
    register(
        &engine,
        &foreign,
        target,
        effects(json!([{"kind":"read","name":"other:Table"}])),
    )
    .await;
    let original = engine.fx_graphs.snapshot("orders").unwrap();
    engine
        .router_msg(&local, &call(target, Some("orders"), Some((root, &caller))))
        .await
        .unwrap();
    engine
        .router_msg(&caller, &call(target, Some("orders"), None))
        .await
        .unwrap();
    engine
        .router_msg(
            &caller,
            &call("missing::arbitrary", Some("orders"), Some((root, &caller))),
        )
        .await
        .unwrap();
    engine
        .router_msg(&caller, &call(target, Some("  "), Some((root, &caller))))
        .await
        .unwrap();
    assert!(Arc::ptr_eq(
        &original,
        &engine.fx_graphs.snapshot("orders").unwrap()
    ));
    // The spoof and the top-level call still route. Drain their actual frames
    // so neither can satisfy the assertion for the genuine nested call below.
    for _ in 0..2 {
        assert!(
            matches!(next_protocol_frame(&mut local_rx).await, Message::InvokeFunction {function_id,..} if function_id == target)
        );
    }
    // Even with a local homonym, no namespace in the request addresses default.
    engine
        .router_msg(&caller, &call(target, None, Some((root, &caller))))
        .await
        .unwrap();
    assert!(
        matches!(next_protocol_frame(&mut foreign_rx).await, Message::InvokeFunction{function_id,..} if function_id==target)
    );
    let f = view(&engine, "orders", root).unwrap();
    assert_eq!(f.entry.effective_grade(), EarnedGrade::Unknown);
    assert!(f.foreign.contains(&(
        crate::fx::graph::Namespace::new(DEFAULT_NAMESPACE).unwrap(),
        id(target)
    )));
    assert!(f.entry.effects(Level::Read).is_empty() && f.entry.effects(Level::Write).is_empty());
    assert!(f.learned.is_empty());
    let same = call(target, Some("orders"), Some((root, &foreign)));
    engine.router_msg(&caller, &same).await.unwrap();
    assert!(
        matches!(next_protocol_frame(&mut local_rx).await, Message::InvokeFunction{function_id,..} if function_id==target)
    );
    let after = engine.fx_graphs.snapshot("orders").unwrap();
    let f = after.function(&id(root)).unwrap();
    assert!(f.learned.contains(&id(target)));
    assert_eq!(f.entry.effective_grade(), EarnedGrade::Unknown);
    assert!(f.foreign.contains(&(
        crate::fx::graph::Namespace::new(DEFAULT_NAMESPACE).unwrap(),
        id(target)
    )));
    assert_eq!(f.entry.effects(Level::Write)[0].as_str(), "local:Table");
    engine.router_msg(&caller, &same).await.unwrap();
    assert!(Arc::ptr_eq(
        &after,
        &engine.fx_graphs.snapshot("orders").unwrap()
    ));
}

#[tokio::test]
async fn learns_an_attempted_hop_without_changing_the_existing_refusal() {
    ensure_default_meter();
    let engine = Engine::new();
    let target = "store::denied";
    let root = "orders::submit";
    let mut session = session_with_hooks(None, None);
    session.forbidden_functions.push(target.into());
    let (tx, mut rx) = mpsc::channel(8);
    let caller = WorkerConnection::with_session(tx, session);
    engine.worker_registry.register_worker(caller.clone());
    let (callee, mut callee_rx) = connect(&engine, DEFAULT_NAMESPACE).await;
    register(&engine, &caller, root, effects(json!([]))).await;
    register(&engine, &callee, target, None).await;
    engine
        .router_msg(&caller, &call(target, None, Some((root, &caller))))
        .await
        .unwrap();
    assert!(
        matches!(next_protocol_frame(&mut rx).await, Message::InvocationResult{error:Some(e),..} if e.code == crate::protocol::FORBIDDEN)
    );
    assert!(callee_rx.try_recv().is_err());
    assert!(
        view(&engine, DEFAULT_NAMESPACE, root)
            .unwrap()
            .learned
            .contains(&id(target))
    );
}

#[tokio::test]
async fn legacy_worker_target_is_routable_but_not_evidence_of_a_pure_chain() {
    ensure_default_meter();
    let engine = Engine::new();
    let (caller, _caller_rx) = connect(&engine, DEFAULT_NAMESPACE).await;
    let (callee, mut target_rx) = connect(&engine, DEFAULT_NAMESPACE).await;
    let root = "orders::submit";
    register(&engine, &caller, root, effects(json!([]))).await;
    register(&engine, &callee, "publish", None).await;
    let msg = call("publish", None, Some((root, &caller)));
    engine.router_msg(&caller, &msg).await.unwrap();
    assert!(
        matches!(next_protocol_frame(&mut target_rx).await, Message::InvokeFunction {function_id, ..} if function_id == "publish")
    );
    let v = view(&engine, DEFAULT_NAMESPACE, root).unwrap();
    assert_eq!(v.entry.effective_grade(), EarnedGrade::Unknown);
    assert_eq!(v.hop.effective_grade(), EarnedGrade::Confirmed);
    let old = engine.fx_graphs.snapshot(DEFAULT_NAMESPACE).unwrap();
    engine.router_msg(&caller, &msg).await.unwrap();
    assert!(Arc::ptr_eq(
        &old,
        &engine.fx_graphs.snapshot(DEFAULT_NAMESPACE).unwrap()
    ));
    register(&engine, &caller, root, effects(json!([]))).await;
    assert_eq!(
        view(&engine, DEFAULT_NAMESPACE, root)
            .unwrap()
            .entry
            .effective_grade(),
        EarnedGrade::Confirmed
    );
}
