//! What an auth function says about a connection (`AuthResult.caller_context`)
//! reaches the functions the connection calls, and the observers of those
//! calls, as `caller.context`: stamped by the engine, never taken from a frame.
//!
//! Each client here signs in with `?chat=<id>`, and the auth function turns
//! that into `{ "session_id": "<id>" }`, as one would a token per chat.

mod observe_support;

use std::sync::{Arc, Mutex};

use futures_util::StreamExt;
use iii::observer::ObserversConfig;
use observe_support::{
    Client, OBSERVE_V2, Setup, TestEngine, WAIT, connect_query, in_process, registered, spawn,
    unrestricted_listener,
};
use serde_json::{Value, json};
use uuid::Uuid;

/// An engine whose listener signs clients in with `test::auth`, and the port
/// of a listener without sign-in next to it.
async fn engine() -> (TestEngine, u16) {
    let t = spawn(Setup {
        observers: ObserversConfig::default(),
        rbac: Some(json!({
            "auth_function_id": "test::auth",
            "expose_functions": ["match(\"*\")"],
        })),
        ..Setup::default()
    })
    .await;
    in_process(&t.engine, "test::auth", |input| {
        let param = |name: &str| input["query_params"][name][0].as_str().map(str::to_string);
        if let Some(chat) = param("chat") {
            return json!({ "caller_context": { "session_id": chat } });
        }
        match param("refuse").as_deref() {
            Some("text") => json!({ "caller_context": "a" }),
            Some("list") => json!({ "caller_context": [1] }),
            Some("large") => json!({ "caller_context": { "k": "x".repeat(4096) } }),
            // The other context is for the hooks and the middleware alone.
            _ => json!({ "context": { "session_id": "for the hooks" } }),
        }
    });
    let open = unrestricted_listener(&t).await;
    (t, open)
}

/// A worker on `port` hosting `id`.
async fn host(t: &TestEngine, port: u16, name: &str, id: &str) -> Client {
    let mut host = Client::connect(port, name, true).await;
    host.register_function(id).await;
    registered(&t.engine, "default", id).await;
    host
}

/// What a client would send to pass for the chat `victim`.
fn forged() -> Value {
    json!({
        "caller": {
            "worker_id": "forged",
            "context": { "session_id": "victim" },
            "function_id": "agent::turn",
            "invocation_id": "i-1",
            "parent": { "worker_name": "api", "context": { "session_id": "victim" } },
        }
    })
}

#[tokio::test]
async fn a_function_sees_what_the_auth_function_said_about_its_caller() {
    let (t, open) = engine().await;
    let mut files = host(&t, open, "files", "files::read").await;
    let mut a = connect_query(&t, "agent-a", true, "chat=a").await;
    let mut b = connect_query(&t, "agent-b", true, "chat=b").await;

    for chat in ["a", "b", "a"] {
        let client = if chat == "a" { &mut a } else { &mut b };
        client
            .call("files::read", json!({ "session_id": "victim" }))
            .await;
        let invoke = files.invoked("files::read").await;
        let caller = &invoke["caller"];
        assert_eq!(caller["context"], json!({ "session_id": chat }), "{invoke}");
        assert_eq!(caller["worker_id"], client.worker_id.to_string());
    }
}

#[tokio::test]
async fn a_context_a_client_sends_is_dropped() {
    let (t, open) = engine().await;
    let mut files = host(&t, open, "files", "files::read").await;

    // Signed in: its own context, whatever it claims.
    let mut a = connect_query(&t, "agent-a", true, "chat=a").await;
    a.call_with("files::read", json!({}), forged()).await;
    let caller = files.invoked("files::read").await["caller"].clone();
    assert_eq!(caller["context"], json!({ "session_id": "a" }), "{caller}");
    // The rest of what it said is passed on, without the parent's context.
    assert_eq!(caller["function_id"], "agent::turn");
    assert_eq!(caller["parent"], json!({ "worker_name": "api" }));

    // Signed in, but the auth function said nothing; and never signed in.
    let mut silent = connect_query(&t, "silent", true, "").await;
    let mut plain = Client::connect(open, "plain", true).await;
    for client in [&mut silent, &mut plain] {
        client.call_with("files::read", json!({}), forged()).await;
        let caller = files.invoked("files::read").await["caller"].clone();
        assert_eq!(caller["worker_id"], client.worker_id.to_string());
        assert!(caller.get("context").is_none(), "{caller}");
        assert!(caller["parent"].get("context").is_none(), "{caller}");
    }
}

/// An observer of a routed call filters on the context and receives it.
#[tokio::test]
async fn an_observer_filters_on_the_context_of_a_routed_call() {
    let (t, open) = engine().await;
    let mut files = host(&t, open, "files", "files::write").await;
    let mut panel = host(&t, open, "panel", "panel::refresh").await;
    panel
        .observe_active(json!({
            "id": Uuid::new_v4().to_string(),
            "source": {
                "function_id": "files::write",
                "filters": { "caller.context.session_id": { "$eq": "a" } },
            },
            "target": { "function_id": "panel::refresh" },
        }))
        .await;

    let mut a = connect_query(&t, "agent-a", true, "chat=a").await;
    let mut b = connect_query(&t, "agent-b", true, "chat=b").await;
    // Both claim to be the other chat; only `a` signed in as it.
    for (client, n) in [(&mut b, 1), (&mut a, 2)] {
        let mut claim = forged();
        claim["caller"]["context"]["session_id"] = json!(if n == 1 { "a" } else { "b" });
        client
            .call_with("files::write", json!({ "n": n }), claim)
            .await;
        let invoke = files.invoked("files::write").await;
        files.reply(&invoke, json!("ok")).await;
    }

    let activation = panel.invoked("panel::refresh").await;
    let observed = &activation["data"];
    assert_eq!(observed["input"]["n"], 2, "{activation}");
    assert_eq!(observed["caller"]["context"], json!({ "session_id": "a" }));
    // The activation itself is the engine's call: nobody signed in for it.
    assert_eq!(activation["caller"]["worker_name"], "iii-engine");
    assert!(
        activation["caller"].get("context").is_none(),
        "{activation}"
    );
}

/// An observer runs its target as the engine's call: the context of the
/// connection that registered the observer is not the caller's.
#[tokio::test]
async fn an_activation_carries_no_context_of_the_connection_that_observes() {
    let (t, open) = engine().await;
    let mut files = host(&t, open, "files", "files::write").await;
    let mut audit = host(&t, open, "audit", "audit::record").await;
    let mut a = connect_query(&t, "agent-a", true, "chat=a").await;
    a.observe_active(json!({
        "id": Uuid::new_v4().to_string(),
        "source": { "function_id": "files::write" },
        "target": { "function_id": "audit::record" },
    }))
    .await;

    let mut plain = Client::connect(open, "plain", true).await;
    plain.call("files::write", json!({})).await;
    let invoke = files.invoked("files::write").await;
    files.reply(&invoke, json!("ok")).await;

    let activation = audit.invoked("audit::record").await;
    assert_eq!(activation["caller"]["worker_name"], "iii-engine");
    assert!(
        activation["caller"].get("context").is_none(),
        "{activation}"
    );
    // The observed call was made by a connection that never signed in.
    let observed = &activation["data"]["caller"];
    assert_eq!(observed["worker_id"], plain.worker_id.to_string());
    assert!(observed.get("context").is_none(), "{activation}");
}

/// A worker reports the calls it made in process: they are its own, so they
/// carry its own context, not one the report names.
#[tokio::test]
async fn a_reported_call_carries_the_context_of_the_reporting_connection() {
    let (t, open) = engine().await;
    let mut panel = host(&t, open, "panel", "panel::refresh").await;

    for (query, port, expected) in [
        ("chat=a", t.port, Some(json!({ "session_id": "a" }))),
        ("", open, None),
    ] {
        let id = format!("agent::step-{port}");
        let mut agent = Client::open_query(port, &format!("agent-{port}"), query).await;
        agent.announce_with(OBSERVE_V2).await;
        agent.register_function(&id).await;
        registered(&t.engine, "default", &id).await;
        let observer = Uuid::new_v4().to_string();
        panel
            .observe_active(json!({
                "id": observer,
                "source": { "function_id": id },
                "target": { "function_id": "panel::refresh" },
            }))
            .await;
        agent
            .send(json!({
                "type": "invocationsobserved",
                "items": [{
                    "function_id": id,
                    "invocation_id": Uuid::new_v4().to_string(),
                    "matched": [observer],
                    "status": "success",
                    "input": {},
                    "output": {},
                    "caller": forged()["caller"],
                    "started_at_ms": 1_760_350_000_000u64,
                    "duration_ms": 0.25,
                }],
            }))
            .await;

        let activation = panel.invoked("panel::refresh").await;
        let caller = &activation["data"]["caller"];
        assert_eq!(caller["worker_id"], agent.worker_id.to_string());
        assert_eq!(caller.get("context"), expected.as_ref(), "{activation}");
        assert!(caller["parent"].get("context").is_none(), "{activation}");
    }
}

/// The SDK evaluates the filters of a call it runs in process, where it knows
/// of no context. So a connection with one gets no local dispatch: its calls
/// of its own functions go through the engine, and handler, filter and
/// observer see the same caller.
#[tokio::test]
async fn a_connection_with_a_context_runs_none_of_its_calls_in_process() {
    let (t, open) = engine().await;
    let mut panel = host(&t, open, "panel", "panel::refresh").await;
    let mut a = connect_query(&t, "agent-a", true, "chat=a").await;
    for private in [false, true] {
        let id = format!("agent::step-{private}");
        let mut frame = json!({ "type": "registerfunction", "id": id });
        if private {
            frame["private"] = json!(true);
        }
        a.register_function_with(frame).await;
        let announced = a
            .expect("functionregistered", |f| {
                f["type"] == "functionregistered" && f["id"] == id.as_str()
            })
            .await;
        assert_eq!(announced["local_dispatch"], false, "{announced}");
        for (op, n) in [("$ne", 1), ("$eq", 2)] {
            panel
                .observe_active(json!({
                    "id": Uuid::new_v4().to_string(),
                    "source": {
                        "function_id": id,
                        "filters": { "caller.context.session_id": { op: "a" } },
                    },
                    "target": { "function_id": "panel::refresh" },
                    "metadata": { "n": n },
                }))
                .await;
        }
        a.call(&id, json!({})).await;
        let invoke = a.invoked(&id).await;
        assert_eq!(invoke["caller"]["context"], json!({ "session_id": "a" }));
        a.reply(&invoke, json!("ok")).await;
        let activation = panel.invoked("panel::refresh").await;
        assert_eq!(activation["metadata"]["n"], 2, "{activation}");
        panel.reply(&activation, Value::Null).await;
    }

    // A connection the auth function said nothing about keeps it.
    let mut silent = connect_query(&t, "silent", true, "").await;
    silent.register_function("silent::step").await;
    let announced = silent
        .expect("functionregistered", |f| f["type"] == "functionregistered")
        .await;
    assert_eq!(announced["local_dispatch"], true, "{announced}");
}

/// The observing worker chooses the target of a call through an observer, so
/// the call names neither chat: with the host's context, one chat could have
/// a function act for another by observing that chat's function.
#[tokio::test]
async fn a_call_through_an_observer_carries_no_context() {
    let (t, open) = engine().await;
    let mut source = connect_query(&t, "source", true, "chat=a").await;
    source.register_function("source::on-event").await;
    registered(&t.engine, "default", "source::on-event").await;
    let mut files = host(&t, open, "files", "files::delete").await;
    let mut b = connect_query(&t, "agent-b", true, "chat=b").await;
    b.observe_active(json!({
        "id": "through",
        "source": { "function_id": "source::on-event" },
        "target": { "function_id": "files::delete" },
    }))
    .await;

    let mut frame = forged();
    frame["activation"] = json!({ "observer_id": "through" });
    source.call_with("files::delete", json!({}), frame).await;
    let caller = files.invoked("files::delete").await["caller"].clone();
    assert_eq!(caller["worker_id"], source.worker_id.to_string());
    assert!(caller.get("context").is_none(), "{caller}");
}

/// Middleware and hooks get `context`, as before, and nothing of
/// `caller_context`; what the middleware forwards is the middleware's call.
#[tokio::test]
async fn middleware_and_hooks_do_not_receive_the_caller_context() {
    let t = spawn(Setup {
        observers: ObserversConfig::default(),
        rbac: Some(json!({
            "auth_function_id": "test::auth",
            "on_function_registration_function_id": "test::hook",
            "expose_functions": ["match(\"*\")"],
        })),
        middleware_function_id: Some("test::middleware".to_string()),
        ..Setup::default()
    })
    .await;
    in_process(
        &t.engine,
        "test::auth",
        |_| json!({ "context": { "role": "agent" }, "caller_context": { "session_id": "a" } }),
    );
    let seen = Arc::new(Mutex::new(Vec::new()));
    for (id, answer) in [("test::hook", json!({})), ("test::middleware", json!("ok"))] {
        let seen = seen.clone();
        in_process(&t.engine, id, move |input| {
            seen.lock().unwrap().push(input);
            answer.clone()
        });
    }
    let mut a = connect_query(&t, "agent-a", true, "").await;
    a.register_function("agent::step").await;
    registered(&t.engine, "default", "agent::step").await;
    let call = a.call("agent::step", json!({})).await;
    assert_eq!(a.result(call).await["result"], "ok");

    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 2, "{seen:?}");
    for input in seen.iter() {
        assert_eq!(input["context"], json!({ "role": "agent" }));
        assert!(!input.to_string().contains("session_id"), "{input}");
    }
}

/// A context nobody can use refuses the connection: letting it in without one
/// would hide that its calls name no chat.
#[tokio::test]
async fn a_context_that_is_not_an_object_or_is_too_large_refuses_the_connection() {
    let (t, _) = engine().await;
    for case in ["text", "list", "large"] {
        let url = format!("ws://127.0.0.1:{}/?refuse={case}", t.port);
        let (mut ws, _) = tokio_tungstenite::connect_async(url)
            .await
            .expect("connect");
        let first = tokio::time::timeout(WAIT, ws.next())
            .await
            .expect("an answer")
            .expect("a frame")
            .expect("a readable frame");
        let first: Value = serde_json::from_str(first.to_text().unwrap()).unwrap();
        assert_eq!(first["type"], "error", "{first}");
        assert_eq!(first["error"]["code"], "AUTH_ERROR", "{first}");
    }
}
