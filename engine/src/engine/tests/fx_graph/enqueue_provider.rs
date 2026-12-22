// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! An `enqueue` action calls the queue provider for the caller: the limits of the caller hold
//! that call, as they hold a direct one.

use super::*;
use crate::{
    engine::{ENQUEUE_PROVIDER_FUNCTION_ID as PROVIDER, FX_CHECK, Handler},
    fx::WorkerFx,
    protocol::{CallAction, DEFAULT_NAMESPACE, ErrorBody},
    workers::{engine_fn::EngineFunctionsWorker, traits::Worker},
};
use std::sync::atomic::{AtomicUsize, Ordering};

const NS: &str = "shop";
type Inbox = mpsc::Receiver<Outbound>;

fn set_tier(engine: &Engine, worker: &WorkerConnection, effects: Value, unknown: Value) {
    let fx = WorkerFx::parse(&json!({"tiers":[{
        "name":"support-tier", "grade":"declared", "effects":effects, "unknown":unknown
    }]}))
    .unwrap();
    let scope = fx.scope(Some("support"), &worker.id.to_string()).unwrap();
    engine.set_worker_fx(&worker.id, fx, scope);
}

fn reads() -> Value {
    json!({"read":"all","connects":"all"})
}

fn jobs() -> Option<Value> {
    effects(json!([{"kind":"write","name":"queue:Jobs"}]))
}

fn enqueue(target: &str, ns: &str) -> Message {
    let mut message = call(target, Some(ns), None);
    if let Message::InvokeFunction { action, .. } = &mut message {
        *action = Some(CallAction::Enqueue {
            queue: "orders".into(),
        });
    }
    message
}

/// `orders::get` reads and `orders::create` writes.
async fn orders(engine: &Engine) -> (WorkerConnection, Inbox) {
    let (orders, mut rx) = connect(engine, NS).await;
    enable_fx_delivery(&orders);
    for (id, kind) in [("orders::get", "read"), ("orders::create", "write")] {
        let list = effects(json!([{"kind":kind,"name":"orders:Orders"}]));
        register_fx(engine, &orders, &mut rx, id, list).await;
    }
    (orders, rx)
}

/// A queue worker, with the effects that its provider declares.
async fn queue(engine: &Engine, evidence: Option<Value>) -> (WorkerConnection, Inbox) {
    let (queue, mut rx) = connect(engine, NS).await;
    enable_fx_delivery(&queue);
    register_fx(engine, &queue, &mut rx, PROVIDER, evidence).await;
    (queue, rx)
}

/// A provider in the engine's process that counts its jobs.
fn host_provider(engine: &Engine, ns: &str) -> Arc<AtomicUsize> {
    let count = Arc::new(AtomicUsize::new(0));
    let counted = count.clone();
    engine.register_function_handler_ns(
        ns,
        make_request(PROVIDER),
        Handler::new(move |_| {
            counted.fetch_add(1, Ordering::Relaxed);
            async { FunctionResult::Success(None) }
        }),
    );
    count
}

async fn answer(rx: &mut Inbox, target: &str) -> Result<Option<Value>, ErrorBody> {
    let Message::InvocationResult {
        function_id,
        result,
        error,
        ..
    } = next_protocol_frame(rx).await
    else {
        panic!("expected the answer of {target}")
    };
    assert_eq!(function_id, target);
    error.map_or(Ok(result), Err)
}

async fn denied(rx: &mut Inbox, target: &str) -> (ErrorBody, serde_json::Map<String, Value>) {
    let mut error = answer(rx, target).await.expect_err("a refusal");
    assert_eq!(error.code, "FX_DENIED", "{error:?}");
    let details = *error.details.take().expect("details");
    (error, details)
}

/// The job reaches the provider with no path of the caller, and the caller gets its receipt.
async fn queued(
    engine: &Engine,
    (worker, rx): (&WorkerConnection, &mut Inbox),
    replies: &mut Inbox,
    target: &str,
) {
    let Message::InvokeFunction {
        invocation_id: Some(id),
        function_id,
        fx_context: None,
        data,
        ..
    } = next_protocol_frame(rx).await
    else {
        panic!("expected a call of the provider with no path")
    };
    assert_eq!(
        (function_id.as_str(), &data["function_id"]),
        (PROVIDER, &json!(target))
    );
    let reply =
        json!({"type":"invocationresult","invocation_id":id,"function_id":PROVIDER,"result":null});
    let reply = serde_json::from_value(reply).unwrap();
    engine.router_msg(worker, &reply).await.unwrap();
    let receipt = answer(replies, target).await.unwrap().unwrap();
    assert_eq!(receipt["messageReceiptId"], data["messageReceiptId"]);
}

/// Nothing arrives, also after the tasks that the engine started had time to run.
async fn silent(rx: &mut Inbox) {
    let wait = std::time::Duration::from_millis(30);
    let frame = tokio::time::timeout(wait, rx.recv()).await;
    assert!(frame.is_err(), "{frame:?}");
}

#[tokio::test]
async fn a_tier_holds_the_write_of_the_job_as_a_direct_call() {
    ensure_default_meter();
    let engine = Arc::new(Engine::new());
    EngineFunctionsWorker::create(engine.clone(), None)
        .await
        .unwrap()
        .register_functions(engine.clone());
    let (support, mut replies) = connect(&engine, NS).await;
    let (_orders, mut delivered) = orders(&engine).await;
    let (queue, mut inbox) = queue(&engine, jobs()).await;
    set_tier(&engine, &support, reads(), json!([]));

    // The target is allowed. The write of the job is not, and says why as the direct call does.
    let direct = call(PROVIDER, Some(NS), None);
    engine.router_msg(&support, &direct).await.unwrap();
    let direct = denied(&mut replies, PROVIDER).await;
    let get = enqueue("orders::get", NS);
    engine.router_msg(&support, &get).await.unwrap();
    let refused = denied(&mut replies, "orders::get").await;
    assert_eq!(json!([refused.0, refused.1]), json!([direct.0, direct.1]));
    assert_eq!(refused.1["path"], json!([PROVIDER]));
    assert_eq!(
        refused.1["missing"],
        json!([{"kind":"write","name":"queue:Jobs"}])
    );

    // `engine::fx::check` says it before, when it gets the two functions.
    let mut preview = call(FX_CHECK, None, None);
    if let Message::InvokeFunction { data, .. } = &mut preview {
        let calls = ["orders::get", PROVIDER].map(|id| json!({"function_id":id,"namespace":NS}));
        *data = json!({ "calls": calls });
    }
    engine.router_msg(&support, &preview).await.unwrap();
    let preview = answer(&mut replies, FX_CHECK).await.unwrap().unwrap();
    assert_eq!(preview["decisions"][0]["allowed"], json!(true));
    let error = &preview["decisions"][1]["error"];
    assert_eq!(error["message"], json!(refused.0.message));
    assert_eq!(error["details"], json!(refused.1));

    // A refused target is named first.
    let create = enqueue("orders::create", NS);
    engine.router_msg(&support, &create).await.unwrap();
    let (_, details) = denied(&mut replies, "orders::create").await;
    assert_eq!(details["path"], json!(["orders::create"]));

    // Nobody waits for the answer: no job, and no message.
    let mut unanswered = enqueue("orders::get", NS);
    if let Message::InvokeFunction { invocation_id, .. } = &mut unanswered {
        *invocation_id = None;
    }
    engine.router_msg(&support, &unanswered).await.unwrap();
    silent(&mut inbox).await;
    assert!(replies.try_recv().is_err());

    // A tier that grants the write of the queue, and no other write.
    let grants = json!({"read":"all","write":["queue:Jobs"],"connects":"all"});
    set_tier(&engine, &support, grants, json!([]));
    engine.router_msg(&support, &get).await.unwrap();
    queued(&engine, (&queue, &mut inbox), &mut replies, "orders::get").await;
    engine.router_msg(&support, &create).await.unwrap();
    denied(&mut replies, "orders::create").await;
    silent(&mut inbox).await;
    assert!(delivered.try_recv().is_err());
}

#[tokio::test]
async fn a_caller_with_no_tier_queues_also_a_function_with_a_bound() {
    ensure_default_meter();
    let engine = Engine::new();
    let (client, mut replies) = connect(&engine, NS).await;
    let (orders, mut delivered) = orders(&engine).await;
    let mut bounded = registration("orders::list", effects(json!([])));
    if let Message::RegisterFunction { bound, .. } = &mut bounded {
        *bound = Some(json!("read-only"));
    }
    publish_fx(&engine, &orders, &mut delivered, bounded).await;
    let (queue, mut inbox) = queue(&engine, jobs()).await;
    // The bound limits the function when it runs, not the caller that queues it.
    for target in ["orders::create", "orders::list"] {
        let message = enqueue(target, NS);
        engine.router_msg(&client, &message).await.unwrap();
        queued(&engine, (&queue, &mut inbox), &mut replies, target).await;
    }
}

#[tokio::test]
async fn a_provider_with_no_effects_needs_an_unknown_grant() {
    ensure_default_meter();
    let engine = Engine::new();
    let (support, mut replies) = connect(&engine, NS).await;
    let (_orders, _delivered) = orders(&engine).await;
    let (queue, mut inbox) = queue(&engine, None).await;
    let get = enqueue("orders::get", NS);

    set_tier(
        &engine,
        &support,
        json!({"read":"all","write":"all","connects":"all"}),
        json!([]),
    );
    engine.router_msg(&support, &get).await.unwrap();
    let (error, details) = denied(&mut replies, "orders::get").await;
    assert!(error.message.contains(PROVIDER), "{error:?}");
    assert_eq!(details["path"], json!([PROVIDER]));
    silent(&mut inbox).await;

    set_tier(&engine, &support, reads(), json!([PROVIDER]));
    engine.router_msg(&support, &get).await.unwrap();
    queued(&engine, (&queue, &mut inbox), &mut replies, "orders::get").await;
}

#[tokio::test]
async fn a_provider_on_an_older_sdk_is_refused_as_on_a_direct_call() {
    ensure_default_meter();
    let engine = Engine::new();
    let (support, mut replies) = connect(&engine, NS).await;
    let (_orders, _delivered) = orders(&engine).await;
    let (old, mut inbox) = connect(&engine, NS).await;
    register(&engine, &old, PROVIDER, None).await;
    set_tier(&engine, &support, reads(), json!("all"));
    for (message, target) in [
        (call(PROVIDER, Some(NS), None), PROVIDER),
        (enqueue("orders::get", NS), "orders::get"),
    ] {
        engine.router_msg(&support, &message).await.unwrap();
        let (_, details) = denied(&mut replies, target).await;
        assert_eq!(details["function_id"], json!(PROVIDER));
        assert_eq!(details["required_feature"], json!("fx.context.v1"));
    }
    silent(&mut inbox).await;
}

#[tokio::test]
async fn a_tier_does_not_change_the_error_of_a_missing_provider() {
    ensure_default_meter();
    let engine = Engine::new();
    let (support, mut replies) = connect(&engine, NS).await;
    let (_orders, _delivered) = orders(&engine).await;
    set_tier(&engine, &support, reads(), json!([]));
    let get = enqueue("orders::get", NS);

    engine.router_msg(&support, &get).await.unwrap();
    let error = answer(&mut replies, "orders::get").await.unwrap_err();
    assert_eq!(error.code, "enqueue_error");
    assert!(error.message.contains("No queue provider is installed"));

    // A provider in `default` is not the one of this namespace.
    let legacy = host_provider(&engine, DEFAULT_NAMESPACE);
    engine.router_msg(&support, &get).await.unwrap();
    let error = answer(&mut replies, "orders::get").await.unwrap_err();
    assert_eq!(error.code, "enqueue_error");
    assert!(error.message.contains("namespace-aware release"));
    assert_eq!(legacy.load(Ordering::Relaxed), 0);
}

#[tokio::test]
async fn the_tier_of_the_first_caller_holds_a_job_of_a_later_function() {
    ensure_default_meter();
    let engine = Engine::new();
    let (support, mut replies) = connect(&engine, NS).await;
    let (_orders, _delivered) = orders(&engine).await;
    let (helper, mut at_helper) = connect(&engine, NS).await;
    enable_fx_delivery(&helper);
    register_fx(
        &engine,
        &helper,
        &mut at_helper,
        "helper::run",
        effects(json!([])),
    )
    .await;
    let (queue, mut inbox) = queue(&engine, jobs()).await;

    let grants = json!({"read":"all","write":["queue"],"connects":"all"});
    for (tier, allowed) in [(reads(), false), (grants, true)] {
        set_tier(&engine, &support, tier, json!([]));
        let run = call("helper::run", Some(NS), None);
        engine.router_msg(&support, &run).await.unwrap();
        let Message::InvokeFunction {
            invocation_id: Some(delivery),
            fx_context: reference @ Some(_),
            ..
        } = next_protocol_frame(&mut at_helper).await
        else {
            panic!("expected a restricted delivery")
        };
        let mut child = enqueue("orders::get", NS);
        if let Message::InvokeFunction { fx_context, .. } = &mut child {
            *fx_context = reference;
        }
        engine.router_msg(&helper, &child).await.unwrap();
        if allowed {
            queued(&engine, (&queue, &mut inbox), &mut at_helper, "orders::get").await;
        } else {
            let (_, details) = denied(&mut at_helper, "orders::get").await;
            assert_eq!(details["tier_from"], json!({"worker":"support"}));
            assert_eq!(details["path"], json!(["helper::run", PROVIDER]));
            silent(&mut inbox).await;
        }
        let done = json!({"type":"invocationresult","invocation_id":delivery,"function_id":"helper::run","result":true});
        let done = serde_json::from_value(done).unwrap();
        engine.router_msg(&helper, &done).await.unwrap();
        answer(&mut replies, "helper::run").await.unwrap();
    }
}

/// The engine calls the provider in a task: another one can take its place before that.
#[tokio::test]
async fn the_provider_that_was_checked_is_the_one_that_is_called() {
    ensure_default_meter();
    let engine = Engine::new();
    let (support, mut replies) = connect(&engine, NS).await;
    let (_orders, _delivered) = orders(&engine).await;
    set_tier(&engine, &support, reads(), json!([]));
    let get = enqueue("orders::get", NS);

    engine.router_msg(&support, &get).await.unwrap();
    let late = host_provider(&engine, NS);
    let error = answer(&mut replies, "orders::get").await.unwrap_err();
    assert!(error.message.contains("No queue provider is installed"));
    assert_eq!(late.load(Ordering::Relaxed), 0);

    engine.router_msg(&support, &get).await.unwrap();
    let next = host_provider(&engine, NS);
    answer(&mut replies, "orders::get").await.unwrap();
    assert_eq!(late.load(Ordering::Relaxed), 1);
    assert_eq!(next.load(Ordering::Relaxed), 0);
}

/// A rule that reads the payload gets the input of the provider, not the data of the caller.
#[tokio::test]
async fn a_function_reference_of_the_provider_is_read_in_its_own_input() {
    ensure_default_meter();
    let engine = Engine::new();
    let (support, mut replies) = connect(&engine, NS).await;
    let (_orders, _delivered) = orders(&engine).await;
    let (queue, mut inbox) = connect(&engine, NS).await;
    enable_fx_delivery(&queue);
    let mut provider = registration(PROVIDER, jobs());
    if let Message::RegisterFunction { request_format, .. } = &mut provider {
        *request_format = Some(
            json!({"type":"object","required":["function_id"],"properties":{
                "function_id":{"type":"string","x-iii-function-ref":true}
            }}),
        );
    }
    publish_fx(&engine, &queue, &mut inbox, provider).await;
    let grants = json!({"read":"all","write":["queue:Jobs"],"connects":"all"});
    set_tier(&engine, &support, grants, json!([]));
    let get = enqueue("orders::get", NS);
    engine.router_msg(&support, &get).await.unwrap();
    queued(&engine, (&queue, &mut inbox), &mut replies, "orders::get").await;
}
