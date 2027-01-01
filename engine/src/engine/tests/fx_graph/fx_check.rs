// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

use super::*;
use crate::{
    engine::{EngineTrait, FX_CHECK, FxCheckInput, Handler},
    fx::{WorkerFx, context::FxReference},
    observer::InvocationCtx,
    protocol::FEATURE_FX_CONTEXT_V1,
    workers::{calls_record::CallsRecordWorker, engine_fn::EngineFunctionsWorker, traits::Worker},
};
use std::sync::atomic::{AtomicUsize, Ordering};
use uuid::Uuid;

async fn engine() -> Arc<Engine> {
    ensure_default_meter();
    let engine = Arc::new(Engine::new());
    EngineFunctionsWorker::create(engine.clone(), None)
        .await
        .unwrap()
        .register_functions(engine.clone());
    engine
}

fn effect_set(engine: &Engine, worker: &WorkerConnection, name: &str, effects: Value) -> Value {
    let block = json!({"name": name, "grade": "declared", "effects": effects});
    let fx = WorkerFx::parse(&json!({"allowed_effects": [&block]})).unwrap();
    let scope = fx.scope(Some(name), &worker.id.to_string()).unwrap();
    engine.set_worker_fx(&worker.id, fx, scope);
    json!({"origin": {"worker": name}, "allowed_effects": [block]})
}

fn query(
    input: Value,
    reference: Option<FxReference>,
    caller: Option<(&str, &WorkerConnection)>,
) -> Message {
    let mut frame = call(FX_CHECK, Some(DEFAULT_NAMESPACE), caller);
    if let Message::InvokeFunction {
        data, fx_context, ..
    } = &mut frame
    {
        *data = input;
        *fx_context = reference;
    }
    frame
}

async fn result(rx: &mut mpsc::Receiver<Outbound>) -> Result<Value, Value> {
    match next_protocol_frame(rx).await {
        Message::InvocationResult {
            result: Some(value),
            error: None,
            ..
        } => Ok(value),
        Message::InvocationResult {
            error: Some(error), ..
        } => Err(json!(error)),
        _ => panic!("expected invocation result"),
    }
}

async fn answer(engine: &Engine, worker: &WorkerConnection, invocation_id: Uuid, target: &str) {
    let frame = serde_json::from_value(json!({
        "type": "invocationresult", "invocation_id": invocation_id, "function_id": target, "result": true
    })).unwrap();
    engine.router_msg(worker, &frame).await.unwrap();
}

#[tokio::test]
async fn empty_query_reports_held_scopes_and_exposes_wire_schemas() {
    let engine = engine().await;
    let (worker, mut rx) = connect(&engine, "shop").await;
    let scope = effect_set(
        &engine,
        &worker,
        "reader",
        json!({"read": "all", "connects": "all"}),
    );
    let expected = json!({"scopes": [scope], "decisions": []});
    for input in [json!({}), json!({"calls": []})] {
        engine
            .router_msg(&worker, &query(input, None, None))
            .await
            .unwrap();
        assert_eq!(result(&mut rx).await.unwrap(), expected);
    }

    // A trusted connection context with no inherited delivery still sees its
    // current effect set. A payload stamp by itself must not identify a worker.
    let internal = engine
        .call(
            crate::engine::Cause::unknown(),
            FX_CHECK,
            json!({"_caller_worker_id": worker.id}),
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(internal, json!({"scopes": [], "decisions": []}));
    let ctx = Arc::new(InvocationCtx::from_connection(
        worker.id,
        engine.worker_registry.clone(),
        None,
        None,
    ));
    let input = serde_json::from_value(json!({})).unwrap();
    assert_eq!(
        InvocationCtx::scope(ctx, async { json!(engine.fx_check(input, None).unwrap()) }).await,
        expected
    );

    let listed = engine
        .call(
            crate::engine::Cause::unknown(),
            "engine::functions::info",
            json!({"function_id": FX_CHECK}),
        )
        .await
        .unwrap()
        .unwrap();
    let request = &listed["request_schema"];
    let response = &listed["response_schema"];
    assert_eq!(request["properties"]["calls"]["type"], "array");
    assert_eq!(request["properties"]["calls"]["maxItems"], 256);
    assert_eq!(
        request["definitions"]["FxCheckCall"]["required"],
        json!(["function_id"])
    );
    assert!(
        request["definitions"]["FxCheckCall"]["properties"]
            .get("payload")
            .is_some()
    );
    let required = response["required"].as_array().unwrap();
    assert_eq!(required.len(), 2);
    assert!(required.contains(&json!("scopes")) && required.contains(&json!("decisions")));
}

#[tokio::test]
async fn call_limit_is_inclusive_and_oversize_has_no_side_effects() {
    let engine = engine().await;
    let (caller, mut replies) = connect(&engine, "shop").await;
    let (host, mut deliveries) = connect(&engine, "shop").await;
    enable_fx_delivery(&host);
    effect_set(
        &engine,
        &caller,
        "reader",
        json!({"read": "all", "connects": "all"}),
    );
    register_fx(
        &engine,
        &host,
        &mut deliveries,
        "orders::get",
        effects(json!([])),
    )
    .await;
    let recorder = CallsRecordWorker::create(engine.clone(), None)
        .await
        .unwrap();
    recorder.initialize().await.unwrap();
    let cursor = engine.calls.events(0).next;
    let graph = engine.fx_graphs.snapshot("shop").unwrap();

    let target = json!({"function_id": "orders::get", "namespace": "shop"});
    let mut calls = vec![target.clone(); 255];
    calls.push(json!({"function_id": "orders::get"}));
    engine
        .router_msg(&caller, &query(json!({"calls": calls}), None, None))
        .await
        .unwrap();
    let preview = result(&mut replies).await.unwrap();
    let decisions = preview["decisions"].as_array().unwrap();
    assert_eq!(decisions.len(), 256);
    assert!(decisions[..255].iter().all(|decision| {
        decision["function_id"] == "orders::get"
            && decision["namespace"] == "shop"
            && decision["allowed"] == true
    }));
    assert_eq!(decisions[255]["namespace"], DEFAULT_NAMESPACE);
    assert_eq!(decisions[255]["error"]["code"], "function_not_found");

    calls.push(target);
    let oversize = json!({"calls": calls});
    // A malformed first entry must not take precedence over the known array size.
    calls[0] = json!({});
    for input in [oversize, json!({"calls": calls})] {
        engine
            .router_msg(&caller, &query(input, None, None))
            .await
            .unwrap();
        let error = result(&mut replies).await.unwrap_err();
        assert_eq!(error["code"], "deserialization_error");
        assert!(error["message"].as_str().unwrap().contains(
            "calls must contain at most 256 entries; split the request into smaller batches"
        ));
    }
    assert!(deliveries.try_recv().is_err());
    let events = engine.calls.events(cursor);
    assert!(events.events.is_empty());
    assert_eq!(events.next, cursor);
    assert!(Arc::ptr_eq(
        &graph,
        &engine.fx_graphs.snapshot("shop").unwrap()
    ));
}

#[test]
fn streaming_deserialization_does_not_parse_an_extra_call() {
    let calls = r#"{"function_id":"orders::get"},"#.repeat(256);
    let input = format!(r#"{{"calls":[{calls}null]}}"#);
    let error = serde_json::from_str::<FxCheckInput>(&input).err().unwrap();
    assert!(
        error
            .to_string()
            .contains("calls must contain at most 256 entries")
    );
}

#[tokio::test]
async fn namespaced_preview_matches_dispatch_without_learning_or_delivering() {
    let engine = engine().await;
    let (caller, mut replies) = connect(&engine, "shop").await;
    let (host, mut deliveries) = connect(&engine, "shop").await;
    let (other, mut default_deliveries) = connect(&engine, DEFAULT_NAMESPACE).await;
    enable_fx_delivery(&host);
    let scope = effect_set(
        &engine,
        &caller,
        "reader",
        json!({"read": "all", "connects": "all"}),
    );
    register(&engine, &caller, "app::entry", effects(json!([]))).await;
    let read_id = register_fx(
        &engine,
        &host,
        &mut deliveries,
        "orders::get",
        effects(json!([{"kind":"read", "name":"orders:Order"}])),
    )
    .await;
    let writes = effects(json!([{"kind":"write", "name":"orders:Order"}]));
    register_fx(
        &engine,
        &host,
        &mut deliveries,
        "orders::put",
        writes.clone(),
    )
    .await;
    register(&engine, &other, "orders::put", writes).await;
    let hosted_calls = Arc::new(AtomicUsize::new(0));
    let counted = hosted_calls.clone();
    engine.register_function_handler_ns(
        "shop",
        make_request("app::hosted"),
        Handler::new(move |_| {
            counted.fetch_add(1, Ordering::Relaxed);
            async { FunctionResult::Success(Some(json!(true))) }
        }),
    );
    let recorder = CallsRecordWorker::create(engine.clone(), None)
        .await
        .unwrap();
    recorder.initialize().await.unwrap();
    let cursor = engine.calls.events(0).next;
    let handler = engine.functions.get_handler("shop", "app::hosted").unwrap();
    let graph = engine.fx_graphs.snapshot("shop").unwrap();
    let calls = json!({"calls": [
        {"function_id":"orders::get", "namespace":"shop", "payload":{"opaque":"never-return-this"}},
        {"function_id":"orders::put", "namespace":"shop"},
        {"function_id":"orders::get"},
        {"function_id":"orders::get", "namespace":"  "},
        {"function_id":"app::hosted", "namespace":"shop"},
    ]});
    engine
        .router_msg(&caller, &query(calls, None, Some(("app::entry", &other))))
        .await
        .unwrap();
    let preview = result(&mut replies).await.unwrap();
    assert_eq!(preview["scopes"], json!([scope]));
    let decisions = preview["decisions"].as_array().unwrap();
    assert_eq!(
        decisions[0],
        json!({"function_id":"orders::get", "namespace":"shop", "allowed":true})
    );
    assert_eq!(
        decisions[1]["error"]["details"]["path"],
        json!(["orders::put"])
    );
    assert_eq!(
        decisions[1]["error"]["details"]["graph_version"],
        graph.version()
    );
    assert_eq!(decisions[2]["namespace"], DEFAULT_NAMESPACE);
    assert_eq!(decisions[2]["error"]["code"], "function_not_found");
    assert_eq!(
        decisions[3]["error"]["code"],
        crate::protocol::INVALID_NAMESPACE
    );
    assert_eq!(decisions[4]["allowed"], true);
    assert!(!preview.to_string().contains("never-return-this"));
    assert!(engine.calls.events(cursor).events.is_empty());
    assert!(
        !engine
            .observers
            .options(DEFAULT_NAMESPACE, FX_CHECK)
            .observable
    );
    assert!(Arc::ptr_eq(
        &graph,
        &engine.fx_graphs.snapshot("shop").unwrap()
    ));
    assert!(Arc::ptr_eq(
        &handler,
        &engine.functions.get_handler("shop", "app::hosted").unwrap()
    ));
    assert_eq!(hosted_calls.load(Ordering::Relaxed), 0);
    assert!(deliveries.try_recv().is_err() && default_deliveries.try_recv().is_err());

    engine
        .router_msg(&caller, &call("orders::get", None, None))
        .await
        .unwrap();
    assert_eq!(
        result(&mut replies).await.unwrap_err(),
        decisions[2]["error"]
    );

    engine
        .router_msg(&caller, &call("orders::put", Some("shop"), None))
        .await
        .unwrap();
    assert_eq!(
        result(&mut replies).await.unwrap_err(),
        decisions[1]["error"]
    );
    engine
        .router_msg(&caller, &call("orders::get", Some("shop"), None))
        .await
        .unwrap();
    let Message::InvokeFunction {
        invocation_id: Some(delivery),
        fx_context: Some(_),
        publication_id: Some(stamp),
        ..
    } = next_protocol_frame(&mut deliveries).await
    else {
        panic!("expected restricted delivery")
    };
    assert_eq!(stamp, read_id);
    answer(&engine, &host, delivery, "orders::get").await;
    assert_eq!(result(&mut replies).await.unwrap(), decisions[0]["allowed"]);
}

#[tokio::test]
async fn anchored_parent_path_intersects_effect_sets_and_uses_hop_not_entry() {
    let engine = engine().await;
    let ns = "shop";
    let (root, mut root_replies) = connect(&engine, ns).await;
    let (helper, mut helper_rx) = connect(&engine, ns).await;
    let (target, mut target_rx) = connect(&engine, ns).await;
    for worker in [&helper, &target] {
        enable_fx_delivery(worker);
    }
    let root_scope = effect_set(
        &engine,
        &root,
        "root",
        json!({"read":"all", "connects":"all"}),
    );
    let helper_scope = effect_set(
        &engine,
        &helper,
        "helper",
        json!({"write":"all", "connects":"all"}),
    );
    register_fx(
        &engine,
        &helper,
        &mut helper_rx,
        "helper::run",
        effects(json!([])),
    )
    .await;
    register_fx(
        &engine,
        &target,
        &mut target_rx,
        "orders::put",
        effects(json!([{"kind":"write", "name":"orders:Order"}])),
    )
    .await;
    register_fx(
        &engine,
        &target,
        &mut target_rx,
        "orders::chain",
        effects(json!([{"kind":"call", "function":"orders::put"}])),
    )
    .await;
    let input = json!({"calls":[{"function_id":"orders::chain", "namespace":ns}, {"function_id":"orders::put", "namespace":ns}]});
    engine
        .router_msg(&helper, &query(input.clone(), None, None))
        .await
        .unwrap();
    assert_eq!(
        result(&mut helper_rx).await.unwrap()["decisions"][0]["allowed"],
        true
    );
    engine
        .router_msg(&root, &query(input.clone(), None, None))
        .await
        .unwrap();
    assert_eq!(
        result(&mut root_replies).await.unwrap()["decisions"][0]["allowed"],
        false,
        "an entry joins its descendants"
    );
    engine
        .router_msg(&root, &call("helper::run", Some(ns), None))
        .await
        .unwrap();
    let Message::InvokeFunction {
        invocation_id: Some(parent),
        fx_context: Some(reference),
        ..
    } = next_protocol_frame(&mut helper_rx).await
    else {
        panic!("expected parent delivery")
    };
    engine
        .router_msg(
            &helper,
            &query(input, Some(reference), Some(("helper::run", &helper))),
        )
        .await
        .unwrap();
    let preview = result(&mut helper_rx).await.unwrap();
    assert_eq!(preview["scopes"], json!([root_scope, helper_scope]));
    assert_eq!(
        preview["decisions"][0]["allowed"], true,
        "a hop does not join its descendants"
    );
    assert_eq!(
        preview["decisions"][1]["error"]["details"]["path"],
        json!(["helper::run", "orders::put"])
    );
    assert_eq!(
        preview["decisions"][1]["error"]["details"]["effect_set_from"],
        json!({"worker":"root"})
    );
    let mut real = call("orders::put", Some(ns), None);
    if let Message::InvokeFunction { fx_context, .. } = &mut real {
        *fx_context = Some(reference);
    }
    engine.router_msg(&helper, &real).await.unwrap();
    assert_eq!(
        result(&mut helper_rx).await.unwrap_err(),
        preview["decisions"][1]["error"]
    );
    assert!(target_rx.try_recv().is_err());
    answer(&engine, &helper, parent, "helper::run").await;
}

#[tokio::test]
async fn private_and_rbac_refusals_do_not_expose_policy_evidence() {
    let engine = engine().await;
    let (tx, mut replies) = mpsc::channel(32);
    let mut session = super::super::session_with_hooks(None, None);
    session.forbidden_functions.push("orders::forbidden".into());
    let caller = WorkerConnection::with_session(tx, session);
    engine.worker_registry.register_worker(caller.clone());
    let (host, mut host_rx) = connect(&engine, DEFAULT_NAMESPACE).await;
    effect_set(
        &engine,
        &caller,
        "reader",
        json!({"read":"all", "connects":"all"}),
    );
    let private = serde_json::from_value(json!({
        "type": "registerfunction", "id": "orders::private", "private": true,
        "effects": effects(json!([{"kind":"write", "name":"orders:Order"}]))
    }))
    .unwrap();
    engine.router_msg(&host, &private).await.unwrap();
    register(&engine, &host, "orders::forbidden", None).await;
    let calls =
        json!({"calls":[{"function_id":"orders::private"}, {"function_id":"orders::forbidden"}]});
    engine
        .router_msg(&caller, &query(calls, None, None))
        .await
        .unwrap();
    let preview = result(&mut replies).await.unwrap();
    for (index, target) in ["orders::private", "orders::forbidden"]
        .into_iter()
        .enumerate()
    {
        let decision = &preview["decisions"][index];
        assert_eq!(decision["allowed"], false);
        assert_eq!(decision["error"]["code"], crate::protocol::FORBIDDEN);
        assert!(decision["error"].get("details").is_none());
        engine
            .router_msg(&caller, &call(target, None, None))
            .await
            .unwrap();
        assert_eq!(result(&mut replies).await.unwrap_err(), decision["error"]);
    }
    assert!(host_rx.try_recv().is_err());
}

#[tokio::test]
async fn preview_reports_legacy_and_external_transport_only_for_restricted_deliveries() {
    use crate::engine::{
        InvocationKind,
        fx_graph::{PUBLICATION, WorkerPublication},
    };
    let engine = engine().await;
    let ns = "shop";
    let (caller, mut replies) = connect(&engine, ns).await;
    let (host, mut host_rx) = connect(&engine, ns).await;
    register(&engine, &host, "orders::legacy", effects(json!([]))).await;
    let external = "orders::external";
    engine.function_owners.insert(
        (ns.into(), external.into()),
        (host.id, InvocationKind::External),
    );
    PUBLICATION.sync_scope(
        WorkerPublication {
            publication_id: None,
            policy: None,
            namespace: ns.into(),
            function_id: external.into(),
            owner: host.id,
            kind: InvocationKind::External,
            effects: None,
        },
        || {
            engine.register_function_handler_ns(
                ns,
                make_request(external),
                Handler::new(|_| async {
                    panic!("preview and restricted dispatch must not run the callback")
                }),
            )
        },
    );
    let calls = json!({"calls":[{"function_id":"orders::legacy", "namespace":ns}, {"function_id":external, "namespace":ns}]});
    engine
        .router_msg(&caller, &query(calls.clone(), None, None))
        .await
        .unwrap();
    let preview = result(&mut replies).await.unwrap();
    assert_eq!(preview["scopes"], json!([]));
    for index in 0..2 {
        assert_eq!(preview["decisions"][index]["allowed"], true);
    }
    let fx = WorkerFx::parse(&json!({"allowed_effects":[{"name":"reader","grade":"declared","effects":{"connects":"all"},"unknown":"all"}]})).unwrap();
    engine.set_worker_fx(
        &caller.id,
        fx.clone(),
        fx.scope(Some("reader"), &caller.id.to_string()).unwrap(),
    );
    engine
        .router_msg(&caller, &query(calls, None, None))
        .await
        .unwrap();
    let preview = result(&mut replies).await.unwrap();
    assert_eq!(
        preview["decisions"][0]["error"]["details"]["required_feature"],
        FEATURE_FX_CONTEXT_V1
    );
    assert_eq!(
        preview["decisions"][1]["error"]["message"],
        "HTTP worker transport cannot carry a restricted delivery context"
    );
    for (index, target) in ["orders::legacy", external].into_iter().enumerate() {
        engine
            .router_msg(&caller, &call(target, Some(ns), None))
            .await
            .unwrap();
        assert_eq!(
            result(&mut replies).await.unwrap_err(),
            preview["decisions"][index]["error"]
        );
    }
    assert!(host_rx.try_recv().is_err());
}

#[tokio::test]
async fn only_engine_owned_and_private_host_routes_bypass_middleware() {
    let engine = engine().await;
    let (tx, mut replies) = mpsc::channel(32);
    let mut session = super::super::session_with_hooks(None, None);
    Arc::make_mut(&mut session.config).middleware_function_id = Some("test::middleware".into());
    let caller = WorkerConnection::with_session(tx, session);
    engine.worker_registry.register_worker(caller.clone());
    enable_fx_delivery(&caller);
    let (worker, _rx) = connect(&engine, DEFAULT_NAMESPACE).await;
    register(&engine, &worker, "engine::worker-probe", effects(json!([]))).await;
    for id in ["engine::hosted-probe", "test::middleware"] {
        engine.register_function_handler(
            make_request(id),
            Handler::new(|_| async { panic!("preview must not run any handler") }),
        );
    }
    let private = serde_json::from_value(json!({
        "type":"registerfunction", "id":"test::private", "private":true,
        "effects": effects(json!([]))
    }))
    .unwrap();
    publish_fx(&engine, &caller, &mut replies, private).await;
    assert!(
        engine
            .observers
            .options(DEFAULT_NAMESPACE, "test::private")
            .private
    );
    let input = json!({"calls":[
        {"function_id":"engine::hosted-probe"}, {"function_id":"engine::worker-probe"},
        {"function_id":"test::private"}
    ]});
    engine
        .router_msg(&caller, &query(input.clone(), None, None))
        .await
        .unwrap();
    let preview = result(&mut replies).await.unwrap();
    assert_eq!(
        preview["decisions"][1]["error"]["code"],
        "route_undetermined"
    );
    effect_set(
        &engine,
        &caller,
        "reader",
        json!({"read":"all", "connects":"all"}),
    );
    engine
        .router_msg(&caller, &query(input, None, None))
        .await
        .unwrap();
    let preview = result(&mut replies).await.unwrap();
    assert_eq!(preview["decisions"][0]["allowed"], true);
    assert_eq!(preview["decisions"][2]["allowed"], true);
    engine
        .router_msg(&caller, &call("engine::worker-probe", None, None))
        .await
        .unwrap();
    assert_eq!(
        result(&mut replies).await.unwrap_err(),
        preview["decisions"][1]["error"]
    );
}

/// The preview, `engine::functions::info` and dispatch agree on a function in a
/// namespace other than `default` that calls functions the engine hosts there.
#[tokio::test]
async fn preview_info_and_dispatch_agree_on_a_call_to_an_engine_function() {
    let engine = engine().await;
    let (caller, mut replies) = connect(&engine, "shop").await;
    let (host, mut deliveries) = connect(&engine, "shop").await;
    enable_fx_delivery(&host);
    effect_set(
        &engine,
        &caller,
        "reader",
        json!({"read": "all", "connects": "all"}),
    );
    register_fx(
        &engine,
        &host,
        &mut deliveries,
        "app::claim",
        effects(json!([
            {"kind":"read", "name":"app:Entry"},
            {"kind":"call", "function":"engine::workers::list"},
            {"kind":"call", "function":"engine::functions::info"},
        ])),
    )
    .await;

    let calls = json!({"calls": [{"function_id":"app::claim", "namespace":"shop"}]});
    engine
        .router_msg(&caller, &query(calls, None, None))
        .await
        .unwrap();
    let preview = result(&mut replies).await.unwrap();
    assert_eq!(
        preview["decisions"],
        json!([{"function_id":"app::claim", "namespace":"shop", "allowed":true}])
    );
    let info = engine
        .call(
            crate::engine::Cause::unknown(),
            "engine::functions::info",
            json!({"function_id": "app::claim", "namespace": "shop"}),
        )
        .await
        .unwrap()
        .unwrap();
    // The function's own grade; before the fix the preview found `unknown`.
    assert_eq!(info["grade"], "confirmed");
    let view = view(&engine, "shop", "app::claim").unwrap();
    assert_eq!(view.entry.effective_grade(), EarnedGrade::Confirmed);
    assert!(view.entry.unknown().is_empty());

    engine
        .router_msg(&caller, &call("app::claim", Some("shop"), None))
        .await
        .unwrap();
    assert!(matches!(
        next_protocol_frame(&mut deliveries).await,
        Message::InvokeFunction { function_id, .. } if function_id == "app::claim"
    ));
}

/// `call` through `engine::fx::call`, with these limits.
fn asking(mut call: Message, limits: &Value) -> Message {
    if let Message::InvokeFunction {
        function_id,
        namespace,
        data,
        ..
    } = &mut call
    {
        *data = json!({
            "function_id": function_id, "namespace": namespace, "payload": data,
            "allowed_effects": limits,
        });
        *function_id = "engine::fx::call".into();
        *namespace = None;
    }
    call
}

/// What a caller puts on one call holds for what the call leads to, and comes on top of what the
/// caller is under.
#[tokio::test]
async fn limits_on_one_call_hold_for_every_call_from_it() {
    let engine = engine().await;
    let ns = "shop";
    let (agent, mut replies) = connect(&engine, ns).await;
    let (host, mut inbox) = connect(&engine, ns).await;
    enable_fx_delivery(&host);
    enable_fx_delivery(&agent);
    for (id, list) in [
        (
            "orders::get",
            json!([{"kind":"read", "name":"orders:Order"}]),
        ),
        (
            "orders::put",
            json!([{"kind":"write", "name":"orders:Order"}]),
        ),
    ] {
        register_fx(&engine, &host, &mut inbox, id, effects(list)).await;
    }
    let look = json!([{"name": "look", "grade": "declared", "effects": {"read": "all", "connects": "all"}}]);

    let put = call("orders::put", Some(ns), None);
    engine
        .router_msg(&agent, &asking(put.clone(), &look))
        .await
        .unwrap();
    let refused = result(&mut replies).await.unwrap_err();
    assert_eq!(refused["code"], "FX_DENIED");
    assert!(refused.to_string().contains("look"), "{refused}");

    let get = call("orders::get", Some(ns), None);
    engine
        .router_msg(&agent, &asking(get.clone(), &look))
        .await
        .unwrap();
    let Message::InvokeFunction {
        invocation_id: Some(delivery),
        fx_context: Some(within),
        ..
    } = next_protocol_frame(&mut inbox).await
    else {
        panic!("expected a delivery with limits")
    };

    // What runs under them cannot do more, with limits of its own or with none.
    let more = json!([{"name": "more", "grade": "declared",
        "effects": {"read": "all", "write": "all", "connects": "all"}}]);
    for mut put in [put.clone(), asking(put.clone(), &more)] {
        if let Message::InvokeFunction { fx_context, .. } = &mut put {
            *fx_context = Some(within);
        }
        engine.router_msg(&host, &put).await.unwrap();
        let refused = result(&mut inbox).await.unwrap_err();
        assert_eq!(refused["code"], "FX_DENIED");
        assert!(refused.to_string().contains("look"), "{refused}");
    }
    answer(&engine, &host, delivery, "orders::get").await;
    assert_eq!(result(&mut replies).await.unwrap(), true);

    // The next call has none.
    engine.router_msg(&agent, &put).await.unwrap();
    assert!(matches!(
        next_protocol_frame(&mut inbox).await,
        Message::InvokeFunction {
            fx_context: None,
            ..
        }
    ));

    // What only tells about the mesh is within any limits, and no other function of the engine is.
    // `engine::fx::check` says so too.
    for (id, allowed) in [
        ("engine::workers::list", true),
        ("engine::fx::seal::arm", false),
    ] {
        let input = json!({"allowed_effects": look, "calls": [{"function_id": id}]});
        engine
            .router_msg(&agent, &query(input, None, None))
            .await
            .unwrap();
        let said = result(&mut replies).await.unwrap()["decisions"][0].clone();
        assert_eq!(said["allowed"], allowed, "{said}");
        let call = call(id, Some(DEFAULT_NAMESPACE), None);
        engine
            .router_msg(&agent, &asking(call, &look))
            .await
            .unwrap();
        match result(&mut replies).await {
            Ok(_) => assert!(allowed),
            Err(error) => assert_eq!(error, said["error"]),
        }
    }

    engine
        .router_msg(&agent, &asking(get, &json!([])))
        .await
        .unwrap();
    assert_eq!(
        result(&mut replies).await.unwrap_err()["code"],
        "INVALID_ARGUMENTS"
    );
    // One in another: both hold, whichever is outside.
    for (outer, inner) in [(&look, &more), (&more, &look)] {
        let put = asking(asking(put.clone(), inner), outer);
        engine.router_msg(&agent, &put).await.unwrap();
        let refused = result(&mut replies).await.unwrap_err();
        assert!(refused.to_string().contains("look"), "{refused}");
    }
}
