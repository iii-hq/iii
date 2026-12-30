// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

mod dispatch_timing;
mod enforced;
mod enqueue_provider;
mod function_policy;
mod fx_check;
mod handover;
mod mixed_tiers;
mod restricted_context;
mod sdk_interop;
mod seal_sync;
mod tier_routing;

use super::*;
use crate::observer::events::test_support::{FX_DELIVERY, publish_fx};
use crate::{fx::graph::FunctionView, protocol::Caller};
use iii_fx_policy::{EarnedGrade, FunctionId, Level};
use serde_json::Value;

mod executor_depth {
    use super::*;
    use uuid::Uuid;

    async fn reply(engine: &Engine, worker: &WorkerConnection, id: Uuid) {
        let msg = serde_json::from_value(json!({"type":"invocationresult", "invocation_id":id, "function_id":"probe::run", "result":true})).unwrap();
        engine.router_msg(worker, &msg).await.unwrap();
    }

    #[tokio::test]
    async fn restricted_depth_outlives_its_caller_but_not_its_handler() {
        ensure_default_meter();
        let engine = Engine::new();
        let (caller, _) = connect(&engine, "ns").await;
        let (host, mut rx) = connect(&engine, "ns").await;
        enable_fx_delivery(&host);
        let publication = register_fx(&engine, &host, &mut rx, "probe::run", None).await;
        let request = Uuid::new_v4();
        let start = |depth| {
            let scope = serde_json::from_value(json!({"origin":{"worker":"source"},"tiers":[{"name":"reader","grade":"declared","effects":{"read":"all","connects":"all"},"unknown":"all"}]})).unwrap();
            let path = crate::fx::context::FxPath::try_from(vec![scope]).unwrap();
            Box::pin(engine.remember_invocation(
                &caller,
                Some(request),
                "probe::run",
                Some("ns"),
                Value::Null,
                None,
                None,
                None,
                None,
                Some(depth),
                Some(path),
            ))
        };
        let mut old = start(7);
        assert!(futures::poll!(&mut old).is_pending());
        let Message::InvokeFunction {
            invocation_id: Some(a),
            fx_context: Some(first),
            publication_id: Some(stamp),
            ..
        } = next_protocol_frame(&mut rx).await
        else {
            panic!("expected first delivery")
        };
        assert_eq!(stamp, publication);
        drop(old);
        assert!(host.fx_bindings.resolve(Some(first), "ns").is_err());
        assert_eq!(host.inflight_depth(), Some(7));
        let mut new = start(3);
        assert!(futures::poll!(&mut new).is_pending());
        let Message::InvokeFunction {
            invocation_id: Some(b),
            fx_context: Some(second),
            publication_id: Some(stamp),
            ..
        } = next_protocol_frame(&mut rx).await
        else {
            panic!("expected replacement delivery")
        };
        assert_eq!(stamp, publication);
        assert_ne!(a, b);
        reply(&engine, &host, a).await;
        assert_eq!(host.inflight_depth(), Some(3));
        assert!(host.fx_bindings.resolve(Some(second), "ns").is_ok());
        engine.cleanup_worker(&caller).await;
        assert!(new.await.unwrap().is_err());
        assert!(host.fx_bindings.resolve(Some(second), "ns").is_err());
        assert_eq!(host.inflight_depth(), Some(3));
        engine.cleanup_worker(&host).await;
        assert_eq!(host.inflight_depth(), None);
        assert!(host.executions.read().await.is_empty());
    }

    #[tokio::test]
    async fn old_executor_reply_preserves_its_new_caller_role() {
        ensure_default_meter();
        let engine = Engine::new();
        let (caller, _) = connect(&engine, "ns").await;
        let (old_host, mut old_rx) = connect(&engine, "ns").await;
        let (new_host, mut new_rx) = connect(&engine, "ns").await;
        let id = Uuid::new_v4();
        register(&engine, &old_host, "probe::run", None).await;
        let mut old = Box::pin(engine.remember_invocation(
            &caller,
            Some(id),
            "probe::run",
            Some("ns"),
            Value::Null,
            None,
            None,
            None,
            None,
            Some(9),
            None,
        ));
        assert!(futures::poll!(&mut old).is_pending());
        assert!(
            matches!(next_protocol_frame(&mut old_rx).await, Message::InvokeFunction { invocation_id: Some(i), .. } if i == id)
        );
        drop(old);
        register(&engine, &new_host, "probe::other", None).await;
        let mut new = Box::pin(engine.remember_invocation(
            &old_host,
            Some(id),
            "probe::other",
            Some("ns"),
            Value::Null,
            None,
            None,
            None,
            None,
            Some(4),
            None,
        ));
        assert!(futures::poll!(&mut new).is_pending());
        assert!(
            matches!(next_protocol_frame(&mut new_rx).await, Message::InvokeFunction { invocation_id: Some(i), .. } if i == id)
        );
        reply(&engine, &old_host, id).await;
        assert!(engine.invocations.is_pending(&id, "probe::other"));
        assert!(old_host.invocations.read().await.contains(&id));
        assert!(old_host.executions.read().await.is_empty());
        assert_eq!(old_host.inflight_depth(), None);
        assert_eq!(new_host.inflight_depth(), Some(4));
        engine.cleanup_worker(&old_host).await;
        assert!(new.await.unwrap().is_err());
        reply(&engine, &new_host, id).await;
        assert_eq!(new_host.inflight_depth(), None);
        assert!(new_host.executions.read().await.is_empty());
    }
}

#[tokio::test]
async fn overlapping_deliveries_keep_distinct_parent_ids() {
    ensure_default_meter();
    let engine = Engine::new();
    let ns = "correlation";
    let (client, mut client_rx) = connect(&engine, ns).await;
    let (host, mut host_rx) = connect(&engine, ns).await;
    let (leaf, mut leaf_rx) = connect(&engine, ns).await;
    leaf.features.set(&["observe.v1".into()]);
    register(&engine, &host, "probe::parent", None).await;
    register(&engine, &leaf, "probe::child", None).await;
    // An observe.v1 host is acknowledged before its first invocation is delivered.
    let ack = next_protocol_frame(&mut leaf_rx).await;
    assert!(
        matches!(&ack, Message::FunctionRegistered { id, namespace, .. } if id == "probe::child" && namespace == ns),
        "unexpected registration frame: {ack:?}"
    );
    let mut scopes = Vec::new();
    for detached in [false, true] {
        let mut msg = call("probe::parent", Some(ns), None);
        let Message::InvokeFunction {
            invocation_id: Some(request),
            action,
            ..
        } = &mut msg
        else {
            unreachable!()
        };
        let request = *request;
        if detached {
            *action = Some(crate::protocol::CallAction::Void);
        }
        engine.router_msg(&client, &msg).await.unwrap();
        let Message::InvokeFunction {
            invocation_id: Some(parent),
            ..
        } = next_protocol_frame(&mut host_rx).await
        else {
            panic!("expected parent delivery")
        };
        assert_eq!(request == parent, !detached);
        assert!(host.invocations.read().await.contains(&parent));
        let mut child = call("probe::child", Some(ns), Some(("probe::parent", &host)));
        let Message::InvokeFunction {
            caller: Some(caller),
            invocation_id: Some(child_id),
            ..
        } = &mut child
        else {
            unreachable!()
        };
        let child_id = *child_id;
        caller.invocation_id = Some(parent.to_string()); // What an SDK in this handler asserts.
        engine.router_msg(&host, &child).await.unwrap();
        let Message::InvokeFunction {
            invocation_id: Some(delivery),
            caller: Some(caller),
            ..
        } = next_protocol_frame(&mut leaf_rx).await
        else {
            panic!("expected child delivery with caller")
        };
        assert_eq!(delivery, child_id);
        assert_ne!(delivery, parent);
        assert_eq!(caller.invocation_id, Some(parent.to_string()));
        assert_eq!(caller.worker_id, Some(host.id.to_string()));
        scopes.push((parent, delivery, detached));
    }
    assert_ne!(scopes[0].0, scopes[1].0);
    for (parent, child, detached) in scopes.into_iter().rev() {
        for (worker, id, name) in [
            (&leaf, child, "probe::child"),
            (&host, parent, "probe::parent"),
        ] {
            let reply = serde_json::from_value(json!({"type":"invocationresult", "invocation_id":id, "function_id":name, "result":id})).unwrap();
            engine.router_msg(worker, &reply).await.unwrap();
            assert!(!engine.invocations.is_pending(&id, name));
            assert!(!worker.invocations.read().await.contains(&id));
            if name == "probe::child" || !detached {
                let rx = if name == "probe::child" {
                    &mut host_rx
                } else {
                    &mut client_rx
                };
                assert!(
                    matches!(next_protocol_frame(rx).await, Message::InvocationResult { invocation_id, result: Some(value), error: None, .. } if invocation_id == id && value == json!(id))
                );
            }
        }
    }
    assert!(matches!(
        client_rx.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));
}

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

fn registration(name: &str, evidence: Option<Value>) -> Message {
    let mut msg = register_function_msg(name);
    if let Message::RegisterFunction { effects, .. } = &mut msg {
        *effects = evidence;
    }
    msg
}

async fn register(engine: &Engine, worker: &WorkerConnection, name: &str, evidence: Option<Value>) {
    engine
        .router_msg(worker, &registration(name, evidence))
        .await
        .unwrap();
}

fn enable_fx_delivery(worker: &WorkerConnection) {
    let features: Vec<_> = FX_DELIVERY.iter().map(|&f| f.to_owned()).collect();
    assert!(worker.features.set(&features));
}

async fn register_fx(
    engine: &Engine,
    worker: &WorkerConnection,
    rx: &mut mpsc::Receiver<Outbound>,
    name: &str,
    evidence: Option<Value>,
) -> uuid::Uuid {
    publish_fx(engine, worker, rx, registration(name, evidence)).await
}

fn call(
    target: &str,
    namespace: Option<&str>,
    caller: Option<(&str, &WorkerConnection)>,
) -> Message {
    Message::InvokeFunction {
        publication_id: None,
        fx_context: None,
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
async fn graph_order_namespace_teardown() {
    use crate::function::FunctionChange;
    ensure_default_meter();
    let engine = Engine::new();
    for (ns, worker_first) in [("worker-last", false), ("host-last", true)] {
        let (worker, _rx) = connect(&engine, ns).await;
        assert!(engine.fx_graphs.snapshot(ns).is_none());
        register(&engine, &worker, "work::run", None).await;
        let handler: Arc<crate::function::HandlerFn> =
            Arc::new(|_, _, _, _| Box::pin(async { FunctionResult::Success(None) }));
        let mark = |change| {
            engine.fx_graphs.on_change(
                change,
                ns,
                "host::run",
                &handler,
                &engine.function_owners,
                &engine.worker_registry,
            )
        };
        mark(FunctionChange::Registered);
        let before = engine.fx_graphs.snapshot(ns).unwrap();
        if worker_first {
            engine.cleanup_worker(&worker).await;
            assert!(
                engine
                    .fx_graphs
                    .snapshot(ns)
                    .unwrap()
                    .is_hosted(&id("host::run"))
            );
            mark(FunctionChange::Unregistered);
        } else {
            mark(FunctionChange::Unregistered);
            assert!(view(&engine, ns, "work::run").unwrap().live);
            engine.cleanup_worker(&worker).await;
        }
        assert!(engine.fx_graphs.snapshot(ns).is_none());
        assert!(before.function(&id("work::run")).unwrap().live);
        assert!(before.is_hosted(&id("host::run")));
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
    engine.worker_registry.unregister_worker(&old.id);
    register(&engine, &new, name, effects(json!([]))).await;
    engine.set_worker_fx(
        &old.id,
        crate::fx::WorkerFx {
            ceiling: Some(crate::fx::Grade::Unknown),
            ..Default::default()
        },
        None,
    );
    let unregister = Message::UnregisterFunction { id: name.into() };
    engine.router_msg(&old, &unregister).await.unwrap();
    let after_unregister = view(&engine, DEFAULT_NAMESPACE, name).unwrap();
    assert!(after_unregister.live);
    assert_eq!(after_unregister.owner, new.id.to_string());
    assert_eq!(
        after_unregister.entry.effective_grade(),
        EarnedGrade::Confirmed
    );
    engine.cleanup_worker(&old).await;
    let f = view(&engine, DEFAULT_NAMESPACE, name).unwrap();
    assert!(f.live);
    assert_eq!(f.owner, new.id.to_string());
    assert_eq!(f.entry.effective_grade(), EarnedGrade::Confirmed);
    engine.router_msg(&new, &unregister).await.unwrap();
    assert!(view(&engine, DEFAULT_NAMESPACE, name).is_none_or(|f| !f.live));
}

async fn install_http(engine: &Arc<Engine>) {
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
}

#[tokio::test]
async fn prepared_http_cannot_outlive_cleanup_or_overwrite_a_newer_publication() {
    ensure_default_meter();
    for cleanup in [false, true] {
        let mut engine = Engine::new();
        let ns = DEFAULT_NAMESPACE;
        let name = "remote::race";
        let (old, _rx) = connect(&engine, ns).await;
        let (new, _rx2) = connect(&engine, ns).await;
        let resume = Arc::new(tokio::sync::Notify::new());
        engine.pause_prepared_http = Some((old.id, resume.clone()));
        let engine = Arc::new(engine);
        install_http(&engine).await;
        let msg: Message = serde_json::from_value(json!({"type":"registerfunction", "id":name, "private":true, "invocation":{"url":"http://127.0.0.1/old"}})).unwrap();
        let mut first = std::pin::pin!(engine.router_msg(&old, &msg));
        assert!(futures_util::poll!(&mut first).is_pending());
        let key = (ns.to_string(), name.to_string());
        let module = engine
            .service_registry
            .get_service::<HttpFunctionsWorker>("http_functions")
            .unwrap();
        if cleanup {
            engine.cleanup_worker(&old).await;
            resume.notify_one();
            first.await.unwrap();
            assert!(!engine.function_owners.contains_key(&key));
            assert!(engine.functions.get(ns, name).is_none());
            assert!(view(&engine, ns, name).is_none());
        } else {
            register(&engine, &new, name, effects(json!([]))).await;
            let handler = engine.functions.get(ns, name).unwrap().handler;
            // A departed successor would allow an ordinary new claim. This old
            // request must still not reclaim its lease after preparation.
            engine.worker_registry.unregister_worker(&new.id);
            resume.notify_one();
            first.await.unwrap();
            assert!(Arc::ptr_eq(
                &handler,
                &engine.functions.get(ns, name).unwrap().handler
            ));
            assert_eq!(
                *engine.function_owners.get(&key).unwrap(),
                (new.id, crate::engine::InvocationKind::Regular)
            );
            let f = view(&engine, ns, name).unwrap();
            assert!(f.live);
            assert_eq!(f.owner, new.id.to_string());
            assert_eq!(f.entry.effective_grade(), EarnedGrade::Confirmed);
        }
        assert!(!module.http_functions().contains_key(&key));
        assert!(!engine.observers.options(ns, name).private);
        assert!(old.get_external_function_ids().await.is_empty());
        assert!(engine.publication_gates.is_empty());
    }
}

#[tokio::test]
async fn hosted_takeover_survives_a_prepared_http_replacement_and_cleanup() {
    use crate::observer::events;
    ensure_default_meter();
    let engine = Arc::new(Engine::new());
    install_http(&engine).await;
    let (worker, _rx) = connect(&engine, DEFAULT_NAMESPACE).await;
    let name = "remote::events";
    let key = (DEFAULT_NAMESPACE.to_owned(), name.to_owned());
    let http = engine
        .service_registry
        .get_service::<HttpFunctionsWorker>("http_functions")
        .unwrap();
    let registration: Message = serde_json::from_value(json!({"type":"registerfunction", "id":name, "invocation":{"url":"http://127.0.0.1/unused"}})).unwrap();
    engine.router_msg(&worker, &registration).await.unwrap();
    assert!(http.http_functions().contains_key(&key));
    assert_eq!(
        view(&engine, DEFAULT_NAMESPACE, name).unwrap().owner,
        worker.id.to_string()
    );

    let resume = Arc::new(tokio::sync::Notify::new());
    let mut writer = (*engine).clone();
    writer.pause_prepared_http = Some((worker.id, resume.clone()));
    let mut replacement = std::pin::pin!(writer.router_msg(&worker, &registration));
    assert!(futures_util::poll!(&mut replacement).is_pending());
    events::register_event_source(&engine, name, "test source", json!({}));
    let hosted = engine
        .functions
        .get(DEFAULT_NAMESPACE, name)
        .unwrap()
        .handler;
    resume.notify_one();
    replacement.await.unwrap();
    engine.cleanup_worker(&worker).await;

    assert!(Arc::ptr_eq(
        &hosted,
        &engine
            .functions
            .get(DEFAULT_NAMESPACE, name)
            .unwrap()
            .handler
    ));
    assert!(engine.observers.options(DEFAULT_NAMESPACE, name).private);
    assert!(
        engine
            .fx_graphs
            .snapshot(DEFAULT_NAMESPACE)
            .unwrap()
            .is_hosted(&id(name))
    );
    assert!(!engine.function_owners.contains_key(&key));
    assert!(!http.http_functions().contains_key(&key));
    assert_eq!(
        engine
            .call(crate::engine::Cause::unknown(), name, json!({}))
            .await
            .unwrap_err()
            .code,
        crate::protocol::FORBIDDEN
    );
}

#[tokio::test]
async fn only_a_worker_publication_counts_even_when_its_handler_is_http() {
    ensure_default_meter();
    let engine = Arc::new(Engine::new());
    let (worker, _rx) = connect(&engine, DEFAULT_NAMESPACE).await;
    let mut msg = register_function_msg("remote::http");
    if let Message::RegisterFunction {
        invocation,
        private,
        effects: data,
        ..
    } = &mut msg
    {
        *private = true;
        *invocation =
            Some(serde_json::from_value(json!({"url":"http://127.0.0.1:1234/test"})).unwrap());
        *data = effects(json!([{"kind":"read", "name":"remote:Table"}]));
    }
    engine.router_msg(&worker, &msg).await.unwrap(); // module not loaded
    assert!(view(&engine, DEFAULT_NAMESPACE, "remote::http").is_none());
    install_http(&engine).await;
    let key = (DEFAULT_NAMESPACE.to_string(), "remote::http".to_string());
    let module = engine
        .service_registry
        .get_service::<HttpFunctionsWorker>("http_functions")
        .unwrap();
    let mut invalid = msg.clone();
    if let Message::RegisterFunction {
        invocation: Some(invocation),
        private,
        ..
    } = &mut invalid
    {
        invocation.url = "invalid URL".into();
        *private = false;
    }
    engine.router_msg(&worker, &invalid).await.unwrap();
    assert!(view(&engine, DEFAULT_NAMESPACE, &key.1).is_none());
    assert!(!engine.function_owners.contains_key(&key));
    assert!(!module.http_functions().contains_key(&key));
    assert!(engine.functions.get(DEFAULT_NAMESPACE, &key.1).is_none());
    assert!(worker.get_external_function_ids().await.is_empty());
    engine.router_msg(&worker, &msg).await.unwrap();
    let f = view(&engine, DEFAULT_NAMESPACE, "remote::http").unwrap();
    assert!(f.live);
    assert_eq!(f.owner, worker.id.to_string());
    assert_eq!(f.entry.effects(Level::Read)[0].as_str(), "remote:Table");
    let handler = engine
        .functions
        .get(DEFAULT_NAMESPACE, &key.1)
        .unwrap()
        .handler;
    engine.router_msg(&worker, &invalid).await.unwrap();
    assert!(Arc::ptr_eq(
        &handler,
        &engine
            .functions
            .get(DEFAULT_NAMESPACE, &key.1)
            .unwrap()
            .handler
    ));
    assert!(engine.observers.options(DEFAULT_NAMESPACE, &key.1).private);
    assert_eq!(
        module.http_functions().get(&key).unwrap().url,
        "http://127.0.0.1:1234/test"
    );
    assert!(worker.has_external_function_id(&key.1).await);
    assert_eq!(
        engine
            .function_owners
            .get(&(DEFAULT_NAMESPACE.into(), "remote::http".into()))
            .map(|owner| owner.0),
        Some(worker.id)
    );
    assert!(Arc::ptr_eq(
        &f,
        &view(&engine, DEFAULT_NAMESPACE, "remote::http").unwrap()
    ));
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
    assert!(view(&engine, DEFAULT_NAMESPACE, "remote::http").is_none_or(|f| !f.live));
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
