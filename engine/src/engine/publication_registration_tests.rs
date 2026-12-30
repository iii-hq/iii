// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

use super::*;
use crate::workers::{observability::metrics::ensure_default_meter, traits::Worker};
use serde_json::json;

const NS: &str = "orders";
const PUB: &str = crate::protocol::FEATURE_FX_PUBLICATION_V1;
const LOCAL: &str = "catalog::lookup";
const EFFECTIVE: &str = "tenant::catalog::lookup";

fn fixture(key: &str) -> Value {
    let document: Value =
        serde_json::from_str(include_str!("../../../sdk/fixtures/fx/publication-v1.json")).unwrap();
    document[key].clone()
}

fn session(engine: &Engine, allow: bool, hook: bool) -> Session {
    let mut config = WorkerManagerConfig::default();
    if hook {
        config.rbac = Some(
            serde_json::from_value(json!({
                "on_function_registration_function_id": "test::deny"
            }))
            .unwrap(),
        );
    }
    Session {
        engine: Arc::new(engine.clone()),
        config: Arc::new(config),
        ip_address: "loopback".into(),
        session_id: Uuid::new_v4(),
        namespaces: Default::default(),
        allowed_functions: vec![],
        forbidden_functions: vec![],
        allow_function_registration: allow,
        context: Value::Null,
        function_registration_prefix: Some("tenant".into()),
        fx_seal: None,
    }
}

fn peer(
    engine: &Engine,
    session: Session,
    features: &[&str],
) -> (WorkerConnection, mpsc::Receiver<Outbound>) {
    ensure_default_meter();
    let (tx, rx) = mpsc::channel(16);
    let worker = WorkerConnection::with_session(tx, session);
    worker
        .features
        .set(&features.iter().map(|f| f.to_string()).collect::<Vec<_>>());
    engine
        .namespace_states
        .insert(worker.id, NamespaceState::Resolved(NS.into()));
    engine.worker_registry.register_worker(worker.clone());
    (worker, rx)
}

async fn register(engine: &Engine, worker: &WorkerConnection, frame: &Value) {
    let message = serde_json::from_value(frame.clone()).unwrap();
    engine.router_msg(worker, &message).await.unwrap();
}

fn frame(rx: &mut mpsc::Receiver<Outbound>) -> Value {
    serde_json::to_value(
        rx.try_recv()
            .expect("synchronous outcome")
            .into_message()
            .unwrap(),
    )
    .unwrap()
}

fn outcome(frame: &Value, ty: &str, request: &Value) {
    assert_eq!(frame["type"], ty);
    assert_eq!(frame["namespace"], NS);
    assert_eq!(
        frame[if ty == "functionregistered" {
            "id"
        } else {
            "function_id"
        }],
        EFFECTIVE
    );
    assert_eq!(frame["publication_id"], request["publication_id"]);
}

async fn feed(engine: &Engine, worker: &WorkerConnection, ack: Value) {
    // Exercise the production writer's ACK path against an in-memory sink.
    let _ = engine
        .feed_outbound(
            worker,
            &mut futures::sink::drain(),
            Outbound::Protocol(serde_json::from_value(ack).unwrap()),
            ([127, 0, 0, 1], 0).into(),
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn a_late_ack_never_releases_the_replacement_handler() {
    for reuse_id in [false, true] {
        let engine = Engine::new();
        let (worker, mut rx) = peer(&engine, session(&engine, true, false), &[PUB, "observe.v2"]);
        let writer = tokio::spawn(std::future::pending::<()>());
        worker.writer.set(writer.abort_handle()).unwrap();
        let a = fixture("register_a");
        let mut b = fixture("register_b");
        if reuse_id {
            b["publication_id"] = a["publication_id"].clone();
        }
        register(&engine, &worker, &a).await;
        let ack_a = frame(&mut rx);
        outcome(&ack_a, "functionregistered", &a);
        register(&engine, &worker, &b).await;
        let ack_b = frame(&mut rx);
        outcome(&ack_b, "functionregistered", &b);
        assert_ne!(ack_a["revision"], ack_b["revision"]);
        assert_eq!(ack_b["local_dispatch"], false);

        feed(&engine, &worker, ack_a).await;
        let (foreign, _foreign_rx) = peer(&engine, session(&engine, true, false), &[PUB]);
        feed(&engine, &foreign, ack_b.clone()).await;
        let mut wrong_namespace = ack_b.clone();
        wrong_namespace["namespace"] = json!(DEFAULT_NAMESPACE);
        feed(&engine, &worker, wrong_namespace).await;
        engine
            .observers
            .features_declared_late(&engine, &worker, NS)
            .await;
        let handler = engine.functions.get_handler(NS, EFFECTIVE).unwrap();
        assert!(matches!(handler(None, Value::Null, None, None).await,
            FunctionResult::Failure(error) if error.code == "FX_DENIED"));
        assert!(
            rx.try_recv().is_err(),
            "no delivery or guessed catch-up ACK"
        );

        feed(&engine, &worker, ack_b).await;
        assert!(matches!(
            handler(None, Value::Null, None, None).await,
            FunctionResult::Deferred
        ));
        let delivery = frame(&mut rx);
        assert_eq!(delivery["function_id"], EFFECTIVE);
        assert_eq!(delivery["publication_id"], b["publication_id"]);
        writer.abort();
    }
}

/// A function that moves to a new registration refuses no call meanwhile: the call waits, and goes
/// to the worker after the ACK.
#[tokio::test(start_paused = true)]
async fn a_call_waits_for_the_ack_of_its_registration() {
    let engine = Engine::new();
    let (worker, mut rx) = peer(&engine, session(&engine, true, false), &[PUB, "observe.v2"]);
    let writer = tokio::spawn(std::future::pending::<()>());
    worker.writer.set(writer.abort_handle()).unwrap();
    let request = fixture("register_a");
    register(&engine, &worker, &request).await;
    let ack = frame(&mut rx);
    outcome(&ack, "functionregistered", &request);

    let handler = engine.functions.get_handler(NS, EFFECTIVE).unwrap();
    let mut call = handler(None, Value::Null, None, None);
    assert!(futures::poll!(&mut call).is_pending());
    assert!(rx.try_recv().is_err(), "nothing before the ACK");
    feed(&engine, &worker, ack).await;
    assert!(matches!(call.await, FunctionResult::Deferred));
    let delivery = frame(&mut rx);
    assert_eq!(delivery["publication_id"], request["publication_id"]);
    writer.abort();
}

#[tokio::test]
async fn direct_conflict_and_revocation_identify_different_publications() {
    let engine = Engine::new();
    let (owner, mut owner_rx) = peer(&engine, session(&engine, true, false), &[PUB]);
    let (rival, mut rival_rx) = peer(&engine, session(&engine, true, false), &[PUB]);
    let a = fixture("register_a");
    let b = fixture("register_b");
    register(&engine, &owner, &a).await;
    let ack = frame(&mut owner_rx);
    outcome(&ack, "functionregistered", &a);
    assert_eq!(ack["observers"], json!([]));
    assert_eq!(ack["local_dispatch"], false);
    register(&engine, &rival, &b).await;
    let refusal = frame(&mut rival_rx);
    outcome(&refusal, "registrationrejected", &b);
    assert_eq!(refusal["owner_worker_id"], owner.id.to_string());

    engine.publish_engine_source(NS, EFFECTIVE, || {
        engine.register_function_handler_ns(
            NS,
            RegisterFunctionRequest {
                function_id: EFFECTIVE.into(),
                description: None,
                request_format: None,
                response_format: None,
                metadata: None,
            },
            Handler::new(|_: Value| async { FunctionResult::Success(Some(json!("hosted"))) }),
        );
    });
    let revoked = frame(&mut owner_rx);
    outcome(&revoked, "registrationrejected", &a);
    assert_eq!(revoked["owner_worker_id"], "");
    // A direct engine-hosted conflict has exactly the same empty owner, but
    // it answers B's attempt rather than revoking A a second time.
    register(&engine, &rival, &b).await;
    let refused = frame(&mut rival_rx);
    outcome(&refused, "registrationrejected", &b);
    assert_eq!(refused["owner_worker_id"], "");
    assert!(engine.publication_ids.is_empty());
}

#[tokio::test]
async fn denied_auth_or_hook_answers_only_the_negotiated_attempt() {
    let engine = Engine::new();
    ensure_default_meter();
    engine.register_function_handler(
        RegisterFunctionRequest {
            function_id: "test::deny".into(),
            description: None,
            request_format: None,
            response_format: None,
            metadata: None,
        },
        Handler::new(|_: Value| async { FunctionResult::Success(Some(json!(false))) }),
    );
    let a = fixture("register_a");
    for hook in [false, true] {
        let (worker, mut rx) = peer(&engine, session(&engine, hook, hook), &[PUB]);
        register(&engine, &worker, &a).await;
        let rejected = frame(&mut rx);
        outcome(&rejected, "registrationrejected", &a);
        assert_eq!(rejected["code"], crate::protocol::FORBIDDEN);
        let (legacy, mut legacy_rx) = peer(&engine, session(&engine, hook, hook), &[]);
        register(&engine, &legacy, &a).await;
        assert!(legacy_rx.try_recv().is_err());
    }
    assert!(engine.functions.get_handler(NS, EFFECTIVE).is_none());
}

#[tokio::test]
async fn catchup_does_not_adopt_an_unnegotiated_stamp_or_enable_a_policy() {
    let engine = Engine::new();
    let (worker, mut rx) = peer(&engine, session(&engine, true, false), &[]);
    let a = fixture("register_a");
    register(&engine, &worker, &a).await;
    assert!(rx.try_recv().is_err());
    assert!(worker.features.set(&[PUB.into(), "observe.v1".into()]));
    engine
        .observers
        .features_declared_late(&engine, &worker, NS)
        .await;
    let old = frame(&mut rx);
    assert!(old.get("publication_id").is_none());
    assert_eq!(old["local_dispatch"], false);
    let handler = engine.functions.get_handler(NS, EFFECTIVE).unwrap();
    assert!(matches!(handler(None, Value::Null, None, None).await,
        FunctionResult::Failure(error) if error.code == "FX_DENIED"));
    let b = fixture("register_b");
    register(&engine, &worker, &b).await;
    outcome(&frame(&mut rx), "functionregistered", &b);
    engine
        .observers
        .features_declared_late(&engine, &worker, NS)
        .await;
    assert!(rx.try_recv().is_err());
}

async fn install_http(engine: &Arc<Engine>) {
    let config = json!({"security": {
        "require_https": true, "url_allowlist": ["*"], "block_private_ips": false
    }});
    let module = HttpFunctionsWorker::create(engine.clone(), Some(config))
        .await
        .unwrap();
    module.initialize().await.unwrap();
}

#[tokio::test]
async fn a_captured_handler_sends_only_its_own_stamp_after_replacement() {
    let engine = Engine::new();
    let (worker, mut rx) = peer(&engine, session(&engine, true, false), &[PUB]);
    let a = fixture("register_a");
    let b = fixture("register_b");
    register(&engine, &worker, &a).await;
    outcome(&frame(&mut rx), "functionregistered", &a);
    let handler_a = engine.functions.get_handler(NS, EFFECTIVE).unwrap();
    let delayed = handler_a(None, Value::Null, None, None);
    register(&engine, &worker, &b).await;
    outcome(&frame(&mut rx), "functionregistered", &b);
    assert!(matches!(delayed.await, FunctionResult::Deferred));
    let stale = frame(&mut rx);
    assert_eq!(stale["function_id"], EFFECTIVE);
    assert_eq!(stale["publication_id"], a["publication_id"]);
    let handler_b = engine.functions.get_handler(NS, EFFECTIVE).unwrap();
    assert!(matches!(
        handler_b(None, Value::Null, None, None).await,
        FunctionResult::Deferred
    ));
    assert_eq!(frame(&mut rx)["publication_id"], b["publication_id"]);
}

#[tokio::test]
async fn superseded_http_preparation_rejects_its_own_attempt() {
    let engine = Arc::new(Engine::new());
    let (worker, mut rx) = peer(&engine, session(&engine, true, false), &[PUB]);
    install_http(&engine).await;
    let mut paused = engine.as_ref().clone();
    let resume = Arc::new(tokio::sync::Notify::new());
    paused.pause_prepared_http = Some((worker.id, resume.clone()));
    let mut a = fixture("register_a");
    a.as_object_mut().unwrap().remove("bound");
    a["invocation"] = json!({"url": "https://192.0.2.1/unused"});
    let mut pending = std::pin::pin!(register(&paused, &worker, &a));
    assert!(futures_util::poll!(&mut pending).is_pending());
    let b = fixture("register_b");
    register(&engine, &worker, &b).await;
    outcome(&frame(&mut rx), "functionregistered", &b);
    let current = engine.functions.get_handler(NS, EFFECTIVE).unwrap();
    resume.notify_one();
    pending.await;
    let stale = frame(&mut rx);
    outcome(&stale, "registrationrejected", &a);
    assert_eq!(stale["code"], "REGISTRATION_SUPERSEDED");
    assert!(Arc::ptr_eq(
        &current,
        &engine.functions.get_handler(NS, EFFECTIVE).unwrap()
    ));
}

#[tokio::test]
async fn external_handoff_and_invalid_replacements_leave_no_stale_receipt() {
    let engine = Arc::new(Engine::new());
    let (worker, mut rx) = peer(&engine, session(&engine, true, false), &[PUB, "observe.v1"]);
    let mut a = fixture("register_a");
    a.as_object_mut().unwrap().remove("bound");
    a["invocation"] = json!({"url": "https://192.0.2.1/unused"});
    register(&engine, &worker, &a).await;
    let unavailable = frame(&mut rx);
    outcome(&unavailable, "registrationrejected", &a);
    assert_eq!(unavailable["code"], "HTTP_FUNCTIONS_UNAVAILABLE");
    install_http(&engine).await;
    let mut invalid_url = a.clone();
    invalid_url["invocation"]["url"] = json!("not a URL");
    register(&engine, &worker, &invalid_url).await;
    let bad_url = frame(&mut rx);
    outcome(&bad_url, "registrationrejected", &a);
    assert_eq!(bad_url["code"], "url_validation_failed");
    register(&engine, &worker, &a).await;
    engine
        .observers
        .function_registered(&engine, &worker, NS, EFFECTIVE);
    assert!(
        rx.try_recv().is_err(),
        "no regular ACK for an external publication"
    );
    let b = fixture("register_b");
    register(&engine, &worker, &b).await;
    outcome(&frame(&mut rx), "functionregistered", &b);
    let current = engine.functions.get_handler(NS, EFFECTIVE).unwrap();
    for invalid in [
        json!({"bound":"no-such-tier"}),
        json!({"bound":"read-only", "invocation":a["invocation"]}),
    ] {
        let mut request = a.clone();
        request.as_object_mut().unwrap().remove("invocation");
        request
            .as_object_mut()
            .unwrap()
            .extend(invalid.as_object().unwrap().clone());
        register(&engine, &worker, &request).await;
        let rejected = frame(&mut rx);
        outcome(&rejected, "registrationrejected", &a);
        assert_eq!(rejected["code"], "INVALID_FUNCTION_POLICY");
        assert!(Arc::ptr_eq(
            &current,
            &engine.functions.get_handler(NS, EFFECTIVE).unwrap()
        ));
    }
    engine
        .router_msg(&worker, &Message::UnregisterFunction { id: LOCAL.into() })
        .await
        .unwrap();
    assert!(engine.publication_ids.is_empty());
}

/// A listener has the middleware [`EFFECTIVE`]. Keep it: the id is free again without it.
fn reserve(engine: &Engine) -> Arc<WorkerManagerConfig> {
    let listener = Arc::new(WorkerManagerConfig {
        middleware_function_id: Some(EFFECTIVE.into()),
        ..Default::default()
    });
    engine.add_listener(&listener);
    listener
}

/// The session of a listener with `rbac`.
fn client(engine: &Engine) -> Session {
    let mut session = session(engine, true, false);
    Arc::make_mut(&mut session.config).rbac = Some(serde_json::from_value(json!({})).unwrap());
    session
}

fn refused_as_reserved(frame: &Value, request: &Value) {
    outcome(frame, "registrationrejected", request);
    assert_eq!(frame["code"], FUNCTION_NAMESPACE_CONFLICT);
    assert_eq!(frame["owner_worker_id"], RESERVED_FOR_LISTENER);
}

/// The refusal comes before the engine reads the URL, and at the commit of a publication that was
/// prepared while the id was free.
#[tokio::test]
async fn an_id_that_a_listener_calls_is_refused_at_each_step_of_a_publication() {
    let engine = Arc::new(Engine::new());
    let (worker, mut rx) = peer(&engine, client(&engine), &[PUB]);
    let published = |engine: &Engine| {
        engine.functions.get_handler(NS, EFFECTIVE).is_some()
            || engine
                .function_owners
                .contains_key(&(NS.into(), EFFECTIVE.into()))
            || !engine.publication_ids.is_empty()
    };
    let regular = fixture("register_a");
    let mut http = regular.clone();
    http.as_object_mut().unwrap().remove("bound");
    http["invocation"] = json!({"url": "https://192.0.2.1/unused"});

    let listener = reserve(&engine);
    // No HTTP functions worker is there: a later step has another refusal.
    for request in [&regular, &http] {
        register(&engine, &worker, request).await;
        refused_as_reserved(&frame(&mut rx), request);
        assert!(!published(&engine));
    }
    drop(listener);

    install_http(&engine).await;
    let mut paused = engine.as_ref().clone();
    let resume = Arc::new(tokio::sync::Notify::new());
    paused.pause_prepared_http = Some((worker.id, resume.clone()));
    let mut pending = std::pin::pin!(register(&paused, &worker, &http));
    assert!(futures_util::poll!(&mut pending).is_pending());
    let _listener = reserve(&engine);
    resume.notify_one();
    pending.await;
    refused_as_reserved(&frame(&mut rx), &http);
    assert!(!published(&engine));

    // A worker with no `rbac` on its listener can have it.
    let (trusted, mut rx) = peer(&engine, session(&engine, true, false), &[PUB]);
    register(&engine, &trusted, &regular).await;
    outcome(&frame(&mut rx), "functionregistered", &regular);
}

/// Who has the id already keeps the publication that it has, with no change to it.
#[tokio::test]
async fn a_client_cannot_publish_again_an_id_that_a_listener_calls_now() {
    let engine = Engine::new();
    let (worker, mut rx) = peer(&engine, client(&engine), &[PUB]);
    let a = fixture("register_a");
    register(&engine, &worker, &a).await;
    outcome(&frame(&mut rx), "functionregistered", &a);
    let handler = engine.functions.get_handler(NS, EFFECTIVE).unwrap();

    let _listener = reserve(&engine);
    let b = fixture("register_b");
    register(&engine, &worker, &b).await;
    refused_as_reserved(&frame(&mut rx), &b);
    let current = engine.functions.get_handler(NS, EFFECTIVE).unwrap();
    assert!(Arc::ptr_eq(&handler, &current));
    assert!(matches!(
        current(None, Value::Null, None, None).await,
        FunctionResult::Deferred
    ));
    assert_eq!(frame(&mut rx)["publication_id"], a["publication_id"]);
}
