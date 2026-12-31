// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The functions that the args of an observer give, as `middleware_function_ids` of a route: the
//! host of the source calls them itself, so the engine checks them when it makes the observer, and
//! after each change of the tier or of the function.

use super::*;

const READS: &str = "auth::check";
const WRITES: &str = "auth::record";

/// `app` has the tier and adds the routes, `http` serves them, and `auth` has the middleware.
struct Routes {
    engine: Arc<Engine>,
    app: WorkerConnection,
    answers: mpsc::Receiver<Outbound>,
    http: WorkerConnection,
    hosted: mpsc::Receiver<Outbound>,
    auth: WorkerConnection,
    calls: mpsc::Receiver<Outbound>,
    _target: mpsc::UnboundedReceiver<Value>,
}

/// What the host of the source hears about the observer.
#[derive(Debug, PartialEq)]
enum Hears {
    Added,
    Removed,
    Nothing,
}

fn source(marked: bool) -> Message {
    let mut item = json!({"type":"string"});
    if marked {
        item["x-iii-function-ref"] = json!(true);
    }
    serde_json::from_value(json!({
        "type":"registerfunction", "id":SOURCE, "effects":{"grade":"confirmed", "list":[]},
        "args_format":{"type":"object", "additionalProperties":false, "properties":{
            "middleware_function_ids":{"type":"array", "items":item}
        }}
    }))
    .unwrap()
}

fn effect(kind: &str) -> Value {
    json!([{"kind":kind, "name":"auth:Users"}])
}

impl Routes {
    /// All but the source.
    async fn without_source() -> Self {
        let engine = Arc::new(Engine::new());
        let (app, answers) = worker(&engine, "app", test_support::CAPTURE_ONLY);
        let (http, hosted) = worker(&engine, "http", test_support::CURRENT_SDK);
        let (auth, calls) = worker(&engine, "auth", test_support::FX_DELIVERY);
        let _target = test_support::capture(&engine, TARGET);
        let mut routes = Self {
            engine,
            app,
            answers,
            http,
            hosted,
            auth,
            calls,
            _target,
        };
        routes.publish(READS, effect("read")).await;
        routes.publish(WRITES, effect("write")).await;
        tier(&routes.engine, &routes.app, json!("all"));
        routes
    }

    async fn new(marked: bool) -> Self {
        let mut routes = Self::without_source().await;
        routes.serve(marked).await;
        assert_eq!(routes.hears().await, Hears::Nothing);
        routes
    }

    async fn serve(&mut self, marked: bool) {
        let source = source(marked);
        self.engine.router_msg(&self.http, &source).await.unwrap();
    }

    async fn publish(&mut self, id: &str, list: Value) {
        let message = registration(id, list);
        test_support::publish_fx(&self.engine, &self.auth, &mut self.calls, message).await;
    }

    async fn unregister(&self, id: &str) {
        send(
            &self.engine,
            &self.auth,
            json!({"type":"unregisterfunction", "id":id}),
        )
        .await;
    }

    async fn route(&mut self, middleware: &[&str]) -> ObserverState {
        let mut request = test_support::request(OBSERVER, SOURCE, TARGET, None);
        request.source.args = Some(json!({"middleware_function_ids":middleware}));
        self.engine
            .observers
            .observe(&self.engine, &self.app, request)
            .await;
        loop {
            if let Message::ObserveResult { state, .. } = next(&mut self.answers).await {
                return state;
            }
        }
    }

    /// The error of a route that the engine refuses. The host does not hear about it.
    async fn refused(&mut self, middleware: &[&str]) -> crate::protocol::ErrorBody {
        let mut request = test_support::request(OBSERVER, SOURCE, TARGET, None);
        request.source.args = Some(json!({"middleware_function_ids":middleware}));
        self.engine
            .observers
            .observe(&self.engine, &self.app, request)
            .await;
        let error = observe_result(&mut self.answers, ObserverState::Error).await;
        assert_eq!(self.hears().await, Hears::Nothing);
        error.expect("a reason")
    }

    /// The next message to the host about [`OBSERVER`]. The host acknowledges each observer.
    async fn hears(&mut self) -> Hears {
        let quiet = Duration::from_millis(100);
        while let Ok(outbound) = tokio::time::timeout(quiet, self.hosted.recv()).await {
            let (revision, ids) = match outbound.unwrap().into_message() {
                Some(Message::ObserverAdded {
                    revision, observer, ..
                }) => (revision, vec![observer.id]),
                Some(Message::FunctionRegistered {
                    revision,
                    observers,
                    ..
                }) => (revision, observers.into_iter().map(|o| o.id).collect()),
                Some(Message::ObserverRemoved { id, .. }) => {
                    assert_eq!(id, OBSERVER);
                    return Hears::Removed;
                }
                _ => continue,
            };
            for id in &ids {
                let ack = json!({"type":"observerack", "function_id":SOURCE, "id":id,
                    "revision":revision});
                send(&self.engine, &self.http, ack).await;
            }
            if ids.iter().any(|id| id == OBSERVER) {
                return Hears::Added;
            }
        }
        Hears::Nothing
    }

    fn denial(&self) -> String {
        let (state, reason) = self
            .engine
            .observers
            .get(OBSERVER)
            .unwrap()
            .snapshot_state();
        assert_eq!(state, ObserverState::Pending);
        reason.expect("a reason").message
    }
}

#[tokio::test]
async fn a_route_with_a_middleware_that_the_tier_refuses_is_refused() {
    let mut routes = Routes::new(true).await;
    for ids in [&[WRITES][..], &[READS, WRITES]] {
        let error = routes.refused(ids).await;
        assert_eq!(error.code, "FX_DENIED");
        let text = error.message;
        assert!(text.contains("refuses auth::record"), "{text}");
        assert!(
            text.contains("give auth::record in middleware_function_ids"),
            "{text}"
        );
    }
}

#[tokio::test]
async fn a_route_with_a_middleware_that_the_tier_allows_works() {
    let mut routes = Routes::new(true).await;
    routes.route(&[READS, READS]).await;
    assert_eq!(routes.hears().await, Hears::Added);
    assert_state(&routes.engine, ObserverState::Active);
}

#[tokio::test]
async fn the_calls_that_a_middleware_declares_are_checked_too() {
    let mut routes = Routes::new(true).await;
    let chain = json!([{"kind":"call", "function":WRITES}]);
    routes.publish("auth::chain", chain).await;
    let error = routes.refused(&["auth::chain"]).await;
    assert_eq!(error.code, "FX_DENIED");
    assert!(error.message.contains("auth::chain"), "{}", error.message);
}

#[tokio::test]
async fn a_middleware_with_no_list_is_refused() {
    let mut routes = Routes::new(true).await;
    let message = json!({"type":"registerfunction", "id":"auth::silent"});
    let message = serde_json::from_value(message).unwrap();
    test_support::publish_fx(&routes.engine, &routes.auth, &mut routes.calls, message).await;
    assert_eq!(routes.refused(&["auth::silent"]).await.code, "FX_DENIED");
}

/// The host makes these calls: the engine would act on its connection.
#[tokio::test]
async fn an_engine_function_that_acts_on_its_caller_is_refused() {
    let mut routes = Routes::new(true).await;
    for id in ["engine::workers::register", "engine::channels::create"] {
        let error = routes.refused(&[READS, id]).await;
        assert_eq!(error.code, "FX_DENIED");
        let text = format!("give {id} in middleware_function_ids");
        assert!(error.message.contains(&text), "{}", error.message);
    }
}

/// A host with no mark is an older one.
#[tokio::test]
async fn a_host_with_no_mark_gets_each_route_of_a_worker_with_a_tier() {
    let mut routes = Routes::new(false).await;
    routes.route(&[WRITES]).await;
    assert_eq!(routes.hears().await, Hears::Added);
    assert_state(&routes.engine, ObserverState::Active);
}

/// All that the host and the worker with a route hear, for a worker with no tier.
async fn heard_with_no_tier(marked: bool) -> Vec<Value> {
    fn take(rx: &mut mpsc::Receiver<Outbound>, heard: &mut Vec<Value>) {
        while let Ok(message) = rx.try_recv() {
            heard.push(serde_json::to_value(message.into_message().unwrap()).unwrap());
        }
    }
    let mut routes = Routes::without_source().await;
    routes.serve(marked).await;
    let (free, answers) = worker(&routes.engine, "free", test_support::CAPTURE_ONLY);
    (routes.app, routes.answers) = (free, answers);
    let ids = [WRITES, "auth::missing", "engine::workers::register"];
    let mut heard = Vec::new();
    for (index, ids) in [&ids[..], &ids[..1], &[]].into_iter().enumerate() {
        let id = format!("route-{index}");
        let target = if index == 1 { "test::absent" } else { TARGET };
        let mut request = test_support::request(&id, SOURCE, target, None);
        request.source.args = Some(json!({"middleware_function_ids":ids}));
        let engine = &routes.engine;
        engine.observers.observe(engine, &routes.app, request).await;
        take(&mut routes.hosted, &mut heard);
        take(&mut routes.answers, &mut heard);
    }
    routes.publish(WRITES, effect("read")).await;
    routes.unregister(WRITES).await;
    routes.publish("auth::missing", effect("write")).await;
    routes.serve(marked).await;
    take(&mut routes.hosted, &mut heard);
    take(&mut routes.answers, &mut heard);
    // The views name the connection of `free`, which each run makes anew.
    let connection = routes.app.id.to_string();
    let heard = serde_json::to_string(&heard).unwrap();
    serde_json::from_str(&heard.replace(&connection, "free")).unwrap()
}

#[tokio::test]
async fn the_mark_changes_nothing_for_a_worker_with_no_tier() {
    let heard = heard_with_no_tier(true).await;
    let added = |m: &&Value| m["type"] == "observeradded";
    assert_eq!(heard.iter().filter(added).count(), 3);
    assert_eq!(heard, heard_with_no_tier(false).await);
}

/// The host calls a middleware that it has: it has the observer only while the tier allows each one.
#[tokio::test]
async fn a_change_of_the_middleware_takes_the_route_from_its_host_and_gives_it_back() {
    let mut routes = Routes::new(true).await;
    routes.route(&[READS]).await;
    assert_eq!(routes.hears().await, Hears::Added);

    routes.publish(READS, effect("write")).await;
    assert_eq!(routes.hears().await, Hears::Removed);
    assert!(routes.denial().contains("refuses auth::check"));

    routes.publish(READS, effect("read")).await;
    assert_eq!(routes.hears().await, Hears::Added);
    assert_state(&routes.engine, ObserverState::Active);

    routes.unregister(READS).await;
    assert_eq!(routes.hears().await, Hears::Removed);
    assert!(routes.denial().contains("auth::check not found"));
    routes.publish(READS, effect("write")).await;
    assert_eq!(routes.hears().await, Hears::Nothing);
    routes.publish(READS, effect("read")).await;
    assert_eq!(routes.hears().await, Hears::Added);
    assert_state(&routes.engine, ObserverState::Active);
}

/// The change can also be in a function that the middleware calls.
#[tokio::test]
async fn a_route_waits_for_its_middleware_and_follows_the_chain_of_it() {
    let mut routes = Routes::new(true).await;
    assert_eq!(routes.route(&["auth::chain"]).await, ObserverState::Pending);
    assert_eq!(routes.hears().await, Hears::Nothing);
    assert!(routes.denial().contains("auth::chain not found"));

    let chain = json!([{"kind":"call", "function":READS}]);
    routes.publish("auth::chain", chain).await;
    assert_eq!(routes.hears().await, Hears::Added);
    assert_state(&routes.engine, ObserverState::Active);

    routes.publish(READS, effect("write")).await;
    assert_eq!(routes.hears().await, Hears::Removed);
    assert!(routes.denial().contains("auth::chain"));
    routes.publish(READS, effect("read")).await;
    assert_eq!(routes.hears().await, Hears::Added);
}

#[tokio::test]
async fn a_change_of_the_tier_ends_only_a_route_that_it_refuses() {
    let mut routes = Routes::new(true).await;
    routes.route(&[READS]).await;
    assert_eq!(routes.hears().await, Hears::Added);

    tier(&routes.engine, &routes.app, json!(["auth:Users"]));
    assert_eq!(routes.hears().await, Hears::Nothing);
    assert_state(&routes.engine, ObserverState::Active);

    tier(&routes.engine, &routes.app, json!(["orders:Orders"]));
    assert_eq!(routes.hears().await, Hears::Removed);
    assert!(routes.denial().contains("refuses auth::check"));

    tier(&routes.engine, &routes.app, json!("all"));
    assert_eq!(routes.hears().await, Hears::Added);
    assert_state(&routes.engine, ObserverState::Active);
}

/// The args are known only when the source is there.
#[tokio::test]
async fn a_source_that_registers_later_gets_only_an_allowed_route() {
    for (id, heard) in [(READS, Hears::Added), (WRITES, Hears::Nothing)] {
        let mut routes = Routes::without_source().await;
        assert_eq!(routes.route(&[id]).await, ObserverState::Pending);
        routes.serve(true).await;
        assert_eq!(routes.hears().await, heard, "{id}");
        if heard == Hears::Added {
            assert_state(&routes.engine, ObserverState::Active);
        } else {
            assert!(routes.denial().contains("refuses auth::record"));
        }
    }
}

/// The SDK of the host sends these ids to `default`, and each other id to its own namespace.
#[tokio::test]
async fn an_id_is_in_the_namespace_where_the_host_calls_it() {
    let routes = Routes::new(true).await;
    let shop = (String::from("shop"), String::from("http::on-request"));
    let Message::RegisterFunction { args_format, .. } = source(true) else {
        unreachable!()
    };
    let options = crate::observer::FunctionOptions {
        args_format,
        ..Default::default()
    };
    routes
        .engine
        .observers
        .set_options(&shop.0, &shop.1, options);
    let ids = [READS, "engine::workers::list", "configuration::set"];
    let named = routes
        .engine
        .observers
        .named_functions(&shop, &json!({"middleware_function_ids":ids}));
    let named: Vec<_> = named.into_iter().map(|named| named.function).collect();
    let expected = ["shop", DEFAULT_NAMESPACE, DEFAULT_NAMESPACE]
        .into_iter()
        .zip(ids)
        .map(|(namespace, id)| (namespace.to_owned(), id.to_owned()));
    assert_eq!(named, expected.collect::<Vec<_>>());
}

/// The target of the first route is not there: that is no reason to hold back the second one.
#[tokio::test]
async fn a_route_that_waited_for_its_middleware_stops_no_route_of_another_worker() {
    let mut routes = Routes::new(true).await;
    let (other, _answers) = worker(&routes.engine, "other", test_support::CAPTURE_ONLY);
    tier(&routes.engine, &other, json!("all"));
    let mut first = test_support::request("first", SOURCE, "test::absent", None);
    first.source.args = Some(json!({"middleware_function_ids":["auth::one"]}));
    let engine = &routes.engine;
    engine.observers.observe(engine, &other, first).await;
    routes.route(&["auth::one", "auth::two"]).await;
    routes.publish("auth::one", effect("read")).await;
    assert_eq!(routes.hears().await, Hears::Nothing);

    routes.publish("auth::two", effect("read")).await;
    assert_eq!(routes.hears().await, Hears::Added);
    assert_state(&routes.engine, ObserverState::Active);
}

/// The route has its first state, and its source does not have it yet. With its target in another
/// namespace, no other change of the engine looks at the route.
#[tokio::test(flavor = "multi_thread")]
async fn a_middleware_that_registers_while_the_route_is_made_does_not_lose_it() {
    let mut routes = Routes::new(true).await;
    let (away, mut sink) = worker(&routes.engine, "away", test_support::FX_DELIVERY);
    routes.engine.begin_namespace_resolution(&away);
    routes
        .engine
        .resolve_connection_namespace(&away, "away")
        .await;
    let target = registration(TARGET, json!([]));
    test_support::publish_fx(&routes.engine, &away, &mut sink, target).await;
    let mut request = test_support::request(OBSERVER, SOURCE, TARGET, None);
    request.target.namespace = Some("away".into());
    request.source.args = Some(json!({"middleware_function_ids":["auth::late"]}));
    let mut message = registration("auth::late", effect("read"));
    if let Message::RegisterFunction { publication_id, .. } = &mut message {
        *publication_id = Some(Uuid::new_v4());
    }
    let (engine, auth) = (routes.engine.clone(), routes.auth.clone());
    let runtime = tokio::runtime::Handle::current();
    let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let registered = done.clone();
    tokio::task::block_in_place(|| {
        crate::observer::interleave::once(move || {
            let register = || runtime.block_on(engine.router_msg(&auth, &message));
            std::thread::scope(|scope| scope.spawn(register).join().unwrap()).unwrap();
            registered.store(true, std::sync::atomic::Ordering::SeqCst);
        });
        let engine = &routes.engine;
        let observing = engine.observers.observe(engine, &routes.app, request);
        tokio::runtime::Handle::current().block_on(observing)
    });
    assert!(done.load(std::sync::atomic::Ordering::SeqCst));
    assert_eq!(routes.hears().await, Hears::Added);
    assert_state(&routes.engine, ObserverState::Active);
}

/// Two threads change the tier: whoever is last, the host has what the tier allows.
#[test]
fn two_changes_at_one_time_leave_the_host_with_what_the_tier_allows() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let mut routes = runtime.block_on(Routes::new(true));
    runtime.block_on(routes.route(&[READS]));
    let (engine, app) = (&routes.engine, &routes.app);
    let observer = engine.observers.get(OBSERVER).unwrap();
    for round in 0..400u64 {
        let start = std::sync::Barrier::new(2);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                crate::observer::interleave::enable(0x9e37_79b9_7f4a_7c15 ^ (round + 1));
                start.wait();
                tier(engine, app, json!(["orders:Orders"]));
            });
            start.wait();
            for _ in 0..(round % 64) * 32 {
                std::hint::spin_loop();
            }
            tier(engine, app, json!("all"));
        });
        let (withheld, told) = observer.with_flags(|f| (f.withheld, f.announced.is_some()));
        assert_eq!(told, !withheld, "{:?}", observer.snapshot_state());
        tier(engine, app, json!("all"));
        while routes.hosted.try_recv().is_ok() {}
        while routes.answers.try_recv().is_ok() {}
    }
}
