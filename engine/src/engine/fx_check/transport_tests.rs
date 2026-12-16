// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

use std::sync::Arc;

use super::*;
use crate::{
    engine::fx_graph::EndpointEvidence,
    function::FunctionResult,
    observer::events::test_support,
    protocol::{FEATURE_FX_CONTEXT_V1, FEATURE_FX_PUBLICATION_V1, Message},
    workers::worker::WorkerManagerConfig,
};

const ID: &str = "test::select";

fn registration(id: &str, marked: bool) -> Message {
    let mut frame = json!({"type":"registerfunction", "id":id,
        "effects":{"grade":"confirmed", "list":[]}});
    if marked {
        frame["request_format"] = json!({"type":"object", "properties":{
            "cb":{"type":"string", "x-iii-function-ref":true}
        }});
    }
    serde_json::from_value(frame).unwrap()
}

#[tokio::test]
async fn captured_marked_handler_sends_its_own_identity_after_same_socket_replacement() {
    let engine = Engine::new();
    let (peer, mut frames) = test_support::worker_with(&engine, &[FEATURE_FX_PUBLICATION_V1]);
    let graphs = &engine.fx_graphs;
    let ns = DEFAULT_NAMESPACE;

    let a = test_support::publish_fx(&engine, &peer, &mut frames, registration(ID, true)).await;
    let selected = engine.functions.get(ns, ID).unwrap();
    let payload = json!({});
    let input = RouteInput::Payload(&payload);
    let path = graphs.check_route(ns, ID, &selected.handler, None, input);
    assert!(path.unwrap().is_none());

    let b = test_support::publish_fx(&engine, &peer, &mut frames, registration(ID, true)).await;
    assert_ne!(a, b);
    let current = engine.functions.get(ns, ID).unwrap();
    assert!(!Arc::ptr_eq(&current.handler, &selected.handler));
    let endpoint = graphs.endpoint_evidence(&engine.functions, ns, ID, &selected.handler, false);
    assert!(matches!(endpoint, EndpointEvidence::Pending));
    let check_static = |handler| graphs.check_route(ns, ID, handler, None, RouteInput::Static);
    assert!(check_static(&selected.handler).is_err());
    assert!(check_static(&current.handler).unwrap().is_none());

    // Release A only after B is visible. A new route may no longer select A,
    // but the already admitted call must not acquire B's stamp at dispatch.
    for (function, stamp) in [(selected, a), (current, b)] {
        let result = function.call_handler(None, json!({}), None).await;
        assert!(matches!(result, FunctionResult::Deferred));
        assert!(matches!(frames.try_recv().unwrap().into_message(),
            Some(Message::InvokeFunction { publication_id: Some(id), fx_context: None, .. }) if id == stamp));
    }
}

#[tokio::test]
async fn unnegotiated_identity_is_not_evidence_even_for_static_reference_only_admission() {
    let engine = Engine::new();
    let (peer, mut frames) = test_support::worker_with(&engine, &[FEATURE_FX_CONTEXT_V1]);
    let ns = DEFAULT_NAMESPACE;
    let offered = Uuid::new_v4();
    let mut marked = registration(ID, true);
    if let Message::RegisterFunction { publication_id, .. } = &mut marked {
        *publication_id = Some(offered);
    }
    engine.router_msg(&peer, &marked).await.unwrap();
    let handler = engine.functions.get_handler(ns, ID).unwrap();
    let graphs = &engine.fx_graphs;
    let endpoint = graphs.endpoint_evidence(&engine.functions, ns, ID, &handler, false);
    let EndpointEvidence::Settled(evidence) = endpoint else {
        panic!("a committed incompatible endpoint is not pending");
    };
    let admission = graphs.check_evidence(ns, ID, evidence, None, RouteInput::Static);
    let refusal = admission.err().expect("static admission requires identity");
    let preview = engine
        .preview_fx_route(None, None, None, ID, None, json!({}))
        .unwrap_err();
    assert_eq!(json!(refusal), json!(preview));
    assert_eq!(refusal.code, "FX_DENIED");
    let details = refusal.details.unwrap();
    assert_eq!(details["required_feature"], FEATURE_FX_PUBLICATION_V1);
    assert!(!json!(preview).to_string().contains(&offered.to_string()));
    assert!(frames.try_recv().is_err());

    let plain = registration(ID, false);
    engine.router_msg(&peer, &plain).await.unwrap();
    engine
        .preview_fx_route(None, None, None, ID, None, json!({}))
        .unwrap();
    let ordinary = engine.functions.get(ns, ID).unwrap();
    let result = ordinary.call_handler(None, json!({}), None).await;
    assert!(matches!(result, FunctionResult::Deferred));
    let frame = frames.try_recv().unwrap().into_message();
    assert!(matches!(
        frame,
        Some(Message::InvokeFunction {
            publication_id: None,
            fx_context: None,
            ..
        })
    ));
}

#[tokio::test]
async fn preview_checks_middleware_transport_before_returning_undetermined() {
    let engine = Arc::new(Engine::new());
    let (peer, mut frames) = test_support::worker_with(&engine, &[FEATURE_FX_PUBLICATION_V1]);
    let (caller, _replies) = test_support::worker_with(&engine, &[]);
    let _target = test_support::capture(&engine, "test::target");
    let session = Session {
        engine: engine.clone(),
        config: Arc::new(WorkerManagerConfig {
            middleware_function_id: Some(ID.into()),
            ..Default::default()
        }),
        allowed_functions: vec!["test::target".into()],
        forbidden_functions: vec![],
        namespaces: Default::default(),
        allow_function_registration: false,
        context: json!({}),
        function_registration_prefix: None,
        fx_seal: None,
        ip_address: String::new(),
        session_id: Uuid::new_v4(),
    };
    let preview = || {
        engine
            .preview_fx_route(
                Some((caller.id, &session)),
                Some(caller.id),
                None,
                "test::target",
                None,
                json!({}),
            )
            .unwrap_err()
    };
    test_support::publish_fx(&engine, &peer, &mut frames, registration(ID, true)).await;
    assert_eq!(preview().code, "route_undetermined");
    let mut bounded = registration(ID, false);
    if let Message::RegisterFunction { bound, .. } = &mut bounded {
        *bound = Some(json!({"grade":"declared", "effects":{"connects":"all"}, "unknown":"all"}));
    }
    test_support::publish_fx(&engine, &peer, &mut frames, bounded).await;
    let refusal = preview();
    assert_eq!(refusal.code, "FX_DENIED");
    let details = refusal.details.unwrap();
    assert_eq!(details["required_feature"], FEATURE_FX_CONTEXT_V1);
    assert!(frames.try_recv().is_err(), "preview dispatched middleware");
}

#[tokio::test]
async fn a_later_feature_declaration_cannot_upgrade_a_committed_route() {
    let engine = Engine::new();
    let (peer, mut frames) = test_support::worker_with(&engine, &[]);
    let ordinary = registration(ID, false);
    engine.router_msg(&peer, &ordinary).await.unwrap();
    let features = [
        FEATURE_FX_PUBLICATION_V1.into(),
        FEATURE_FX_CONTEXT_V1.into(),
    ];
    assert!(peer.features.set(&features));
    let scope = serde_json::from_value(json!({
        "origin":{"worker":"reader"},
        "tiers":[{"name":"reader", "grade":"declared", "effects":{"connects":"all"}, "unknown":"all"}]
    }))
    .unwrap();
    let path = FxPath::root(&scope);
    let preview = || engine.preview_fx_route(None, None, None, ID, Some(&path), Value::Null);
    let old = preview().unwrap_err();
    assert_eq!(
        old.details.unwrap()["required_feature"],
        FEATURE_FX_CONTEXT_V1
    );

    // The socket now supports both features, but an unstamped registration
    // still cannot carry a restricted call. An ordinary call remains legal.
    engine.router_msg(&peer, &ordinary).await.unwrap();
    assert_eq!(preview().unwrap_err().code, "FX_DENIED");
    engine
        .preview_fx_route(None, None, None, ID, None, Value::Null)
        .unwrap();
    test_support::publish_fx(&engine, &peer, &mut frames, ordinary).await;
    preview().unwrap();
    assert!(frames.try_recv().is_err());
}
