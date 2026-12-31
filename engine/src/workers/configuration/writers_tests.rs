// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! An entry's `writers`, checked on calls the engine routes from worker
//! connections, the way a worker's SDK makes them.

use std::{sync::Arc, time::Duration};

use serde_json::{Value, json};
use tokio::sync::mpsc;

use super::{ConfigurationWorker, adapters::ConfigurationAdapter, adapters::fs::FsAdapter};
use crate::{
    engine::{Engine, EngineTrait, Outbound},
    protocol::{ErrorBody, Message},
    worker_connections::WorkerConnection,
    workers::traits::Worker,
};

mod files;
mod identity;
mod malformed;
mod migration;
mod open;

struct Fixture {
    engine: Arc<Engine>,
    worker: ConfigurationWorker,
    dir: tempfile::TempDir,
}

async fn fixture() -> Fixture {
    fixture_in(tempfile::tempdir().expect("tempdir")).await
}

async fn fixture_in(dir: tempfile::TempDir) -> Fixture {
    crate::workers::observability::metrics::ensure_default_meter();
    let adapter = Arc::new(
        FsAdapter::new(Some(json!({ "directory": dir.path() })))
            .await
            .expect("fs adapter"),
    ) as Arc<dyn ConfigurationAdapter>;
    let engine = Arc::new(Engine::new());
    let worker = ConfigurationWorker::for_test(engine.clone(), adapter);
    <ConfigurationWorker as Worker>::register_functions(&worker, engine.clone());
    Fixture {
        engine,
        worker,
        dir,
    }
}

/// A worker connection: its registered name (none for an unnamed one) and
/// namespace (none for `default`), and its socket.
struct Connection {
    worker: WorkerConnection,
    socket: mpsc::Receiver<Outbound>,
}

impl Fixture {
    fn connect(&self, namespace: Option<&str>, name: Option<&str>) -> Connection {
        let (tx, socket) = mpsc::channel(64);
        let mut worker = WorkerConnection::new(tx);
        worker.name = name.map(String::from);
        worker.namespace = namespace.map(String::from);
        self.engine.worker_registry.register_worker(worker.clone());
        Connection { worker, socket }
    }

    /// `function_id` called from `connection`, as its SDK would.
    async fn call(
        &self,
        connection: &mut Connection,
        function_id: &str,
        data: Value,
    ) -> Result<Value, ErrorBody> {
        let invoke = Message::InvokeFunction {
            invocation_id: Some(uuid::Uuid::new_v4()),
            function_id: function_id.to_string(),
            data,
            traceparent: None,
            baggage: None,
            action: None,
            metadata: None,
            namespace: None,
            caller: None,
            observe_depth: None,
            activation: None,
        };
        self.engine
            .router_msg(&connection.worker, &invoke)
            .await
            .expect("routed");
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                match connection.socket.recv().await.expect("socket open") {
                    Outbound::Protocol(Message::InvocationResult {
                        result,
                        error: None,
                        ..
                    }) => break Ok(result.unwrap_or(Value::Null)),
                    Outbound::Protocol(Message::InvocationResult {
                        error: Some(error), ..
                    }) => break Err(error),
                    _ => {}
                }
            }
        })
        .await
        .expect("an invocation result")
    }

    async fn writers(&self, id: &str) -> Option<Vec<String>> {
        self.worker.store.get(id).await.expect("entry").writers
    }

    async fn value(&self, id: &str) -> Value {
        self.worker.store.get(id).await.expect("entry").value
    }

    fn file(&self, id: &str) -> Value {
        serde_yaml::from_slice(&std::fs::read(self.dir.path().join(format!("{id}.yaml"))).unwrap())
            .unwrap()
    }
}

fn schema() -> Value {
    json!({ "type": "object", "properties": { "n": { "type": "integer" } } })
}

fn register(id: &str, n: i64, writers: Option<Value>) -> Value {
    let mut input = json!({
        "id": id,
        "name": id,
        "description": "test",
        "schema": schema(),
        "initial_value": { "n": n },
    });
    if let Some(writers) = writers {
        input["writers"] = writers;
    }
    input
}

fn ensure(id: &str, writers: Option<Value>) -> Value {
    let mut input = register(id, 0, writers);
    input["description"] = json!("ensured");
    input
}

fn set(id: &str, n: i64, flush: bool) -> Value {
    json!({ "id": id, "value": { "n": n }, "flush": flush })
}

fn migrate(from: &str, to: &str) -> Value {
    json!({ "from_id": from, "to_id": to })
}

fn refused(result: Result<Value, ErrorBody>, code: &str, id: &str) {
    let err = result.expect_err("refused");
    assert_eq!(err.code, code, "{}", err.message);
    assert!(err.message.contains(id), "{}", err.message);
}

/// `billing` creates `billing` with only itself as writer.
async fn owned_entry(f: &Fixture, billing: &mut Connection) {
    f.call(
        billing,
        "configuration::register",
        register("billing", 1, Some(json!(["self"]))),
    )
    .await
    .expect("created");
}

fn write_open_file(f: &Fixture, filename: &str) -> Value {
    let open = json!({"id": "open", "name": "open", "description": "test", "value": {"n": 2}});
    std::fs::write(
        f.dir.path().join(filename),
        serde_yaml::to_string(&open).unwrap(),
    )
    .unwrap();
    open
}

async fn queue_open_file(f: &Fixture, filename: &str) -> Value {
    let (tx, mut rx) = mpsc::unbounded_channel();
    f.worker.store.adapter().watch(tx).await.unwrap();
    let open = write_open_file(f, filename);
    // The adapter knows the file, but the store has not accepted it yet.
    let _queued = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .unwrap()
        .unwrap();
    let cached = f.worker.store.adapter().get("open").await.unwrap().unwrap();
    assert_eq!(cached.writers, None);
    assert!(f.worker.store.get("open").await.is_none());
    open
}

async fn open_entry() -> (Fixture, Connection) {
    let f = fixture().await;
    let mut caller = f.connect(None, None);
    f.call(
        &mut caller,
        "configuration::register",
        register("open", 1, None),
    )
    .await
    .unwrap();
    (f, caller)
}

#[tokio::test]
async fn a_named_writer_writes_through_every_function() {
    let f = fixture().await;
    let mut billing = f.connect(None, Some("billing"));
    owned_entry(&f, &mut billing).await;

    for input in [set("billing", 2, true), set("billing", 3, false)] {
        f.call(&mut billing, "configuration::set", input)
            .await
            .expect("set");
    }
    f.call(
        &mut billing,
        "configuration::register",
        register("billing", 4, None),
    )
    .await
    .expect("register");
    f.call(
        &mut billing,
        "configuration::ensure",
        ensure("billing", None),
    )
    .await
    .expect("ensure");
    f.call(
        &mut billing,
        "configuration::migrate",
        migrate("billing", "billing-v2"),
    )
    .await
    .expect("migrate");
    assert_eq!(f.value("billing-v2").await, json!({ "n": 4 }));
}

#[tokio::test]
async fn a_worker_not_named_is_refused_by_every_function() {
    let f = fixture().await;
    let mut billing = f.connect(None, Some("billing"));
    let mut other = f.connect(None, Some("other"));
    owned_entry(&f, &mut billing).await;

    for (function, input) in [
        ("configuration::set", set("billing", 9, true)),
        ("configuration::set", set("billing", 9, false)),
        ("configuration::register", register("billing", 9, None)),
        ("configuration::ensure", ensure("billing", None)),
        ("configuration::migrate", migrate("billing", "elsewhere")),
    ] {
        refused(
            f.call(&mut other, function, input).await,
            "NOT_A_WRITER",
            "billing",
        );
    }
    let entry = f.worker.store.get_active("billing").await.expect("entry");
    assert_eq!(entry.value, json!({ "n": 1 }), "memory-only write refused");
    assert_eq!(entry.description, "test", "ensure refused");
    assert!(f.worker.store.get("elsewhere").await.is_none());
}

#[tokio::test]
async fn engine_code_writes_an_entry_with_writers() {
    let f = fixture().await;
    let mut billing = f.connect(None, Some("billing"));
    owned_entry(&f, &mut billing).await;
    f.engine
        .call("configuration::set", set("billing", 2, true))
        .await
        .expect("set");
    f.engine
        .call("configuration::register", register("billing", 3, None))
        .await
        .expect("register");
    assert_eq!(f.value("billing").await, json!({ "n": 3 }));
    assert_eq!(f.writers("billing").await, Some(vec!["billing".into()]));
}

#[tokio::test]
async fn a_call_that_omits_writers_keeps_them() {
    let f = fixture().await;
    let mut billing = f.connect(None, Some("billing"));
    owned_entry(&f, &mut billing).await;
    f.call(
        &mut billing,
        "configuration::register",
        register("billing", 2, None),
    )
    .await
    .expect("register");
    f.call(
        &mut billing,
        "configuration::ensure",
        ensure("billing", None),
    )
    .await
    .expect("ensure");
    f.call(&mut billing, "configuration::set", set("billing", 3, true))
        .await
        .expect("set");
    assert_eq!(f.writers("billing").await, Some(vec!["billing".into()]));
    assert_eq!(f.file("billing")["writers"], json!(["billing"]));
}

#[tokio::test]
async fn a_worker_not_named_cannot_change_writers() {
    let f = fixture().await;
    let mut billing = f.connect(None, Some("billing"));
    let mut other = f.connect(None, Some("other"));
    owned_entry(&f, &mut billing).await;
    for function in ["configuration::register", "configuration::ensure"] {
        refused(
            f.call(
                &mut other,
                function,
                register("billing", 1, Some(json!(["self"]))),
            )
            .await,
            "NOT_A_WRITER",
            "billing",
        );
    }
    assert_eq!(f.writers("billing").await, Some(vec!["billing".into()]));
}

#[tokio::test]
async fn writers_sent_for_an_entry_that_exists_without_them_are_ignored() {
    let f = fixture().await;
    let mut billing = f.connect(None, Some("billing"));
    let mut other = f.connect(None, Some("other"));
    f.call(
        &mut billing,
        "configuration::register",
        register("billing", 1, None),
    )
    .await
    .expect("created without writers");
    f.call(
        &mut billing,
        "configuration::register",
        register("billing", 2, Some(json!(["self"]))),
    )
    .await
    .expect("register succeeds");
    f.call(
        &mut billing,
        "configuration::ensure",
        ensure("billing", Some(json!(["self"]))),
    )
    .await
    .expect("ensure succeeds");
    assert_eq!(f.writers("billing").await, None);
    assert!(f.file("billing").get("writers").is_none());
    f.call(&mut other, "configuration::set", set("billing", 3, true))
        .await
        .expect("still open to every caller");
}

#[tokio::test]
async fn an_ignored_list_is_not_checked_and_never_fails_the_call() {
    let f = fixture().await;
    let mut billing = f.connect(None, Some("billing"));
    let mut unnamed = f.connect(None, None);
    f.call(
        &mut billing,
        "configuration::register",
        register("billing", 1, None),
    )
    .await
    .expect("created without writers");
    // An empty name, and `self` from a caller with no name: invalid lists, but ignored here.
    f.call(
        &mut billing,
        "configuration::register",
        register("billing", 2, Some(json!([""]))),
    )
    .await
    .expect("an ignored list does not fail register");
    f.call(
        &mut unnamed,
        "configuration::ensure",
        ensure("billing", Some(json!(["self"]))),
    )
    .await
    .expect("an ignored list does not fail ensure");
    assert_eq!(f.writers("billing").await, None);
}

#[tokio::test]
async fn ensure_can_replace_a_list_with_no_worker_writers() {
    let f = fixture().await;
    let mut billing = f.connect(None, Some("billing"));
    owned_entry(&f, &mut billing).await;
    f.call(
        &mut billing,
        "configuration::ensure",
        ensure("billing", Some(json!([]))),
    )
    .await
    .unwrap();
    let view = f
        .call(
            &mut billing,
            "configuration::schema",
            json!({"id":"billing"}),
        )
        .await
        .unwrap();
    assert_eq!(view["writers"], json!([]));
    assert_eq!(f.file("billing")["writers"], json!([]));
    refused(
        f.call(&mut billing, "configuration::set", set("billing", 3, true))
            .await,
        "NOT_A_WRITER",
        "billing",
    );
    f.engine
        .call("configuration::set", set("billing", 4, true))
        .await
        .unwrap();
}

#[tokio::test]
async fn ignoring_an_initial_list_on_an_existing_entry_warns() {
    let (f, _) = open_entry().await;
    assert_ignored_list_warns(&f).await;

    let unscanned = fixture().await;
    write_open_file(&unscanned, "open.yaml");
    assert_ignored_list_warns(&unscanned).await;

    let legacy = fixture().await;
    queue_open_file(&legacy, "old.yaml").await;
    assert_ignored_list_warns(&legacy).await;
}

async fn assert_ignored_list_warns(f: &Fixture) {
    use std::io::{Read, Seek};
    let mut log = tempfile::tempfile().unwrap();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(log.try_clone().unwrap())
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);
    f.worker
        .store
        .register_by(
            &super::writers::WriteCaller::Unnamed,
            super::store::Registration {
                id: "open".into(),
                name: "open".into(),
                description: String::new(),
                schema: schema(),
                value: None,
                metadata: None,
                writers: Some(vec!["self".into()]),
            },
        )
        .await
        .unwrap();
    log.rewind().unwrap();
    let mut messages = String::new();
    log.read_to_string(&mut messages).unwrap();
    assert_eq!(
        messages.matches("Ignored `writers`").count(),
        1,
        "{messages}"
    );
}
