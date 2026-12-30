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
    let fx = crate::fx::WorkerFx::parse(&json!({"tiers":[{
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

/// A function that moves to a new registration refuses no call meanwhile: the call waits for the
/// ACK, and its limits are checked after that. A breach recorded in the wait stops it.
#[tokio::test]
async fn a_call_waits_for_the_ack_and_is_checked_after_it() {
    for breached in [false, true] {
        ensure_default_meter();
        let engine = Arc::new(Engine::new());
        let (support, mut replies) = connect(&engine, NS).await;
        limit(&engine, &support);
        let (tx, mut host_rx) = mpsc::channel(32);
        let mut host = WorkerConnection::new(tx);
        host.name = Some("orders".into());
        host.namespace = Some(NS.into());
        engine.worker_registry.register_worker(host.clone());
        engine.begin_namespace_resolution(&host);
        engine.resolve_connection_namespace(&host, NS).await;
        enable_fx_delivery(&host);
        let writer = tokio::spawn(std::future::pending::<()>());
        host.writer.set(writer.abort_handle()).unwrap();
        register_fx(&engine, &host, &mut host_rx, GET, reads()).await;
        let key = (NS.to_string(), GET.to_string());
        let receipt = engine.publication_ids.get(&key).unwrap().clone();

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
    for _ in 0..1100 {
        engine.router_msg(&other, &claim).await.unwrap();
    }
    assert!(engine.was_replaced(&old.id), "forgotten");
}
