// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

use super::*;
use crate::{
    engine::{FX_CHECK, Handler, fx_graph::RouteInput},
    fx::{WorkerFx, context::FxReference},
    protocol::{CallAction, FEATURE_FX_PUBLICATION_V1},
    workers::{engine_fn::EngineFunctionsWorker, traits::Worker},
};
use std::{
    sync::atomic::{AtomicUsize, Ordering},
    time::Duration,
};
use uuid::Uuid;

const NS: &str = "policy-shop";
const SELECT: &str = "flow::select";
const READ: &str = "orders::read";
const WRITE: &str = "orders::write";

fn schema() -> Value {
    json!({"type":"object", "properties": {
        "cb": {"$ref":"#/$defs/Function"},
        "optional": {"anyOf":[{"$ref":"#/$defs/Function"},{"type":"null"}]},
        "ordinary": {"type":"string", "examples":["orders::write"]}
    }, "required":["cb"], "$defs":{"Function":{"type":"string","x-iii-function-ref":true}}})
}

fn policy_message(target: &str, bound: Option<Value>, request: Option<Value>) -> Message {
    let mut frame =
        json!({"type":"registerfunction", "id":target, "effects":{"grade":"confirmed","list":[]}});
    if let Some(bound) = bound {
        frame["bound"] = bound;
    }
    if let Some(request) = request {
        frame["request_format"] = request;
    }
    serde_json::from_value(frame).unwrap()
}

async fn policy(
    engine: &Engine,
    worker: &WorkerConnection,
    target: &str,
    bound: Option<Value>,
    request: Option<Value>,
) {
    engine
        .router_msg(worker, &policy_message(target, bound, request))
        .await
        .unwrap();
}

fn invoke(
    target: &str,
    payload: Value,
    reference: Option<FxReference>,
    action: Option<CallAction>,
) -> Message {
    let mut frame = call(target, Some(NS), None);
    if let Message::InvokeFunction {
        data,
        fx_context,
        action: mode,
        ..
    } = &mut frame
    {
        *data = payload;
        *fx_context = reference;
        *mode = action;
    }
    frame
}

async fn delivery(
    rx: &mut mpsc::Receiver<Outbound>,
    target: &str,
    expected: Option<Uuid>,
) -> (Uuid, Option<FxReference>) {
    let frame = next_protocol_frame(rx).await;
    if expected.is_none() {
        assert!(json!(&frame).get("publication_id").is_none());
    }
    let Message::InvokeFunction {
        invocation_id: Some(id),
        function_id,
        fx_context,
        publication_id,
        ..
    } = frame
    else {
        panic!("expected worker delivery of {target}");
    };
    assert_eq!(function_id, target);
    assert_eq!(publication_id, expected);
    (id, fx_context)
}

async fn answer(engine: &Engine, worker: &WorkerConnection, id: Uuid, target: &str) {
    let reply = serde_json::from_value(
        json!({"type":"invocationresult", "invocation_id":id, "function_id":target, "result":true}),
    )
    .unwrap();
    engine.router_msg(worker, &reply).await.unwrap();
}

async fn denied(rx: &mut mpsc::Receiver<Outbound>) -> crate::protocol::ErrorBody {
    let Message::InvocationResult {
        error: Some(error), ..
    } = next_protocol_frame(rx).await
    else {
        panic!("expected FX refusal");
    };
    assert_eq!(error.code, "FX_DENIED");
    error
}

fn assign(engine: &Engine, worker: &WorkerConnection, grade: &str, effects: Value) {
    let fx =
        WorkerFx::parse(&json!({"tiers":[{"name":"custom", "grade":grade, "effects":effects}]}))
            .unwrap();
    let scope = fx.scope(Some("fixture"), &worker.id.to_string()).unwrap();
    engine.set_worker_fx(&worker.id, fx, scope);
}

#[tokio::test]
async fn malformed_or_unassigned_bound_cannot_claim_or_publish() {
    ensure_default_meter();
    let engine = Engine::new();
    let (owner, mut replies) = connect(&engine, NS).await;
    let (other, _) = connect(&engine, NS).await;
    enable_fx_delivery(&owner);
    assign(
        &engine,
        &other,
        "declared",
        json!({"read":"all","connects":"all"}),
    );
    for bound in [
        json!(null),
        json!("custom"),
        json!("missing"),
        json!({"effects":{}}),
        json!({"grade":"confirmed"}),
        json!({"grade":"confirmed","effects":null}),
        json!({"grade":"confirmed","effects":{},"name":"custom"}),
        json!({"grade":"confirmed","effects":{},"unknown":null}),
    ] {
        let attempt = Uuid::new_v4();
        let mut msg = policy_message(SELECT, Some(bound), None);
        let Message::RegisterFunction { publication_id, .. } = &mut msg else {
            unreachable!()
        };
        *publication_id = Some(attempt);
        engine.router_msg(&owner, &msg).await.unwrap();
        assert!(matches!(next_protocol_frame(&mut replies).await,
            Message::RegistrationRejected { code, publication_id, .. }
            if code == "INVALID_FUNCTION_POLICY" && publication_id == Some(attempt)));
        assert!(
            !engine
                .function_owners
                .contains_key(&(NS.into(), SELECT.into()))
        );
        assert!(engine.functions.get_handler(NS, SELECT).is_none());
    }
    assign(
        &engine,
        &owner,
        "declared",
        json!({"read":"all","connects":"all"}),
    );
    publish_fx(
        &engine,
        &owner,
        &mut replies,
        policy_message(SELECT, Some(json!("custom")), Some(schema())),
    )
    .await;
    // Changing the assigned tier must not change the publication's already-resolved bound.
    assign(&engine, &owner, "enforced", json!({"connects":"all"}));
    register(
        &engine,
        &other,
        READ,
        effects(json!([{"kind":"read","name":"orders:Table"}])),
    )
    .await;
    let handler = engine.functions.get_handler(NS, SELECT).unwrap();
    let path = engine
        .fx_graphs
        .check_route(
            NS,
            SELECT,
            &handler,
            None,
            RouteInput::Payload(&json!({"cb":READ})),
        )
        .unwrap()
        .unwrap();
    assert_eq!(json!(path.as_ref()[0].origin()), json!({"bound":SELECT}));
    assert_eq!(json!(path.as_ref()[0].tiers()[0].grade()), "declared");
}

#[tokio::test]
async fn ambiguous_or_indirect_marked_schemas_cannot_publish() {
    ensure_default_meter();
    let engine = Engine::new();
    let (owner, mut replies) = connect(&engine, NS).await;
    let mark = json!({"type":"string","x-iii-function-ref":true});
    for declaration in [
        json!({"oneOf":[mark,{"type":"string"}]}),
        json!({"type":"array","items":mark}),
        json!({"$ref":"https://example.invalid/schema","$defs":{"Ref":mark}}),
        json!({"$ref":"#/${defs}/Link","$defs":{"Link":{"properties":{"ref":mark,"next":{"$ref":"#/${defs}/Link"}}}}}),
    ] {
        policy(&engine, &owner, SELECT, None, Some(declaration)).await;
        assert!(matches!(next_protocol_frame(&mut replies).await,
            Message::RegistrationRejected { code, .. } if code == "INVALID_FUNCTION_POLICY"));
        assert!(engine.functions.get_handler(NS, SELECT).is_none());
    }
    policy(
        &engine,
        &owner,
        SELECT,
        None,
        Some(json!({"type":"string","examples":[mark]})),
    )
    .await;
    assert!(engine.functions.get_handler(NS, SELECT).is_some());
    assert!(!engine.function_has_policy(NS, SELECT));
}

#[tokio::test]
async fn bound_only_tree_checks_refs_without_learning_or_inheriting_the_references_bound() {
    ensure_default_meter();
    let engine = Engine::new();
    let (client, mut replies) = connect(&engine, NS).await;
    let (selector, mut selections) = connect(&engine, NS).await;
    let (leaf, mut leaves) = connect(&engine, NS).await;
    for worker in [&selector, &leaf] {
        enable_fx_delivery(worker);
    }
    let selector_id = publish_fx(
        &engine,
        &selector,
        &mut selections,
        policy_message(SELECT, Some(json!("read-only")), Some(schema())),
    )
    .await;
    // A bound on a mentioned function doesn't apply until it is actually called.
    let mut read = register_function_msg(READ);
    if let Message::RegisterFunction {
        bound,
        effects: facts,
        ..
    } = &mut read
    {
        *bound = Some(json!("enforced"));
        *facts = effects(json!([{"kind":"read","name":"orders:Table"}]));
    }
    publish_fx(&engine, &leaf, &mut leaves, read).await;
    register_fx(
        &engine,
        &leaf,
        &mut leaves,
        WRITE,
        effects(json!([{"kind":"write","name":"orders:Table"}])),
    )
    .await;
    let alternate_id = register_fx(
        &engine,
        &leaf,
        &mut leaves,
        "orders::alternate",
        effects(json!([])),
    )
    .await;
    register_fx(&engine, &leaf, &mut leaves, "orders::unknown", None).await;
    let (foreign, _) = connect(&engine, "other-policy-shop").await;
    register(&engine, &foreign, "orders::foreign", effects(json!([]))).await;

    for payload in [
        json!({"cb":WRITE}),
        json!({"cb":"orders::foreign"}),
        json!({"cb":"orders::unknown"}),
        json!({}),
        json!({"cb":null}),
        json!({"cb":READ, "optional":null}),
        json!({"cb":READ,"optional":WRITE}),
    ] {
        engine
            .router_msg(&client, &invoke(SELECT, payload, None, None))
            .await
            .unwrap();
        denied(&mut replies).await;
        assert!(selections.try_recv().is_err());
    }
    engine
        .router_msg(
            &client,
            &invoke(SELECT, json!({"cb":READ,"ordinary":WRITE}), None, None),
        )
        .await
        .unwrap();
    let (invocation, reference) = delivery(&mut selections, SELECT, Some(selector_id)).await;
    assert!(
        reference.is_some(),
        "bound starts a delivery context without a worker tier"
    );
    // Preview from inside the delivery keeps the live bound and the path up to this hop.
    let builtins = EngineFunctionsWorker::create(Arc::new(engine.clone()), None)
        .await
        .unwrap();
    builtins.register_functions(Arc::new(engine.clone()));
    let mut query = call(FX_CHECK, Some(DEFAULT_NAMESPACE), None);
    if let Message::InvokeFunction {
        fx_context, data, ..
    } = &mut query
    {
        *fx_context = reference;
        *data = json!({"calls":[{"function_id":WRITE,"namespace":NS,"payload":{}}]});
    }
    engine.router_msg(&selector, &query).await.unwrap();
    let Message::InvocationResult {
        result: Some(preview),
        error: None,
        ..
    } = next_protocol_frame(&mut selections).await
    else {
        panic!("preview must answer without delivering the target");
    };
    assert_eq!(preview["scopes"][0]["origin"], json!({"bound":SELECT}));
    assert_eq!(
        preview["decisions"][0]["error"]["details"]["path"],
        json!([SELECT, WRITE])
    );
    assert!(leaves.try_recv().is_err());
    assert!(view(&engine, NS, SELECT).unwrap().learned.is_empty());

    for target in [READ, WRITE] {
        engine
            .router_msg(&selector, &invoke(target, json!({}), reference, None))
            .await
            .unwrap();
        let error = denied(&mut selections).await;
        assert_eq!(
            error.details.unwrap()["tier_from"],
            json!({"bound": if target == READ { READ } else { SELECT }})
        );
        assert!(leaves.try_recv().is_err());
    }
    // A genuinely routed downstream void call receives the same inherited bound.
    engine
        .router_msg(
            &selector,
            &invoke(
                "orders::alternate",
                json!({}),
                reference,
                Some(CallAction::Void),
            ),
        )
        .await
        .unwrap();
    let (id, child_ref) = delivery(&mut leaves, "orders::alternate", Some(alternate_id)).await;
    assert_ne!(reference, child_ref);
    let child = leaf.fx_bindings.resolve(child_ref, NS).unwrap().unwrap();
    assert_eq!(child.calls(), &[SELECT, "orders::alternate"]);
    assert_eq!(json!(child.as_ref()[0].origin()), json!({"bound":SELECT}));
    answer(&engine, &leaf, id, "orders::alternate").await;
    answer(&engine, &selector, invocation, SELECT).await;
    assert!(
        matches!(next_protocol_frame(&mut replies).await, Message::InvocationResult { result: Some(value), error: None, .. } if value == true)
    );
    assert!(selector.fx_bindings.resolve(reference, NS).is_err());
}

#[tokio::test]
async fn a_known_unknown_uses_grants_but_an_unresolved_reference_never_does() {
    ensure_default_meter();
    let engine = Engine::new();
    let (worker, mut frames) = connect(&engine, NS).await;
    enable_fx_delivery(&worker);
    // The shared evaluator permits a target whose own Unknown is explicitly
    // admitted, but does not take the grade of only the known references.
    let mut registration = register_function_msg(SELECT);
    if let Message::RegisterFunction {
        bound,
        request_format,
        ..
    } = &mut registration
    {
        *bound = Some(json!({"grade":"declared", "effects":{"connects":"all"}, "unknown":"all"}));
        *request_format = Some(schema());
    }
    publish_fx(&engine, &worker, &mut frames, registration).await;
    register_fx(&engine, &worker, &mut frames, "known::unknown", None).await;
    let handler = engine.functions.get_handler(NS, SELECT).unwrap();
    let check = |input| {
        engine
            .fx_graphs
            .check_route(NS, SELECT, &handler, None, RouteInput::Payload(&input))
    };
    assert!(check(json!({"cb":"known::unknown"})).unwrap().is_some());
    let err = check(json!({"cb":"missing::unknown"})).unwrap_err();
    assert_eq!(err.code, "FX_DENIED");
    assert!(!json!(err).to_string().contains("missing::unknown"));
}

#[tokio::test]
async fn no_reference_legacy_route_does_not_project_or_create_context() {
    ensure_default_meter();
    let engine = Engine::new();
    let (client, mut replies) = connect(&engine, NS).await;
    let (legacy, mut frames) = connect(&engine, NS).await;
    register(&engine, &legacy, "legacy::run", None).await;
    let handler = engine.functions.get_handler(NS, "legacy::run").unwrap();
    let mut project = |_: &crate::fx::function_policy::ReferencePlan| {
        panic!("the no-reference route must not project payloads")
    };
    for active in [false, true] {
        if active {
            let (host, _) = connect(&engine, NS).await;
            policy(
                &engine,
                &host,
                SELECT,
                Some(json!("read-only")),
                Some(schema()),
            )
            .await;
        }
        assert!(
            engine
                .fx_graphs
                .check_route(
                    NS,
                    "legacy::run",
                    &handler,
                    None,
                    RouteInput::Projected(&mut project)
                )
                .unwrap()
                .is_none()
        );
        engine
            .router_msg(
                &client,
                &invoke("legacy::run", json!({"cb":"not::published"}), None, None),
            )
            .await
            .unwrap();
        let (id, reference) = delivery(&mut frames, "legacy::run", None).await;
        assert!(reference.is_none());
        assert!(legacy.fx_bindings.unused());
        answer(&engine, &legacy, id, "legacy::run").await;
        assert!(matches!(
            next_protocol_frame(&mut replies).await,
            Message::InvocationResult { error: None, .. }
        ));
    }
}

#[tokio::test]
async fn enqueue_rejects_before_queue_routing_and_preflight_never_allows_unresolved_refs() {
    ensure_default_meter();
    let engine = Engine::new();
    let (client, mut replies) = connect(&engine, NS).await;
    let (selector, mut frames) = connect(&engine, NS).await;
    let (leaf, _) = connect(&engine, NS).await;
    enable_fx_delivery(&selector);
    for (target, bound) in [
        (SELECT, Some(json!("read-only"))),
        ("flow::unbounded", None),
    ] {
        publish_fx(
            &engine,
            &selector,
            &mut frames,
            policy_message(target, bound, Some(schema())),
        )
        .await;
    }
    register(
        &engine,
        &leaf,
        WRITE,
        effects(json!([{"kind":"write","name":"orders:Table"}])),
    )
    .await;
    register(
        &engine,
        &leaf,
        READ,
        effects(json!([{"kind":"read","name":"orders:Table"}])),
    )
    .await;
    engine
        .router_msg(
            &client,
            &invoke(
                SELECT,
                json!({"cb":WRITE}),
                None,
                Some(CallAction::Enqueue {
                    queue: "unregistered".into(),
                }),
            ),
        )
        .await
        .unwrap();
    let error = denied(&mut replies).await;
    let snapshot = engine.fx_graphs.snapshot(NS).unwrap();
    let preview = engine.fx_check(
        serde_json::from_value(json!({"calls":[
            {"function_id":SELECT,"namespace":NS,"payload":{"cb":READ}},
            {"function_id":SELECT,"namespace":NS,"payload":{"cb":WRITE}},
            {"function_id":"flow::unbounded","namespace":NS,"payload":{"cb":"absent::function"}}
        ]}))
        .unwrap(),
        None,
    );
    let preview = json!(preview);
    assert_eq!(preview["decisions"][0]["allowed"], true);
    assert_eq!(preview["decisions"][1]["error"], json!(error));
    assert_eq!(preview["decisions"][2]["allowed"], false);
    assert!(!preview.to_string().contains("absent::function"));
    assert!(Arc::ptr_eq(
        &snapshot,
        &engine.fx_graphs.snapshot(NS).unwrap()
    ));
}

fn preview_one(engine: &Engine, payload: Value) -> Value {
    let input = serde_json::from_value(json!({"calls":[{
        "function_id": SELECT, "namespace": NS, "payload": payload
    }]}))
    .unwrap();
    json!(engine.fx_check(input, None))["decisions"][0].clone()
}

#[tokio::test]
async fn unscoped_marked_calls_match_preview_without_evaluating_effects() {
    ensure_default_meter();
    let engine = Engine::new();
    let (client, mut replies) = connect(&engine, NS).await;
    let (selector, mut frames) = connect(&engine, NS).await;
    let (leaf, _rx) = connect(&engine, NS).await;
    // Marked references need a publication, not a context lease.
    assert!(selector.features.set(&[FEATURE_FX_PUBLICATION_V1.into()]));
    let selector_id = publish_fx(
        &engine,
        &selector,
        &mut frames,
        policy_message(SELECT, None, Some(schema())),
    )
    .await;
    register(&engine, &leaf, WRITE, None).await;

    let preview = |payload| preview_one(&engine, payload);
    for payload in [
        json!({}),
        json!({"cb":"secret::absent"}),
        json!({"cb":WRITE,"optional":null}),
    ] {
        let decision = preview(payload.clone());
        engine
            .router_msg(&client, &invoke(SELECT, payload, None, None))
            .await
            .unwrap();
        let error = denied(&mut replies).await;
        assert_eq!(decision["error"], json!(error));
        assert!(!decision.to_string().contains("secret::absent"));
        assert!(frames.try_recv().is_err());
    }

    // The named function is live, but its effects are Unknown. Resolving the
    // reference without a scope neither evaluates those effects nor mints a lease.
    let payload = json!({"cb":WRITE});
    assert_eq!(preview(payload.clone())["allowed"], true);
    engine
        .router_msg(&client, &invoke(SELECT, payload, None, None))
        .await
        .unwrap();
    let (id, reference) = delivery(&mut frames, SELECT, Some(selector_id)).await;
    assert!(reference.is_none());
    assert!(selector.fx_bindings.unused());
    answer(&engine, &selector, id, SELECT).await;
    assert!(matches!(
        next_protocol_frame(&mut replies).await,
        Message::InvocationResult { error: None, .. }
    ));
}

#[tokio::test]
async fn context_only_peer_loses_marked_delivery_but_can_serve_an_ordinary_replacement() {
    ensure_default_meter();
    let engine = Engine::new();
    let (client, mut replies) = connect(&engine, NS).await;
    let (peer, mut frames) = connect(&engine, NS).await;
    assert!(
        peer.features
            .set(&[crate::protocol::FEATURE_FX_CONTEXT_V1.into()])
    );
    register(&engine, &peer, READ, effects(json!([]))).await;
    policy(&engine, &peer, SELECT, None, Some(schema())).await;
    let request = invoke(SELECT, json!({"cb":READ}), None, None);
    engine.router_msg(&client, &request).await.unwrap();
    let error = denied(&mut replies).await;
    assert_eq!(
        error.details.unwrap()["required_feature"],
        FEATURE_FX_PUBLICATION_V1
    );
    assert!(frames.try_recv().is_err());
    assert!(peer.fx_bindings.unused());

    register(&engine, &peer, SELECT, effects(json!([]))).await;
    engine
        .router_msg(&client, &invoke(SELECT, json!({}), None, None))
        .await
        .unwrap();
    let (id, reference) = delivery(&mut frames, SELECT, None).await;
    assert!(reference.is_none());
    answer(&engine, &peer, id, SELECT).await;
    assert!(matches!(
        next_protocol_frame(&mut replies).await,
        Message::InvocationResult { error: None, .. }
    ));
}

#[tokio::test]
async fn marked_only_routes_enter_middleware_without_prechecking_its_input() {
    ensure_default_meter();
    let engine = Arc::new(Engine::new());
    EngineFunctionsWorker::create(engine.clone(), None)
        .await
        .unwrap()
        .register_functions(engine.clone());
    let (tx, mut replies) = mpsc::channel(32);
    let bounded = "flow::bounded";
    let mut session = super::super::session_with_hooks(None, None);
    session
        .namespaces
        .insert(NS.into(), vec![SELECT.into(), bounded.into()]);
    Arc::make_mut(&mut session.config).middleware_function_id = Some("flow::middleware".into());
    let caller = WorkerConnection::with_session(tx, session);
    engine.worker_registry.register_worker(caller.clone());
    let (selector, mut frames) = connect(&engine, NS).await;
    // Marked references need a publication, not a context lease.
    assert!(selector.features.set(&[FEATURE_FX_PUBLICATION_V1.into()]));
    publish_fx(
        &engine,
        &selector,
        &mut frames,
        policy_message(SELECT, None, Some(schema())),
    )
    .await;
    publish_fx(
        &engine,
        &selector,
        &mut frames,
        policy_message(bounded, Some(json!("read-only")), None),
    )
    .await;
    let calls = Arc::new(AtomicUsize::new(0));
    let middleware_calls = calls.clone();
    engine.register_function_handler_ns(
        NS,
        make_request("flow::middleware"),
        Handler::new(move |input| {
            middleware_calls.fetch_add(1, Ordering::Relaxed);
            async move { FunctionResult::Success(Some(input)) }
        }),
    );
    let payload = json!({"as_sent":true});
    let mut preview = call(FX_CHECK, None, None);
    if let Message::InvokeFunction { data, .. } = &mut preview {
        *data = json!({"calls":[
            {"function_id":SELECT, "namespace":NS, "payload":payload},
            {"function_id":bounded, "namespace":NS}
        ]});
    }
    engine.router_msg(&caller, &preview).await.unwrap();
    let Message::InvocationResult {
        result: Some(result),
        ..
    } = next_protocol_frame(&mut replies).await
    else {
        panic!("expected FX check results");
    };
    assert_eq!(
        result["decisions"][0]["error"]["code"],
        "route_undetermined"
    );
    assert_eq!(result["decisions"][1]["error"]["code"], "FX_DENIED");
    assert_eq!(calls.load(Ordering::Relaxed), 0);

    engine
        .router_msg(&caller, &invoke(SELECT, payload.clone(), None, None))
        .await
        .unwrap();
    let Message::InvocationResult {
        result: Some(result),
        ..
    } = next_protocol_frame(&mut replies).await
    else {
        panic!("expected middleware result");
    };
    assert_eq!(result["function_id"], SELECT);
    assert_eq!(result["namespace"], NS);
    assert_eq!(result["payload"], payload);
    engine
        .router_msg(&caller, &invoke(bounded, json!({}), None, None))
        .await
        .unwrap();
    denied(&mut replies).await;
    assert_eq!(calls.load(Ordering::Relaxed), 1);
    assert!(frames.try_recv().is_err());

    engine.functions.remove(NS, "flow::middleware");
    let marker = json!({"type":"string", "x-iii-function-ref":true});
    let middleware_id = publish_fx(
        &engine,
        &selector,
        &mut frames,
        policy_message(
            "flow::middleware",
            None,
            Some(
                json!({"type":"object", "required":["function_id", "payload"], "properties":{
                    "function_id": marker,
                    "payload": {"type":"object", "required":["cb"], "properties":{"cb": marker}}
                }}),
            ),
        ),
    )
    .await;
    let mut preview = call(FX_CHECK, None, None);
    if let Message::InvokeFunction { data, .. } = &mut preview {
        *data = json!({"calls":[
            {"function_id": SELECT, "namespace": NS, "payload": {}},
            {"function_id": SELECT, "namespace": NS, "payload": {"cb": bounded}}
        ]});
    }
    engine.router_msg(&caller, &preview).await.unwrap();
    let Message::InvocationResult {
        result: Some(result),
        ..
    } = next_protocol_frame(&mut replies).await
    else {
        panic!("expected FX check results for the middleware");
    };
    assert_eq!(result["decisions"][0]["error"]["code"], "FX_DENIED");
    assert_eq!(
        result["decisions"][1]["error"]["code"],
        "route_undetermined"
    );
    assert!(frames.try_recv().is_err());
    engine
        .router_msg(&caller, &invoke(SELECT, json!({}), None, None))
        .await
        .unwrap();
    assert_eq!(
        result["decisions"][0]["error"],
        json!(denied(&mut replies).await)
    );
    assert!(frames.try_recv().is_err());
    engine
        .router_msg(&caller, &invoke(SELECT, json!({"cb": bounded}), None, None))
        .await
        .unwrap();
    let (id, reference) = delivery(&mut frames, "flow::middleware", Some(middleware_id)).await;
    assert!(reference.is_none());
    answer(&engine, &selector, id, "flow::middleware").await;
    assert!(matches!(
        next_protocol_frame(&mut replies).await,
        Message::InvocationResult { error: None, .. }
    ));
}

#[tokio::test]
async fn delayed_prefixed_delivery_keeps_the_accepted_publication() {
    ensure_default_meter();
    let fixture: Value = serde_json::from_str(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../sdk/fixtures/fx/publication-v1.json"
    )))
    .unwrap();
    let ns = fixture["namespace"].as_str().unwrap();
    let effective = fixture["effective_id"].as_str().unwrap();
    let engine = Engine::new();
    let (first, _first_replies) = connect(&engine, ns).await;
    let (second, mut replies) = connect(&engine, ns).await;
    let (tx, mut socket) = mpsc::channel(16);
    let host = WorkerConnection::with_session(tx, session_with_prefix("tenant"));
    enable_fx_delivery(&host);
    engine.worker_registry.register_worker(host.clone());

    let mut held = Vec::new();
    for (key, client) in [("register_a", &first), ("register_b", &second)] {
        let mut attempt = fixture[key].clone();
        // The vector describes identity; supply confirmed effects so this read-only
        // bound really admits the engine call instead of refusing an unknown handler.
        attempt["effects"] = json!({"grade":"confirmed", "list":[]});
        let registration = serde_json::from_value(attempt.clone()).unwrap();
        engine.router_msg(&host, &registration).await.unwrap();
        let ack = next_protocol_frame(&mut socket).await;
        assert!(matches!(ack, Message::FunctionRegistered {
            id, namespace, publication_id: Some(stamp), ..
        } if id == effective && namespace == ns && json!(stamp) == attempt["publication_id"]));
        engine
            .router_msg(client, &call(effective, Some(ns), None))
            .await
            .unwrap();
        // Retain the actual outbound A frame across the same-socket replacement.
        held.push(next_protocol_frame(&mut socket).await);
    }
    let expected = &fixture["deliveries_after_b"];
    let unpack = |frame, case: &Value| {
        let Message::InvokeFunction {
            function_id,
            invocation_id: Some(id),
            fx_context: Some(_),
            publication_id: Some(stamp),
            ..
        } = frame
        else {
            panic!("expected a restricted worker frame")
        };
        assert_eq!(json!(stamp), case["frame"]["publication_id"]);
        assert_eq!(json!(function_id), case["frame"]["function_id"]);
        (id, stamp)
    };
    let [a, b]: [Message; 2] = held.try_into().unwrap();
    let (_, stale) = unpack(a, &expected[0]);
    let (id, current) = unpack(b, &expected[1]);
    assert_ne!(stale, current);
    answer(&engine, &host, id, effective).await;
    assert!(matches!(next_protocol_frame(&mut replies).await,
        Message::InvocationResult { error: None, result: Some(value), .. } if value == true));
    engine.cleanup_worker(&host).await;
}

#[tokio::test]
async fn only_the_exact_policy_free_replacement_can_run_before_publication() {
    ensure_default_meter();
    let engine = Engine::new();
    let (client, mut replies) = connect(&engine, NS).await;
    let (owner, mut frames) = connect(&engine, NS).await;
    policy(
        &engine,
        &owner,
        "flow::unrelated",
        Some(json!("read-only")),
        None,
    )
    .await;
    policy(&engine, &owner, SELECT, None, None).await;
    let (tx, mut proxied_replies) = mpsc::channel(32);
    let mut session = super::super::session_with_hooks(None, None);
    session.namespaces.insert(NS.into(), vec![SELECT.into()]);
    Arc::make_mut(&mut session.config).middleware_function_id = Some("flow::middleware".into());
    let proxied = WorkerConnection::with_session(tx, session);
    engine.worker_registry.register_worker(proxied.clone());
    engine.register_function_handler_ns(
        NS,
        make_request("flow::middleware"),
        Handler::new(|input| async move { FunctionResult::Success(Some(input)) }),
    );
    assign(
        &engine,
        &owner,
        "declared",
        json!({"read":"all","connects":"all"}),
    );
    let scope = owner.fx_scope.current.load_full().unwrap();
    let path = crate::fx::context::FxPath::root(&scope);

    let listener = engine.functions.observer_listener_for_test();
    for marked in [false, true] {
        let old = engine.functions.get_handler(NS, SELECT).unwrap();
        let (entered, visible) = tokio::sync::oneshot::channel();
        let (release, resume) = std::sync::mpsc::channel();
        let pause = std::sync::Mutex::new(Some((entered, resume)));
        let original = listener.clone();
        engine
            .functions
            .set_observer_listener(Arc::new(move |change, ns, id, handler| {
                if ns == NS
                    && id == SELECT
                    && let Some((entered, resume)) = pause.lock().unwrap().take()
                {
                    entered.send(()).unwrap();
                    resume.recv_timeout(Duration::from_secs(10)).unwrap();
                }
                original(change, ns, id, handler);
            }));
        let runtime = tokio::runtime::Handle::current();
        let registration = tokio::task::spawn_blocking({
            let engine = engine.clone();
            let owner = owner.clone();
            move || runtime.block_on(policy(&engine, &owner, SELECT, None, marked.then(schema)))
        });
        tokio::time::timeout(Duration::from_secs(10), visible)
            .await
            .unwrap()
            .unwrap();
        let new = engine.functions.get_handler(NS, SELECT).unwrap();
        assert!(!Arc::ptr_eq(&new, &old));
        assert!(engine.fx_graphs.route_evidence(NS, SELECT, &new).is_none());
        assert_eq!(engine.middleware_refuses_fx_route(NS, SELECT, None), marked);
        assert!(engine.middleware_refuses_fx_route(NS, SELECT, Some(&path)));
        assert!(
            engine
                .fx_graphs
                .check_route(NS, SELECT, &new, Some(&path), RouteInput::Static)
                .is_err()
        );
        engine
            .router_msg(&proxied, &invoke(SELECT, json!({}), None, None))
            .await
            .unwrap();
        if marked {
            denied(&mut proxied_replies).await;
        } else {
            let Message::InvocationResult {
                result: Some(envelope),
                ..
            } = next_protocol_frame(&mut proxied_replies).await
            else {
                panic!("the proven policy-free handler must not block middleware");
            };
            assert_eq!(envelope["function_id"], SELECT);
        }

        let preview = preview_one(&engine, json!({}));
        assert_eq!(preview["allowed"], !marked);
        engine
            .router_msg(&client, &invoke(SELECT, json!({}), None, None))
            .await
            .unwrap();
        if marked {
            let error = denied(&mut replies).await;
            assert_eq!(preview["error"], json!(error));
            assert!(error.message.starts_with("No current FX policy evidence"));
            assert!(frames.try_recv().is_err());
        } else {
            let (id, reference) = delivery(&mut frames, SELECT, None).await;
            assert!(reference.is_none());
            answer(&engine, &owner, id, SELECT).await;
            assert!(matches!(
                next_protocol_frame(&mut replies).await,
                Message::InvocationResult { error: None, .. }
            ));
        }
        release.send(()).unwrap();
        registration.await.unwrap();
        assert!(engine.fx_graphs.route_evidence(NS, SELECT, &new).is_some());
    }
}
