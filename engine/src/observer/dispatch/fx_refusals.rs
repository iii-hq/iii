// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

use std::{sync::Arc, time::Duration};

use serde_json::{Value, json};
use tokio::sync::mpsc;
use uuid::Uuid;

use super::ObserverCall;
use crate::{
    engine::{Engine, EngineTrait, Outbound},
    fx::WorkerFx,
    invocation::Completion,
    observer::events::test_support,
    protocol::{Activation, ErrorBody, FEATURE_FX_CONTEXT_V1, FEATURE_FX_PUBLICATION_V1, Message},
    worker_connections::WorkerConnection,
};

const SOURCE: &str = "orders::read";
const TARGET: &str = "sink::accept";
const OBSERVER: &str = "test-refusal";
const WAIT: Duration = Duration::from_secs(5);

struct Fixture {
    engine: Arc<Engine>,
    host: WorkerConnection,
    target: WorkerConnection,
    target_publication: Option<Uuid>,
    host_rx: mpsc::Receiver<Outbound>,
    target_rx: mpsc::Receiver<Outbound>,
    _creator_rx: mpsc::Receiver<Outbound>,
}

impl Fixture {
    async fn new(target_features: &[&str]) -> Self {
        Self::with_references(target_features, false).await
    }

    async fn with_references(target_features: &[&str], marked: bool) -> Self {
        let engine = Arc::new(Engine::new());
        let (creator, _creator_rx) = test_support::worker(&engine);
        let (host, mut host_rx) = test_support::worker_with(&engine, test_support::CURRENT_SDK);
        let (target, mut target_rx) = test_support::worker_with(&engine, target_features);
        let set_effect_set = || {
            let fx = WorkerFx::parse(&json!({"allowed_effects": [{
                "name": "reader", "grade": "declared",
                "effects": {"read": "all", "connects": "all"}
            }]}))
            .unwrap();
            let scope = fx.scope(Some("viewer"), &creator.id.to_string()).unwrap();
            engine.set_worker_fx(&creator.id, fx, scope);
        };
        let ready = test_support::FX_DELIVERY
            .iter()
            .all(|f| target_features.contains(f));
        if ready {
            set_effect_set();
        }
        let mut target_publication = None;
        for (worker, id) in [(&host, SOURCE), (&target, TARGET)] {
            let mut frame = json!({
                "type": "registerfunction", "id": id,
                "effects": {"grade":"confirmed","earned_by":{"tool":"test","method":"compiled","gaps":[]}, "list": []}
            });
            if id == TARGET && marked {
                let reference = json!({"type":"string","x-iii-function-ref":true});
                frame["request_format"] = json!({"type":"object", "required":["input"], "properties": {
                    "input":{"type":"object","properties":{"cb":reference},"required":["cb"]}
                }});
            }
            let msg = serde_json::from_value(frame).unwrap();
            if id == TARGET && target_features.contains(&FEATURE_FX_PUBLICATION_V1) {
                target_publication =
                    Some(test_support::publish_fx(&engine, worker, &mut target_rx, msg).await);
            } else {
                engine.router_msg(worker, &msg).await.unwrap();
            }
        }
        let mut request = test_support::request(OBSERVER, SOURCE, TARGET, None);
        if marked {
            request.source.capture = Some(vec![crate::protocol::Capture::Input]);
        }
        request.source.raw_input = !marked;
        engine.observers.observe(&engine, &creator, request).await;
        let ack = tokio::time::timeout(WAIT, async {
            loop {
                if let Some(Message::ObserverAdded {
                    function_id,
                    namespace,
                    revision,
                    observer,
                }) = host_rx.recv().await.unwrap().into_message()
                {
                    return Message::ObserverAck {
                        function_id,
                        namespace: Some(namespace),
                        revision,
                        id: observer.id,
                        error: None,
                    };
                }
            }
        })
        .await
        .expect("the source host was told about its observer");
        engine.router_msg(&host, &ack).await.unwrap();
        assert!(engine.observers.get(OBSERVER).unwrap().is_active());
        if !ready {
            // Exercise activation refusal, not rejection of a prospective observer.
            set_effect_set();
        }
        Self {
            engine,
            host,
            target,
            target_publication,
            host_rx,
            target_rx,
            _creator_rx,
        }
    }

    async fn trigger(&mut self, payload: Value) {
        let engine = self.engine.clone();
        let source = iii_compose_base::task::spawn(async move {
            engine
                .call(crate::engine::Cause::unknown(), SOURCE, payload)
                .await
        });
        let (id, _, _) = next_delivery(&mut self.host_rx, None).await;
        self.engine
            .router_msg(&self.host, &reply(SOURCE, id, None))
            .await
            .unwrap();
        source.await.unwrap().unwrap();
    }

    fn explicit(
        &self,
        request_id: Uuid,
        data: Value,
    ) -> tokio::task::JoinHandle<Result<Option<Value>, ErrorBody>> {
        let engine = self.engine.clone();
        let host = self.host.clone();
        iii_compose_base::task::spawn(async move {
            engine
                .observers
                .observer_call(
                    &host,
                    ObserverCall {
                        invocation_id: Some(request_id),
                        data,
                        caller: None,
                        observe_depth: None,
                        activation: Activation {
                            observer_id: OBSERVER.into(),
                            activation_id: None,
                        },
                        traceparent: None,
                        baggage: None,
                        fire_and_forget: false,
                        attempt: None,
                    },
                )
                .await
        })
    }

    async fn assert_counts(&self, fx_denied: u64, too_large: u64, target_error: u64) {
        tokio::time::timeout(WAIT, async {
            while self.engine.observers.in_flight(OBSERVER) != Some((0, 0)) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("observer did not settle");
        let info = self
            .engine
            .observers
            .get_info(&self.engine, None, OBSERVER)
            .unwrap();
        let failures = &info.activation_failures;
        assert_eq!(failures.get("FX_DENIED").copied().unwrap_or(0), fx_denied);
        assert_eq!(
            failures.get("TARGET_ERROR").copied().unwrap_or(0),
            target_error
        );
        assert_eq!(failures.values().sum::<u64>(), fx_denied + target_error);
        assert_eq!(
            info.dropped.get("TOO_LARGE").copied().unwrap_or(0),
            too_large
        );
    }

    // Simulate the size guard at the writer boundary. The callback has only
    // queued the frame here: the mock never forwards the oversized frame.
    async fn reject_oversize(&mut self, expected: Option<Uuid>, error: ErrorBody) -> Uuid {
        let (delivery, size, restricted) =
            next_delivery(&mut self.target_rx, self.target_publication).await;
        assert!(restricted);
        if let Some(request) = expected {
            assert_ne!(delivery, request, "the caller's ID is not the writer's ID");
        }
        let limit = 1024;
        assert!(size > limit);
        let execution = self.target.executions.lock().remove(&delivery).unwrap();
        let pending = self
            .engine
            .invocations
            .take_generation(&delivery, execution.generation)
            .unwrap();
        self.engine.observers.refused_send(delivery, size, limit);
        pending.complete(Completion::from(Err(error)));
        delivery
    }
}

async fn next_delivery(
    rx: &mut mpsc::Receiver<Outbound>,
    expected: Option<Uuid>,
) -> (Uuid, usize, bool) {
    tokio::time::timeout(WAIT, async {
        loop {
            let outbound = rx.recv().await.unwrap();
            let size = match &outbound {
                Outbound::Invoke { frame, .. } => frame.len(),
                Outbound::Protocol(msg @ Message::InvokeFunction { .. }) => {
                    serde_json::to_vec(msg).unwrap().len()
                }
                _ => continue,
            };
            if let Some(Message::InvokeFunction {
                invocation_id: Some(id),
                fx_context,
                publication_id,
                ..
            }) = outbound.into_message()
            {
                assert_eq!(publication_id, expected);
                return (id, size, fx_context.is_some());
            }
        }
    })
    .await
    .expect("no invocation was queued")
}

fn reply(function_id: &str, invocation_id: Uuid, error: Option<ErrorBody>) -> Message {
    Message::InvocationResult {
        invocation_id,
        function_id: function_id.into(),
        result: None,
        error,
        traceparent: None,
        baggage: None,
        matched: None,
        delivered: false,
    }
}

#[tokio::test]
async fn marked_references_use_projected_and_explicit_inputs() {
    let mut fixture = Fixture::with_references(test_support::FX_DELIVERY, true).await;
    fixture.trigger(json!({"cb":"missing::reference"})).await;
    tokio::time::timeout(WAIT, async {
        let observer = fixture.engine.observers.get(OBSERVER).unwrap();
        while observer.failure_snapshot().get("FX_DENIED") != Some(&1) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("observer must refuse unresolved projected input");
    // The source itself is a known, effect-free worker function. If the check
    // reads its original payload instead of the projected envelope, it fails.
    fixture.trigger(json!({"cb":SOURCE})).await;
    let (activation, _, restricted) =
        next_delivery(&mut fixture.target_rx, fixture.target_publication).await;
    assert!(restricted);
    fixture
        .engine
        .router_msg(&fixture.target, &reply(TARGET, activation, None))
        .await
        .unwrap();
    fixture.assert_counts(1, 0, 0).await;
    assert_eq!(
        fixture
            .explicit(Uuid::new_v4(), json!({"cb":SOURCE}))
            .await
            .unwrap()
            .unwrap_err()
            .code,
        "FX_DENIED"
    );
    let allowed = fixture.explicit(Uuid::new_v4(), json!({"input":{"cb":SOURCE}}));
    let (activation, _, restricted) =
        next_delivery(&mut fixture.target_rx, fixture.target_publication).await;
    assert!(restricted);
    fixture
        .engine
        .router_msg(&fixture.target, &reply(TARGET, activation, None))
        .await
        .unwrap();
    allowed.await.unwrap().unwrap();
}

#[tokio::test]
async fn missing_fx_context_feature_is_a_refusal_for_automatic_and_explicit_calls() {
    let mut fixture = Fixture::new(&[]).await;
    fixture.trigger(json!({})).await;
    let observer = fixture.engine.observers.get(OBSERVER).unwrap();
    tokio::time::timeout(WAIT, async {
        while observer.failure_snapshot().get("FX_DENIED") != Some(&1) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("missing fx.context.v1 should count as FX_DENIED");
    fixture.assert_counts(1, 0, 0).await;
    // Transport is checked at admission, before spending a fire or reserving a slot.
    assert_eq!(observer.fires.load(std::sync::atomic::Ordering::Acquire), 0);
    assert!(fixture.target_rx.try_recv().is_err());

    let error = fixture
        .explicit(Uuid::new_v4(), json!({}))
        .await
        .unwrap()
        .unwrap_err();
    assert_eq!(serde_json::to_value(error).unwrap(), serde_json::to_value(
        ErrorBody::new("FX_DENIED", "Upgrade the worker hosting sink::accept: restricted deliveries require fx.context.v1")
            .with_details(serde_json::Map::from_iter([
                ("function_id".into(), json!(TARGET)),
                ("required_feature".into(), json!(FEATURE_FX_CONTEXT_V1)),
            ]))
    ).unwrap());
    fixture.assert_counts(2, 0, 0).await;
    assert_eq!(observer.fires.load(std::sync::atomic::Ordering::Acquire), 0);
    assert!(fixture.target_rx.try_recv().is_err());
}

#[tokio::test]
async fn the_writer_rejects_restricted_calls_by_delivery_id() {
    let mut fixture = Fixture::new(test_support::FX_DELIVERY).await;
    let input = json!("x".repeat(4096));
    let error = ErrorBody::new("payload_too_large", "the writer refused the frame");
    fixture.trigger(input.clone()).await;
    let automatic = fixture.reject_oversize(None, error.clone()).await;
    fixture.assert_counts(0, 1, 0).await;

    let request = Uuid::new_v4();
    let explicit = fixture.explicit(request, input);
    let delivery = fixture.reject_oversize(Some(request), error.clone()).await;
    assert_ne!(automatic, delivery);
    assert_eq!(
        serde_json::to_value(explicit.await.unwrap().unwrap_err()).unwrap(),
        serde_json::to_value(error).unwrap()
    );
    fixture.assert_counts(0, 2, 0).await;
}

#[tokio::test]
async fn worker_errors_using_refusal_codes_are_still_target_failures() {
    let mut fixture = Fixture::new(test_support::FX_DELIVERY).await;
    for (index, code) in ["FX_DENIED", "payload_too_large"].into_iter().enumerate() {
        let error = ErrorBody::new(code, "returned by the worker");
        fixture.trigger(json!({})).await;
        let (id, _, _) = next_delivery(&mut fixture.target_rx, fixture.target_publication).await;
        fixture
            .engine
            .router_msg(&fixture.target, &reply(TARGET, id, Some(error.clone())))
            .await
            .unwrap();
        fixture.assert_counts(0, 0, (index * 2 + 1) as u64).await;

        let explicit = fixture.explicit(Uuid::new_v4(), json!({}));
        let (id, _, _) = next_delivery(&mut fixture.target_rx, fixture.target_publication).await;
        fixture
            .engine
            .router_msg(&fixture.target, &reply(TARGET, id, Some(error)))
            .await
            .unwrap();
        assert_eq!(explicit.await.unwrap().unwrap_err().code, code);
        fixture.assert_counts(0, 0, (index * 2 + 2) as u64).await;
    }
}
