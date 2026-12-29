//! The functions a worker listener calls itself (its auth function, middleware
//! and registration hooks) are for trusted workers to host: a client of a
//! listener with `rbac` is refused their ids, also while nobody holds them.

mod observe_support;

use iii::workers::{traits::Worker, worker::WorkerManager};
use observe_support::{
    Client, Setup, TestEngine, eventually, in_process, listener, registered, spawn,
    unrestricted_listener,
};
use serde_json::{Value, json};

/// Connects `name` in `namespace`.
async fn join(port: u16, name: &str, namespace: &str) -> Client {
    let mut client = Client::open(port, name).await;
    client
        .send(json!({
            "type": "invokefunction",
            "function_id": "engine::workers::register",
            "data": { "runtime": "test", "name": name, "namespace": namespace },
            "action": { "type": "void" },
        }))
        .await;
    client
}

/// `worker` registers `id` in `namespace`, and the engine accepts it.
async fn hosts(t: &TestEngine, worker: &mut Client, namespace: &str, id: &str) {
    worker.register_function(id).await;
    registered(&t.engine, namespace, id).await;
}

/// `worker` disconnects, and the engine lets go of its `id`.
async fn leave(t: &TestEngine, worker: Client, namespace: &str, id: &str) {
    worker.disconnect().await;
    assert!(
        eventually(|| t.engine.functions.get(namespace, id).is_none()).await,
        "`{id}` outlived its worker"
    );
}

/// `client` registers `id`, which is `registered_as` in `namespace`, and the
/// engine refuses it.
async fn refused_as(
    t: &TestEngine,
    client: &mut Client,
    namespace: &str,
    id: &str,
    registered_as: &str,
) {
    client.register_function(id).await;
    let rejected = client
        .expect(&format!("registrationrejected of `{registered_as}`"), |f| {
            f["type"] == "registrationrejected" && f["function_id"] == registered_as
        })
        .await;
    assert_eq!(rejected["code"], "FUNCTION_NAMESPACE_CONFLICT");
    assert_eq!(rejected["namespace"], namespace);
    assert_eq!(
        rejected["owner_worker_id"],
        "engine (called by a worker listener)"
    );
    assert!(t.engine.functions.get(namespace, registered_as).is_none());
}

async fn refused(t: &TestEngine, client: &mut Client, namespace: &str, id: &str) {
    refused_as(t, client, namespace, id, id).await;
}

/// The auth function of the client's own listener, while its worker is away.
/// Back on the trusted port, that worker takes the id again and admits the
/// next client.
#[tokio::test]
async fn a_client_cannot_take_the_auth_function_while_its_worker_is_away() {
    let t = spawn(Setup {
        rbac: Some(json!({ "auth_function_id": "svc::auth" })),
        ..Setup::default()
    })
    .await;
    let trusted = unrestricted_listener(&t).await;
    let mut auth = Client::connect(trusted, "auth", false).await;
    hosts(&t, &mut auth, "default", "svc::auth").await;
    let (_, mut client) = tokio::join!(
        auth.serve("svc::auth", json!({})),
        Client::connect(t.port, "client", false)
    );
    leave(&t, auth, "default", "svc::auth").await;

    refused(&t, &mut client, "default", "svc::auth").await;

    // The refusal costs the client that id only.
    hosts(&t, &mut client, "default", "client::own").await;

    let mut auth = Client::connect(trusted, "auth", false).await;
    hosts(&t, &mut auth, "default", "svc::auth").await;
    let (asked, _second) = tokio::join!(
        auth.serve("svc::auth", json!({})),
        Client::connect(t.port, "second", false)
    );
    assert!(asked["data"]["ip_address"].is_string(), "{asked}");
}

/// Ids are shared by every listener of the engine: a client is refused the one
/// another listener has in `rbac.<field>` while its worker is away.
async fn another_listeners_id_is_refused(field: &str) {
    let t = spawn(Setup {
        rbac: Some(json!({})),
        ..Setup::default()
    })
    .await;
    listener(&t, json!({ "rbac": { field: "svc::called" } })).await;
    let trusted = unrestricted_listener(&t).await;
    let mut owner = Client::connect(trusted, "owner", false).await;
    hosts(&t, &mut owner, "default", "svc::called").await;
    let mut client = Client::connect(t.port, "client", false).await;
    leave(&t, owner, "default", "svc::called").await;

    refused(&t, &mut client, "default", "svc::called").await;
    hosts(&t, &mut client, "default", "client::own").await;

    // The engine calls it in `default`: elsewhere it is an id like any other.
    let mut elsewhere = join(t.port, "elsewhere", "orders").await;
    hosts(&t, &mut elsewhere, "orders", "svc::called").await;

    let mut owner = Client::connect(trusted, "owner", false).await;
    hosts(&t, &mut owner, "default", "svc::called").await;
}

#[tokio::test]
async fn a_client_cannot_take_another_listeners_auth_function() {
    another_listeners_id_is_refused("auth_function_id").await;
}

#[tokio::test]
async fn a_client_cannot_take_another_listeners_function_hook() {
    another_listeners_id_is_refused("on_function_registration_function_id").await;
}

#[tokio::test]
async fn a_client_cannot_take_another_listeners_observer_hook() {
    another_listeners_id_is_refused("on_observer_registration_function_id").await;
}

/// The observer hook of the client's own listener.
#[tokio::test]
async fn a_client_cannot_take_the_observer_hook_of_its_own_listener() {
    let t = spawn(Setup {
        rbac: Some(json!({ "on_observer_registration_function_id": "svc::hook" })),
        ..Setup::default()
    })
    .await;
    let mut client = Client::connect(t.port, "client", false).await;
    refused(&t, &mut client, "default", "svc::hook").await;
}

/// The middleware runs in the namespace of the call it wraps, so its id is
/// reserved in every one.
async fn the_middleware_is_refused(t: &TestEngine, namespace: &str) {
    let trusted = unrestricted_listener(t).await;
    let mut owner = join(trusted, "owner", namespace).await;
    hosts(t, &mut owner, namespace, "svc::middleware").await;
    let mut client = join(t.port, "client", namespace).await;
    hosts(t, &mut client, namespace, "client::own").await;
    leave(t, owner, namespace, "svc::middleware").await;

    refused(t, &mut client, namespace, "svc::middleware").await;

    let mut owner = join(trusted, "owner", namespace).await;
    hosts(t, &mut owner, namespace, "svc::middleware").await;
}

async fn engine_with_middleware() -> TestEngine {
    spawn(Setup {
        rbac: Some(json!({})),
        middleware_function_id: Some("svc::middleware".to_string()),
        ..Setup::default()
    })
    .await
}

#[tokio::test]
async fn a_client_cannot_take_the_middleware_in_default() {
    the_middleware_is_refused(&engine_with_middleware().await, "default").await;
}

#[tokio::test]
async fn a_client_cannot_take_the_middleware_in_another_namespace() {
    the_middleware_is_refused(&engine_with_middleware().await, "orders").await;
}

/// A listener without `rbac` runs its middleware too.
#[tokio::test]
async fn a_client_cannot_take_the_middleware_of_a_trusted_listener() {
    let t = spawn(Setup {
        rbac: Some(json!({})),
        ..Setup::default()
    })
    .await;
    listener(&t, json!({ "middleware_function_id": "svc::middleware" })).await;
    the_middleware_is_refused(&t, "orders").await;
}

/// An engine that prefixes the ids of a session with `?prefix=` and renames
/// `client::renamed` to `svc::called`, which another listener calls. The id
/// that counts is the one the function would get.
async fn engine_that_rewrites_ids() -> TestEngine {
    let t = spawn(Setup {
        rbac: Some(json!({
            "auth_function_id": "test::auth",
            "on_function_registration_function_id": "test::rename",
        })),
        ..Setup::default()
    })
    .await;
    in_process(
        &t.engine,
        "test::auth",
        |input| match input["query_params"]["prefix"][0].as_str() {
            Some(prefix) => json!({ "function_registration_prefix": prefix }),
            None => json!({}),
        },
    );
    in_process(&t.engine, "test::rename", |input| {
        if input["function_id"] == "client::renamed" {
            json!({ "function_id": "svc::called" })
        } else {
            json!({})
        }
    });
    listener(&t, json!({ "rbac": { "auth_function_id": "svc::called" } })).await;
    t
}

#[tokio::test]
async fn a_prefix_does_not_lead_to_a_reserved_id() {
    let t = engine_that_rewrites_ids().await;
    let mut prefixed = Client::open_query(t.port, "prefixed", "prefix=svc").await;
    prefixed.announce(false).await;
    refused_as(&t, &mut prefixed, "default", "called", "svc::called").await;
}

#[tokio::test]
async fn a_hooks_answer_does_not_lead_to_a_reserved_id() {
    let t = engine_that_rewrites_ids().await;
    let mut renamed = Client::connect(t.port, "renamed", false).await;
    refused_as(
        &t,
        &mut renamed,
        "default",
        "client::renamed",
        "svc::called",
    )
    .await;
}

/// A worker of a listener without `rbac` hosts these ids as before: again
/// after it reconnects, also while its previous connection is still open.
#[tokio::test]
async fn a_trusted_worker_takes_its_ids_again_after_a_reconnect() {
    let t = spawn(Setup {
        middleware_function_id: Some("svc::middleware".to_string()),
        rbac: Some(json!({
            "auth_function_id": "svc::auth",
            "on_function_registration_function_id": "svc::on-function",
            "on_observer_registration_function_id": "svc::on-observer",
        })),
        ..Setup::default()
    })
    .await;
    let trusted = unrestricted_listener(&t).await;
    let ids = [
        "svc::auth",
        "svc::middleware",
        "svc::on-function",
        "svc::on-observer",
    ];
    let mut worker = Client::connect(trusted, "owner", false).await;
    for id in ids {
        hosts(&t, &mut worker, "default", id).await;
    }

    let previous = (worker.worker_id, worker.reattach_token.clone());
    let mut reattached = Client::connect_with(trusted, "owner", false, Some(previous)).await;
    let is_refusal = |f: &Value| f["type"] == "registrationrejected";
    for id in ids {
        reattached.register_function(id).await;
        reattached.call_with(id, json!({}), json!({})).await;
        // The call reaches the new connection: it hosts the function now.
        reattached.invoked(id).await;
    }
    assert!(!reattached.has_seen(is_refusal));

    for id in ids {
        assert!(t.engine.functions.get("default", id).is_some());
    }
    reattached.disconnect().await;
    assert!(
        eventually(|| {
            ids.iter()
                .all(|id| t.engine.functions.get("default", id).is_none())
        })
        .await
    );
    let mut worker = Client::connect(trusted, "owner", false).await;
    for id in ids {
        hosts(&t, &mut worker, "default", id).await;
    }
    assert!(!worker.has_seen(is_refusal));
}

/// The engine keeps the registrations of a worker until its
/// `engine::workers::register` gives the namespace, and refuses the id then.
#[tokio::test]
async fn an_id_registered_before_the_worker_announces_itself_is_refused() {
    let t = engine_with_middleware().await;
    let publication = uuid::Uuid::new_v4().to_string();
    let mut client = Client::open(t.port, "client").await;
    client
        .register_function_with(json!({
            "type": "registerfunction",
            "id": "svc::middleware",
            "publication_id": publication,
        }))
        .await;
    client.register_function("client::own").await;
    client.announce_with(&["fx.publication.v1"]).await;
    let rejected = client
        .expect("registrationrejected", |f| {
            f["type"] == "registrationrejected"
        })
        .await;
    assert_eq!(rejected["function_id"], "svc::middleware");
    assert_eq!(rejected["publication_id"], publication);
    registered(&t.engine, "default", "client::own").await;
    assert!(
        t.engine
            .functions
            .get("default", "svc::middleware")
            .is_none()
    );
}

/// Listeners start one after another: the ids of one that does not listen yet
/// are refused to the clients of the first.
#[tokio::test]
async fn an_id_is_reserved_before_the_listener_that_calls_it_starts() {
    let t = spawn(Setup {
        rbac: Some(json!({})),
        ..Setup::default()
    })
    .await;
    let _not_started = WorkerManager::create(
        t.engine.clone(),
        Some(json!({ "port": 0, "rbac": { "auth_function_id": "svc::auth" } })),
    )
    .await
    .expect("create the second WorkerManager");
    let mut client = Client::connect(t.port, "client", false).await;
    refused(&t, &mut client, "default", "svc::auth").await;
}
