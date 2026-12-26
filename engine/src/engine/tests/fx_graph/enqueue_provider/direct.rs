// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! A direct call of the queue provider: the limits of the caller hold the function that the job
//! names, as they do for an `enqueue` action.

use super::*;

/// The input that the engine gives to the provider.
fn job(target: &str) -> Value {
    json!({
        "queue": "orders", "function_id": target, "namespace": NS, "data": {},
        "messageReceiptId": "r-1", "traceparent": null, "baggage": null
    })
}

fn direct(input: Value) -> Message {
    let mut message = call(PROVIDER, Some(NS), None);
    if let Message::InvokeFunction { data, .. } = &mut message {
        *data = input;
    }
    message
}

/// The write of the job, and each read.
fn queues() -> Value {
    json!({"read":"all","write":["queue:Jobs"],"connects":"all"})
}

/// The function of the job that arrives at the provider. An event comes as an encoded frame.
async fn arrives(queue: &mut Queue) -> Value {
    let wait = std::time::Duration::from_secs(5);
    let frame = loop {
        let frame = tokio::time::timeout(wait, queue.inbox.recv()).await;
        if let Some(message) = frame.expect("a job").expect("open").into_message() {
            break message;
        }
    };
    let Message::InvokeFunction {
        function_id, data, ..
    } = frame
    else {
        panic!("expected a call of the provider: {frame:?}")
    };
    assert_eq!(function_id, PROVIDER);
    data["function_id"].clone()
}

/// A tier with these effects, `orders`, and a queue worker.
async fn caller(engine: &Engine, effects: Value) -> (WorkerConnection, Inbox, Queue) {
    let (support, replies) = connect(engine, NS).await;
    set_tier(engine, &support, effects, json!([]));
    let (_orders, _delivered) = orders(engine).await;
    let queue = queue(engine, jobs()).await;
    (support, replies, queue)
}

/// The provider does not get the call. The answer: the error of the engine, with its details.
async fn refused(
    engine: &Engine,
    worker: &WorkerConnection,
    replies: &mut Inbox,
    queue: &mut Queue,
    message: &Message,
) -> Value {
    engine.router_msg(worker, message).await.unwrap();
    silent(&mut queue.inbox).await;
    let Message::InvokeFunction { function_id, .. } = message else {
        unreachable!()
    };
    json!(answer(replies, function_id).await.unwrap_err())
}

#[tokio::test]
async fn a_direct_call_checks_the_named_function_as_the_action_does() {
    ensure_default_meter();
    let engine = Engine::new();
    let (support, mut replies, mut queue) = caller(&engine, queues()).await;
    let (host, mut inbox) = connect(&engine, NS).await;
    for (worker, replies, id) in [
        (&host, &mut inbox, "orders::private"),
        (&support, &mut replies, "support::private"),
    ] {
        enable_fx_delivery(worker);
        let mut message = registration(id, effects(json!([])));
        if let Message::RegisterFunction { private, .. } = &mut message {
            *private = true;
        }
        publish_fx(&engine, worker, replies, message).await;
    }

    // A caller can also queue a private function of its own.
    for target in ["orders::get", "support::private"] {
        let call = direct(job(target));
        engine.router_msg(&support, &call).await.unwrap();
        assert_eq!(arrives(&mut queue).await, json!(target));
    }
    for (target, code) in [
        ("orders::create", "FX_DENIED"),
        ("orders::missing", "function_not_found"),
        ("orders::private", "FORBIDDEN"),
    ] {
        let action = enqueue(target, NS);
        let action = refused(&engine, &support, &mut replies, &mut queue, &action).await;
        assert_eq!(action["code"], json!(code));
        let call = direct(job(target));
        let call = refused(&engine, &support, &mut replies, &mut queue, &call).await;
        assert_eq!(call, action, "{target}");
    }

    // Nobody waits for the answer: no job, and no message.
    let mut void = direct(job("orders::create"));
    if let Message::InvokeFunction { action, .. } = &mut void {
        *action = Some(CallAction::Void);
    }
    engine.router_msg(&support, &void).await.unwrap();
    silent(&mut queue.inbox).await;
    assert!(replies.try_recv().is_err());

    // The tier refuses the two functions: the error is of the named one.
    set_tier(&engine, &support, reads(), json!([]));
    let action = enqueue("orders::create", NS);
    let action = refused(&engine, &support, &mut replies, &mut queue, &action).await;
    let call = direct(job("orders::create"));
    let call = refused(&engine, &support, &mut replies, &mut queue, &call).await;
    assert_eq!(call["details"]["path"], json!(["orders::create"]));
    assert_eq!(call, action);
}

/// The engine makes the call for a function that runs in its process.
#[tokio::test]
async fn a_call_that_the_engine_makes_keeps_the_limits_for_its_job() {
    ensure_default_meter();
    let engine = Engine::new();
    let (support, mut replies, mut queue) = caller(&engine, queues()).await;
    let forwarder = engine.clone();
    engine.register_function_handler_ns(
        NS,
        make_request("helper::run"),
        Handler::new(move |input| {
            let engine = forwarder.clone();
            async move {
                let cause = crate::engine::Cause::unknown();
                let call = engine.call_value_with_metadata_ns(cause, NS, PROVIDER, input, None);
                match call.await {
                    Ok(result) => FunctionResult::Success(result),
                    Err(error) => FunctionResult::Failure(error),
                }
            }
        }),
    );
    let run = |target: &str| {
        let mut message = call("helper::run", Some(NS), None);
        if let Message::InvokeFunction { data, .. } = &mut message {
            *data = job(target);
        }
        message
    };
    let call = run("orders::create");
    let error = refused(&engine, &support, &mut replies, &mut queue, &call).await;
    assert_eq!(error["code"], json!("FX_DENIED"));
    let path = error["details"]["path"].as_array().unwrap();
    assert_eq!(path.last(), Some(&json!("orders::create")));
    let call = run("orders::get");
    engine.router_msg(&support, &call).await.unwrap();
    assert_eq!(arrives(&mut queue).await, json!("orders::get"));
}

#[tokio::test]
async fn a_provider_in_the_process_of_the_engine_gets_no_job_that_the_tier_refuses() {
    ensure_default_meter();
    let engine = Engine::new();
    let (support, mut replies) = connect(&engine, NS).await;
    let (_orders, _delivered) = orders(&engine).await;
    set_tier(&engine, &support, reads(), json!([]));
    let count = host_provider(&engine, NS);
    for (target, allowed) in [("orders::create", false), ("orders::get", true)] {
        let message = direct(job(target));
        engine.router_msg(&support, &message).await.unwrap();
        assert_eq!(answer(&mut replies, PROVIDER).await.is_ok(), allowed);
        assert_eq!(count.load(Ordering::Relaxed), usize::from(allowed));
    }
}

#[tokio::test]
async fn with_limits_a_job_names_a_function_and_a_namespace() {
    ensure_default_meter();
    let engine = Engine::new();
    let (support, mut replies, mut queue) = caller(&engine, queues()).await;
    let field = |name: &str, value: Value| {
        let mut input = job("orders::get");
        input[name] = value;
        input
    };
    let mut unnamed = job("orders::get");
    unnamed.as_object_mut().unwrap().remove("function_id");
    let inputs = [
        json!(null),
        json!({}),
        json!([job("orders::get")]),
        unnamed,
        field("function_id", json!(null)),
        field("function_id", json!(5)),
        field("function_id", json!(["orders::get"])),
        field("namespace", json!(5)),
        field("namespace", json!("")),
        field("namespace", json!(" ")),
    ];
    for input in &inputs {
        let call = direct(input.clone());
        let error = refused(&engine, &support, &mut replies, &mut queue, &call).await;
        assert_eq!(error["code"], json!("FX_DENIED"), "{input}");
        let message = error["message"].as_str().unwrap();
        assert!(
            message.contains("could not be resolved"),
            "{input}: {error}"
        );
    }

    // The provider itself is refused first: it says what the tier must grant.
    set_tier(&engine, &support, reads(), json!([]));
    for input in inputs {
        let call = direct(input);
        let error = refused(&engine, &support, &mut replies, &mut queue, &call).await;
        assert_eq!(error["details"]["path"], json!([PROVIDER]));
    }
}

#[tokio::test]
async fn the_function_is_the_one_in_the_namespace_of_the_job() {
    ensure_default_meter();
    let engine = Engine::new();
    let (support, mut replies, mut queue) = caller(&engine, queues()).await;
    let (other, mut inbox) = connect(&engine, "other").await;
    enable_fx_delivery(&other);
    for (id, kind) in [("orders::get", "write"), ("orders::create", "read")] {
        let list = effects(json!([{"kind":kind,"name":"orders:Orders"}]));
        register_fx(&engine, &other, &mut inbox, id, list).await;
    }
    let in_other = |target: &str| {
        let mut input = job(target);
        input["namespace"] = json!("other");
        direct(input)
    };
    engine
        .router_msg(&support, &in_other("orders::create"))
        .await
        .unwrap();
    assert_eq!(arrives(&mut queue).await, json!("orders::create"));
    let call = in_other("orders::get");
    let error = refused(&engine, &support, &mut replies, &mut queue, &call).await;
    assert_eq!(error["details"]["path"], json!(["orders::get"]));

    // The queue worker reads a job with no namespace as one of `default`, and also `null`.
    let mut absent = job("orders::get");
    absent.as_object_mut().unwrap().remove("namespace");
    let mut null = job("orders::get");
    null["namespace"] = json!(null);
    let calls = [absent, null].map(direct);
    for call in &calls {
        let error = refused(&engine, &support, &mut replies, &mut queue, call).await;
        assert_eq!(error["code"], json!("function_not_found"));
    }
    let (local, mut inbox) = connect(&engine, DEFAULT_NAMESPACE).await;
    enable_fx_delivery(&local);
    register_fx(
        &engine,
        &local,
        &mut inbox,
        "orders::get",
        effects(json!([])),
    )
    .await;
    for call in &calls {
        engine.router_msg(&support, call).await.unwrap();
        assert_eq!(arrives(&mut queue).await, json!("orders::get"));
    }
}

/// The queue would call the provider with no limits, and that call would queue the last function.
#[tokio::test]
async fn a_job_in_a_job_is_checked_too() {
    ensure_default_meter();
    let engine = Engine::new();
    let (support, mut replies, mut queue) = caller(&engine, queues()).await;
    for (target, allowed) in [("orders::get", true), ("orders::create", false)] {
        let mut input = job(target);
        for _ in 0..3 {
            let mut outer = job(PROVIDER);
            outer["data"] = input;
            input = outer;
        }
        let mut action = enqueue(PROVIDER, NS);
        if let Message::InvokeFunction { data, .. } = &mut action {
            *data = input["data"].clone();
        }
        let call = direct(input);
        if allowed {
            engine.router_msg(&support, &call).await.unwrap();
            assert_eq!(arrives(&mut queue).await, json!(PROVIDER));
            engine.router_msg(&support, &action).await.unwrap();
            assert_eq!(arrives(&mut queue).await, json!(PROVIDER));
            continue;
        }
        for message in [call, action] {
            let error = refused(&engine, &support, &mut replies, &mut queue, &message).await;
            assert_eq!(error["details"]["path"], json!(["orders::create"]));
        }
    }
}

/// A function that the data of the job names, in a field that the called function marks.
#[tokio::test]
async fn the_data_of_the_job_is_the_input_of_the_function() {
    ensure_default_meter();
    let engine = Engine::new();
    let (support, mut replies, mut queue) = caller(&engine, queues()).await;
    let (each, mut inbox) = connect(&engine, NS).await;
    enable_fx_delivery(&each);
    let mut message = registration("orders::each", effects(json!([])));
    if let Message::RegisterFunction { request_format, .. } = &mut message {
        *request_format = Some(json!({"type":"object","required":["cb"],"properties":{
            "cb":{"type":"string","x-iii-function-ref":true}
        }}));
    }
    publish_fx(&engine, &each, &mut inbox, message).await;
    let with = |data: Value| {
        let mut input = job("orders::each");
        input["data"] = data;
        direct(input)
    };
    let call = with(json!({"cb":"orders::get"}));
    engine.router_msg(&support, &call).await.unwrap();
    assert_eq!(arrives(&mut queue).await, json!("orders::each"));
    for data in [json!({"cb":"orders::create"}), json!({}), json!(null)] {
        let call = with(data);
        let error = refused(&engine, &support, &mut replies, &mut queue, &call).await;
        assert_eq!(error["code"], json!("FX_DENIED"));
    }
}

/// `support` calls `helper::run`, and that function calls the provider. Its limits are the tier of
/// `support`, or the bound of `helper::run` with no tier.
#[tokio::test]
async fn a_function_that_was_called_with_limits_passes_them_to_its_job() {
    ensure_default_meter();
    for tiered in [true, false] {
        let engine = Engine::new();
        let (support, _replies) = connect(&engine, NS).await;
        let (_orders, _delivered) = orders(&engine).await;
        let limit = json!({"grade":"declared","effects":queues()});
        let mut helper = if tiered {
            set_tier(&engine, &support, queues(), json!([]));
            let (worker, mut inbox) = connect(&engine, NS).await;
            enable_fx_delivery(&worker);
            let list = effects(json!([]));
            let publication = register_fx(&engine, &worker, &mut inbox, "helper::run", list).await;
            Queue {
                worker,
                inbox,
                publication,
            }
        } else {
            bounded(&engine, limit, "helper::run", effects(json!([]))).await
        };
        let mut queue = queue(&engine, jobs()).await;
        let run = call("helper::run", Some(NS), None);
        engine.router_msg(&support, &run).await.unwrap();
        let Message::InvokeFunction {
            fx_context: reference @ Some(_),
            ..
        } = next_protocol_frame(&mut helper.inbox).await
        else {
            panic!("expected a restricted delivery")
        };
        let child = |target: &str| {
            let mut child = direct(job(target));
            if let Message::InvokeFunction { fx_context, .. } = &mut child {
                *fx_context = reference;
            }
            child
        };
        engine
            .router_msg(&helper.worker, &child("orders::get"))
            .await
            .unwrap();
        assert_eq!(arrives(&mut queue).await, json!("orders::get"));
        let call = child("orders::create");
        let (worker, replies) = (&helper.worker, &mut helper.inbox);
        let error = refused(&engine, worker, replies, &mut queue, &call).await;
        let from = if tiered {
            json!({"worker":"support"})
        } else {
            json!({"bound":"helper::run"})
        };
        assert_eq!(error["details"]["tier_from"], from);
        assert_eq!(
            error["details"]["path"],
            json!(["helper::run", "orders::create"])
        );
    }
}

#[tokio::test]
async fn a_call_with_no_limits_is_as_before() {
    ensure_default_meter();
    for policies in [false, true] {
        let engine = Engine::new();
        let (client, _replies) = connect(&engine, NS).await;
        let (_orders, _delivered) = orders(&engine).await;
        // The bound limits the function when it runs, not the caller that queues it.
        let _host = if policies {
            let list = effects(json!([]));
            Some(bounded(&engine, json!("read-only"), "notes::list", list).await)
        } else {
            None
        };
        let mut queue = queue(&engine, jobs()).await;
        for input in [
            job("orders::create"),
            job("orders::missing"),
            job("notes::list"),
            json!({}),
        ] {
            engine
                .router_msg(&client, &direct(input.clone()))
                .await
                .unwrap();
            assert_eq!(arrives(&mut queue).await, input["function_id"]);
        }
    }
}

/// The session opens the provider and not the function of the job.
#[tokio::test]
async fn a_refusal_says_nothing_of_a_function_that_the_session_does_not_open() {
    use crate::workers::worker::rbac_config::{FunctionFilter, RbacConfig};
    ensure_default_meter();
    let engine = Arc::new(Engine::new());
    let (_orders, _delivered) = orders(&engine).await;
    let (other, _other_inbox) = connect(&engine, "other").await;
    register(&engine, &other, "orders::elsewhere", None).await;
    let mut queue = queue(&engine, jobs()).await;
    let mut session = super::super::session_with_hooks(None, None);
    session.engine = engine.clone();
    session.config = Arc::new(crate::workers::worker::WorkerManagerConfig {
        rbac: Some(RbacConfig {
            auth_function_id: None,
            expose_functions: vec![FunctionFilter::match_pattern(PROVIDER).in_namespace(NS)],
            on_function_registration_function_id: None,
            on_observer_registration_function_id: None,
        }),
        ..Default::default()
    });
    let session = Arc::new(session);
    let (tx, mut replies) = mpsc::channel(32);
    let mut client = WorkerConnection::new(tx);
    client.session = Some(session.clone());
    engine.worker_registry.register_worker(client.clone());
    set_tier(&engine, &client, queues(), json!([]));

    for target in ["orders::create", "orders::missing", "orders::elsewhere"] {
        let action = enqueue(target, NS);
        let action = refused(&engine, &client, &mut replies, &mut queue, &action).await;
        let text = format!("function '{target}' not allowed (add to rbac.expose_functions)");
        assert_eq!(action["message"], json!(text));
        let mut nested = job(PROVIDER);
        nested["data"] = job(target);
        for input in [job(target), nested] {
            let call = direct(input.clone());
            let call = refused(&engine, &client, &mut replies, &mut queue, &call).await;
            assert_eq!(call, action);
            let path = engine.worker_registry.fx_scope(&client.id).unwrap();
            let path = path.as_deref().map(crate::fx::context::FxPath::root);
            let preview = engine.preview_fx_route(
                Some((client.id, &session)),
                Some(client.id),
                Some(NS),
                PROVIDER,
                path.as_ref(),
                input,
            );
            assert_eq!(json!(preview.unwrap_err()), action);
        }
    }
}

#[tokio::test]
async fn the_preview_says_what_a_direct_call_gets() {
    ensure_default_meter();
    let engine = Arc::new(Engine::new());
    EngineFunctionsWorker::create(engine.clone(), None)
        .await
        .unwrap()
        .register_functions(engine.clone());
    let (support, mut replies, mut queue) = caller(&engine, queues()).await;
    let targets = ["orders::get", "orders::create", "orders::missing"];
    let mut preview = call(FX_CHECK, None, None);
    if let Message::InvokeFunction { data, .. } = &mut preview {
        let calls =
            targets.map(|id| json!({"function_id":PROVIDER,"namespace":NS,"payload":job(id)}));
        *data = json!({ "calls": calls });
    }
    engine.router_msg(&support, &preview).await.unwrap();
    let preview = answer(&mut replies, FX_CHECK).await.unwrap().unwrap();
    assert_eq!(preview["decisions"][0]["allowed"], json!(true));
    for (index, target) in targets.into_iter().enumerate().skip(1) {
        let call = direct(job(target));
        let error = refused(&engine, &support, &mut replies, &mut queue, &call).await;
        assert_eq!(preview["decisions"][index]["error"], error);
    }
}

/// `forbidden_functions` takes precedence over the grant of the provider, also for a job.
#[tokio::test]
async fn a_session_queues_no_function_that_it_forbids() {
    use crate::observer::events::test_support;
    ensure_default_meter();
    let engine = Arc::new(Engine::new());
    let (host, mut reports) = orders(&engine).await;
    register_fx(&engine, &host, &mut reports, "orders::source", None).await;
    let update = effects(json!([{"kind":"write","name":"orders:Orders"}]));
    register_fx(&engine, &host, &mut reports, "orders::update", update).await;
    let mut queue = queue(&engine, jobs()).await;
    let mut session = super::super::session_with_hooks(None, None);
    session.engine = engine.clone();
    session.config = Arc::default();
    session.forbidden_functions.push("orders::create".into());
    let (tx, mut replies) = mpsc::channel(32);
    let mut client = WorkerConnection::new(tx);
    client.session = Some(Arc::new(session));
    engine.worker_registry.register_worker(client.clone());
    engine.begin_namespace_resolution(&client);
    engine.resolve_connection_namespace(&client, NS).await;

    let nested = |target: &str| {
        let mut input = job(PROVIDER);
        input["data"] = job(target);
        input
    };
    let mut nested_action = enqueue(PROVIDER, NS);
    if let Message::InvokeFunction { data, .. } = &mut nested_action {
        *data = job("orders::create");
    }
    for call in [
        enqueue("orders::create", NS),
        direct(job("orders::create")),
        direct(nested("orders::create")),
        nested_action,
    ] {
        let error = refused(&engine, &client, &mut replies, &mut queue, &call).await;
        assert_eq!(error["code"], json!("FORBIDDEN"));
        let text = "function 'orders::create' not allowed (remove from rbac.forbidden_functions)";
        assert_eq!(error["message"], json!(text));
    }

    let call = direct(json!({}));
    let error = refused(&engine, &client, &mut replies, &mut queue, &call).await;
    assert_eq!(error["code"], json!("FORBIDDEN"));

    let features = test_support::CAPTURE_ONLY.iter().map(|f| f.to_string());
    assert!(client.features.set(&features.collect::<Vec<_>>()));
    let mut request = test_support::request("watch", "orders::source", PROVIDER, None);
    request.source.namespace = Some(NS.into());
    request.source.raw_input = true;
    request.target.namespace = Some(NS.into());
    test_support::observe_request(&engine, &client, request).await;
    let host_call = |input: &Value| -> Message {
        serde_json::from_value(json!({"type":"invokefunction", "function_id":PROVIDER,
            "data":input, "activation":{"observer_id":"watch"}}))
        .unwrap()
    };
    let report = async |input: &Value| {
        let report = json!({"type":"invocationsobserved","items":[{
            "function_id":"orders::source", "invocation_id":Uuid::new_v4(), "matched":["watch"],
            "status":"success", "started_at_ms":1, "duration_ms":0, "input":input
        }]});
        let report = Message::from_frame(&report.to_string()).unwrap();
        engine.router_msg(&host, &report).await.unwrap();
    };
    // The engine reads no function in an event that is this deep.
    let mut deep = job("orders::create");
    deep["data"] = (0..100).fold(json!([]), |inner, _| json!([inner]));
    for input in [
        job("orders::create"),
        nested("orders::create"),
        deep.clone(),
        json!({}),
    ] {
        report(&input).await;
        silent(&mut queue.inbox).await;
        if input != deep {
            let call = host_call(&input);
            engine.router_msg(&host, &call).await.unwrap();
            silent(&mut queue.inbox).await;
        }
    }

    // No other function changes.
    let mut other = job("orders::missing");
    other["namespace"] = json!("other");
    for input in [job("orders::get"), nested("orders::get"), other] {
        let call = direct(input.clone());
        engine.router_msg(&client, &call).await.unwrap();
        assert_eq!(arrives(&mut queue).await, input["function_id"], "{input}");
        report(&input).await;
        assert_eq!(arrives(&mut queue).await, input["function_id"], "{input}");
        engine.router_msg(&host, &host_call(&input)).await.unwrap();
        assert_eq!(arrives(&mut queue).await, input["function_id"], "{input}");
    }

    // The tier refuses a function that the session opens: the reason is the one of the tier.
    set_tier(&engine, &client, queues(), json!([]));
    while replies.try_recv().is_ok() {}
    for call in [
        direct(job("orders::update")),
        direct(nested("orders::update")),
    ] {
        let error = refused(&engine, &client, &mut replies, &mut queue, &call).await;
        assert_eq!(error["code"], json!("FX_DENIED"));
        assert_eq!(error["details"]["function_id"], json!("orders::update"));
    }
}
