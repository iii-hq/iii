// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

use std::{sync::Arc, time::Duration};

use serde_json::{Value, json};
use tokio::sync::mpsc;
use uuid::Uuid;

use super::*;
use crate::{
    engine::{NamespaceConflict, Outbound},
    protocol::{Message, WORKER_NAMESPACE_CONFLICT},
    worker_connections::WorkerConnection,
    workers::{observability::metrics::ensure_default_meter, registry::WorkerRegistration},
};

fn registered(n: u64) -> CallEvent {
    CallEvent::Register(Registered {
        at_ms: n,
        namespace: "default".into(),
        function_id: format!("f{n}"),
        worker: "w".into(),
        owner_id: None,
        proof: None,
    })
}

fn numbers(events: &[CallEvent]) -> Vec<u64> {
    events
        .iter()
        .map(|event| match event {
            CallEvent::Register(registered) => registered.at_ms,
            other => panic!("expected a registration, got {other:?}"),
        })
        .collect()
}

fn mocks(value: Value) -> Vec<CallMock> {
    serde_json::from_value(value).expect("mocks")
}

// ---------------------------------------------------------------------------
// The record
// ---------------------------------------------------------------------------

/// `{"in": {"in": ..}}` with this number of objects.
fn nested(levels: usize) -> Value {
    (1..levels).fold(json!({}), |inside, _| json!({ "in": inside }))
}

/// The page of a record with one call with `payload`, as a reader gets it.
fn page_of(is_check: bool, payload: Value) -> String {
    let record = CallRecord::default();
    if is_check {
        record.keep_names_only();
    }
    record.start();
    record.record(CallEvent::Call(Call {
        at_ms: 5,
        namespace: "default".into(),
        function_id: "orders::get".into(),
        host: Some(Host::Engine),
        payload,
        invocation_id: Some("i-1".into()),
        caller: Caller {
            worker: "shop".into(),
            proof: None,
            function_id: None,
            invocation_id: None,
        },
        observer: None,
        observing: None,
        attempt: None,
        mock: Some(0),
    }));
    serde_json::to_string(&record.events(0)).expect("JSON")
}

#[test]
fn only_the_record_of_a_check_leaves_the_payload_out() {
    let page = |payload: &str| {
        format!(
            r#"{{"events":[{{"kind":"call","at_ms":5,"namespace":"default","function_id":"orders::get","host":"engine","payload":{payload},"invocation_id":"i-1","caller":{{"worker":"shop"}},"mock":0}}],"next":1}}"#
        )
    };
    let deep = nested(200);
    let deep_text = deep.to_string();
    let secret =
        json!({ "id": "o-1", "function_id": "a::b", "namespace": "shop", "key": "secret" });
    let odd = json!({ "id": 7, "function_id": ["a::b"], "namespace": 7 });
    for (payload, names) in [
        (
            secret,
            json!({ "id": "o-1", "function_id": "a::b", "namespace": "shop" }),
        ),
        (json!({ "namespace": null, "id": "" }), json!({ "id": "" })),
        // The reader of a check takes no other value as the name of an entry or a function.
        (odd, json!({ "namespace": "7" })),
        (
            json!({ "namespace": deep.clone() }),
            json!({ "namespace": deep_text }),
        ),
        (
            json!({ "id": deep.clone(), "function_id": deep.clone() }),
            json!({}),
        ),
        (deep, json!({})),
        (json!(["id"]), json!({})),
        (json!("id"), json!({})),
        (Value::Null, json!({})),
    ] {
        let whole = payload.to_string();
        assert_eq!(page_of(false, payload.clone()), page(&whole));
        assert_eq!(page_of(true, payload), page(&names.to_string()), "{whole}");
    }
    let large = "\"".repeat(MAX_PAGE_BYTES);
    assert!(page_of(true, json!({ "sql": large })).len() < 500);
    // Two long names stay two.
    let named = |last: &str| {
        let name = [&large, last].concat();
        page_of(
            true,
            json!({ "id": name, "function_id": name, "namespace": [name] }),
        )
    };
    assert!(named("a").len() < 5000);
    assert_ne!(named("a"), named("b"));
}

#[test]
fn nothing_is_recorded_and_no_mock_answers_while_no_worker_runs() {
    let record = CallRecord::default();
    record.set_mocks(mocks(json!([
        { "function_id": "orders::get", "response": { "result": 1 } }
    ])));
    record.record(registered(1));

    assert!(!record.is_on());
    assert_eq!(record.events(0).events, vec![]);
    assert_eq!(record.events(0).next, 0);
    assert_eq!(record.mock_for("orders::get", &json!({})), None);
}

#[test]
fn the_events_after_a_cursor_come_back_in_order() {
    let record = CallRecord::default();
    record.start();
    for n in 1..=5 {
        record.record(registered(n));
    }

    let all = record.events(0);
    assert_eq!(numbers(&all.events), vec![1, 2, 3, 4, 5]);
    assert_eq!((all.next, all.dropped), (5, 0));

    let later = record.events(3);
    assert_eq!(numbers(&later.events), vec![4, 5]);
    assert_eq!((later.next, later.dropped), (5, 0));

    let none = record.events(5);
    assert!(none.events.is_empty());
    assert_eq!((none.next, none.dropped), (5, 0));
}

#[test]
fn past_the_cap_the_oldest_events_go_and_dropped_counts_them() {
    let record = CallRecord::default();
    record.start();
    let total = MAX_EVENTS as u64 + 5;
    for n in 1..=total {
        record.record(registered(n));
    }

    let all = record.events(0);
    assert_eq!(all.events.len(), MAX_EVENTS);
    assert_eq!(numbers(&all.events[..1]), vec![6]);
    assert_eq!((all.next, all.dropped), (total, 5));

    // Two of the events after 3 are gone: 4 and 5.
    let later = record.events(3);
    assert_eq!(numbers(&later.events[..1]), vec![6]);
    assert_eq!(later.dropped, 2);

    let kept = record.events(10);
    assert_eq!(numbers(&kept.events[..1]), vec![11]);
    assert_eq!(kept.dropped, 0);
}

#[test]
fn the_reply_names_dropped_only_when_events_were_lost() {
    let reply = CallsEventsResult {
        events: vec![],
        next: 7,
        dropped: 0,
    };
    assert_eq!(
        serde_json::to_value(&reply).unwrap(),
        json!({ "events": [], "next": 7 })
    );
}

#[test]
fn a_reply_holds_one_page_of_events_and_next_goes_on_from_it() {
    let record = CallRecord::default();
    record.start();
    let big = "x".repeat(1024 * 1024);
    for n in 1..=20 {
        record.record(CallEvent::Register(Registered {
            at_ms: n,
            namespace: "default".into(),
            function_id: big.clone(),
            worker: "w".into(),
            owner_id: None,
            proof: None,
        }));
    }

    let (mut after, mut seen) = (0, Vec::new());
    loop {
        let page = record.events(after);
        if page.events.is_empty() {
            assert_eq!(page.next, 20);
            break;
        }
        let bytes: usize = page
            .events
            .iter()
            .map(|event| serde_json::to_vec(event).unwrap().len())
            .sum();
        assert!(page.events.len() < 20 && bytes <= MAX_PAGE_BYTES);
        assert_eq!(page.next, after + page.events.len() as u64);
        seen.extend(numbers(&page.events));
        after = page.next;
    }
    assert_eq!(seen, (1..=20).collect::<Vec<_>>());
}

#[test]
fn an_event_bigger_than_a_page_comes_alone() {
    let record = CallRecord::default();
    record.start();
    record.record(CallEvent::Register(Registered {
        at_ms: 1,
        namespace: "default".into(),
        function_id: "x".repeat(MAX_PAGE_BYTES + 1),
        worker: "w".into(),
        owner_id: None,
        proof: None,
    }));
    record.record(registered(2));

    let first = record.events(0);
    assert_eq!((numbers(&first.events), first.next), (vec![1], 1));
    let second = record.events(first.next);
    assert_eq!((numbers(&second.events), second.next), (vec![2], 2));
}

#[test]
fn the_last_worker_to_stop_drops_the_record_and_the_mocks() {
    let record = CallRecord::default();
    record.start();
    record.start();
    record.record(registered(1));
    record.set_mocks(mocks(json!([
        { "function_id": "orders::get", "response": { "result": 1 } }
    ])));

    record.stop();
    assert!(record.is_on(), "one worker still runs");
    assert_eq!(record.events(0).events.len(), 1);

    record.stop();
    assert!(!record.is_on());
    assert!(record.mocks().is_empty());
    record.start();
    assert!(record.events(0).events.is_empty());
    // A stop with no worker running changes nothing.
    record.stop();
    record.stop();
    assert!(!record.is_on());
}

#[test]
fn an_event_of_a_stopped_run_is_not_kept_in_the_next() {
    let record = CallRecord::default();
    record.start();
    // A call reads the run, then the last worker stops and one starts again
    // before the call takes the lock.
    let run = record.run().expect("the record is on");
    record.stop();
    record.start();
    record.append(run, registered(1));
    assert!(record.events(0).events.is_empty());

    record.record(registered(2));
    assert_eq!(numbers(&record.events(0).events), vec![2]);
}

// ---------------------------------------------------------------------------
// The mocks
// ---------------------------------------------------------------------------

#[test]
fn a_mock_answers_a_call_whose_payload_has_its_keys() {
    let record = CallRecord::default();
    record.start();
    record.set_mocks(mocks(json!([
        { "function_id": "orders::get",
          "request": { "payload": { "id": "o-1", "filter": { "status": "open" } } },
          "response": { "result": { "total": 10 } } },
        { "function_id": "orders::get",
          "response": { "error": { "code": "NOT_FOUND", "message": "no order" } } },
    ])));

    let first = json!({ "id": "o-1", "filter": { "status": "open", "limit": 5 }, "x": 1 });
    assert_eq!(
        record.mock_for("orders::get", &first),
        Some((0, MockResponse::Result(json!({ "total": 10 }))))
    );

    // A value that differs, or a key that is absent, skips the first mock.
    for payload in [
        json!({ "id": "o-2", "filter": { "status": "open" } }),
        json!({ "id": "o-1" }),
        json!("o-1"),
    ] {
        let (index, response) = record.mock_for("orders::get", &payload).expect("a mock");
        assert_eq!(index, 1, "payload {payload}");
        let (result, error) = response.into_parts();
        let error = error.expect("an error");
        assert_eq!(result, None);
        assert_eq!(
            (error.code.as_str(), error.message.as_str()),
            ("NOT_FOUND", "no order")
        );
    }

    assert_eq!(record.mock_for("orders::list", &first), None);
}

#[test]
fn a_null_payload_matcher_matches_only_a_null_payload() {
    let record = CallRecord::default();
    record.start();
    record.set_mocks(mocks(json!([
        { "function_id": "f", "request": { "payload": null }, "response": { "result": "null" } },
        { "function_id": "f", "request": {}, "response": { "result": "any" } },
    ])));
    let index = |payload: Value| record.mock_for("f", &payload).map(|(index, _)| index);
    assert_eq!(index(Value::Null), Some(0));
    assert_eq!(index(json!(42)), Some(1));
    assert_eq!(index(json!({})), Some(1));
    let set = serde_json::to_value(record.mocks()).unwrap();
    assert_eq!(set[0]["request"], json!({ "payload": null }));
    assert_eq!(set[1]["request"], json!({}));
}

#[test]
fn a_mock_response_is_one_result_or_one_error() {
    let parse = |value: Value| serde_json::from_value::<CallMock>(value);

    let null = parse(json!({ "function_id": "f", "response": { "result": null } })).unwrap();
    assert_eq!(null.response, MockResponse::Result(Value::Null));
    let (result, error) = null.response.into_parts();
    assert_eq!(result, Some(Value::Null));
    assert!(error.is_none());

    for wrong in [
        json!({ "function_id": "f", "response": {} }),
        json!({ "function_id": "f", "response": { "result": 1, "error": { "code": "E", "message": "m" } } }),
        json!({ "function_id": "f", "response": { "error": { "code": "E" } } }),
        json!({ "function_id": "f", "response": { "result": 1 }, "extra": true }),
        json!({ "function_id": "f", "request": { "body": {} }, "response": { "result": 1 } }),
        json!({ "function": "f", "response": { "result": 1 } }),
    ] {
        assert!(parse(wrong.clone()).is_err(), "{wrong} must be refused");
    }
}

#[test]
fn the_inputs_take_the_engine_stamp_and_refuse_other_keys() {
    let set: CallsSetInput =
        serde_json::from_value(json!({ "mocks": [], "_caller_worker_id": "w-1" })).unwrap();
    assert!(set.mocks.is_empty());
    assert!(serde_json::from_value::<CallsSetInput>(json!({ "mock": [] })).is_err());

    let events: CallsEventsInput =
        serde_json::from_value(json!({ "_caller_worker_id": "w-1" })).unwrap();
    assert_eq!(events.after, 0);
    assert!(serde_json::from_value::<CallsEventsInput>(json!({ "since": 1 })).is_err());
}

/// The function mocks of a case of `fx::check` (iii-compose) are an input of
/// `engine::calls::set`, and the place of the mock that answers leads back to
/// the case.
#[test]
fn the_function_mocks_of_fx_check_are_a_set_input() {
    use iii_compose::fx::{json::Obj, mocks::FunctionMocks};

    let case: Vec<Obj> = serde_json::from_value(json!([
        { "type": "file", "path": "/work/a.json" },
        { "type": "function", "function": "stock::reserve",
          "request": { "payload": { "sku": "tea" } }, "response": { "result": { "reserved": 2 } } },
        { "type": "function", "function": "stock::reserve",
          "response": { "error": { "code": "OUT_OF_STOCK", "message": "no tea" } } },
        { "type": "function", "function": "a::b", "response": { "error": {} } },
        { "type": "function", "function": "a::c" },
    ]))
    .unwrap();
    let mocks = FunctionMocks::of(&case);
    let set: CallsSetInput = serde_json::from_value(mocks.set_request()).expect("a set input");
    assert_eq!(set.mocks.len(), 4);
    let record = CallRecord::default();
    record.start();
    record.set_mocks(set.mocks);

    let answer = |function_id: &str, payload: Value| {
        let (index, response) = record.mock_for(function_id, &payload).expect("a mock");
        (mocks.case_index(index), response)
    };
    assert_eq!(
        answer("stock::reserve", json!({ "sku": "tea", "qty": 2 })),
        (Some(1), MockResponse::Result(json!({ "reserved": 2 })))
    );
    let (place, response) = answer("stock::reserve", json!({ "sku": "mate" }));
    assert_eq!(place, Some(2));
    let (_, error) = response.into_parts();
    assert_eq!(error.map(|e| e.code), Some("OUT_OF_STOCK".to_string()));
    let (place, response) = answer("a::b", json!(null));
    assert_eq!(place, Some(3));
    let (_, error) = response.into_parts();
    assert_eq!(error.map(|e| e.code), Some("MOCK".to_string()));
    assert_eq!(
        answer("a::c", json!({})),
        (Some(4), MockResponse::Result(Value::Null))
    );
}

// ---------------------------------------------------------------------------
// The worker
// ---------------------------------------------------------------------------

#[test]
fn the_worker_runs_only_when_a_config_lists_it() {
    let registration = inventory::iter::<WorkerRegistration>
        .into_iter()
        .find(|registration| registration.name == "iii-calls-record")
        .expect("iii-calls-record is a worker of the engine");
    assert!(!registration.is_default);
    assert!(!registration.mandatory);
}

#[tokio::test]
async fn the_worker_turns_the_record_on_and_its_functions_answer() {
    ensure_default_meter();
    let engine = Arc::new(Engine::new());
    let worker = CallsRecordWorker::create(engine.clone(), None)
        .await
        .expect("create");
    worker.initialize().await.expect("initialize");
    worker.register_functions(engine.clone());
    assert!(engine.calls.is_on());

    let set = engine
        .call(
            crate::engine::Cause::unknown(),
            "engine::calls::set",
            json!({ "mocks": [{ "function_id": "orders::get", "response": { "result": 1 } }] }),
        )
        .await
        .expect("engine::calls::set");
    assert_eq!(
        set,
        Some(json!({ "mocks": [{ "function_id": "orders::get", "response": { "result": 1 } }] }))
    );

    let refused = engine
        .call(
            crate::engine::Cause::unknown(),
            "engine::calls::set",
            json!({ "mocks": [{ "function": "orders::get" }] }),
        )
        .await;
    assert!(refused.is_err(), "a mock with a wrong key is refused");
    assert_eq!(
        engine.calls.mocks().len(),
        1,
        "a refused set changes nothing"
    );

    let events = engine
        .call(
            crate::engine::Cause::unknown(),
            "engine::calls::events",
            json!({ "after": 0 }),
        )
        .await
        .expect("engine::calls::events");
    assert_eq!(events, Some(json!({ "events": [], "next": 0 })));

    worker.destroy().await.expect("destroy");
    assert!(!engine.calls.is_on());
    assert!(engine.calls.mocks().is_empty());
}

// ---------------------------------------------------------------------------
// What the engine records
// ---------------------------------------------------------------------------

struct Connection {
    worker: WorkerConnection,
    rx: mpsc::Receiver<Outbound>,
}

fn connect(engine: &Engine, name: &str) -> Connection {
    let (tx, rx) = mpsc::channel::<Outbound>(16);
    let worker = WorkerConnection::new(tx);
    engine.worker_registry.register_worker(worker.clone());
    engine.worker_registry.update_worker_metadata(
        &worker.id,
        "node".into(),
        None,
        Some(name.into()),
        None,
        None,
        None,
        None,
        None,
        None,
    );
    Connection { worker, rx }
}

fn register_message(function_id: &str) -> Message {
    Message::RegisterFunction {
        publication_id: None,
        id: function_id.into(),
        description: None,
        request_format: None,
        response_format: None,
        metadata: None,
        invocation: None,
        args_format: None,
        private: false,
        observable: true,
        observe: None,
        bound: None,
        effects: None,
    }
}

fn invoke_message(function_id: &str, data: Value, invocation_id: Option<Uuid>) -> Message {
    Message::InvokeFunction {
        publication_id: None,
        fx_context: None,
        invocation_id,
        function_id: function_id.into(),
        data,
        traceparent: None,
        baggage: None,
        action: None,
        metadata: None,
        namespace: None,
        caller: Some(Box::new(crate::protocol::Caller {
            function_id: Some("shop::checkout".into()),
            invocation_id: Some("inv-0".into()),
            ..Default::default()
        })),
        observe_depth: None,
        activation: None,
    }
}

async fn next_frame(rx: &mut mpsc::Receiver<Outbound>) -> Message {
    loop {
        match tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .expect("timed out waiting for a frame")
            .expect("channel open")
        {
            Outbound::Protocol(message) => return message,
            _ => continue,
        }
    }
}

fn on_engine() -> Arc<Engine> {
    ensure_default_meter();
    let engine = Arc::new(Engine::new());
    engine.calls.start();
    engine
}

#[tokio::test]
async fn a_mock_answers_a_call_of_a_worker_and_the_record_has_it() {
    let engine = on_engine();
    let mut shop = connect(&engine, "shop");
    engine.calls.set_mocks(mocks(json!([
        { "function_id": "orders::get",
          "request": { "payload": { "id": "o-1" } },
          "response": { "result": { "total": 10 } } }
    ])));

    let invocation_id = Uuid::new_v4();
    engine
        .router_msg(
            &shop.worker,
            &invoke_message("orders::get", json!({ "id": "o-1" }), Some(invocation_id)),
        )
        .await
        .expect("invoke");

    match next_frame(&mut shop.rx).await {
        Message::InvocationResult {
            invocation_id: answered,
            function_id,
            result,
            error,
            ..
        } => {
            assert_eq!(answered, invocation_id);
            assert_eq!(function_id, "orders::get");
            assert_eq!(result, Some(json!({ "total": 10 })));
            assert!(error.is_none());
        }
        other => panic!("expected the answer of the mock, got {other:?}"),
    }

    let events = engine.calls.events(0).events;
    let [CallEvent::Call(call)] = events.as_slice() else {
        panic!("expected one call, got {events:?}");
    };
    assert_eq!(call.function_id, "orders::get");
    assert_eq!(call.namespace, "default");
    assert_eq!(
        call.payload,
        json!({ "id": "o-1" }),
        "the payload as the worker sent it"
    );
    assert_eq!(call.invocation_id, Some(invocation_id.to_string()));
    assert_eq!(
        call.caller,
        Caller {
            worker: "shop".into(),
            proof: None,
            function_id: Some("shop::checkout".into()),
            invocation_id: Some("inv-0".into()),
        }
    );
    assert_eq!(call.mock, Some(0));
    assert_eq!(call.observer, None);
}

#[tokio::test]
async fn a_call_no_mock_names_is_recorded_and_goes_to_its_function() {
    let engine = on_engine();
    let mut orders = connect(&engine, "orders");
    let shop = connect(&engine, "shop");
    engine
        .router_msg(&orders.worker, &register_message("orders::get"))
        .await
        .expect("register");
    engine.calls.set_mocks(mocks(json!([
        { "function_id": "orders::get",
          "request": { "payload": { "id": "o-1" } },
          "response": { "result": 1 } }
    ])));

    engine
        .router_msg(
            &shop.worker,
            &invoke_message("orders::get", json!({ "id": "o-2" }), Some(Uuid::new_v4())),
        )
        .await
        .expect("invoke");

    match next_frame(&mut orders.rx).await {
        Message::InvokeFunction { function_id, .. } => assert_eq!(function_id, "orders::get"),
        other => panic!("expected the call to reach orders, got {other:?}"),
    }

    let events = engine.calls.events(0).events;
    assert!(
        matches!(&events[0], CallEvent::Register(r) if r.function_id == "orders::get" && r.worker == "orders"),
        "{events:?}"
    );
    let CallEvent::Call(call) = &events[1] else {
        panic!("expected a call, got {events:?}");
    };
    assert_eq!(
        (call.function_id.as_str(), call.mock),
        ("orders::get", None)
    );
    assert_eq!(call.caller.worker, "shop");
}

#[tokio::test]
async fn a_void_call_gets_no_answer_from_a_mock() {
    let engine = on_engine();
    let mut shop = connect(&engine, "shop");
    engine.calls.set_mocks(mocks(json!([
        { "function_id": "audit::log", "response": { "result": true } }
    ])));

    let mut message = invoke_message("audit::log", json!({}), Some(Uuid::new_v4()));
    if let Message::InvokeFunction { action, .. } = &mut message {
        *action = Some(crate::protocol::CallAction::Void);
    }
    engine
        .router_msg(&shop.worker, &message)
        .await
        .expect("invoke");

    let CallEvent::Call(call) = &engine.calls.events(0).events[0] else {
        panic!("expected a call");
    };
    assert_eq!(call.mock, Some(0));
    assert!(
        tokio::time::timeout(Duration::from_millis(200), shop.rx.recv())
            .await
            .is_err(),
        "nobody waits for a void call"
    );
}

#[tokio::test]
async fn the_calls_of_the_record_itself_are_not_recorded() {
    let engine = on_engine();
    let worker = CallsRecordWorker::create(engine.clone(), None)
        .await
        .expect("create");
    worker.register_functions(engine.clone());
    let mut tester = connect(&engine, "tester");

    engine
        .router_msg(
            &tester.worker,
            &invoke_message(
                "engine::calls::events",
                json!({ "after": 0 }),
                Some(Uuid::new_v4()),
            ),
        )
        .await
        .expect("invoke");
    match next_frame(&mut tester.rx).await {
        Message::InvocationResult { result, .. } => {
            assert_eq!(result, Some(json!({ "events": [], "next": 0 })))
        }
        other => panic!("expected the record, got {other:?}"),
    }
}

#[tokio::test]
async fn a_refused_registration_is_recorded() {
    let engine = on_engine();
    let first = connect(&engine, "orders");
    let mut second = connect(&engine, "orders-2");
    engine
        .router_msg(&first.worker, &register_message("orders::get"))
        .await
        .expect("register");
    engine
        .router_msg(&second.worker, &register_message("orders::get"))
        .await
        .expect("register");

    match next_frame(&mut second.rx).await {
        Message::RegistrationRejected { code, .. } => {
            assert_eq!(code, crate::protocol::FUNCTION_NAMESPACE_CONFLICT)
        }
        other => panic!("expected a refusal, got {other:?}"),
    }
    let events = engine.calls.events(0).events;
    assert_eq!(
        events[1],
        CallEvent::Rejected(Rejected {
            at_ms: match &events[1] {
                CallEvent::Rejected(rejected) => rejected.at_ms,
                other => panic!("expected a refusal, got {other:?}"),
            },
            namespace: "default".into(),
            worker: "orders-2".into(),
            function_id: Some("orders::get".into()),
            code: crate::protocol::FUNCTION_NAMESPACE_CONFLICT.into(),
        })
    );
}

#[tokio::test]
async fn a_refused_worker_name_is_recorded_with_that_name() {
    let engine = on_engine();
    let connection = connect(&engine, "orders");
    engine
        .reject_worker_registration(
            connection.worker.id,
            NamespaceConflict {
                namespace: "default".into(),
                name: "state".into(),
                owner_worker_id: Uuid::new_v4().to_string(),
            },
        )
        .await;
    let CallEvent::Rejected(rejected) = &engine.calls.events(0).events[0] else {
        panic!("expected a refusal");
    };
    assert_eq!(
        (rejected.worker.as_str(), rejected.code.as_str()),
        ("state", WORKER_NAMESPACE_CONFLICT)
    );
}

#[tokio::test]
async fn a_call_with_a_blank_namespace_is_recorded_and_refused_not_mocked() {
    let engine = on_engine();
    let mut shop = connect(&engine, "shop");
    engine.calls.set_mocks(mocks(json!([
        { "function_id": "orders::get", "response": { "result": 1 } }
    ])));

    let mut message = invoke_message("orders::get", json!({}), Some(Uuid::new_v4()));
    if let Message::InvokeFunction { namespace, .. } = &mut message {
        *namespace = Some(String::new());
    }
    engine
        .router_msg(&shop.worker, &message)
        .await
        .expect("invoke");

    match next_frame(&mut shop.rx).await {
        Message::InvocationResult {
            result: None,
            error: Some(error),
            ..
        } => assert_eq!(error.code, crate::protocol::INVALID_NAMESPACE),
        other => panic!("expected the refusal, got {other:?}"),
    }
    let CallEvent::Call(call) = &engine.calls.events(0).events[0] else {
        panic!("expected the call to be recorded");
    };
    assert_eq!(
        (
            call.namespace.as_str(),
            call.function_id.as_str(),
            call.mock
        ),
        ("", "orders::get", None)
    );
}

#[tokio::test]
async fn a_mock_answers_a_private_function_only_for_its_host() {
    let engine = on_engine();
    let mut cron = connect(&engine, "cron");
    let mut shop = connect(&engine, "shop");
    let mut private = register_message("cron::tick");
    if let Message::RegisterFunction { private, .. } = &mut private {
        *private = true;
    }
    engine
        .router_msg(&cron.worker, &private)
        .await
        .expect("register");
    engine.calls.set_mocks(mocks(json!([
        { "function_id": "cron::tick", "response": { "result": "mocked" } }
    ])));

    engine
        .router_msg(
            &shop.worker,
            &invoke_message("cron::tick", json!({}), Some(Uuid::new_v4())),
        )
        .await
        .expect("invoke");
    match next_frame(&mut shop.rx).await {
        Message::InvocationResult {
            result: None,
            error: Some(error),
            ..
        } => assert_eq!(error.code, crate::protocol::FORBIDDEN),
        other => panic!("expected the private refusal, got {other:?}"),
    }

    engine
        .router_msg(
            &cron.worker,
            &invoke_message("cron::tick", json!({}), Some(Uuid::new_v4())),
        )
        .await
        .expect("invoke");
    match next_frame(&mut cron.rx).await {
        Message::InvocationResult { result, .. } => assert_eq!(result, Some(json!("mocked"))),
        other => panic!("expected the mock, got {other:?}"),
    }

    let mocked: Vec<_> = engine
        .calls
        .events(0)
        .events
        .iter()
        .filter_map(|event| match event {
            CallEvent::Call(call) => Some((call.caller.worker.clone(), call.mock)),
            _ => None,
        })
        .collect();
    assert_eq!(
        mocked,
        vec![("shop".to_string(), None), ("cron".to_string(), Some(0))]
    );
}

#[tokio::test]
async fn a_function_the_engine_takes_over_is_recorded_as_refused() {
    let engine = on_engine();
    let stream = connect(&engine, "stream");
    engine
        .router_msg(&stream.worker, &register_message("stream::on-change"))
        .await
        .expect("register");
    crate::observer::events::register_event_source(
        &engine,
        "stream::on-change",
        "Stream changed",
        json!({}),
    );

    let [
        _,
        CallEvent::Release(released),
        CallEvent::Rejected(rejected),
    ] = &engine.calls.events(0).events[..]
    else {
        panic!("expected a release and a refusal");
    };
    assert_eq!(released.function_id, "stream::on-change");
    assert_eq!(
        (
            rejected.worker.as_str(),
            rejected.function_id.as_deref(),
            rejected.code.as_str()
        ),
        (
            "stream",
            Some("stream::on-change"),
            crate::protocol::FUNCTION_NAMESPACE_CONFLICT
        )
    );
}

#[tokio::test]
async fn a_refusal_at_the_handshake_is_recorded_with_the_peer() {
    use futures_util::StreamExt;

    use crate::{
        engine::{EngineTrait, Handler, RegisterFunctionRequest},
        function::FunctionResult,
        protocol::ErrorBody,
        workers::worker::WorkerManager,
    };
    type HandlerFuture = std::pin::Pin<
        Box<dyn std::future::Future<Output = FunctionResult<Option<Value>, ErrorBody>> + Send>,
    >;

    let engine = on_engine();
    engine.register_function_handler(
        RegisterFunctionRequest {
            function_id: "test::auth".to_string(),
            description: None,
            request_format: None,
            response_format: None,
            metadata: None,
        },
        Handler::new(|_: Value| {
            Box::pin(async {
                FunctionResult::Success(Some(json!({ "namespaces": { "orders": ["*"] } })))
            }) as HandlerFuture
        }),
    );
    let probe = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = probe.local_addr().unwrap().port();
    drop(probe);
    let manager = WorkerManager::create(
        engine.clone(),
        Some(json!({
            "port": port,
            "host": "127.0.0.1",
            "rbac": { "auth_function_id": "test::auth" },
        })),
    )
    .await
    .expect("create WorkerManager");
    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    manager
        .start_background_tasks(shutdown_rx, shutdown_tx)
        .await
        .expect("start WorkerManager");

    // `billing`, outside the session's namespaces.
    let (mut ws, _) = tokio_tungstenite::connect_async(format!(
        "ws://127.0.0.1:{port}/?iii_worker_namespace=YmlsbGluZw"
    ))
    .await
    .expect("connect");
    while let Some(Ok(_)) = tokio::time::timeout(Duration::from_secs(5), ws.next())
        .await
        .expect("the engine closes the socket")
    {}

    let events = engine.calls.events(0).events;
    let rejected = events
        .iter()
        .find_map(|event| match event {
            CallEvent::Rejected(rejected) => Some(rejected),
            _ => None,
        })
        .expect("the refusal is recorded");
    assert_eq!(
        (rejected.code.as_str(), rejected.namespace.as_str()),
        (crate::protocol::NAMESPACE_FORBIDDEN, "billing")
    );
    assert!(rejected.worker.starts_with("127.0.0.1:"), "{rejected:?}");
}

#[tokio::test]
async fn a_mock_never_answers_a_function_the_engine_hosts() {
    let engine = on_engine();
    crate::workers::engine_fn::EngineFunctionsWorker::create(engine.clone(), None)
        .await
        .expect("create")
        .register_functions(engine.clone());
    let mut shop = connect(&engine, "shop");
    engine.calls.set_mocks(mocks(json!([
        { "function_id": "engine::functions::list", "response": { "result": "mocked" } }
    ])));

    engine
        .router_msg(
            &shop.worker,
            &invoke_message("engine::functions::list", json!({}), Some(Uuid::new_v4())),
        )
        .await
        .expect("invoke");
    match next_frame(&mut shop.rx).await {
        Message::InvocationResult { result, .. } => assert_ne!(result, Some(json!("mocked"))),
        other => panic!("expected the engine's answer, got {other:?}"),
    }
    let CallEvent::Call(call) = &engine.calls.events(0).events[0] else {
        panic!("expected the call to be recorded");
    };
    assert_eq!(call.mock, None);
}

#[tokio::test]
async fn a_call_that_a_middleware_intercepts_goes_on_without_a_mock() {
    use crate::workers::worker::{WorkerManagerConfig, rbac_session::Session};

    let engine = on_engine();
    let (tx, mut rx) = mpsc::channel::<Outbound>(16);
    let worker = WorkerConnection::with_session(
        tx,
        Session {
            engine: engine.clone(),
            config: Arc::new(WorkerManagerConfig {
                middleware_function_id: Some("test::middleware".into()),
                ..Default::default()
            }),
            ip_address: "127.0.0.1".into(),
            session_id: Uuid::new_v4(),
            namespaces: Default::default(),
            allowed_functions: vec!["orders::get".into()],
            forbidden_functions: vec![],
            allow_function_registration: true,
            context: json!({}),
            function_registration_prefix: None,
            fx_seal: None,
        },
    );
    engine.worker_registry.register_worker(worker.clone());
    engine.calls.set_mocks(mocks(json!([
        { "function_id": "orders::get", "response": { "result": "mocked" } }
    ])));

    engine
        .router_msg(
            &worker,
            &invoke_message("orders::get", json!({}), Some(Uuid::new_v4())),
        )
        .await
        .expect("invoke");
    match next_frame(&mut rx).await {
        Message::InvocationResult { result, .. } => assert_ne!(result, Some(json!("mocked"))),
        other => panic!("expected the middleware's answer, got {other:?}"),
    }
    let CallEvent::Call(call) = &engine.calls.events(0).events[0] else {
        panic!("expected the call to be recorded");
    };
    assert_eq!(call.mock, None);
}

#[tokio::test]
async fn the_seal_control_calls_are_never_recorded() {
    let engine = on_engine();
    let compose = connect(&engine, "compose");
    for function_id in iii_sandbox_contract::SEAL_CONTROL_FUNCTIONS {
        engine
            .router_msg(
                &compose.worker,
                &invoke_message(
                    function_id,
                    json!({ "control_token": "5d".repeat(32) }),
                    None,
                ),
            )
            .await
            .expect("invoke");
    }
    assert!(engine.calls.events(0).events.is_empty());
}

/// The arm carries the control secret and the `config_override` of the operator. Neither is in
/// the record, in a call to the middleware, in the logs or in an answer.
#[tokio::test]
async fn the_override_of_a_sealed_start_shows_nowhere() {
    use crate::fx::seal::testing;
    use crate::workers::{
        engine_fn::EngineFunctionsWorker,
        traits::Worker,
        worker::{WorkerManagerConfig, rbac_session::Session},
    };
    let (_guard, logs) = crate::deprecation::test_support::capture_at(tracing::Level::TRACE);
    let engine = on_engine();
    testing::enable(&engine);
    EngineFunctionsWorker::create(engine.clone(), None)
        .await
        .unwrap()
        .register_functions(engine.clone());
    let mut middleware = connect(&engine, "middleware");
    engine
        .router_msg(&middleware.worker, &register_message("test::middleware"))
        .await
        .expect("register");
    let (tx, mut answers) = mpsc::channel::<Outbound>(16);
    let compose = WorkerConnection::with_session(
        tx,
        Session {
            engine: engine.clone(),
            config: Arc::new(WorkerManagerConfig {
                middleware_function_id: Some("test::middleware".into()),
                ..Default::default()
            }),
            ip_address: "127.0.0.1".into(),
            session_id: Uuid::new_v4(),
            namespaces: Default::default(),
            allowed_functions: vec!["engine::fx::seal::arm".into(), "configuration::set".into()],
            forbidden_functions: vec![],
            allow_function_registration: true,
            context: json!({}),
            function_registration_prefix: None,
            fx_seal: None,
        },
    );
    engine.worker_registry.register_worker(compose.clone());

    let mut seal = testing::new_seal("shop", "api", None);
    seal.config_override = Some(json!({"token": "of-the-run"}));
    let frames = [("engine::fx::seal::arm", testing::arm_request(&seal))];
    let mut shown = String::new();
    for (function_id, data) in frames {
        let frame = invoke_message(function_id, data, Some(Uuid::new_v4()));
        engine.router_msg(&compose, &frame).await.expect("invoke");
    }
    let Message::InvocationResult { result, .. } = next_frame(&mut answers).await else {
        panic!("no answer of the arm");
    };
    assert_eq!(result.expect("armed")["state"], "armed");
    let mut unknown = testing::arm_request(&seal);
    unknown["unknown"] = json!("of-the-run");
    let refused = invoke_message("engine::fx::seal::arm", unknown, Some(Uuid::new_v4()));
    engine.router_msg(&compose, &refused).await.expect("invoke");
    tokio::time::sleep(Duration::from_millis(100)).await;
    while let Ok(frame) = answers.try_recv() {
        shown += &format!("{frame:?}\n");
    }
    while let Ok(frame) = middleware.rx.try_recv() {
        shown += &format!("{frame:?}\n");
    }
    shown += &format!("{:?}\n", engine.calls.events(0).events);
    shown += &logs.contents();
    for secret in [testing::secret().as_str(), "of-the-run"] {
        assert!(!shown.contains(secret), "{shown}");
    }
}

#[tokio::test]
async fn a_call_through_an_observer_to_the_seal_control_is_never_recorded() {
    use crate::{
        observer::events::test_support,
        workers::{engine_fn::EngineFunctionsWorker, traits::Worker},
    };
    let engine = on_engine();
    EngineFunctionsWorker::create(engine.clone(), None)
        .await
        .unwrap()
        .register_functions(engine.clone());
    let _source = test_support::capture(&engine, "orders::get");
    let compose = connect(&engine, "compose");
    let secret = "5d".repeat(32);
    for (n, function_id) in iii_sandbox_contract::SEAL_CONTROL_FUNCTIONS
        .into_iter()
        .enumerate()
    {
        let id = format!("seal-{n}");
        engine
            .observers
            .observe(
                &engine,
                &compose.worker,
                test_support::request(&id, "orders::get", function_id, None),
            )
            .await;
        assert!(
            engine.observers.get(&id).is_some(),
            "the observer of `{function_id}` was created"
        );
        let mut frame = invoke_message("ignored", json!({ "control_token": secret }), None);
        if let Message::InvokeFunction { activation, .. } = &mut frame {
            *activation = Some(crate::protocol::Activation {
                observer_id: id,
                activation_id: None,
            });
        }
        engine
            .router_msg(&compose.worker, &frame)
            .await
            .expect("invoke");
    }
    let events = engine.calls.events(0).events;
    assert!(
        !format!("{events:?}").contains(&secret),
        "the control secret is in the record: {events:?}"
    );
}

/// Each message that a worker can send is in the record of a check, or has a reason not to be:
/// see `SentMessage::of`. A new message does not compile without its place there.
#[test]
fn each_message_of_a_worker_has_its_place_in_the_record() {
    let id = Uuid::nil().to_string();
    let source = json!({ "function_id": "a::b" });
    let kept = [
        json!({ "type": "registerfunction", "id": "a::b" }),
        json!({ "type": "unregisterfunction", "id": "a::b" }),
        json!({ "type": "registerservice", "id": "a" }),
        json!({ "type": "observe", "id": "o", "source": source, "target": source }),
        json!({ "type": "unobserve", "id": "o" }),
        json!({ "type": "invocationsobserved", "items": [] }),
        json!({ "type": "invocationresult", "invocation_id": id, "function_id": "a::b" }),
        json!({ "type": "observerack", "function_id": "a::b", "id": "o", "revision": 1 }),
    ];
    for frame in kept {
        let message: Message = serde_json::from_value(frame.clone()).expect("a message");
        let sent = SentMessage::of(&message).expect("in the record");
        assert_eq!(serde_json::to_value(sent).unwrap(), frame["type"]);
    }
    let with_no_event = [
        json!({ "type": "invokefunction", "function_id": "a::b", "data": {} }),
        json!({ "type": "ping" }),
        json!({ "type": "pong" }),
        json!({ "type": "localinvocationstats", "window_ms": 1 }),
        json!({ "type": "reattach", "previous_worker_id": id }),
        json!({ "type": "workerregistered", "worker_id": id }),
    ];
    for frame in with_no_event {
        let message: Message = serde_json::from_value(frame.clone()).expect("a message");
        assert_eq!(SentMessage::of(&message), None, "{frame}");
    }
}
