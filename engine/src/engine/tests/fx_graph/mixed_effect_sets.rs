// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! One connection answers a call with limits and does other work at the same time.

use super::*;
use crate::{
    engine::Handler,
    fx::context::{FxContext, FxPath},
    observer::events::test_support,
    protocol::{CallAction, ErrorBody, ParentCaller},
    worker_connections::MAX_GIVEN_UP,
};
use tokio::task::JoinHandle;
use uuid::Uuid;

const NS: &str = "shop";
const PLAIN: &str = "w::plain";
const LIMITED: &str = "w::limited";
const LEAF: &str = "leaf::ping";
const SOURCE: &str = "w::on-event";

type Rx = mpsc::Receiver<Outbound>;

fn path(name: &str) -> FxPath {
    let scope = serde_json::from_value(
        json!({"origin":{"worker":name},"allowed_effects":[{"name":"reader",
        "grade":"declared","effects":{"read":"all","connects":"all"},"unknown":"all"}]}),
    );
    FxPath::try_from(vec![scope.unwrap()]).unwrap()
}

async fn next(rx: &mut Rx) -> Message {
    let next = tokio::time::timeout(Duration::from_secs(5), rx.recv()).await;
    next.expect("no frame").unwrap().into_message().unwrap()
}

/// The worker `w`, a client that calls it, and a worker that `w` calls.
struct Mixed {
    engine: Arc<Engine>,
    client: WorkerConnection,
    _at_client: Rx,
    w: WorkerConnection,
    at_w: Rx,
    leaf: WorkerConnection,
    at_leaf: Rx,
}

impl Mixed {
    async fn new() -> Self {
        ensure_default_meter();
        let engine = Arc::new(Engine::new());
        let (client, _at_client) = connect(&engine, NS).await;
        let (w, mut at_w) = connect(&engine, NS).await;
        let (leaf, mut at_leaf) = connect(&engine, NS).await;
        enable_fx_delivery(&w);
        enable_fx_delivery(&leaf);
        for name in [PLAIN, LIMITED, SOURCE] {
            register_fx(&engine, &w, &mut at_w, name, None).await;
        }
        register_fx(&engine, &leaf, &mut at_leaf, LEAF, None).await;
        Self {
            engine,
            client,
            _at_client,
            w,
            at_w,
            leaf,
            at_leaf,
        }
    }

    /// A call with limits that `w` answers now. The task is its caller.
    async fn limited(&mut self, label: &str) -> (JoinHandle<()>, Uuid, FxContext) {
        let (engine, client, limits) = (self.engine.clone(), self.client.clone(), path(label));
        let caller = tokio::spawn(async move {
            let _ = engine
                .remember_invocation(
                    &client,
                    None,
                    LIMITED,
                    Some(NS),
                    json!({}),
                    None,
                    None,
                    None,
                    None,
                    None,
                    Some(limits),
                )
                .await;
        });
        match next(&mut self.at_w).await {
            Message::InvokeFunction {
                invocation_id: Some(id),
                fx_context: Some(reference),
                ..
            } => (caller, id, reference),
            other => panic!("expected a delivery with limits: {other:?}"),
        }
    }

    /// A call with no limits that `w` answers now.
    async fn plain(&mut self, action: Option<CallAction>) -> Uuid {
        let mut request = call(PLAIN, Some(NS), None);
        set_action(&mut request, action);
        self.engine
            .router_msg(&self.client, &request)
            .await
            .unwrap();
        plain_delivery(&mut self.at_w, PLAIN).await
    }

    /// `n` calls of the observer `watch` that `w` runs on after their timeout.
    async fn past_timeout(&mut self, n: usize) -> Vec<Uuid> {
        let mut ids = Vec::new();
        for _ in 0..n {
            event(self).await;
            ids.push(plain_delivery(&mut self.at_w, PLAIN).await);
        }
        wait_until(|| {
            let running = self.w.executions.lock();
            ids.iter()
                .all(|id| running.get(id).is_none_or(|e| e.abandoned))
        })
        .await;
        ids
    }

    async fn answer(&self, id: Uuid) {
        answer(&self.engine, &self.w, id).await;
    }

    async fn send(&self, frame: &Message) {
        self.engine.router_msg(&self.w, frame).await.unwrap();
    }

    /// The call of `w` reaches the other worker, with no limits.
    async fn passes(&mut self, frame: Message) {
        self.send(&frame).await;
        let id = plain_delivery(&mut self.at_leaf, LEAF).await;
        answer(&self.engine, &self.leaf, id).await;
        if has_answer(&frame) {
            let answer = next(&mut self.at_w).await;
            assert!(
                matches!(answer, Message::InvocationResult { error: None, .. }),
                "{answer:?}"
            );
        }
    }

    /// The engine refuses the call of `w`, and no worker gets it.
    async fn refused(&mut self, frame: Message) -> ErrorBody {
        self.send(&frame).await;
        let Message::InvocationResult {
            error: Some(error), ..
        } = next(&mut self.at_w).await
        else {
            panic!("expected a refusal of {frame:?}");
        };
        assert_eq!(error.code, "FX_DENIED");
        assert!(self.at_leaf.try_recv().is_err());
        error
    }
}

async fn plain_delivery(rx: &mut Rx, function: &str) -> Uuid {
    match next(rx).await {
        Message::InvokeFunction {
            invocation_id: Some(id),
            fx_context: None,
            function_id,
            ..
        } if function_id == function => id,
        other => panic!("expected {function} with no limits: {other:?}"),
    }
}

async fn answer(engine: &Engine, worker: &WorkerConnection, id: Uuid) {
    let reply = json!({"type":"invocationresult","invocation_id":id,"function_id":"","result":1});
    let reply = serde_json::from_value(reply).unwrap();
    engine.router_msg(worker, &reply).await.unwrap();
}

fn set_action(frame: &mut Message, value: Option<CallAction>) {
    if let Message::InvokeFunction { action, .. } = frame {
        *action = value;
    }
}

fn has_answer(frame: &Message) -> bool {
    matches!(frame, Message::InvokeFunction { action: None, .. })
}

/// A call from the handler that runs `invocation`, as each SDK sends it.
fn from_handler(invocation: impl ToString) -> Message {
    let mut frame = call(LEAF, Some(NS), None);
    if let Message::InvokeFunction { caller, .. } = &mut frame {
        *caller = Some(Box::new(Caller {
            function_id: Some(PLAIN.into()),
            invocation_id: Some(invocation.to_string()),
            ..Default::default()
        }));
    }
    frame
}

/// A call from a function that `w` called itself, in process, from the handler that runs `parent`.
/// The SDK made its id. The four SDKs call in process only when the handler carries no limits, so
/// a parent with limits is here only when its code lost them.
fn from_own_function(parent: impl ToString) -> Message {
    called_by(Uuid::new_v4(), parent)
}

fn called_by(invocation: Uuid, parent: impl ToString) -> Message {
    let mut frame = from_handler(invocation);
    if let Message::InvokeFunction {
        caller: Some(caller),
        ..
    } = &mut frame
    {
        caller.parent = Some(ParentCaller {
            function_id: Some(PLAIN.into()),
            invocation_id: Some(parent.to_string()),
            ..Default::default()
        });
    }
    frame
}

fn through_observer(mut frame: Message) -> Message {
    if let Message::InvokeFunction { activation, .. } = &mut frame {
        *activation = Some(crate::protocol::Activation {
            observer_id: "watch".into(),
            activation_id: None,
        });
    }
    frame
}

/// `creator` has `target` called for each event of `w`.
async fn observe(m: &Mixed, creator: &WorkerConnection, target: &str) {
    let mut request = test_support::request("watch", SOURCE, target, None);
    request.max_in_flight = Some(1);
    request.source.namespace = Some(NS.into());
    request.source.raw_input = true;
    request.target.namespace = Some(NS.into());
    test_support::observe_request(&m.engine, creator, request).await;
}

#[tokio::test]
async fn a_handler_with_no_limits_calls_out_beside_a_call_with_limits() {
    let mut m = Mixed::new().await;
    let before = m.plain(None).await;
    let (_a, limited, reference) = m.limited("alpha").await;
    let (_b, ..) = m.limited("beta").await;
    let beside = m.plain(None).await;
    let void = m.plain(Some(CallAction::Void)).await;
    for id in [before, beside, void] {
        m.passes(from_handler(id)).await;
        let mut frame = from_handler(id);
        set_action(&mut frame, Some(CallAction::Void));
        m.passes(frame).await;
    }

    // The handler that has limits keeps them.
    let mut frame = from_handler(limited);
    if let Message::InvokeFunction { fx_context, .. } = &mut frame {
        *fx_context = Some(reference);
    }
    m.send(&frame).await;
    assert!(matches!(
        next(&mut m.at_leaf).await,
        Message::InvokeFunction {
            fx_context: Some(_),
            ..
        }
    ));
}

#[tokio::test]
async fn a_call_that_names_no_running_delivery_without_limits_stays_refused() {
    let mut m = Mixed::new().await;
    let (_a, first, _) = m.limited("alpha").await;
    let (_b, second, _) = m.limited("beta").await;
    for id in [first, second] {
        m.refused(from_handler(id)).await;
    }

    let ended = m.plain(None).await;
    m.passes(from_handler(ended)).await;
    m.answer(ended).await;
    m.refused(from_handler(ended)).await;

    // What another connection runs, in the same namespace and in another one.
    for ns in [NS, "stock"] {
        let (other, mut at_other) = connect(&m.engine, ns).await;
        register(&m.engine, &other, "other::run", None).await;
        let request = call("other::run", Some(ns), None);
        m.engine.router_msg(&m.client, &request).await.unwrap();
        let id = plain_delivery(&mut at_other, "other::run").await;
        m.refused(from_handler(id)).await;
    }

    // A call that `w` made and waits for is not one that `w` runs.
    let running = m.plain(None).await;
    let own = from_handler(running);
    let Message::InvokeFunction {
        invocation_id: Some(own_id),
        ..
    } = &own
    else {
        unreachable!()
    };
    m.send(&own).await;
    plain_delivery(&mut m.at_leaf, LEAF).await;
    m.refused(from_handler(own_id)).await;

    m.refused(from_handler("not an id")).await;
    let mut unnamed = from_handler(running);
    if let Message::InvokeFunction {
        caller: Some(caller),
        ..
    } = &mut unnamed
    {
        caller.invocation_id = None;
    }
    m.refused(unnamed).await;
}

#[tokio::test]
async fn a_delivery_keeps_its_limits_after_its_caller_left() {
    let mut m = Mixed::new().await;
    let (caller, left, reference) = m.limited("alpha").await;
    let (_b, ..) = m.limited("beta").await;
    caller.abort();
    let _ = caller.await;
    assert!(m.w.fx_bindings.resolve(reference.reference(), NS).is_err());
    m.refused(from_handler(left)).await;
    m.answer(left).await;
    m.refused(from_handler(left)).await;
}

/// The engine waits for a call with limits no more, and no other one runs on the connection.
#[tokio::test]
async fn a_delivery_keeps_its_limits_when_no_other_one_runs() {
    let mut m = Mixed::new().await;
    let (caller, left, _) = m.limited("alpha").await;
    caller.abort();
    let _ = caller.await;
    let mut job = from_handler(left);
    set_action(
        &mut job,
        Some(CallAction::Enqueue {
            queue: "jobs".into(),
        }),
    );
    for frame in [
        from_handler(left),
        from_own_function(left),
        through_observer(from_handler(left)),
        job,
    ] {
        m.refused(frame).await;
    }
    let running = m.plain(None).await;
    for frame in [
        from_handler(running),
        from_own_function(running),
        from_handler(Uuid::new_v4()),
        call(LEAF, Some(NS), None),
    ] {
        m.passes(frame).await;
    }
    m.answer(left).await;

    // The same after the timeout of an observer.
    let mut config = (*m.engine.observers.config()).clone();
    config.activation_timeout_ms = 20;
    m.engine.observers.set_config(config);
    let (creator, _at_creator) = connect(&m.engine, NS).await;
    read_only(&m.engine, &creator, "creator");
    observe(&m, &creator, LIMITED).await;
    event(&m).await;
    let Message::InvokeFunction {
        invocation_id: Some(late),
        fx_context: Some(_),
        ..
    } = next(&mut m.at_w).await
    else {
        panic!("expected a delivery with limits");
    };
    wait_until(|| m.engine.observers.in_flight("watch") == Some((0, 0))).await;
    m.refused(from_handler(late)).await;
    m.passes(from_handler(running)).await;
}

#[tokio::test]
async fn an_observer_delivery_with_no_limits_calls_out_until_its_handler_ends() {
    let mut m = Mixed::new().await;
    let mut config = (*m.engine.observers.config()).clone();
    config.activation_timeout_ms = 50;
    m.engine.observers.set_config(config);
    m.engine.register_function_handler_ns(
        NS,
        make_request("jobs::done"),
        Handler::new(|_| async { FunctionResult::Success(Some(json!(1))) }),
    );
    let (creator, _at_creator) = connect(&m.engine, NS).await;
    let mut request = test_support::request("watch", "jobs::done", PLAIN, None);
    request.source.namespace = Some(NS.into());
    request.target.namespace = Some(NS.into());
    test_support::observe_request(&m.engine, &creator, request).await;
    let event = call("jobs::done", Some(NS), None);
    m.engine.router_msg(&m.client, &event).await.unwrap();
    let id = plain_delivery(&mut m.at_w, PLAIN).await;
    let (_a, ..) = m.limited("alpha").await;
    m.passes(from_handler(id)).await;

    // The observer does not wait for the handler any more, and the handler still runs.
    wait_until(|| m.engine.observers.in_flight("watch") == Some((0, 0))).await;
    m.passes(from_handler(id)).await;
    m.answer(id).await;
    m.refused(from_handler(id)).await;
}

/// A call that `w` makes from its own loop is its own work, under its own limits.
#[tokio::test]
async fn a_call_that_names_no_handler_is_work_of_the_worker_itself() {
    const SET: &str = "leaf::set";
    let mut m = Mixed::new().await;
    let write = effects(json!([{"kind":"write", "name":"leaf:items"}]));
    register_fx(&m.engine, &m.leaf, &mut m.at_leaf, SET, write).await;
    m.engine.register_function_handler_ns(
        "default",
        make_request("engine::probe"),
        Handler::new(|_| async { FunctionResult::Success(Some(json!(1))) }),
    );
    let (_a, limited, _) = m.limited("alpha").await;

    m.passes(call(LEAF, Some(NS), None)).await;
    let mut void = call(LEAF, Some(NS), None);
    set_action(&mut void, Some(CallAction::Void));
    m.passes(void).await;
    m.send(&call("engine::probe", None, None)).await;
    let hosted = next(&mut m.at_w).await;
    assert!(matches!(
        hosted,
        Message::InvocationResult { error: None, .. }
    ));
    // `w` itself runs it, with no limits.
    m.send(&call(PLAIN, Some(NS), None)).await;
    let own = plain_delivery(&mut m.at_w, PLAIN).await;
    m.passes(from_handler(own)).await;
    m.answer(own).await;
    next(&mut m.at_w).await;
    m.send(&call(SET, Some(NS), None)).await;
    let id = plain_delivery(&mut m.at_leaf, SET).await;
    answer(&m.engine, &m.leaf, id).await;
    next(&mut m.at_w).await;

    // The limits of `w` itself apply, beside the call and after it.
    read_only(&m.engine, &m.w, "w");
    for ended in [false, true] {
        if ended {
            m.answer(limited).await;
        }
        let error = m.refused(call(SET, Some(NS), None)).await;
        assert_eq!(error.details.unwrap()["effect_set_from"]["worker"], "w");
        m.send(&call(LEAF, Some(NS), None)).await;
        let Message::InvokeFunction {
            invocation_id: Some(id),
            fx_context: Some(_),
            ..
        } = next(&mut m.at_leaf).await
        else {
            panic!("the limits of w go with its call");
        };
        answer(&m.engine, &m.leaf, id).await;
        next(&mut m.at_w).await;
    }
}

#[tokio::test]
async fn a_call_that_names_an_unknown_handler_says_why_it_is_refused() {
    let mut m = Mixed::new().await;
    let (_a, ..) = m.limited("alpha").await;
    let error = m.refused(from_handler(Uuid::new_v4())).await;
    assert!(
        error.message.contains(
            "answers a call that has an effect set at this moment, and the engine does not know the \
             handler that this call names"
        ),
        "{}",
        error.message
    );
}

/// The worker may only read.
fn read_only(engine: &Engine, worker: &WorkerConnection, name: &str) {
    let effect_set = json!({"allowed_effects":[{"name":"reader","grade":"declared",
        "effects":{"read":"all","connects":"all"},"unknown":"all"}]});
    let fx = crate::fx::WorkerFx::parse(&effect_set).unwrap();
    let scope = fx.scope(Some(name), &worker.id.to_string()).unwrap();
    engine.set_worker_fx(&worker.id, fx, scope);
}

/// `w` reports an event of [`SOURCE`].
async fn event(m: &Mixed) {
    let report = json!({"type":"invocationsobserved","items":[{"function_id":SOURCE,
        "invocation_id":Uuid::new_v4(),"matched":["watch"],"status":"success",
        "started_at_ms":1,"duration_ms":0,"input":{}}]});
    let report = Message::from_frame(&report.to_string()).unwrap();
    m.send(&report).await;
}

#[tokio::test]
async fn a_call_through_an_observer_passes_unless_its_handler_has_limits() {
    let mut m = Mixed::new().await;
    let (creator, _at_creator) = connect(&m.engine, NS).await;
    observe(&m, &creator, LEAF).await;
    let (_a, limited, _) = m.limited("alpha").await;
    let running = m.plain(None).await;
    for frame in [
        call(LEAF, Some(NS), None),
        from_handler(Uuid::new_v4()),
        from_handler(running),
        from_own_function(running),
    ] {
        m.passes(through_observer(frame)).await;
    }
    m.refused(through_observer(from_handler(limited))).await;
    m.refused(through_observer(from_own_function(limited)))
        .await;

    // An event that `w` reports starts a new chain, as before.
    event(&m).await;
    let id = plain_delivery(&mut m.at_leaf, LEAF).await;
    answer(&m.engine, &m.leaf, id).await;
}

#[tokio::test]
async fn a_call_through_an_observer_has_the_limits_of_the_creator_and_of_the_worker() {
    const SET: &str = "leaf::set";
    for changes in ["creator", "w"] {
        let mut m = Mixed::new().await;
        let write = effects(json!([{"kind":"write", "name":"leaf:items"}]));
        register_fx(&m.engine, &m.leaf, &mut m.at_leaf, SET, write).await;
        let (creator, _at_creator) = connect(&m.engine, NS).await;
        observe(&m, &creator, SET).await;
        let (_a, ..) = m.limited("alpha").await;
        let running = m.plain(None).await;
        let calls = || {
            [
                call(SET, Some(NS), None),
                from_handler(Uuid::new_v4()),
                from_handler(running),
            ]
            .map(through_observer)
        };
        for frame in calls() {
            m.send(&frame).await;
            let id = plain_delivery(&mut m.at_leaf, SET).await;
            answer(&m.engine, &m.leaf, id).await;
            next(&mut m.at_w).await;
        }

        // One event is delivered and one waits when the effect set comes.
        event(&m).await;
        let first = plain_delivery(&mut m.at_leaf, SET).await;
        event(&m).await;
        wait_until(|| m.engine.observers.in_flight("watch") == Some((1, 1))).await;
        let limits = if changes == "creator" { &creator } else { &m.w };
        read_only(&m.engine, limits, changes);
        let failures = || {
            let failures = m.engine.observers.get("watch").unwrap().failure_snapshot();
            failures.get("FX_DENIED").copied().unwrap_or_default()
        };
        answer(&m.engine, &m.leaf, first).await;
        if changes == "creator" {
            wait_until(|| failures() == 1).await;
            event(&m).await;
            wait_until(|| failures() == 2).await;
        } else {
            // An event has the limits of its creator only.
            let id = plain_delivery(&mut m.at_leaf, SET).await;
            answer(&m.engine, &m.leaf, id).await;
        }
        wait_until(|| m.engine.observers.in_flight("watch") == Some((0, 0))).await;

        for frame in calls() {
            let error = m.refused(frame).await;
            assert_eq!(error.details.unwrap()["effect_set_from"]["worker"], changes);
        }
    }
}

#[tokio::test]
async fn a_function_that_the_worker_calls_itself_has_the_limits_of_the_handler() {
    let mut m = Mixed::new().await;
    let (_a, limited, _) = m.limited("alpha").await;
    let running = m.plain(None).await;
    m.passes(from_own_function(running)).await;
    let mut void = from_own_function(running);
    set_action(&mut void, Some(CallAction::Void));
    m.passes(void).await;

    m.refused(from_own_function(limited)).await;
    m.refused(from_own_function(Uuid::new_v4())).await;
    m.refused(from_own_function("not an id")).await;
    // The engine knows the caller: its parent says nothing.
    m.refused(called_by(limited, running)).await;
    for ns in [NS, "stock"] {
        let (other, mut at_other) = connect(&m.engine, ns).await;
        register(&m.engine, &other, "other::run", None).await;
        let request = call("other::run", Some(ns), None);
        m.engine.router_msg(&m.client, &request).await.unwrap();
        let id = plain_delivery(&mut at_other, "other::run").await;
        m.refused(from_own_function(id)).await;
    }
    m.answer(running).await;
    m.refused(from_own_function(running)).await;
}

/// `w` calls its own function through the engine, and that call has limits. When it ended, late
/// code of it names it and its caller: the same shape as a function that `w` called itself.
#[tokio::test]
async fn a_call_with_limits_that_ended_does_not_become_a_function_of_its_caller() {
    let mut m = Mixed::new().await;
    let (creator, _at_creator) = connect(&m.engine, NS).await;
    read_only(&m.engine, &creator, "creator");
    observe(&m, &creator, LIMITED).await;
    let (_a, ..) = m.limited("alpha").await;
    let running = m.plain(None).await;
    m.send(&through_observer(from_handler(running))).await;
    let Message::InvokeFunction {
        invocation_id: Some(below),
        fx_context: Some(_),
        ..
    } = next(&mut m.at_w).await
    else {
        panic!("expected a delivery with limits");
    };
    m.refused(called_by(below, running)).await;
    m.answer(below).await;
    next(&mut m.at_w).await;
    m.refused(called_by(below, running)).await;
    m.passes(from_handler(running)).await;
}

/// The same, when another connection made that call in the name of the handler.
#[tokio::test]
async fn a_call_with_limits_from_a_second_connection_does_not_become_one_either() {
    let mut m = Mixed::new().await;
    let (_a, ..) = m.limited("alpha").await;
    let running = m.plain(None).await;
    let (second, _at_second) = connect(&m.engine, NS).await;
    read_only(&m.engine, &second, "second");
    let mut frame = from_handler(running);
    if let Message::InvokeFunction { function_id, .. } = &mut frame {
        *function_id = LIMITED.into();
    }
    m.engine.router_msg(&second, &frame).await.unwrap();
    let Message::InvokeFunction {
        invocation_id: Some(below),
        fx_context: Some(_),
        ..
    } = next(&mut m.at_w).await
    else {
        panic!("expected a delivery with limits");
    };
    m.refused(called_by(below, running)).await;
    m.answer(below).await;
    m.refused(called_by(below, running)).await;
    m.passes(from_handler(running)).await;
}

/// A frame that is too large for `w` is refused when it is written, after it waited in the queue.
#[tokio::test]
async fn a_call_with_limits_that_was_never_sent_changes_nothing() {
    use std::sync::atomic::Ordering;
    let mut m = Mixed::new().await;
    let (_a, ..) = m.limited("alpha").await;
    let running = m.plain(None).await;
    let (second, mut at_second) = connect(&m.engine, NS).await;
    read_only(&m.engine, &second, "second");
    let limit = m.w.receive_message_limit.load(Ordering::Relaxed);
    for sent_before in [false, true] {
        for sent in [sent_before, false] {
            let mut frame = from_handler(running);
            if let Message::InvokeFunction { function_id, .. } = &mut frame {
                *function_id = LIMITED.into();
            }
            m.engine.router_msg(&second, &frame).await.unwrap();
            let outbound = m.at_w.recv().await.unwrap();
            // It can be written at any moment.
            m.refused(from_own_function(running)).await;
            let allowed = if sent { limit } else { 1 };
            m.w.receive_message_limit.store(allowed, Ordering::Relaxed);
            let mut written: Vec<tokio_tungstenite::tungstenite::Message> = Vec::new();
            let peer = "127.0.0.1:1".parse().unwrap();
            let _ = m
                .engine
                .feed_outbound(&m.w, &mut written, outbound, peer)
                .await
                .unwrap();
            assert_eq!(written.len(), usize::from(sent));
            if !sent {
                let answer = next(&mut at_second).await;
                assert!(
                    matches!(&answer, Message::InvocationResult { error: Some(e), .. } if e.code == "payload_too_large"),
                    "{answer:?}"
                );
            }
        }
        if sent_before {
            m.refused(from_own_function(running)).await;
        } else {
            m.passes(from_own_function(running)).await;
        }
    }
}

#[tokio::test]
async fn a_worker_keeps_a_fixed_number_of_handlers_that_run_past_their_timeout() {
    let mut m = Mixed::new().await;
    let mut config = (*m.engine.observers.config()).clone();
    config.activation_timeout_ms = 20;
    m.engine.observers.set_config(config);
    let (creator, _at_creator) = connect(&m.engine, NS).await;
    let mut request = test_support::request("watch", SOURCE, PLAIN, None);
    request.max_in_flight = Some(2 * MAX_GIVEN_UP as u32);
    request.source.namespace = Some(NS.into());
    request.target.namespace = Some(NS.into());
    test_support::observe_request(&m.engine, &creator, request).await;
    let (_a, ..) = m.limited("alpha").await;

    let first = m.past_timeout(1).await[0];
    // One that answers late takes no place.
    for late in m.past_timeout(3).await {
        m.answer(late).await;
    }
    m.past_timeout(MAX_GIVEN_UP - 1).await;
    m.passes(from_handler(first)).await;
    let last = m.past_timeout(1).await[0];
    // The call with limits, and the last ones that run on.
    assert_eq!(m.w.executions.lock().len(), 1 + MAX_GIVEN_UP);
    m.refused(from_handler(first)).await;
    m.passes(from_handler(last)).await;
    m.answer(last).await;
    m.refused(from_handler(last)).await;
}

async fn wait_until(mut condition: impl FnMut() -> bool) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while !condition() {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .expect("the condition did not come");
}

#[tokio::test]
async fn a_connection_that_ended_makes_no_more_calls() {
    let mut m = Mixed::new().await;
    let (creator, _at_creator) = connect(&m.engine, NS).await;
    observe(&m, &creator, LEAF).await;
    let (_a, ..) = m.limited("alpha").await;
    let running = m.plain(None).await;
    m.engine.cleanup_worker(&m.w).await;
    for frame in [
        from_handler(running),
        from_own_function(running),
        call(LEAF, Some(NS), None),
        through_observer(call(LEAF, Some(NS), None)),
        through_observer(from_handler(running)),
    ] {
        m.refused(frame).await;
    }
}

#[tokio::test]
async fn a_connection_that_never_had_a_call_with_limits_is_not_checked() {
    let mut m = Mixed::new().await;
    let running = m.plain(None).await;
    for frame in [
        from_handler(running),
        from_handler("not an id"),
        call(LEAF, Some(NS), None),
    ] {
        m.passes(frame).await;
    }
    assert!(m.w.fx_bindings.unused());
}
