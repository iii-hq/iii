// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! `worker_names` in the RBAC auth result, end to end: a session whose auth
//! result lists worker names registers under those names only. A name outside
//! the list is refused with `WORKER_NAME_FORBIDDEN` and the connection closed,
//! before the lease is granted and, under `worker_name_conflict: wait`, before
//! the claim waits. Page names require an explicit grant.
//!
//! The auth function below reads the upgrade's query string: `name=<n>` (any
//! number of times) lists the names, `grant=none` returns an empty list,
//! `grant=null` returns `null`, and `name_prefix=<p>` lists literal prefixes.

mod observe_support;

use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

use iii::observer::InvocationCtx;
use iii::protocol::ObserverState;
use observe_support::{
    Client, Setup, TestEngine, connect, connect_query, eventually, in_process, registered, spawn,
};
use serde_json::{Value, json};

fn grants(input: Value) -> Value {
    let query = &input["query_params"];
    let mut result = match query["grant"][0].as_str() {
        Some("null") => json!({ "worker_names": null }),
        Some("none") => json!({ "worker_names": [] }),
        _ => match query["name"].as_array() {
            Some(names) => json!({ "worker_names": names }),
            None => json!({}),
        },
    };
    if let Some(prefixes) = query["name_prefix"].as_array() {
        result["worker_name_prefixes"] = json!(prefixes);
    }
    if let Some(namespace) = query["namespace"][0].as_str() {
        result["namespaces"] = json!({ namespace: ["*"] });
    }
    if let Some(prefix) = query["prefix"][0].as_str() {
        result["function_registration_prefix"] = json!(prefix);
    }
    result
}

/// An engine whose RBAC listener authenticates with [`grants`], with
/// `worker_name_conflict` set to `conflict` when given.
async fn engine(conflict: Option<&str>) -> TestEngine {
    let t = spawn(Setup {
        rbac: Some(json!({ "auth_function_id": "test::auth" })),
        worker_manager: conflict.map(|conflict| json!({ "worker_name_conflict": conflict })),
        ..Setup::default()
    })
    .await;
    in_process(&t.engine, "test::auth", grants);
    t
}

fn rejected(frame: &Value) -> bool {
    frame["type"] == "registrationrejected"
}

fn name_of(t: &TestEngine, worker: &Client) -> Option<String> {
    t.engine.worker_registry.get_worker_name(&worker.worker_id)
}

/// Whether `worker`'s register waits for a name another connection holds. The
/// waiting claim watches its own connection's `cleanup_done`, which nothing
/// else does for a live connection whose functions nobody calls.
async fn waits_for_its_name(t: &TestEngine, worker: &Client) -> bool {
    eventually(|| {
        t.engine
            .worker_registry
            .get_worker(&worker.worker_id)
            .is_some_and(|connection| connection.cleanup_done.receiver_count() > 0)
    })
    .await
}

/// `engine::workers::register` the way the SDKs send it, declaring `namespace`.
async fn announce_in(client: &mut Client, namespace: &str) {
    let name = client.name.clone();
    client
        .send(json!({
            "type": "invokefunction",
            "function_id": "engine::workers::register",
            "data": { "runtime": "test", "name": name, "namespace": namespace },
            "action": { "type": "void" },
        }))
        .await;
}

/// The refusal `client` gets for its register, after which the engine closes
/// its connection.
async fn refused(t: &TestEngine, client: &mut Client) -> Value {
    let rejection = client.expect("registrationrejected", rejected).await;
    let id = client.worker_id;
    assert!(
        eventually(|| t.engine.worker_registry.get_worker(&id).is_none()).await,
        "the engine closes the refused connection"
    );
    rejection
}

#[tokio::test]
async fn a_session_registers_under_a_name_its_auth_result_lists() {
    let t = engine(None).await;
    let mut billing = connect_query(&t, "billing", true, "name=billing&name=audit").await;
    let mut audit = connect_query(&t, "audit", true, "name=billing&name=audit").await;
    assert!(!billing.has_seen(rejected));
    assert!(!audit.has_seen(rejected));
}

#[tokio::test]
async fn a_name_outside_the_list_is_refused_and_left_free() {
    let t = engine(None).await;
    let mut ops = Client::open_query(t.port, "ops", "name=billing").await;
    ops.announce(true).await;

    let rejection = refused(&t, &mut ops).await;
    assert_eq!(rejection["code"], "WORKER_NAME_FORBIDDEN");
    assert_eq!(rejection["worker_name"], "ops");
    assert_eq!(rejection["namespace"], "default");
    assert_eq!(rejection["owner_worker_id"], "");

    // Nothing was leased: a session that may hold the name takes it.
    connect_query(&t, "ops", true, "name=ops").await;
}

#[tokio::test]
async fn an_awaited_register_outside_the_list_answers_forbidden_with_the_permitted_names() {
    let t = engine(None).await;
    let mut ops = Client::open_query(t.port, "ops", "name=billing&name=audit").await;
    let call = ops
        .call(
            "engine::workers::register",
            json!({ "runtime": "test", "name": "ops" }),
        )
        .await;

    let answer = ops.result(call).await;
    assert_eq!(answer["error"]["code"], "FORBIDDEN", "{answer}");
    assert_eq!(
        answer["error"]["message"],
        "worker name 'ops' not allowed for this session (permitted: audit, billing)",
        "{answer}"
    );
    assert_eq!(refused(&t, &mut ops).await["code"], "WORKER_NAME_FORBIDDEN");
}

#[tokio::test]
async fn an_empty_list_allows_no_name() {
    let t = engine(None).await;
    let mut billing = Client::open_query(t.port, "billing", "grant=none").await;
    let call = billing
        .call(
            "engine::workers::register",
            json!({ "runtime": "test", "name": "billing" }),
        )
        .await;

    let answer = billing.result(call).await;
    assert_eq!(
        answer["error"]["message"],
        "worker name 'billing' not allowed for this session (permitted: none)",
        "{answer}"
    );
    assert_eq!(
        refused(&t, &mut billing).await["code"],
        "WORKER_NAME_FORBIDDEN"
    );
}

/// A register whose input is an array claims no name.
#[tokio::test]
async fn a_register_sent_as_an_array_claims_no_name() {
    let t = engine(None).await;
    let mut billing = Client::open_query(t.port, "billing", "name=billing").await;
    for name in ["ops", "billing"] {
        // The input's fields in the order they are declared.
        let data = json!([
            billing.worker_id.to_string(),
            "test",
            "0.25.0",
            name,
            null,
            null,
            null,
            null,
            null,
            null,
            []
        ]);
        let call = billing.call("engine::workers::register", data).await;
        let answer = billing.result(call).await;
        assert_eq!(answer["error"]["code"], "deserialization_error", "{answer}");
        assert_eq!(name_of(&t, &billing), None);
    }
    // Neither name was leased.
    connect_query(&t, "ops", true, "name=ops").await;
    connect_query(&t, "billing", true, "name=billing").await;
}

/// `engine::workers::register` is never an observer's target: run through
/// an observer, it would take its name from a payload the host chose,
/// outside the session's grants. The observe is refused, so a
/// call through it finds no observer, no name is leased and no other
/// connection is renamed.
#[tokio::test]
async fn the_register_cannot_be_reached_through_an_observer() {
    let t = spawn(Setup {
        rbac: Some(json!({
            "auth_function_id": "test::auth",
            "expose_functions": ["match(\"api::*\")"],
        })),
        ..Setup::default()
    })
    .await;
    in_process(&t.engine, "test::auth", grants);
    let victim = connect_query(&t, "victim", true, "").await;
    let mut billing = connect_query(&t, "billing", true, "name=billing").await;
    billing.register_function("api::x").await;
    registered(&t.engine, "default", "api::x").await;

    let observed = billing
        .observe(json!({
            "id": "rename",
            "source": { "function_id": "api::x" },
            "target": { "function_id": "engine::workers::register" },
        }))
        .await;
    // Were the observer created, it would be active once its owner acks.
    assert!(
        eventually(|| t
            .engine
            .observers
            .get("rename")
            .is_none_or(|observer| observer.state() == ObserverState::Active))
        .await
    );

    let through = billing
        .call_with(
            "api::x",
            json!({
                "_caller_worker_id": victim.worker_id.to_string(),
                "runtime": "test",
                "name": "ops",
            }),
            json!({ "activation": { "observer_id": "rename" } }),
        )
        .await;
    let answer = billing.result(through).await;
    assert_eq!(name_of(&t, &victim).as_deref(), Some("victim"), "{answer}");
    assert_eq!(name_of(&t, &billing).as_deref(), Some("billing"));
    assert_eq!(answer["error"]["code"], "OBSERVER_NOT_FOUND", "{answer}");
    assert_eq!(observed["error"]["code"], "FORBIDDEN", "{observed}");
    assert!(t.engine.observers.get("rename").is_none());
    // `ops` was never leased: a session that may hold it takes it.
    connect_query(&t, "ops", true, "name=ops").await;
}

/// `engine::workers::register` cannot be enqueued: a queue worker would run
/// it later on its own connection, renaming that worker or getting it
/// refused. The call is answered `FORBIDDEN` and names no worker.
#[tokio::test]
async fn the_register_cannot_be_enqueued() {
    let t = engine(None).await;
    let mut caller = Client::open_query(t.port, "billing", "").await;
    let call = caller
        .call_with(
            "engine::workers::register",
            json!({ "runtime": "test", "version": "0.25.0", "name": "billing" }),
            json!({ "action": { "type": "enqueue", "queue": "default" } }),
        )
        .await;

    let answer = caller.result(call).await;
    assert_eq!(answer["error"]["code"], "FORBIDDEN", "{answer}");
    assert_eq!(name_of(&t, &caller), None);
}

/// An enqueue does not declare the submitter's name. Even if the name
/// would be refused, the caller can still register on the same socket.
#[tokio::test]
async fn refusing_a_queued_register_keeps_the_connection_open() {
    let t = engine(None).await;
    let mut caller = Client::open_query(t.port, "billing", "name=billing").await;
    let queued = caller
        .call_with(
            "engine::workers::register",
            json!({ "runtime": "test", "name": "ops" }),
            json!({ "action": { "type": "enqueue", "queue": "default" } }),
        )
        .await;
    let answer = caller.result(queued).await;
    assert_eq!(answer["error"]["code"], "FORBIDDEN", "{answer}");
    assert_eq!(name_of(&t, &caller), None);

    let direct = caller
        .call(
            "engine::workers::register",
            json!({ "runtime": "test", "name": "billing" }),
        )
        .await;
    let answer = caller.result(direct).await;
    assert_eq!(answer["result"]["success"], true, "{answer}");
    assert_eq!(name_of(&t, &caller).as_deref(), Some("billing"));
    assert!(!caller.has_seen(rejected));
}

/// A refused worker that never answers the Close is torn down all the same:
/// its functions and its old name are released, and the refusal still reaches
/// it once it reads. So with a name outside the list as with one a live worker
/// holds. After a name outside the list, no later frame is handled either.
#[tokio::test]
async fn a_refused_worker_that_ignores_the_close_is_torn_down() {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;

    for (name, code) in [
        ("ops", "WORKER_NAME_FORBIDDEN"),
        ("audit", "WORKER_NAMESPACE_CONFLICT"),
    ] {
        let t = spawn(Setup {
            rbac: Some(json!({
                "auth_function_id": "test::auth",
                "expose_functions": ["match(\"api::*\")"],
            })),
            ..Setup::default()
        })
        .await;
        in_process(&t.engine, "test::auth", grants);
        let calls = Arc::new(AtomicUsize::new(0));
        let counted = calls.clone();
        in_process(&t.engine, "api::count", move |_| {
            counted.fetch_add(1, Ordering::SeqCst);
            Value::Null
        });
        let _holder = connect_query(&t, "audit", true, "name=audit").await;

        // Not a `Client`, whose reader answers a Close as soon as it comes.
        let url = format!("ws://127.0.0.1:{}/?name=billing&name=audit", t.port);
        let (mut socket, _) = tokio_tungstenite::connect_async(url).await.unwrap();
        let first = socket.next().await.unwrap().unwrap().into_text().unwrap();
        let first: Value = serde_json::from_str(&first).unwrap();
        let id = first["worker_id"].as_str().unwrap().parse().unwrap();
        let call = |function: &str, data: Value| {
            let frame = json!({
                "type": "invokefunction",
                "function_id": function,
                "data": data,
                "action": { "type": "void" },
            });
            Message::text(frame.to_string())
        };
        let register = |name: &str| {
            call(
                "engine::workers::register",
                json!({ "runtime": "test", "name": name }),
            )
        };
        socket.send(register("billing")).await.unwrap();
        let function = json!({ "type": "registerfunction", "id": "api::held" });
        socket
            .send(Message::text(function.to_string()))
            .await
            .unwrap();
        registered(&t.engine, "default", "api::held").await;
        socket.send(call("api::count", json!({}))).await.unwrap();
        assert!(eventually(|| calls.load(Ordering::SeqCst) == 1).await);

        socket.send(register(name)).await.unwrap();
        if code == "WORKER_NAME_FORBIDDEN" {
            // Refused while its frame is handled, so none after it is.
            for _ in 0..50 {
                socket.send(call("api::count", json!({}))).await.unwrap();
            }
        }
        assert!(
            eventually(|| t.engine.worker_registry.get_worker(&id).is_none()).await,
            "{code}: the engine does not wait for the peer's Close"
        );
        assert!(t.engine.functions.get("default", "api::held").is_none());
        assert_eq!(calls.load(Ordering::SeqCst), 1, "{code}");
        connect_query(&t, "billing", true, "name=billing").await;

        let refusal = tokio::time::timeout(observe_support::WAIT, async {
            while let Some(Ok(message)) = socket.next().await {
                if let Message::Text(text) = message {
                    let frame: Value = serde_json::from_str(&text).unwrap();
                    if rejected(&frame) {
                        return Some(frame);
                    }
                }
            }
            None
        })
        .await
        .expect("the socket ends")
        .expect("the refusal arrives before the socket ends");
        assert_eq!(refusal["code"], code);
        assert_eq!(refusal["worker_name"], name);
    }
}

#[tokio::test]
async fn page_names_require_a_grant_even_on_a_plain_listener() {
    for t in [spawn(Setup::default()).await, engine(None).await] {
        let mut page = Client::open(t.port, " \u{2066}page:todos:1 ").await;
        page.announce(true).await;
        assert_eq!(
            refused(&t, &mut page).await["code"],
            "WORKER_NAME_FORBIDDEN"
        );
        connect(&t, "browser:1", true).await;
    }
}

#[tokio::test]
async fn a_callee_sees_the_granted_page_name() {
    let t = spawn(Setup {
        rbac: Some(json!({
            "auth_function_id": "test::auth",
            "expose_functions": ["match(\"test::caller\")"],
        })),
        ..Setup::default()
    })
    .await;
    in_process(&t.engine, "test::auth", grants);
    in_process(&t.engine, "test::caller", |_| {
        let name = InvocationCtx::current()
            .and_then(|ctx| ctx.caller().and_then(|caller| caller.worker_name.clone()));
        json!({ "name": name })
    });
    let mut page = connect_query(&t, "page:todos:1", true, "name_prefix=page:todos:").await;
    let call = page.call("test::caller", json!({})).await;
    let answer = page.result(call).await;
    assert_eq!(answer["result"]["name"], "page:todos:1", "{answer}");
}

#[tokio::test]
async fn a_page_prefix_grants_only_its_own_names() {
    let t = engine(Some("wait")).await;
    let grant = "name_prefix=page:todos:";
    let owner = connect_query(&t, "page:todos:1", true, grant).await;
    let second = connect_query(&t, "page:todos:2", true, grant).await;
    assert_eq!(name_of(&t, &second).as_deref(), Some("page:todos:2"));
    for (name, query) in [
        ("page:todos:1", ""),
        ("page:todos:3", "grant=none&name_prefix=page:todos:"),
        ("page:billing:1", grant),
        ("todos", grant),
    ] {
        let mut client = Client::open_query(t.port, name, query).await;
        client.announce(true).await;
        assert_eq!(
            refused(&t, &mut client).await["code"],
            "WORKER_NAME_FORBIDDEN"
        );
    }
    assert_eq!(name_of(&t, &owner).as_deref(), Some("page:todos:1"));
}

#[tokio::test]
async fn without_name_grants_unreserved_names_register() {
    let t = engine(None).await;
    let mut absent = connect_query(&t, "anything", true, "").await;
    let mut null = connect_query(&t, "something-else", true, "grant=null").await;
    assert!(!absent.has_seen(rejected));
    assert!(!null.has_seen(rejected));
}

/// A register that names no worker claims no name, so the list does not
/// apply to it.
#[tokio::test]
async fn a_register_without_a_name_is_not_refused() {
    let t = engine(None).await;
    let mut unnamed = Client::open_query(t.port, "", "grant=none").await;
    let call = unnamed
        .call("engine::workers::register", json!({ "runtime": "test" }))
        .await;
    let answer = unnamed.result(call).await;
    assert!(answer["error"].is_null(), "{answer}");
    assert_eq!(answer["result"]["success"], true, "{answer}");
}

/// Under `worker_name_conflict: wait`, a name the session may not hold is
/// refused at once, not waited for: the holder keeps it.
#[tokio::test]
async fn under_wait_a_name_outside_the_list_is_refused_before_it_waits() {
    let t = engine(Some("wait")).await;
    let holder = connect(&t, "billing", true).await;

    let mut claimant = Client::open_query(t.port, "billing", "name=ops").await;
    claimant.announce(true).await;

    assert_eq!(
        refused(&t, &mut claimant).await["code"],
        "WORKER_NAME_FORBIDDEN"
    );
    assert_eq!(name_of(&t, &holder).as_deref(), Some("billing"));
}

/// Under `wait`, a name the session may hold is waited for as before.
#[tokio::test]
async fn under_wait_a_listed_name_still_waits_for_its_holder() {
    let t = engine(Some("wait")).await;
    let holder = connect(&t, "billing", true).await;

    let mut waiter = Client::open_query(t.port, "billing", "name=billing").await;
    waiter.announce(true).await;
    assert!(waits_for_its_name(&t, &waiter).await, "the waiter waits");
    assert!(!waiter.has_seen(rejected));
    assert_eq!(name_of(&t, &waiter), None);

    holder.disconnect().await;
    assert!(
        eventually(|| name_of(&t, &waiter).as_deref() == Some("billing")).await,
        "the waiter takes the name once its holder is gone"
    );
}

/// A worker `billing` in the default namespace comes back (`Reattach`) on a
/// session whose grants are `query`, which may not hold that name there. It
/// does not take the name along: the name is released with the retired
/// connection, and a worker waiting for it gets it.
async fn a_reattach_leaves_the_name(query: &str) {
    let t = engine(Some("wait")).await;
    let owner = connect_query(&t, "billing", true, "name=billing").await;
    let waiter = Client::connect_with(t.port, "billing", true, None).await;
    assert!(waits_for_its_name(&t, &waiter).await, "the waiter waits");
    assert_eq!(name_of(&t, &waiter), None);

    let mut back = Client::open_query(t.port, "billing", query).await;
    back.send(json!({
        "type": "reattach",
        "previous_worker_id": owner.worker_id.to_string(),
        "reattach_token": owner.reattach_token,
    }))
    .await;

    assert!(
        eventually(|| name_of(&t, &waiter).as_deref() == Some("billing")).await,
        "the name goes to the waiter, not to the session that may not hold it"
    );
    drop(owner);
}

#[tokio::test]
async fn a_reattach_does_not_move_a_name_its_new_session_may_not_hold() {
    a_reattach_leaves_the_name("name=ops").await;
}

#[tokio::test]
async fn a_reattach_does_not_move_a_name_out_of_its_new_sessions_namespaces() {
    a_reattach_leaves_the_name("namespace=orders&name=billing").await;
}

/// An engine as [`engine`] whose sessions may invoke `api::*`, with a host
/// for `api::orders` and `api::sink`, and a worker observing one with the
/// other (observer `watch`). Returns the engine and the live clients.
async fn observed_by(name: &str, query: &str) -> (TestEngine, Client, Client) {
    let t = spawn(Setup {
        rbac: Some(json!({
            "auth_function_id": "test::auth",
            "expose_functions": ["match(\"api::*\")"],
        })),
        ..Setup::default()
    })
    .await;
    in_process(&t.engine, "test::auth", grants);
    let mut host = connect_query(&t, "host", true, "").await;
    for function in ["api::orders", "api::sink"] {
        host.register_function(function).await;
        registered(&t.engine, "default", function).await;
    }
    let mut worker = connect_query(&t, name, true, query).await;
    worker
        .observe_active(json!({
            "id": "watch",
            "source": { "function_id": "api::orders" },
            "target": { "function_id": "api::sink" },
        }))
        .await;
    (t, host, worker)
}

#[tokio::test]
async fn a_page_observer_requires_a_fresh_grant_on_reattach() {
    let (t, _host, page) = observed_by("page:todos:1", "name_prefix=page:todos:").await;
    let mut back = Client::open(t.port, "browser:1").await;
    back.send(json!({
        "type": "reattach",
        "previous_worker_id": page.worker_id.to_string(),
        "reattach_token": page.reattach_token,
    }))
    .await;
    back.announce(true).await;
    let disposed = back.state_becomes("watch", "disposed").await;
    assert_eq!(disposed["reason"]["code"], "FORBIDDEN", "{disposed}");
    assert_eq!(name_of(&t, &back).as_deref(), Some("browser:1"));
}

/// A `Reattach` from a session that may not hold the previous connection's
/// name gets none of its observers back: they are disposed `FORBIDDEN`, as an
/// observer the new session may not invoke is, rather than kept under a name
/// the new connection does not hold.
#[tokio::test]
async fn a_reattach_on_a_session_without_the_name_disposes_its_observers() {
    let (t, _host, billing) = observed_by("billing", "name=billing").await;

    let mut back = Client::open_query(t.port, "ops", "name=ops").await;
    back.send(json!({
        "type": "reattach",
        "previous_worker_id": billing.worker_id.to_string(),
        "reattach_token": billing.reattach_token,
    }))
    .await;
    back.announce(true).await;

    let disposed = back.state_becomes("watch", "disposed").await;
    assert_eq!(disposed["reason"]["code"], "FORBIDDEN", "{disposed}");
    assert!(
        eventually(|| t.engine.observers.get("watch").is_none()).await,
        "the observer is gone, not attributed to `billing` on the new connection"
    );
    assert_eq!(name_of(&t, &back).as_deref(), Some("ops"));
    drop(billing);
}

/// A `Reattach` from a session that may hold the name keeps the observers,
/// whether the grant is an exact name or a prefix.
#[tokio::test]
async fn a_reattach_on_a_session_with_the_name_keeps_its_observers() {
    for (name, query) in [
        ("billing", "name=billing"),
        ("page:todos:1", "name_prefix=page:todos:"),
    ] {
        reattach_keeps_observers(name, query).await;
    }
}

async fn reattach_keeps_observers(name: &str, query: &str) {
    let (t, _host, previous) = observed_by(name, query).await;

    let mut back = Client::open_query(t.port, name, query).await;
    back.send(json!({
        "type": "reattach",
        "previous_worker_id": previous.worker_id.to_string(),
        "reattach_token": previous.reattach_token,
    }))
    .await;
    back.announce(true).await;

    let id = back.worker_id.to_string();
    assert!(
        eventually(|| t
            .engine
            .observers
            .get_info(&t.engine, None, "watch")
            .is_ok_and(|info| info.worker.worker_id == id && info.state == "active"))
        .await,
        "the observer moves to the new connection"
    );
    assert_eq!(name_of(&t, &back).as_deref(), Some(name));
    drop(previous);
}

/// A `Reattach` on a session whose grant leaves out the previous name, after
/// the old connection is gone and with the namespace grace period ending
/// before any register: the observers are disposed `FORBIDDEN` all the same.
/// The grant decides, not the register.
#[tokio::test]
async fn a_reattach_without_the_name_disposes_its_observers_before_any_register() {
    let (t, _host, billing) = observed_by("billing", "name=billing").await;
    let (id, token) = (billing.worker_id, billing.reattach_token.clone());
    billing.disconnect().await;
    assert!(
        eventually(|| t.engine.worker_registry.get_worker(&id).is_none()
            && t.engine.observers.get("watch").map(|o| o.state())
                == Some(ObserverState::Suspended))
        .await,
        "the old connection is gone and its observer suspended"
    );
    t.engine.set_registration_namespace_grace_ms(50);

    let mut back = Client::open_query(t.port, "ops", "name=ops").await;
    back.send(json!({
        "type": "reattach",
        "previous_worker_id": id.to_string(),
        "reattach_token": token,
    }))
    .await;

    let disposed = back.state_becomes("watch", "disposed").await;
    assert_eq!(disposed["reason"]["code"], "FORBIDDEN", "{disposed}");
    assert!(eventually(|| t.engine.observers.get("watch").is_none()).await);
    assert_eq!(name_of(&t, &back), None, "no register was sent");
}

/// A `Reattach` on a session that may use neither `default` nor the previous
/// name waits for the register, since the session has no namespace to fall
/// back to. The observers are then disposed `FORBIDDEN`.
#[tokio::test]
async fn a_reattach_without_default_or_the_name_disposes_its_observers_on_register() {
    let (t, _host, billing) = observed_by("billing", "name=billing").await;
    let (id, token) = (billing.worker_id, billing.reattach_token.clone());
    billing.disconnect().await;
    let state = || t.engine.observers.get("watch").map(|o| o.state());
    assert!(
        eventually(|| t.engine.worker_registry.get_worker(&id).is_none()
            && state() == Some(ObserverState::Suspended))
        .await,
        "the old connection is gone and its observer suspended"
    );

    t.engine.set_registration_namespace_grace_ms(50);

    let mut back = Client::open_query(t.port, "ops", "namespace=orders&name=ops").await;
    back.send(json!({
        "type": "reattach",
        "previous_worker_id": id.to_string(),
        "reattach_token": token,
    }))
    .await;
    // Frames are read in order, and this function is not exposed: the engine
    // refuses the call itself, after it has read the reattach.
    let call = back.call("hidden::orders", json!({})).await;
    let answer = back.result(call).await;
    assert_eq!(answer["error"]["code"], "FORBIDDEN", "{answer}");

    // A later connection that may use `default` registers there once its own
    // grace period ends, so the one of `back` has ended too.
    let mut later = Client::open_query(t.port, "later", "").await;
    later.register_function("api::later").await;
    registered(&t.engine, "default", "api::later").await;
    assert_eq!(state(), Some(ObserverState::Suspended), "no register yet");

    announce_in(&mut back, "orders").await;
    let disposed = back.state_becomes("watch", "disposed").await;
    assert_eq!(disposed["reason"]["code"], "FORBIDDEN", "{disposed}");
    assert!(eventually(|| state().is_none()).await);
    assert_eq!(name_of(&t, &back).as_deref(), Some("ops"));
}

/// The list applies in every namespace the session may declare, and the
/// namespace is checked first: a namespace outside the session's scope is
/// refused as `NAMESPACE_FORBIDDEN` whatever the name.
#[tokio::test]
async fn worker_names_and_namespace_grants_both_apply() {
    let t = engine(None).await;
    let query = "namespace=orders&name=billing";

    let mut billing = Client::open_query(t.port, "billing", query).await;
    announce_in(&mut billing, "orders").await;
    let id = billing.worker_id;
    assert!(
        eventually(|| t.engine.worker_registry.get_worker_name(&id).as_deref() == Some("billing"))
            .await,
        "a listed name registers in a granted namespace"
    );

    let mut ops = Client::open_query(t.port, "ops", query).await;
    announce_in(&mut ops, "orders").await;
    assert_eq!(refused(&t, &mut ops).await["code"], "WORKER_NAME_FORBIDDEN");

    let mut elsewhere = Client::open_query(t.port, "ops", query).await;
    announce_in(&mut elsewhere, "analytics").await;
    assert_eq!(
        refused(&t, &mut elsewhere).await["code"],
        "NAMESPACE_FORBIDDEN"
    );
}

/// `function_registration_prefix` shapes the session's function IDs and not
/// its worker name: the name is checked as declared.
#[tokio::test]
async fn the_function_prefix_does_not_apply_to_the_worker_name() {
    let t = engine(None).await;
    let mut billing = connect_query(&t, "billing", true, "name=billing&prefix=tenant").await;
    billing.register_function("svc::run").await;
    registered(&t.engine, "default", "tenant::svc::run").await;
    assert!(!billing.has_seen(rejected));

    let mut prefixed =
        Client::open_query(t.port, "tenant::billing", "name=billing&prefix=tenant").await;
    prefixed.announce(true).await;
    assert_eq!(
        refused(&t, &mut prefixed).await["code"],
        "WORKER_NAME_FORBIDDEN"
    );
}
