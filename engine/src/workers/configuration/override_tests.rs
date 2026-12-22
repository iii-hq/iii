// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! iii fx: a stored entry that changes during a sealed run reaches the run only with the
//! `config_override` of its start merged over it.

use std::sync::Arc;

use serde_json::{Value, json};

use super::adapters::{
    AdapterEnsureOutcome, ConfigurationAdapter, EnsureCandidate, EnsureSupport, ExternalChange,
    RegisterKind, RegisterOutcome, SetOutcome, fs::FsAdapter,
};
use super::configuration::ConfigurationWorker;
use super::structs::{ConfigurationEntry, EnsureAction};
use crate::engine::Engine;
use crate::function::FunctionResult;
use crate::fx::seal::testing;
use crate::protocol::ErrorBody;

const ID: &str = "shop-api";
const HIDDEN: &str = "stored-secret";

struct Setup {
    engine: Engine,
    worker: ConfigurationWorker,
    /// The connection of the sealed run whose entry is [`ID`].
    run: String,
    _open: Vec<Box<dyn std::any::Any>>,
}

async fn with_adapter(adapter: Arc<dyn ConfigurationAdapter>) -> Setup {
    crate::workers::observability::metrics::ensure_default_meter();
    let engine = Engine::new();
    testing::enable(&engine);
    let worker = ConfigurationWorker::for_test(Arc::new(engine.clone()), adapter);
    let (run, open) = sealed(&engine, "api").await;
    Setup {
        engine,
        worker,
        run,
        _open: vec![open],
    }
}

async fn setup() -> Setup {
    let dir = tempfile::tempdir().unwrap();
    let config = json!({ "directory": dir.path().to_str().unwrap() });
    let adapter = FsAdapter::new(Some(config)).await.unwrap();
    let mut setup = with_adapter(Arc::new(adapter)).await;
    setup._open.push(Box::new(dir));
    setup
}

/// A sealed run of `worker` in `shop`: its connection, and what keeps it open.
async fn sealed(engine: &Engine, worker: &str) -> (String, Box<dyn std::any::Any>) {
    let seal = testing::arm(engine, "shop", worker, None);
    let (guest, rx) = testing::connect(engine, &seal).await;
    (guest.id.to_string(), Box::new((guest, rx)))
}

fn answer<T: serde::Serialize>(result: FunctionResult<T, ErrorBody>) -> Result<Value, ErrorBody> {
    match result {
        FunctionResult::Success(answer) => Ok(serde_json::to_value(answer).unwrap()),
        FunctionResult::Failure(error) => Err(error),
        _ => panic!("no answer"),
    }
}

impl Setup {
    /// A call as it comes from the wire, of the operator or of the sealed run.
    async fn call(
        &self,
        function: &str,
        mut data: Value,
        sealed: bool,
    ) -> Result<Value, ErrorBody> {
        if sealed {
            data["_caller_worker_id"] = json!(self.run);
        }
        let worker = &self.worker;
        match function {
            "get" => answer(worker.get_fn(serde_json::from_value(data).unwrap()).await),
            "set" => answer(worker.set_fn(serde_json::from_value(data).unwrap()).await),
            "ensure" => answer(
                worker
                    .ensure_fn(serde_json::from_value(data).unwrap())
                    .await,
            ),
            _ => answer(
                worker
                    .migrate_fn(serde_json::from_value(data).unwrap())
                    .await,
            ),
        }
    }

    async fn register(&self, id: &str, schema: Value, value: Value) {
        let entry = json!({"id": id, "name": id, "description": "", "schema": schema, "initial_value": value});
        self.call("ensure", entry, false).await.unwrap();
    }

    /// What Compose sends before a sealed start.
    async fn start(&self, id: &str, value: Value, config_override: Value) {
        let secret = testing::secret();
        let start = json!({"control_token": secret.as_str(), "config_override": config_override});
        let set = json!({"id": id, "value": value, "flush": false, "sealed_start": start});
        self.call("set", set, false).await.unwrap();
    }

    async fn operator_set(&self, value: Value, flush: bool) {
        let set = json!({"id": ID, "value": value, "flush": flush});
        self.call("set", set, false).await.unwrap();
    }

    /// An edit of the file of the entry, as the watcher gives it.
    async fn edit(&self, value: Value) {
        let mut entry = self.worker.store.get(ID).await.unwrap();
        entry.value = value;
        self.worker
            .store
            .adapter()
            .register(entry.clone())
            .await
            .unwrap();
        self.worker
            .handle_external_change(ExternalChange::Updated { entry })
            .await;
    }

    async fn read(&self, id: &str, sealed: bool, raw: bool) -> Result<Value, ErrorBody> {
        let get = json!({"id": id, "raw": raw});
        Ok(self.call("get", get, sealed).await?["value"].take())
    }

    /// Each answer that gives the run the value of its entry.
    async fn assert_run_reads(&self, expected: Value, step: &str) {
        for raw in [false, true] {
            assert_eq!(self.read(ID, true, raw).await.unwrap(), expected, "{step}");
        }
        let ensure = json!({"id": ID, "name": ID, "description": "", "schema": schema()});
        let ensured = self.call("ensure", ensure, true).await.unwrap();
        assert_eq!(ensured["entry"]["value"], expected, "{step}");
    }
}

fn schema() -> Value {
    json!({"type": "object", "properties": {"port": {"type": "integer"}, "token": {"type": "string"}}})
}

#[tokio::test]
async fn an_override_hides_the_stored_value_after_each_change_of_the_entry() {
    let setup = setup().await;
    let stored = |port: u16| json!({"port": port, "token": HIDDEN});
    let run = |port: u16| json!({"port": port, "token": "of-the-run"});
    setup.register(ID, schema(), stored(1)).await;
    setup
        .start(ID, run(1), json!({"token": "of-the-run"}))
        .await;
    setup.assert_run_reads(run(1), "the start").await;

    setup.edit(stored(2)).await;
    setup.assert_run_reads(run(2), "an edit of the file").await;
    assert_eq!(setup.read(ID, false, true).await.unwrap(), stored(2));

    setup.operator_set(stored(3), true).await;
    setup
        .assert_run_reads(run(3), "a set of the operator")
        .await;
    setup.operator_set(stored(4), false).await;
    setup.assert_run_reads(run(4), "a set in memory").await;
    assert_eq!(setup.read(ID, false, true).await.unwrap(), stored(4));

    // The schema refuses the edit: the last value stays.
    setup
        .edit(json!({"port": "no number", "token": HIDDEN}))
        .await;
    setup.assert_run_reads(run(4), "a refused edit").await;

    // The run writes: both values of the answer hold the override.
    setup.operator_set(stored(5), true).await;
    let write = json!({"id": ID, "value": {"port": 6}});
    let written = setup.call("set", write, true).await.unwrap();
    assert_eq!(written, json!({"old_value": run(5), "new_value": run(6)}));

    let entry = setup.worker.store.get(ID).await.unwrap();
    setup.worker.store.adapter().delete(ID).await.unwrap();
    setup
        .worker
        .handle_external_change(ExternalChange::Deleted { entry })
        .await;
    let gone = setup.read(ID, true, true).await.unwrap_err();
    assert_eq!(gone.code, "NOT_FOUND");
    setup.register(ID, schema(), stored(7)).await;
    setup.assert_run_reads(run(7), "a new entry").await;

    setup.register("older", schema(), stored(8)).await;
    let migrate = json!({"from_id": "older", "to_id": ID});
    setup.call("migrate", migrate, false).await.unwrap();
    setup.assert_run_reads(run(8), "a migration").await;

    // The next start has no override: the run reads the entry.
    setup.start(ID, stored(8), Value::Null).await;
    setup
        .assert_run_reads(stored(8), "a start with no override")
        .await;
}

/// The same rules as at the start: `iii_compose::configuration::merge`.
#[tokio::test]
async fn the_override_wins_whatever_the_shape_of_the_stored_value() {
    let key = |key: &str| json!({"adapter": {"name": "redis", "config": {"key": key}}});
    for (config_override, stored, expected) in [
        (key("o"), json!({"adapter": HIDDEN}), key("o")),
        (key("o"), json!({"adapter": [HIDDEN]}), key("o")),
        (key("o"), key(HIDDEN), key("o")),
        (
            key("o"),
            json!({"adapter": {"name": "kv", "config": {"path": HIDDEN}}}),
            key("o"),
        ),
        (
            json!({"token": null}),
            json!({"token": HIDDEN}),
            json!({"token": null}),
        ),
        (
            json!({"list": [1]}),
            json!({"list": [HIDDEN, 2]}),
            json!({"list": [1]}),
        ),
    ] {
        let setup = setup().await;
        setup.register(ID, json!({}), json!({"first": true})).await;
        setup
            .start(ID, config_override.clone(), config_override.clone())
            .await;
        setup.edit(stored.clone()).await;
        let read = setup.read(ID, true, true).await.unwrap();
        assert_eq!(read, expected, "{config_override} over {stored}");
    }
}

#[tokio::test]
async fn a_merge_that_the_schema_refuses_is_an_error_with_no_value() {
    let setup = setup().await;
    let schema = json!({"type": "object", "not": {"required": ["token", "socket"]}});
    let start = json!({"token": "of-the-run"});
    setup.register(ID, schema.clone(), json!({"port": 1})).await;
    setup.start(ID, start.clone(), start).await;
    setup.edit(json!({"socket": HIDDEN})).await;

    let ensure = json!({"id": ID, "name": ID, "description": "", "schema": schema});
    for refused in [
        setup.read(ID, true, false).await,
        setup.read(ID, true, true).await,
        setup.call("ensure", ensure, true).await,
    ] {
        let error = refused.unwrap_err();
        assert_eq!(error.code, "SCHEMA_INVALID");
        let text = format!("{error:?}");
        assert!(
            !text.contains(HIDDEN) && !text.contains("of-the-run"),
            "{text}"
        );
    }
    let operator = setup.read(ID, false, false).await.unwrap();
    assert_eq!(operator, json!({"socket": HIDDEN}));

    // A value of the start that the schema refuses is in no error text too.
    let secret = testing::secret();
    let start =
        json!({"control_token": secret.as_str(), "config_override": {"token": "of-the-run"}});
    let value = json!({"token": "of-the-run", "socket": "x"});
    let set = json!({"id": ID, "value": value, "flush": false, "sealed_start": start});
    let error = setup.call("set", set, false).await.unwrap_err();
    assert_eq!(error.code, "SCHEMA_INVALID");
    assert!(!error.message.contains("of-the-run"), "{error:?}");
}

#[tokio::test]
async fn only_compose_sends_the_override_of_a_start() {
    let setup = setup().await;
    setup.register(ID, schema(), json!({"token": HIDDEN})).await;
    let run = json!({"token": "of-the-run"});
    setup.start(ID, run.clone(), run.clone()).await;
    for (token, sealed) in [(None, false), (Some("0".repeat(64)), false), (None, true)] {
        let start = json!({"control_token": token, "config_override": null});
        let set = json!({"id": ID, "value": {}, "flush": false, "sealed_start": start});
        let error = setup.call("set", set, sealed).await.unwrap_err();
        assert_eq!(error.code, iii_sandbox_contract::FX_SEAL_FORBIDDEN);
    }
    setup.edit(json!({"port": 2, "token": HIDDEN})).await;
    let expected = json!({"port": 2, "token": "of-the-run"});
    setup
        .assert_run_reads(expected, "the refused calls changed nothing")
        .await;

    let input: super::structs::ConfigurationSetInput = serde_json::from_value(json!({
        "id": ID, "value": {}, "sealed_start": {"control_token": "c", "config_override": "pw"},
    }))
    .unwrap();
    assert!(
        !serde_json::to_string(&input)
            .unwrap()
            .contains("sealed_start")
    );
    let shown = format!("{:?}", input.sealed_start);
    assert!(
        !shown.contains("pw") && !shown.contains("control_token"),
        "{shown}"
    );
}

#[tokio::test]
async fn two_sealed_workers_keep_their_own_overrides() {
    let mut setup = setup().await;
    let (other, open) = sealed(&setup.engine, "web").await;
    for (id, token) in [(ID, "api"), ("shop-web", "web")] {
        setup.register(id, schema(), json!({"token": HIDDEN})).await;
        let start = json!({ "token": token });
        setup.start(id, start.clone(), start).await;
        let set = json!({"id": id, "value": {"port": 2, "token": HIDDEN}});
        setup.call("set", set, false).await.unwrap();
    }
    let read = setup.read(ID, true, true).await.unwrap();
    assert_eq!(read, json!({"port": 2, "token": "api"}));
    setup.run = other;
    let read = setup.read("shop-web", true, true).await.unwrap();
    assert_eq!(read, json!({"port": 2, "token": "web"}));
    drop(open);
}

/// An adapter with its authority elsewhere, as the bridge: only its events change the entry.
struct Remote;

#[async_trait::async_trait]
impl ConfigurationAdapter for Remote {
    fn ensure_support(&self) -> EnsureSupport {
        EnsureSupport::Delegated
    }
    async fn ensure(&self, seed: EnsureCandidate) -> anyhow::Result<AdapterEnsureOutcome> {
        let entry = remote_entry(&seed.id, seed.candidate.unwrap_or_default());
        let action = EnsureAction::Seeded;
        Ok(AdapterEnsureOutcome { action, entry })
    }
    async fn register(&self, entry: ConfigurationEntry) -> anyhow::Result<RegisterOutcome> {
        let kind = RegisterKind::Created;
        Ok(RegisterOutcome { entry, kind })
    }
    async fn set(&self, id: &str, value: Value) -> anyhow::Result<SetOutcome> {
        let entry = remote_entry(id, value);
        let old_value = Some(json!({ "token": HIDDEN }));
        Ok(SetOutcome { entry, old_value })
    }
    async fn get(&self, _: &str) -> anyhow::Result<Option<ConfigurationEntry>> {
        Ok(None)
    }
    async fn delete(&self, _: &str) -> anyhow::Result<Option<ConfigurationEntry>> {
        Ok(None)
    }
    async fn list(&self) -> anyhow::Result<Vec<ConfigurationEntry>> {
        Ok(Vec::new())
    }
    async fn destroy(&self) -> anyhow::Result<()> {
        Ok(())
    }
}

fn remote_entry(id: &str, value: Value) -> ConfigurationEntry {
    ConfigurationEntry {
        id: id.into(),
        name: id.into(),
        description: String::new(),
        schema: schema(),
        value,
        metadata: None,
    }
}

#[tokio::test]
async fn an_override_hides_the_stored_value_of_a_remote_authority() {
    let setup = with_adapter(Arc::new(Remote)).await;
    let change = |port: u16| ExternalChange::Updated {
        entry: remote_entry(ID, json!({"port": port, "token": HIDDEN})),
    };
    setup.worker.handle_external_change(change(1)).await;
    let run = |port: u16| json!({"port": port, "token": "of-the-run"});
    setup
        .start(ID, run(1), json!({"token": "of-the-run"}))
        .await;
    setup.worker.handle_external_change(change(2)).await;
    for raw in [false, true] {
        assert_eq!(setup.read(ID, true, raw).await.unwrap(), run(2));
    }
    let write = json!({"id": ID, "value": {"port": 3}});
    let written = setup.call("set", write, true).await.unwrap();
    assert_eq!(written, json!({"old_value": run(2), "new_value": run(3)}));
}
