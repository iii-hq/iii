// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The observers of a worker whose listener has a middleware: the middleware is called in the
//! place of the target, and no limit goes through it. The rule is the one of a direct call.

use super::*;
use crate::workers::{
    calls_record::{CallEvent, Made, Why},
    worker::{WorkerManagerConfig, rbac_session::Session},
};

const MIDDLEWARE: &str = "auth::middleware";

/// `app` observes, `producer` has the source, and `host` has the target and the middleware.
struct Gate {
    engine: Arc<Engine>,
    app: WorkerConnection,
    answers: mpsc::Receiver<Outbound>,
    producer: WorkerConnection,
    results: mpsc::Receiver<Outbound>,
    host: WorkerConnection,
    calls: mpsc::Receiver<Outbound>,
}

fn effect(kind: &str, name: &str) -> Value {
    json!([{"kind":kind, "name":name}])
}

fn reads() -> Message {
    registration(TARGET, effect("read", "orders:Orders"), None)
}

async fn refusal(rx: &mut mpsc::Receiver<Outbound>) -> crate::protocol::ErrorBody {
    let answer = next(rx).await;
    let Message::InvocationResult {
        error: Some(error), ..
    } = answer
    else {
        panic!("expected a refusal, got {answer:?}");
    };
    error
}

/// A connection of `app`, whose listener has the middleware.
fn behind_middleware(
    engine: &Arc<Engine>,
    features: &[&str],
) -> (WorkerConnection, mpsc::Receiver<Outbound>) {
    let (mut app, answers) = worker(engine, "app", features);
    let session = Arc::new(Session {
        engine: engine.clone(),
        config: Arc::new(WorkerManagerConfig {
            middleware_function_id: Some(MIDDLEWARE.into()),
            ..Default::default()
        }),
        ip_address: "127.0.0.1".into(),
        session_id: Uuid::new_v4(),
        namespaces: Default::default(),
        allowed_functions: vec![],
        forbidden_functions: vec![],
        allow_function_registration: true,
        context: json!({}),
        function_registration_prefix: None,
        fx_seal: None,
    });
    app.session = Some(session.clone());
    let mut connected = engine.worker_registry.workers.get_mut(&app.id).unwrap();
    connected.session = Some(session);
    drop(connected);
    (app, answers)
}

impl Gate {
    async fn without_target() -> Self {
        let engine = Arc::new(Engine::new());
        engine.calls.turn_on();
        let features = [test_support::CAPTURE_ONLY, test_support::FX_DELIVERY].concat();
        let (app, answers) = behind_middleware(&engine, &features);
        let (producer, results) = worker(&engine, "producer", &[]);
        let (host, calls) = worker(&engine, "host", test_support::FX_DELIVERY);
        register(&engine, &producer, SOURCE, json!([])).await;
        let mut gate = Self {
            engine,
            app,
            answers,
            producer,
            results,
            host,
            calls,
        };
        gate.publish(registration(MIDDLEWARE, effect("write", "auth:Log"), None))
            .await;
        gate
    }

    async fn new() -> Self {
        let mut gate = Self::without_target().await;
        gate.publish(reads()).await;
        gate
    }

    async fn publish(&mut self, message: Message) {
        test_support::publish_fx(&self.engine, &self.host, &mut self.calls, message).await;
    }

    async fn observe(&mut self, state: ObserverState) -> Option<crate::protocol::ErrorBody> {
        observe(&self.engine, &self.app, &mut self.answers, SOURCE, state).await
    }

    /// `producer` had a call of the source with `input`.
    async fn fire(&self, input: Value) {
        report_input(&self.engine, &self.producer, &input).await;
    }

    async fn call(&self, by: &WorkerConnection, activation: bool, data: Value) {
        let mut call = json!({"type":"invokefunction", "invocation_id":Uuid::new_v4(),
            "function_id":TARGET, "data":data});
        if activation {
            call["activation"] = json!({"observer_id":OBSERVER});
        }
        send(&self.engine, by, call).await;
    }

    /// The refusal of a call that `producer` makes through the observer.
    async fn refused_through_the_observer(&mut self, data: Value) -> crate::protocol::ErrorBody {
        self.call(&self.producer, true, data).await;
        refusal(&mut self.results).await
    }

    /// The next call that `host` gets: it is of the middleware, with no limit on it. Answers it.
    async fn intercepts(&mut self) -> Value {
        let Message::InvokeFunction {
            invocation_id: Some(id),
            function_id,
            data,
            fx_context,
            ..
        } = next(&mut self.calls).await
        else {
            panic!("expected a call");
        };
        assert_eq!(function_id, MIDDLEWARE);
        assert!(fx_context.is_none());
        self.answer(id).await;
        data
    }

    async fn answer(&self, id: Uuid) {
        let answer = json!({"type":"invocationresult", "invocation_id":id,
            "function_id":MIDDLEWARE, "result":true});
        send(&self.engine, &self.host, answer).await;
    }

    fn nothing_ran(&mut self) {
        assert!(
            self.calls.try_recv().is_err(),
            "neither the middleware nor the target may run"
        );
    }

    fn made(&self) -> Vec<Made> {
        let events = self.engine.calls.events(0).events;
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, CallEvent::Deliver(_) | CallEvent::Call(_))),
            "the target was not called: {events:?}"
        );
        let made = events.into_iter().filter_map(|event| match event {
            CallEvent::Made(made) if made.why == Why::Middleware => Some(made),
            _ => None,
        });
        made.collect()
    }

    /// The activations that the engine counted since the last call of this.
    fn new_activations(&self) -> u64 {
        let observer = self.engine.observers.get(OBSERVER).unwrap();
        let counted = observer.counters().activations.unexported();
        counted.map(|(_, count)| count).sum()
    }

    fn denials(&self) -> Option<u64> {
        let observer = self.engine.observers.get(OBSERVER).unwrap();
        observer.failure_snapshot().get("FX_DENIED").copied()
    }

    fn pending_for_fx(&self) {
        let (state, reason) = self
            .engine
            .observers
            .get(OBSERVER)
            .unwrap()
            .snapshot_state();
        assert_eq!(state, ObserverState::Pending);
        assert_eq!(reason.unwrap().code, "FX_DENIED");
    }
}

#[tokio::test]
async fn an_observer_with_a_tier_is_refused_as_a_direct_call_is() {
    // The first tier allows the target only, the second one the middleware too.
    for write in [json!([]), json!("all")] {
        let mut gate = Gate::new().await;
        let effects = json!({"read":"all", "write":write, "connects":"all"});
        tier_effects(&gate.engine, &gate.app, effects);

        gate.call(&gate.app, false, json!({})).await;
        let direct = refusal(&mut gate.answers).await;
        assert_eq!(direct.code, "FX_DENIED");

        let refused = gate.observe(ObserverState::Error).await.expect("a reason");
        assert_eq!(
            (refused.code, refused.message),
            (direct.code, direct.message)
        );
        assert!(gate.engine.observers.get(OBSERVER).is_none());
        gate.fire(json!({})).await;
        gate.nothing_ran();
    }
}

#[tokio::test]
async fn a_tier_that_comes_later_stops_each_event_and_each_call_through_the_observer() {
    let mut gate = Gate::new().await;
    assert!(gate.observe(ObserverState::Active).await.is_none());
    gate.fire(json!({"n":1})).await;
    let Message::InvokeFunction {
        invocation_id: Some(first),
        function_id,
        ..
    } = next(&mut gate.calls).await
    else {
        panic!("expected a call");
    };
    assert_eq!(function_id, MIDDLEWARE);
    // The second event waits behind the first.
    gate.fire(json!({"n":2})).await;
    assert_eq!(gate.engine.observers.in_flight(OBSERVER), Some((1, 1)));

    let effects = json!({"read":"all", "write":"all", "connects":"all"});
    tier_effects(&gate.engine, &gate.app, effects);
    gate.answer(first).await;
    let engine = gate.engine.clone();
    wait_until(|| engine.observers.in_flight(OBSERVER) == Some((0, 0))).await;
    assert_eq!(gate.denials(), Some(1), "the queued event");

    // A refused event uses no fire.
    let observer = gate.engine.observers.get(OBSERVER).unwrap();
    let fires = observer.fires();
    gate.fire(json!({"n":3})).await;
    assert_eq!(gate.denials(), Some(2));
    assert_eq!(observer.fires(), fires);
    let refused = gate.refused_through_the_observer(json!({"n":4})).await;
    assert_eq!(refused.code, "FX_DENIED");
    assert_eq!(gate.denials(), Some(3));
    let events = gate.engine.calls.events(0).events;
    let [CallEvent::Attempt(attempt), CallEvent::Denied(denied)] = &events[events.len() - 2..]
    else {
        panic!("the call has its number and its refusal: {events:?}");
    };
    assert_eq!(
        (attempt.attempt, "FX_DENIED"),
        (denied.attempt, denied.code.as_str())
    );

    gate.nothing_ran();
    assert_eq!(gate.made().len(), 1);
    assert_eq!(gate.new_activations(), 1);
}

#[tokio::test]
async fn a_target_that_comes_later_does_not_activate_an_observer_with_a_tier() {
    let mut gate = Gate::without_target().await;
    tier(&gate.engine, &gate.app, json!("all"));
    assert!(gate.observe(ObserverState::Pending).await.is_none());
    gate.publish(reads()).await;
    gate.pending_for_fx();
    gate.fire(json!({})).await;
    gate.nothing_ran();
}

/// The limits that start at the target do not go through the middleware either.
#[tokio::test]
async fn a_target_with_a_bound_is_refused_with_no_tier() {
    let schema = json!({"type":"object"});
    let bounded = || registration(TARGET, json!([]), Some(schema.clone()));
    let mut gate = Gate::without_target().await;
    gate.publish(bounded()).await;
    let refused = gate.observe(ObserverState::Error).await.expect("a reason");
    assert_eq!(refused.code, "FX_DENIED");

    let mut gate = Gate::new().await;
    assert!(gate.observe(ObserverState::Active).await.is_none());
    gate.publish(bounded()).await;
    gate.pending_for_fx();
    gate.fire(json!({})).await;
    gate.nothing_ran();
}

#[tokio::test]
async fn with_no_limits_an_observer_goes_through_the_middleware() {
    let mut gate = Gate::new().await;
    // Another worker has a tier: the checks are on.
    let (other, _others) = worker(&gate.engine, "other", test_support::CAPTURE_ONLY);
    tier(&gate.engine, &other, json!([]));
    assert!(gate.observe(ObserverState::Active).await.is_none());
    let observer = gate.engine.observers.get(OBSERVER).unwrap();

    gate.fire(json!({"n":1})).await;
    let seen = gate.intercepts().await;
    assert_eq!(seen["function_id"], TARGET);
    assert_eq!(seen["payload"], json!({"n":1}));
    wait_until(|| gate.engine.observers.in_flight(OBSERVER) == Some((0, 0))).await;
    assert_eq!(gate.new_activations(), 1);
    let made = gate.made();
    let [activation] = made.as_slice() else {
        panic!("one event for one activation: {made:?}");
    };
    assert_eq!(activation.function_id, MIDDLEWARE);
    assert_eq!(activation.caller.as_ref().unwrap().worker, "app");
    assert_eq!(activation.attempt, None);

    gate.call(&gate.producer, true, json!({"n":2})).await;
    assert_eq!(gate.intercepts().await["payload"], json!({"n":2}));
    let made = gate.made();
    let [_, call] = made.as_slice() else {
        panic!("one event for one call: {made:?}");
    };
    assert_eq!(call.function_id, MIDDLEWARE);
    assert!(call.attempt.is_some());
    assert!(observer.failure_snapshot().is_empty());
    gate.nothing_ran();
}

/// The observer has no limits, but who calls through it has.
#[tokio::test]
async fn a_call_through_the_observer_from_a_worker_with_a_tier_is_refused() {
    let mut gate = Gate::new().await;
    tier(&gate.engine, &gate.producer, json!("all"));
    assert!(gate.observe(ObserverState::Active).await.is_none());
    let refused = gate.refused_through_the_observer(json!({})).await;
    assert_eq!(refused.code, "FX_DENIED");
    gate.nothing_ran();
    assert!(gate.made().is_empty());
}

/// The engine checks the function ids that the middleware gets at the marked places of its own
/// input, as on a direct call.
#[tokio::test]
async fn the_references_of_the_middleware_are_checked_before_it_runs() {
    let mut gate = Gate::new().await;
    let marked = json!({"type":"string", "x-iii-function-ref":true});
    let mut middleware = registration(MIDDLEWARE, json!([]), None);
    if let Message::RegisterFunction { request_format, .. } = &mut middleware {
        *request_format = Some(
            json!({"type":"object", "required":["payload"], "properties":{
                "payload":{"type":"object", "required":["cb"], "properties":{"cb":marked}}
            }}),
        );
    }
    gate.publish(middleware).await;
    assert!(gate.observe(ObserverState::Active).await.is_none());

    gate.fire(json!({})).await;
    let engine = gate.engine.clone();
    wait_until(|| engine.observers.in_flight(OBSERVER) == Some((0, 0))).await;
    assert_eq!(gate.denials(), Some(1));
    let refused = gate.refused_through_the_observer(json!({})).await;
    assert_eq!(refused.code, "FX_DENIED");
    assert_eq!(gate.denials(), Some(2));
    gate.nothing_ran();
    assert!(gate.made().is_empty());
    assert_eq!(gate.new_activations(), 0);

    gate.fire(json!({"cb":TARGET})).await;
    assert_eq!(gate.intercepts().await["payload"]["cb"], TARGET);
    gate.call(&gate.producer, true, json!({"cb":TARGET})).await;
    assert_eq!(gate.intercepts().await["payload"]["cb"], TARGET);
    assert_eq!(gate.denials(), Some(2));
}

/// Nobody calls a private function of another worker, and the engine does not for a listener.
#[tokio::test]
async fn a_private_middleware_does_not_run() {
    let mut gate = Gate::new().await;
    assert!(gate.observe(ObserverState::Active).await.is_none());
    let mut middleware = registration(MIDDLEWARE, json!([]), None);
    if let Message::RegisterFunction { private, .. } = &mut middleware {
        *private = true;
    }
    gate.publish(middleware).await;

    gate.fire(json!({"n":1})).await;
    let engine = gate.engine.clone();
    wait_until(|| engine.observers.in_flight(OBSERVER) == Some((0, 0))).await;
    let observer = gate.engine.observers.get(OBSERVER).unwrap();
    assert_eq!(observer.failure_snapshot().values().sum::<u64>(), 1);
    let refused = gate.refused_through_the_observer(json!({"n":2})).await;
    assert_eq!(refused.code, crate::protocol::FORBIDDEN);
    gate.nothing_ran();
    assert!(gate.made().is_empty());
}

/// No middleware is between a worker and its own function, also after the worker connects again.
#[tokio::test]
async fn an_observer_with_a_tier_calls_a_function_of_its_own_worker() {
    let mut gate = Gate::without_target().await;
    test_support::publish_fx(&gate.engine, &gate.app, &mut gate.answers, reads()).await;
    tier(&gate.engine, &gate.app, json!("all"));
    assert!(gate.observe(ObserverState::Active).await.is_none());
    let to_target = |call: &Message| {
        assert!(
            matches!(call, Message::InvokeFunction { function_id, fx_context: Some(_), .. }
                if function_id == TARGET),
            "{call:?}"
        );
    };
    gate.fire(json!({"n":1})).await;
    to_target(&next(&mut gate.answers).await);

    let (previous, token) = (gate.app.id, gate.app.reattach_token);
    gate.engine.cleanup_worker(&gate.app).await;
    let features = [test_support::CAPTURE_ONLY, test_support::FX_DELIVERY].concat();
    let (app, mut answers) = behind_middleware(&gate.engine, &features);
    tier(&gate.engine, &app, json!("all"));
    let observers = &gate.engine.observers;
    let token = Some(token.to_string());
    assert!(
        observers
            .reattach(&gate.engine, previous, token.as_deref(), &app)
            .await
    );
    let mut again = reads();
    if let Message::RegisterFunction { publication_id, .. } = &mut again {
        *publication_id = Some(Uuid::new_v4());
    }
    gate.engine.router_msg(&app, &again).await.unwrap();
    let observer = gate.engine.observers.get(OBSERVER).unwrap();
    let (state, reason) = observer.snapshot_state();
    assert_eq!(state, ObserverState::Active, "{reason:?}");
    gate.fire(json!({"n":2})).await;
    let call = loop {
        match next(&mut answers).await {
            call @ Message::InvokeFunction { .. } => break call,
            _ => continue,
        }
    };
    to_target(&call);
    gate.nothing_ran();
}
