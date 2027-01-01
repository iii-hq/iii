// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! A function that moves to another registration while callers with limits call it.

use super::*;
use std::time::Duration;

const NS: &str = "shop";
const GET: &str = "orders::get";

fn reads() -> Option<Value> {
    effects(json!([{"kind":"read","name":"orders:Orders"}]))
}

fn limit(engine: &Engine, worker: &WorkerConnection) {
    let fx = crate::fx::WorkerFx::parse(&json!({"allowed_effects":[{
        "name":"reads", "grade":"declared", "effects":{"read":"all","connects":"all"}
    }]}))
    .unwrap();
    let scope = fx.scope(Some("support"), &worker.id.to_string()).unwrap();
    engine.set_worker_fx(&worker.id, fx, scope);
}

/// The replaced worker serves a caller with limits until the new registration is there.
#[tokio::test]
async fn a_call_with_limits_finds_one_of_the_two_workers() {
    ensure_default_meter();
    let mut engine = Engine::new();
    let (support, _replies) = connect(&engine, NS).await;
    limit(&engine, &support);
    let (old, mut old_rx) = connect(&engine, NS).await;
    let (next, mut next_rx) = connect(&engine, NS).await;
    enable_fx_delivery(&old);
    enable_fx_delivery(&next);
    register_fx(&engine, &old, &mut old_rx, GET, reads()).await;
    // What a handover leaves of the old connection: open, and it registers nothing more.
    engine.abort_namespace_resolution(&old);
    let resume = Arc::new(tokio::sync::Notify::new());
    engine.pause_after_claim = Some((next.id, resume.clone()));
    let engine = Arc::new(engine);
    let registering = tokio::spawn({
        let (engine, next) = (engine.clone(), next.clone());
        async move {
            register_fx(&engine, &next, &mut next_rx, GET, reads()).await;
            next_rx
        }
    });
    while engine.function_owner(NS, GET) != Some(next.id) {
        tokio::task::yield_now().await;
    }

    let read = || call(GET, Some(NS), None);
    let invoked =
        |frame| matches!(frame, Message::InvokeFunction { function_id, .. } if function_id == GET);
    engine.router_msg(&support, &read()).await.unwrap();
    assert!(invoked(next_protocol_frame(&mut old_rx).await));
    resume.notify_one();
    let mut next_rx = registering.await.unwrap();
    engine.router_msg(&support, &read()).await.unwrap();
    assert!(invoked(next_protocol_frame(&mut next_rx).await));
}

/// The new registration can be private: a call that found the old one does not pass to it.
#[tokio::test]
async fn a_call_with_limits_does_not_pass_to_a_function_that_is_private_by_now() {
    ensure_default_meter();
    let engine = Engine::new();
    let (support, _replies) = connect(&engine, NS).await;
    limit(&engine, &support);
    let (old, mut old_rx) = connect(&engine, NS).await;
    let (next, mut next_rx) = connect(&engine, NS).await;
    enable_fx_delivery(&old);
    enable_fx_delivery(&next);
    register_fx(&engine, &old, &mut old_rx, GET, reads()).await;
    let mut found = engine.functions.get_handler(NS, GET).unwrap();
    engine.abort_namespace_resolution(&old);
    let mut hidden = registration(GET, reads());
    if let Message::RegisterFunction { private, .. } = &mut hidden {
        *private = true;
    }
    publish_fx(&engine, &next, &mut next_rx, hidden).await;

    let scope = engine.worker_registry.fx_scope(&support.id).flatten();
    let path = crate::fx::context::FxPath::with_worker(None, scope.as_deref());
    assert!(path.is_some());
    let refused = engine
        .route_check(Some(support.id), None)
        .call_current(
            NS,
            GET,
            &mut found,
            path.as_ref(),
            crate::engine::fx_graph::RouteInput::Payload(&json!({})),
        )
        .map(|_| ())
        .unwrap_err();
    assert_eq!(refused.code, "FORBIDDEN", "{refused:?}");
}

/// A call looks its function up, and a new registration can replace what it found before the
/// check. The new one is checked then.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_call_with_limits_is_not_refused_while_its_function_moves() {
    const CALLS: usize = 3_000;
    ensure_default_meter();
    let engine = Arc::new(Engine::new());
    let (support, mut replies) = connect(&engine, NS).await;
    limit(&engine, &support);
    let (host, mut host_rx) = connect(&engine, NS).await;
    enable_fx_delivery(&host);
    register_fx(&engine, &host, &mut host_rx, GET, reads()).await;

    let served = tokio::spawn(async move {
        let mut served = 0;
        while served < CALLS {
            if let Message::InvokeFunction { .. } = next_protocol_frame(&mut host_rx).await {
                served += 1;
            }
        }
    });
    let refused = tokio::spawn(async move { next_protocol_frame(&mut replies).await });
    let moving = tokio::spawn({
        let engine = engine.clone();
        async move {
            loop {
                let mut again = registration(GET, reads());
                if let Message::RegisterFunction { publication_id, .. } = &mut again {
                    *publication_id = Some(uuid::Uuid::new_v4());
                }
                engine.router_msg(&host, &again).await.unwrap();
                tokio::task::yield_now().await;
            }
        }
    });
    for _ in 0..CALLS {
        let read = call(GET, Some(NS), None);
        engine.router_msg(&support, &read).await.unwrap();
    }
    tokio::select! {
        served = tokio::time::timeout(Duration::from_secs(30), served) => served.unwrap().unwrap(),
        Ok(refused) = refused => panic!("a call was refused: {refused:?}"),
    }
    moving.abort();
}

/// The engine ends a handover that nobody ends, however long it was to stay open.
#[tokio::test(start_paused = true)]
async fn a_handover_has_a_longest_time() {
    ensure_default_meter();
    let engine = Engine::new();
    let (old, _old_rx) = connect(&engine, NS).await;
    engine.claim_worker_name(NS, old.id, "orders").unwrap();
    engine
        .open_handover(NS, "orders", Some("next"), Duration::MAX, None, false)
        .unwrap();
    tokio::time::sleep(Duration::from_secs(48 * 3600)).await;
    assert!(engine.handovers.is_empty(), "open for two days");
}

/// A function that was private on the replaced worker and is public on the new one: a call of
/// another worker that found the private one does not run there.
#[tokio::test]
async fn a_private_function_of_the_replaced_worker_serves_no_other_worker() {
    ensure_default_meter();
    let mut engine = Engine::new();
    let pause = Arc::new(crate::engine::AdmittedCallPause {
        function_id: GET.to_owned(),
        used: false.into(),
        admitted: tokio::sync::Notify::new(),
        release: tokio::sync::Notify::new(),
    });
    engine.pause_found_call = Some(pause.clone());
    let engine = Arc::new(engine);
    let (other, mut replies) = connect(&engine, NS).await;
    let (old, mut old_rx) = connect(&engine, NS).await;
    let (next, mut next_rx) = connect(&engine, NS).await;
    enable_fx_delivery(&old);
    enable_fx_delivery(&next);
    let mut hidden = registration(GET, reads());
    if let Message::RegisterFunction { private, .. } = &mut hidden {
        *private = true;
    }
    publish_fx(&engine, &old, &mut old_rx, hidden).await;

    engine
        .router_msg(&other, &call(GET, Some(NS), None))
        .await
        .unwrap();
    pause.admitted.notified().await;
    engine.abort_namespace_resolution(&old);
    register_fx(&engine, &next, &mut next_rx, GET, reads()).await;
    pause.release.notify_one();

    tokio::select! {
        frame = next_protocol_frame(&mut old_rx) => {
            panic!("the private function got the call: {frame:?}")
        }
        frame = next_protocol_frame(&mut replies) => panic!("refused: {frame:?}"),
        frame = next_protocol_frame(&mut next_rx) => {
            assert!(matches!(frame, Message::InvokeFunction { .. }), "{frame:?}")
        }
    }
}

/// While the registration that makes it public is on its way, a private function stays closed:
/// the handler that a call finds is still the private one.
#[tokio::test]
async fn a_private_function_opens_with_its_new_handler() {
    ensure_default_meter();
    let engine = Engine::new();
    let (old, mut old_rx) = connect(&engine, NS).await;
    enable_fx_delivery(&old);
    let mut hidden = registration(GET, reads());
    if let Message::RegisterFunction { private, .. } = &mut hidden {
        *private = true;
    }
    publish_fx(&engine, &old, &mut old_rx, hidden).await;
    let refused = || engine.observers.route(NS, GET, None).is_err();
    assert!(refused());
    engine
        .observers
        .announce_options(NS, GET, Default::default());
    assert!(refused(), "open before the public handler is there");
    engine.observers.open_callers(NS, GET);
    assert!(!refused());
}

/// The worker `orders`, whose writer never gets to an ACK: the test opens each registration.
async fn connect_slow(
    engine: &Engine,
) -> (
    WorkerConnection,
    mpsc::Receiver<Outbound>,
    tokio::task::JoinHandle<()>,
) {
    let (tx, rx) = mpsc::channel(32);
    let mut host = WorkerConnection::new(tx);
    host.name = Some("orders".into());
    host.namespace = Some(NS.into());
    engine.worker_registry.register_worker(host.clone());
    engine.begin_namespace_resolution(&host);
    engine.resolve_connection_namespace(&host, NS).await;
    enable_fx_delivery(&host);
    let writer = tokio::spawn(std::future::pending::<()>());
    host.writer.set(writer.abort_handle()).unwrap();
    (host, rx, writer)
}

fn receipt(engine: &Engine, function_id: &str) -> Arc<crate::engine::PublicationReceipt> {
    let key = (NS.to_string(), function_id.to_string());
    engine.publication_ids.get(&key).unwrap().clone()
}

/// A function that moves to a new registration refuses no call meanwhile: the call waits for the
/// ACK, and its limits are checked after that. A breach recorded in the wait stops it.
#[tokio::test]
async fn a_call_waits_for_the_ack_and_is_checked_after_it() {
    for breached in [false, true] {
        ensure_default_meter();
        let engine = Arc::new(Engine::new());
        let (support, mut replies) = connect(&engine, NS).await;
        limit(&engine, &support);
        let (host, mut host_rx, writer) = connect_slow(&engine).await;
        register_fx(&engine, &host, &mut host_rx, GET, reads()).await;
        let receipt = receipt(&engine, GET);

        engine
            .router_msg(&support, &call(GET, Some(NS), None))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(host_rx.try_recv().is_err(), "nothing before the ACK");
        assert!(replies.try_recv().is_err(), "it waits");
        if breached {
            let page = crate::fx::seal::breach::PageBreach {
                packages: Vec::new(),
                events: Vec::new(),
                dropped: 1,
            };
            let _ = engine.fx_breach_intake(NS, "orders", &page);
            assert!(engine.fx_seal.is_breached(NS, "orders"));
        }
        receipt.open();
        tokio::select! {
            frame = next_protocol_frame(&mut host_rx) => {
                assert!(!breached, "it ran after the breach: {frame:?}");
                assert!(matches!(frame, Message::InvokeFunction { .. }), "{frame:?}");
            }
            frame = next_protocol_frame(&mut replies) => {
                let refused = matches!(frame, Message::InvocationResult { error: Some(_), .. });
                assert!(breached && refused, "{frame:?}");
            }
        }
        writer.abort();
    }
}

/// A replaced worker stays one across its connections, whatever others say of themselves: ids
/// are public, and one connection that names a replaced one again and again is one more.
#[tokio::test]
async fn a_stranger_does_not_make_the_engine_forget_a_replaced_worker() {
    ensure_default_meter();
    let engine = Engine::new();
    let (old, _old_rx) = connect(&engine, NS).await;
    let (other, _other_rx) = connect(&engine, NS).await;
    engine.remember_replaced(&old);
    assert!(engine.was_replaced(&old.id));
    let claim = Message::Reattach {
        previous_worker_id: old.id.to_string(),
        reattach_token: None,
    };
    engine.router_msg(&other, &claim).await.unwrap();
    assert!(engine.was_replaced(&old.id), "one claim changes nothing");
    assert!(!engine.was_replaced(&other.id), "without its token");
    for _ in 0..1100 {
        engine.router_msg(&other, &claim).await.unwrap();
    }
    assert!(engine.was_replaced(&old.id), "forgotten");

    // The worker itself, back twice.
    let mut last = old;
    for _ in 0..2 {
        engine.worker_registry.unregister_worker(&last.id);
        let (back, _back_rx) = connect(&engine, NS).await;
        let claim = Message::Reattach {
            previous_worker_id: last.id.to_string(),
            reattach_token: Some(last.reattach_token.to_string()),
        };
        engine.router_msg(&back, &claim).await.unwrap();
        assert!(engine.was_replaced(&back.id), "with its token");
        last = back;
    }
}

/// What brings a call with limits to [`GET`], or to the queue provider.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Limited {
    Worker,
    Engine,
    Queue,
    /// An observer of a worker with limits: an event, and a call of the host of its source.
    Event,
    HostCall,
}

/// A function that registers again while a call waits for its ACK: the call waits for the new
/// one too, also when the ACK of the first one still comes.
#[tokio::test(start_paused = true)]
async fn a_call_waits_for_each_registration_of_its_function() {
    use Limited::*;
    for limited in [Worker, Engine, Queue, Event, HostCall] {
        for first_acked in [true, false] {
            waits_for_each_registration(limited, first_acked).await;
        }
    }
}

async fn waits_for_each_registration(limited: Limited, first_acked: bool) {
    use crate::observer::{InvocationCtx, events::test_support};
    const SOURCE: &str = "orders::source";
    let case = format!("{limited:?}, first ACK: {first_acked}");
    ensure_default_meter();
    let engine = Arc::new(Engine::new());
    let (support, mut replies) = connect(&engine, NS).await;
    limit(&engine, &support);
    let (producer, _reports) = connect(&engine, NS).await;
    register(&engine, &producer, SOURCE, effects(json!([]))).await;
    let (host, mut host_rx, writer) = connect_slow(&engine).await;
    let moves = match limited {
        Limited::Queue => crate::engine::ENQUEUE_PROVIDER_FUNCTION_ID,
        _ => GET,
    };
    for function_id in [GET, moves] {
        register_fx(&engine, &host, &mut host_rx, function_id, reads()).await;
        receipt(&engine, function_id).open();
    }
    if matches!(limited, Limited::Event | Limited::HostCall) {
        let features = test_support::CAPTURE_ONLY.iter().map(|f| f.to_string());
        assert!(support.features.set(&features.collect::<Vec<_>>()));
        let mut request = test_support::request("watch", SOURCE, GET, None);
        request.source.namespace = Some(NS.into());
        request.source.raw_input = true;
        request.target.namespace = Some(NS.into());
        test_support::observe_request(&engine, &support, request).await;
    }
    while replies.try_recv().is_ok() {}
    register_fx(&engine, &host, &mut host_rx, moves, reads()).await;
    let first = receipt(&engine, moves);

    let started = tokio::time::Instant::now();
    let calling = tokio::spawn({
        let engine = engine.clone();
        async move {
            let mut read = call(GET, Some(NS), None);
            let frame = match limited {
                Limited::Worker => return engine.router_msg(&support, &read).await.unwrap(),
                Limited::Queue => {
                    if let Message::InvokeFunction { action, .. } = &mut read {
                        let queue = "jobs".into();
                        *action = Some(crate::protocol::CallAction::Enqueue { queue });
                    }
                    return engine.router_msg(&support, &read).await.unwrap();
                }
                Limited::Engine => {
                    let cause = crate::engine::Cause::unknown();
                    let made = engine.call_value_with_metadata_ns(cause, NS, GET, json!({}), None);
                    let scope = engine.worker_registry.fx_scope(&support.id).flatten();
                    let path = crate::fx::context::FxPath::with_worker(None, scope.as_deref());
                    let ctx = InvocationCtx::engine_internal().with_fx_path(path.unwrap(), NS);
                    let answer = InvocationCtx::scope(Arc::new(ctx), made).await;
                    panic!("nobody answers: {answer:?}");
                }
                Limited::Event => json!({"type":"invocationsobserved", "items":[{
                    "function_id":SOURCE, "invocation_id":uuid::Uuid::new_v4(),
                    "matched":["watch"], "status":"success", "started_at_ms":1,
                    "duration_ms":0, "input":{}
                }]}),
                Limited::HostCall => json!({"type":"invokefunction", "function_id":GET,
                    "data":{}, "activation":{"observer_id":"watch"}}),
            };
            let frame = Message::from_frame(&frame.to_string()).unwrap();
            engine.router_msg(&producer, &frame).await.unwrap();
        }
    });
    tokio::time::sleep(Duration::from_millis(200)).await;
    register_fx(&engine, &host, &mut host_rx, moves, reads()).await;
    if first_acked {
        first.open();
    }
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(host_rx.try_recv().is_err(), "before the ACK: {case}");
    assert!(replies.try_recv().is_err(), "refused: {case}");
    receipt(&engine, moves).open();
    let frame = tokio::time::timeout(Duration::from_secs(1), host_rx.recv()).await;
    let frame = frame.unwrap_or_else(|_| panic!("no call: {case}"));
    let frame = frame.and_then(Outbound::into_message);
    assert!(
        matches!(&frame, Some(Message::InvokeFunction { function_id, .. }) if function_id == moves),
        "{case}: {frame:?}"
    );
    assert!(started.elapsed() < Duration::from_secs(1), "{case}");
    calling.abort();
    writer.abort();
}

/// All the waits of one call have one end: a function that never gets its ACK does not hold it.
#[tokio::test(start_paused = true)]
async fn a_call_does_not_wait_without_end_for_a_function_that_moves() {
    ensure_default_meter();
    let engine = Arc::new(Engine::new());
    let (support, mut replies) = connect(&engine, NS).await;
    limit(&engine, &support);
    let (host, mut host_rx, writer) = connect_slow(&engine).await;
    register_fx(&engine, &host, &mut host_rx, GET, reads()).await;
    engine
        .router_msg(&support, &call(GET, Some(NS), None))
        .await
        .unwrap();
    let moving = tokio::spawn({
        let engine = engine.clone();
        async move {
            loop {
                tokio::time::sleep(Duration::from_millis(300)).await;
                register_fx(&engine, &host, &mut host_rx, GET, reads()).await;
            }
        }
    });
    let started = tokio::time::Instant::now();
    let frame = next_protocol_frame(&mut replies).await;
    let Message::InvocationResult {
        error: Some(error), ..
    } = frame
    else {
        panic!("{frame:?}");
    };
    assert_eq!(error.code, "FX_DENIED", "{error:?}");
    assert!(started.elapsed() < Duration::from_secs(3));
    moving.abort();
    writer.abort();
}

/// The check of a call holds for the handler that it saw: with another in its place, or with one
/// that waits for its ACK, the call looks again, as long as it may wait.
#[tokio::test(start_paused = true)]
async fn a_call_looks_again_when_its_function_moved() {
    ensure_default_meter();
    let engine = Engine::new();
    let (host, mut host_rx, writer) = connect_slow(&engine).await;
    register_fx(&engine, &host, &mut host_rx, GET, reads()).await;
    receipt(&engine, GET).open();
    let current = || engine.functions.get_handler(NS, GET).unwrap();
    let mut wait = crate::engine::fx_graph::AckWait::default();
    let mut moved = |limited, found: &Arc<crate::function::HandlerFn>| {
        let graphs = &engine.fx_graphs;
        graphs.moved(NS, GET, limited, found, &mut wait)
    };
    let found = current();
    assert!(!moved(true, &found), "still there");
    register_fx(&engine, &host, &mut host_rx, GET, reads()).await;
    assert!(moved(true, &current()), "it waits for its ACK");
    receipt(&engine, GET).open();
    assert!(!moved(true, &current()), "it has its ACK");
    assert!(moved(true, &found), "another is there");
    assert!(
        !moved(false, &found),
        "without limits it goes to what it found"
    );
    tokio::time::advance(Duration::from_secs(5)).await;
    assert!(!moved(true, &found), "past the wait");
    writer.abort();
}
