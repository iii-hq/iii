// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

use super::*;
use crate::{
    engine::tests::fx_graph::{effects, register},
    function::FunctionChange,
    protocol::FEATURE_FX_CONTEXT_V1,
};

pub(super) fn fixture() -> Value {
    serde_json::from_str(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../sdk/fixtures/fx/publication-v1.json"
    )))
    .unwrap()
}

pub(super) async fn exercise() {
    ensure_default_meter();
    let spec = fixture();
    let id = spec["submitted_id"].as_str().unwrap();
    let ordinary = spec["ordinary_delivery"]["function_id"].as_str().unwrap();
    let pause = Arc::new(crate::engine::AdmittedCallPause {
        function_id: id.to_owned(),
        used: false.into(),
        admitted: Notify::new(),
        release: Notify::new(),
    });
    let mut engine = Engine::new();
    engine.pause_admitted_call = Some(pause.clone());
    let engine = Arc::new(engine);
    engine.identities.set_operator(super::TOKEN);
    EngineFunctionsWorker::new(engine.clone()).register_functions(engine.clone());
    let socket = TestSocket::start(&engine).await;
    let host = worker(&socket, "publisher", None);
    let reader = worker(
        &socket,
        "reader",
        Some(json!({"allowed_effects": [{
            "name": "reader", "grade": "declared", "effects": {"read": "all", "connects": "all"}
        }]})),
    );
    for sdk in [&host, &reader] {
        sdk.wait_until_registered(WAIT).await.unwrap();
    }

    // A context-aware legacy peer lacks only the publication evidence needed
    // for restricted delivery. These registrations are ordinary functions.
    let (legacy, mut frames) = connect(&engine, NS).await;
    legacy.features.set(&[FEATURE_FX_CONTEXT_V1.into()]);
    for (name, evidence) in [
        (ordinary, json!([])),
        (READ, json!([{"kind":"read", "name":RESOURCE}])),
        (WRITE, json!([{"kind":"write", "name":RESOURCE}])),
    ] {
        register(&engine, &legacy, name, effects(evidence)).await;
    }

    let published = Arc::new(Notify::new());
    let changed = published.clone();
    let watched = id.to_owned();
    engine
        .functions
        .set_change_listener(Arc::new(move |change, ns, name| {
            if change == FunctionChange::Registered && ns == NS && name == watched {
                changed.notify_one();
            }
        }));
    let a = Arc::new(AtomicUsize::new(0));
    let b = Arc::new(AtomicUsize::new(0));
    let count = a.clone();
    let first = host.register_function(
        id,
        RegisterFunction::new(move |_: Selection| {
            count.fetch_add(1, Ordering::Relaxed);
            Ok(json!("A"))
        }),
    );
    timeout(WAIT, published.notified())
        .await
        .expect("publication A");
    // A round trip on the publisher's own connection orders this test after
    // processing the registration, not just after insertion into the registry.
    call(&host, FX_CHECK, json!({})).await.unwrap();
    let payload = json!({"target": READ});
    let in_flight = call(&reader, id, payload.clone());
    let replace = async {
        timeout(WAIT, pause.admitted.notified())
            .await
            .expect("engine admitted A");
        assert_eq!(a.load(Ordering::Relaxed), 0);
        first.unregister();
        let count = b.clone();
        let second = host.register_function(
            id,
            RegisterFunction::new(move |_: Selection| {
                count.fetch_add(1, Ordering::Relaxed);
                Ok(json!("B"))
            }),
        );
        timeout(WAIT, published.notified())
            .await
            .expect("publication B");
        // This owned call waits for B's acceptance before sending.
        assert_eq!(call(&host, id, payload).await.unwrap(), "B");
        assert_eq!(b.load(Ordering::Relaxed), 1);
        pause.release.notify_one();
        second
    };
    let (original, second) = tokio::join!(in_flight, replace);
    assert!(
        matches!(original, Err(Error::Remote { ref code, ref message, .. })
        if code == "FX_DENIED" && message == "Function publication mismatch"),
        "{original:?}"
    );
    // The delivery that was admitted for A enters neither handler.
    assert_eq!(a.load(Ordering::Relaxed), 0);
    assert_eq!(b.load(Ordering::Relaxed), 1);
    assert_eq!(
        call(&reader, id, json!({"target": READ})).await.unwrap(),
        "B"
    );
    assert_eq!(
        (a.load(Ordering::Relaxed), b.load(Ordering::Relaxed)),
        (0, 2)
    );
    second.unregister();
    // A round trip on the publisher's own connection comes after the removal.
    call(&host, FX_CHECK, json!({})).await.unwrap();
    marked_replacement(&engine, &reader, &spec).await;

    // The restricted refusal must not put a frame on the legacy connection.
    // Use the subsequent ordinary round trip as a positive delivery control.
    let refused = call(&reader, ordinary, json!("restricted")).await;
    assert!(
        matches!(refused, Err(Error::Remote { ref code, .. }) if code == "FX_DENIED"),
        "{refused:?}"
    );
    let respond = async {
        let frame = serde_json::to_value(next_protocol_frame(&mut frames).await).unwrap();
        assert_eq!(frame["type"], "invokefunction");
        assert_eq!(frame["function_id"], ordinary);
        assert_eq!(frame["data"], "ordinary");
        assert!(frame.get(spec["field"].as_str().unwrap()).is_none());
        assert!(frame.get("fx_context").is_none());
        let reply = serde_json::from_value(json!({"type":"invocationresult",
            "invocation_id":frame["invocation_id"], "function_id":ordinary, "result":"ordinary"}))
        .unwrap();
        engine.router_msg(&legacy, &reply).await.unwrap();
    };
    let (ordinary_result, ()) = tokio::join!(call(&host, ordinary, json!("ordinary")), respond);
    assert_eq!(ordinary_result.unwrap(), "ordinary");
    for sdk in [&reader, &host] {
        sdk.shutdown_async().await;
    }
    socket.shutdown().await;
}

/// A raw connection makes the registrations of the fixture, and answers their calls.
async fn marked_replacement(engine: &Engine, reader: &IIIClient, spec: &Value) {
    let id = spec["submitted_id"].as_str().unwrap();
    let (publisher, mut frames) = connect(engine, NS).await;
    enable_fx_delivery(&publisher);
    let payload = json!({"target": WRITE});
    let registration = |name: &str, schema: Value| {
        let mut frame = spec[name].clone();
        frame["effects"] = json!({"list": [], "grade": "declared", "earned_by": { "tool": "test", "method": "compiled", "gaps": [] }});
        frame["request_format"] = schema;
        serde_json::from_value(frame).unwrap()
    };

    let first = registration("register_a", json!({"type": "object"}));
    let a = publish_fx(engine, &publisher, &mut frames, first).await;
    let (admitted, ()) = tokio::join!(
        call(reader, id, payload.clone()),
        answer(engine, &publisher, &mut frames, id, a, "A"),
    );
    assert_eq!(admitted.unwrap(), "A");
    let removal = json!({"type": "unregisterfunction", "id": id});
    send(engine, &publisher, removal).await;

    // Only B marks the reference: the effect set of the caller now refuses the input admitted for A.
    let second = registration("register_b", json!(schemars::schema_for!(Selection)));
    let b = publish_fx(engine, &publisher, &mut frames, second).await;
    assert_ne!(a, b);
    let denied = denial(call(reader, id, payload).await).details.unwrap();
    assert_eq!(denied["effect_set_from"], json!({"worker": "reader"}));
    assert_eq!(
        denied["missing"],
        json!([{"kind":"write", "name":RESOURCE}])
    );
    // Refused before B's handler.
    assert!(frames.try_recv().is_err());
    let (read, ()) = tokio::join!(
        call(reader, id, json!({"target": READ})),
        answer(engine, &publisher, &mut frames, id, b, "B"),
    );
    assert_eq!(read.unwrap(), "B");
}

async fn send(engine: &Engine, worker: &WorkerConnection, frame: Value) {
    engine
        .router_msg(worker, &serde_json::from_value(frame).unwrap())
        .await
        .unwrap();
}

/// Takes the next delivery, which must be of `publication`, and answers `result`.
async fn answer(
    engine: &Engine,
    worker: &WorkerConnection,
    frames: &mut mpsc::Receiver<Outbound>,
    id: &str,
    publication: Uuid,
    result: &str,
) {
    let Message::InvokeFunction {
        invocation_id: Some(invocation),
        function_id,
        publication_id,
        ..
    } = next_protocol_frame(frames).await
    else {
        panic!("expected a delivery of {id}");
    };
    assert_eq!(
        (function_id.as_str(), publication_id),
        (id, Some(publication))
    );
    send(
        engine,
        worker,
        json!({"type": "invocationresult", "function_id": id, "invocation_id": invocation, "result": result}),
    )
    .await;
}
