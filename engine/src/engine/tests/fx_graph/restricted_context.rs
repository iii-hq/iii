// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

use super::*;
use crate::fx::context::{FxContext, FxPath};
use crate::protocol::FEATURE_FX_CONTEXT_V1;
use uuid::Uuid;

fn path(name: &str) -> FxPath {
    let scope = serde_json::from_value(json!({"origin":{"worker":name},"allowed_effects":[{"name":"reader","grade":"declared","effects":{"read":"all","connects":"all"},"unknown":"all"}]})).unwrap();
    FxPath::try_from(vec![scope]).unwrap()
}

async fn frame(rx: &mut mpsc::Receiver<Outbound>, publication: Uuid) -> (Uuid, FxContext) {
    match next_protocol_frame(rx).await {
        Message::InvokeFunction {
            invocation_id: Some(id),
            fx_context: Some(reference),
            publication_id: Some(stamp),
            ..
        } if stamp == publication => (id, reference),
        _ => panic!("expected a restricted delivery"),
    }
}

async fn answer(engine: &Engine, worker: &WorkerConnection, id: Uuid, name: &str) {
    let reply = serde_json::from_value(
        json!({"type":"invocationresult","invocation_id":id,"function_id":name,"result":true}),
    )
    .unwrap();
    engine.router_msg(worker, &reply).await.unwrap();
}

#[tokio::test]
async fn restricted_deliveries_follow_the_live_executor_not_the_request_id() {
    ensure_default_meter();
    let engine = Engine::new();
    let ns = "shop";
    let (client, _) = connect(&engine, ns).await;
    let (host, mut at_host) = connect(&engine, ns).await;
    let (leaf, mut at_leaf) = connect(&engine, "stock").await;
    enable_fx_delivery(&host);
    enable_fx_delivery(&leaf);
    let host_id = register_fx(&engine, &host, &mut at_host, "shop::get", None).await;
    let leaf_id = register_fx(&engine, &leaf, &mut at_leaf, "stock::get", None).await;
    let request = Uuid::new_v4();
    let mut roots = Vec::new();
    // Direct internal entry supplies the computed restriction. From this
    // point on, use the real dispatch machinery and normal returned worker frames.
    for label in ["alpha", "beta"] {
        let root = engine.remember_invocation(
            &client,
            Some(request),
            "shop::get",
            Some(ns),
            json!({}),
            None,
            None,
            None,
            None,
            None,
            Some(path(label)),
        );
        let mut root = Box::pin(root);
        assert!(futures::poll!(&mut root).is_pending());
        let (id, reference) = frame(&mut at_host, host_id).await;
        assert_ne!(id, request);
        roots.push((root, id, reference, label));
    }
    assert_ne!(roots[0].1, roots[1].1);
    assert_ne!(roots[0].2, roots[1].2);
    for (root, id, reference, label) in roots.into_iter().rev() {
        answer(&engine, &client, id, "shop::get").await;
        assert!(client.invocations.read().await.contains(&id));
        assert!(engine.invocations.is_pending(&id, "shop::get"));
        assert_eq!(
            host.fx_bindings.resolve(reference.reference(), ns).unwrap(),
            Some(path(label).entered("shop::get", true))
        );
        let mut child = call("stock::get", Some("stock"), None);
        let Message::InvokeFunction {
            fx_context, action, ..
        } = &mut child
        else {
            unreachable!()
        };
        *fx_context = Some(reference.clone());
        // Void is fire-and-forget only for the sender, not the engine/executor pair.
        *action = Some(crate::protocol::CallAction::Void);
        engine.router_msg(&host, &child).await.unwrap();
        let (child_id, child_ref) = frame(&mut at_leaf, leaf_id).await;
        assert_ne!(reference, child_ref);
        assert_eq!(
            leaf.fx_bindings
                .resolve(child_ref.reference(), "stock")
                .unwrap(),
            Some(
                path(label)
                    .entered("shop::get", true)
                    .entered("stock::get", true)
            )
        );
        assert!(host.fx_bindings.resolve(child_ref.reference(), ns).is_err());
        answer(&engine, &leaf, child_id, "stock::get").await;
        assert!(
            leaf.fx_bindings
                .resolve(child_ref.reference(), "stock")
                .is_err()
        );
        assert!(at_host.try_recv().is_err());
        answer(&engine, &host, id, "shop::get").await;
        assert!(host.fx_bindings.resolve(reference.reference(), ns).is_err());
        assert_eq!(root.await.unwrap().unwrap(), Some(json!(true)));
    }
}

#[tokio::test]
async fn internal_forwarder_preserves_the_restricted_path() {
    ensure_default_meter();
    let engine = Engine::new();
    let (caller, _) = connect(&engine, "shop").await;
    let (leaf, mut rx) = connect(&engine, "stock").await;
    enable_fx_delivery(&leaf);
    let publication = register_fx(&engine, &leaf, &mut rx, "stock::get", None).await;
    let forwarder = engine.clone();
    engine.register_function_handler_ns(
        "shop",
        make_request("shop::forward"),
        crate::engine::Handler::new(move |_| {
            let engine = forwarder.clone();
            async move {
                let result = engine
                    .call_value_with_metadata_ns(
                        crate::engine::Cause::unknown(),
                        "stock",
                        "stock::get",
                        Value::Null,
                        None,
                    )
                    .await
                    .expect("forwarded call");
                FunctionResult::Success(result)
            }
        }),
    );
    let mut root = Box::pin(engine.remember_invocation(
        &caller,
        None,
        "shop::forward",
        Some("shop"),
        Value::Null,
        None,
        None,
        None,
        None,
        None,
        Some(path("alpha")),
    ));
    assert!(futures::poll!(&mut root).is_pending());
    let (id, reference) = frame(&mut rx, publication).await;
    assert_eq!(
        leaf.fx_bindings
            .resolve(reference.reference(), "stock")
            .unwrap(),
        Some(
            path("alpha")
                .entered("shop::forward", false)
                .entered("stock::get", true)
        )
    );
    assert!(
        leaf.fx_bindings
            .resolve(reference.reference(), "shop")
            .is_err()
    );
    answer(&engine, &leaf, id, "stock::get").await;
    assert_eq!(root.await.unwrap().unwrap(), Some(json!(true)));
    assert!(
        leaf.fx_bindings
            .resolve(reference.reference(), "stock")
            .is_err()
    );
}

#[tokio::test]
async fn an_old_executor_is_refused_before_restricted_delivery() {
    ensure_default_meter();
    let engine = Engine::new();
    let (caller, _) = connect(&engine, "shop").await;
    let (old, mut rx) = connect(&engine, "shop").await;
    register(&engine, &old, "old::get", None).await;
    let err = engine
        .remember_invocation(
            &caller,
            None,
            "old::get",
            Some("shop"),
            json!(null),
            None,
            None,
            None,
            None,
            None,
            Some(path("alpha")),
        )
        .await
        .unwrap()
        .unwrap_err();
    assert_eq!(err.code, "FX_DENIED");
    assert_eq!(
        err.details.unwrap()["required_feature"],
        FEATURE_FX_CONTEXT_V1
    );
    assert!(rx.try_recv().is_err());
    assert!(old.fx_bindings.unused());
}

#[tokio::test]
async fn missing_publication_only_refuses_the_affected_delivery() {
    ensure_default_meter();
    for declares_publication in [false, true] {
        let engine = Engine::new();
        let ns = "shop";
        let target = "old::get";
        let (client, mut replies) = connect(&engine, ns).await;
        let (peer, mut frames) = connect(&engine, ns).await;
        if declares_publication {
            enable_fx_delivery(&peer);
        } else {
            assert!(peer.features.set(&[FEATURE_FX_CONTEXT_V1.into()]));
        }
        // No token on this particular registration, even in the negotiated case.
        register(&engine, &peer, target, None).await;
        let refusal = engine
            .remember_invocation(
                &client,
                None,
                target,
                Some(ns),
                Value::Null,
                None,
                None,
                None,
                None,
                None,
                Some(path("reader")),
            )
            .await
            .unwrap()
            .unwrap_err();
        assert_eq!(refusal.code, "FX_DENIED");
        assert!(frames.try_recv().is_err());
        assert!(peer.fx_bindings.unused());

        engine
            .router_msg(&client, &call(target, Some(ns), None))
            .await
            .unwrap();
        let Message::InvokeFunction {
            invocation_id: Some(id),
            publication_id: None,
            fx_context: None,
            ..
        } = next_protocol_frame(&mut frames).await
        else {
            panic!("expected ordinary delivery")
        };
        answer(&engine, &peer, id, target).await;
        assert!(matches!(next_protocol_frame(&mut replies).await,
            Message::InvocationResult { invocation_id, error: None, .. } if invocation_id == id));
    }
}

#[tokio::test]
async fn dropping_a_pending_handler_revokes_only_its_lease() {
    ensure_default_meter();
    let engine = Engine::new();
    let (caller, _) = connect(&engine, "ns").await;
    let (host, mut rx) = connect(&engine, "ns").await;
    enable_fx_delivery(&host);
    let publication = register_fx(&engine, &host, &mut rx, "host::run", None).await;
    let mut root = Box::pin(engine.remember_invocation(
        &caller,
        None,
        "host::run",
        Some("ns"),
        json!(null),
        None,
        None,
        None,
        None,
        None,
        Some(path("alpha")),
    ));
    assert!(futures::poll!(&mut root).is_pending());
    let (id, reference) = frame(&mut rx, publication).await;
    assert!(
        host.fx_bindings
            .resolve(reference.reference(), "ns")
            .is_ok()
    );
    drop(root);
    assert_eq!(host.invocation_count().await, 0);
    assert_eq!(caller.invocation_count().await, 0);
    assert!(!engine.invocations.is_pending(&id, "host::run"));
    assert!(
        host.fx_bindings
            .resolve(reference.reference(), "ns")
            .is_err()
    );
}

#[tokio::test]
async fn disconnect_and_failed_send_preserve_the_sibling_delivery() {
    ensure_default_meter();
    let engine = Engine::new();
    let (first, _) = connect(&engine, "shop").await;
    let (second, _) = connect(&engine, "shop").await;
    let (host, mut rx) = connect(&engine, "shop").await;
    enable_fx_delivery(&host);
    let publication = register_fx(&engine, &host, &mut rx, "shop::get", None).await;
    let request = Uuid::new_v4();
    let start = |caller, label| {
        Box::pin(engine.remember_invocation(
            caller,
            Some(request),
            "shop::get",
            Some("shop"),
            Value::Null,
            None,
            None,
            None,
            None,
            None,
            Some(path(label)),
        ))
    };
    let mut left = start(&first, "alpha");
    let mut right = start(&second, "beta");
    assert!(futures::poll!(&mut left).is_pending());
    let (_, a) = frame(&mut rx, publication).await;
    assert!(futures::poll!(&mut right).is_pending());
    let (id, b) = frame(&mut rx, publication).await;
    engine.cleanup_worker(&first).await;
    assert!(host.fx_bindings.resolve(a.reference(), "shop").is_err());
    assert!(left.await.unwrap().is_err());
    rx.close();
    assert_eq!(
        start(&second, "gamma").await.unwrap().unwrap_err().code,
        "channel_send_failed"
    );
    assert_eq!(
        host.fx_bindings.resolve(b.reference(), "shop").unwrap(),
        Some(path("beta").entered("shop::get", true))
    );
    answer(&engine, &host, id, "shop::get").await;
    assert_eq!(right.await.unwrap().unwrap(), Some(json!(true)));
}

#[tokio::test]
async fn mixed_calls_and_late_cleanup_preserve_the_next_generation() {
    ensure_default_meter();
    let engine = Engine::new();
    let (caller, _) = connect(&engine, "shop").await;
    let (host, mut rx) = connect(&engine, "shop").await;
    enable_fx_delivery(&host);
    let publication = register_fx(&engine, &host, &mut rx, "shop::get", None).await;
    let request = Uuid::new_v4();
    let start = |fx| {
        Box::pin(engine.remember_invocation(
            &caller,
            Some(request),
            "shop::get",
            Some("shop"),
            Value::Null,
            None,
            None,
            None,
            None,
            None,
            fx,
        ))
    };
    let mut legacy = start(None);
    assert!(futures::poll!(&mut legacy).is_pending());
    assert!(
        matches!(next_protocol_frame(&mut rx).await, Message::InvokeFunction { invocation_id: Some(id), fx_context: None, publication_id: None, .. } if id == request)
    );
    assert_eq!(
        start(None).await.unwrap().unwrap_err().code,
        "invocation_id_in_use"
    );
    let mut limited = start(Some(path("alpha")));
    assert!(futures::poll!(&mut limited).is_pending());
    let (delivery, _) = frame(&mut rx, publication).await;
    answer(&engine, &host, delivery, "shop::get").await;
    assert!(limited.await.unwrap().is_ok());
    assert!(caller.invocations.read().await.contains(&request));
    answer(&engine, &host, request, "shop::get").await;
    let mut replacement = start(None);
    assert!(futures::poll!(&mut replacement).is_pending());
    assert!(legacy.await.unwrap().is_ok());
    assert!(caller.invocations.read().await.contains(&request));
    assert!(host.invocations.read().await.contains(&request));
    engine.cleanup_worker(&caller).await;
    assert_eq!(
        replacement.await.unwrap().unwrap_err().code,
        "invocation_stopped"
    );
    assert_eq!(host.invocation_count().await, 0);
}

#[tokio::test]
async fn restricted_calls_only_refuse_routes_that_run_middleware() {
    use crate::{engine::Handler, fx::context::FxDelivery, protocol::CallAction};

    ensure_default_meter();
    let engine = Engine::new();
    let ns = crate::protocol::DEFAULT_NAMESPACE;
    let (tx, mut rx) = mpsc::channel(32);
    let mut session = super::super::session_with_hooks(None, None);
    Arc::make_mut(&mut session.config).middleware_function_id = Some("test::middleware".into());
    let worker = WorkerConnection::with_session(tx, session);
    engine.worker_registry.register_worker(worker.clone());
    engine.begin_namespace_resolution(&worker);
    engine.resolve_connection_namespace(&worker, ns).await;
    enable_fx_delivery(&worker);

    let private = serde_json::from_value(json!({
        "type": "registerfunction", "id": "test::private", "private": true
    }))
    .unwrap();
    let publication = publish_fx(&engine, &worker, &mut rx, private).await;
    for function in ["engine::review-probe", "test::read"] {
        engine.register_function_handler(
            make_request(function),
            Handler::new(|_| async { FunctionResult::Success(Some(json!(true))) }),
        );
    }
    engine.register_function_handler(
        make_request("test::middleware"),
        Handler::new(|_| async { panic!("middleware must not receive a restricted call") }),
    );
    let parent = FxDelivery::new(path("test"), ns);
    let reference = parent.attach(worker.id, &worker.fx_bindings).unwrap();
    let invoke = |name, action| {
        let mut message = call(name, Some(ns), None);
        let Message::InvokeFunction {
            fx_context,
            action: field,
            invocation_id,
            ..
        } = &mut message
        else {
            unreachable!()
        };
        *fx_context = Some(reference.into());
        *field = action;
        (invocation_id.unwrap(), message)
    };

    let (id, builtin) = invoke("engine::review-probe", None);
    engine.router_msg(&worker, &builtin).await.unwrap();
    assert!(matches!(next_protocol_frame(&mut rx).await,
        Message::InvocationResult { invocation_id, result: Some(value), error: None, .. }
        if invocation_id == id && value == json!(true)));

    let (id, private) = invoke("test::private", None);
    engine.router_msg(&worker, &private).await.unwrap();
    let (delivery, _) = frame(&mut rx, publication).await;
    assert_ne!(id, delivery);
    answer(&engine, &worker, delivery, "test::private").await;
    assert!(matches!(next_protocol_frame(&mut rx).await,
        Message::InvocationResult { invocation_id, error: None, .. } if invocation_id == id));

    let (id, intercepted) = invoke("test::read", None);
    engine.router_msg(&worker, &intercepted).await.unwrap();
    assert!(matches!(next_protocol_frame(&mut rx).await,
        Message::InvocationResult { invocation_id, error: Some(error), .. }
        if invocation_id == id && error.code == "FX_DENIED"));
    let (_, void) = invoke("test::read", Some(CallAction::Void));
    engine.router_msg(&worker, &void).await.unwrap();
    assert!(rx.try_recv().is_err());
}

#[tokio::test]
async fn only_external_callbacks_refuse_restricted_delivery() {
    use crate::engine::{
        Handler, InvocationKind,
        fx_graph::{PUBLICATION, WorkerPublication},
    };
    ensure_default_meter();
    let engine = Engine::new();
    let (caller, _) = connect(&engine, "shop").await;
    let publish = |name| {
        engine.register_function_handler_ns(
            "shop",
            make_request(name),
            Handler::new(|_| async { FunctionResult::Success(Some(json!(true))) }),
        )
    };
    engine.function_owners.insert(
        ("shop".into(), "ext::get".into()),
        (caller.id, InvocationKind::External),
    );
    PUBLICATION.sync_scope(
        WorkerPublication {
            publication_id: None,
            policy: None,
            namespace: "shop".into(),
            function_id: "ext::get".into(),
            owner: caller.id,
            kind: InvocationKind::External,
            effects: None,
        },
        || publish("ext::get"),
    );
    publish("local::get");
    let call = |name, fx| {
        engine.remember_invocation(
            &caller,
            None,
            name,
            Some("shop"),
            Value::Null,
            None,
            None,
            None,
            None,
            None,
            fx,
        )
    };
    assert_eq!(
        call("ext::get", Some(path("alpha")))
            .await
            .unwrap()
            .unwrap_err()
            .code,
        "FX_DENIED"
    );
    assert_eq!(
        call("ext::get", None).await.unwrap().unwrap(),
        Some(json!(true))
    );
    assert_eq!(
        call("local::get", Some(path("alpha")))
            .await
            .unwrap()
            .unwrap(),
        Some(json!(true))
    );
}
