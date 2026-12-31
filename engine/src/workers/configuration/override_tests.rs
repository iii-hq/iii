// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! iii fx: a stored entry that changes during a sealed run reaches the run only with the
//! `config_override` of its start merged over it.

use std::sync::Arc;

use iii_sandbox_contract::SealRevokeReason;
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
    _dir: Option<tempfile::TempDir>,
}

/// A sealed run with its connection.
struct Run {
    seal: testing::TestSeal,
    caller: String,
    _open: Box<dyn std::any::Any>,
}

fn with_adapter(adapter: Arc<dyn ConfigurationAdapter>) -> Setup {
    crate::workers::observability::metrics::ensure_default_meter();
    let engine = Engine::new();
    testing::enable(&engine);
    Setup {
        worker: ConfigurationWorker::for_test(Arc::new(engine.clone()), adapter),
        engine,
        _dir: None,
    }
}

async fn setup() -> Setup {
    let dir = tempfile::tempdir().unwrap();
    let config = json!({ "directory": dir.path().to_str().unwrap() });
    let adapter = FsAdapter::new(Some(config)).await.unwrap();
    let mut setup = with_adapter(Arc::new(adapter));
    setup._dir = Some(dir);
    setup
}

fn answer<T: serde::Serialize>(result: FunctionResult<T, ErrorBody>) -> Result<Value, ErrorBody> {
    match result {
        FunctionResult::Success(answer) => Ok(serde_json::to_value(answer).unwrap()),
        FunctionResult::Failure(error) => Err(error),
        _ => panic!("no answer"),
    }
}

impl Setup {
    /// A call as it comes from the wire, of `run` or of the operator.
    async fn call(
        &self,
        function: &str,
        mut data: Value,
        run: Option<&Run>,
    ) -> Result<Value, ErrorBody> {
        if let Some(run) = run {
            data["_caller_worker_id"] = json!(run.caller);
        }
        let worker = &self.worker;
        match function {
            "get" => answer(worker.get_fn(serde_json::from_value(data).unwrap()).await),
            "set" => answer(worker.set_fn(serde_json::from_value(data).unwrap()).await),
            "ensure" => {
                let input = serde_json::from_value(data).unwrap();
                answer(worker.ensure_fn(input).await)
            }
            _ => {
                let input = serde_json::from_value(data).unwrap();
                answer(worker.migrate_fn(input).await)
            }
        }
    }

    async fn register(&self, id: &str, schema: Value, value: Value) {
        let entry = json!({"id": id, "name": id, "description": "", "schema": schema, "initial_value": value});
        self.call("ensure", entry, None).await.unwrap();
    }

    /// A sealed start as Compose makes it: the value, when there is one to inject, then the seal.
    async fn start_of(
        &self,
        (namespace, worker, id): (&str, &str, &str),
        value: Option<Value>,
        config_override: Option<Value>,
    ) -> Result<Run, ErrorBody> {
        if let Some(value) = value {
            let set = json!({"id": id, "value": value, "flush": false});
            self.call("set", set, None).await?;
        }
        let mut seal = testing::new_seal(namespace, worker, None);
        seal.config_name = Some(id.to_owned());
        seal.config_override = config_override;
        testing::rearm(&self.engine, &seal)?;
        let (guest, rx) = testing::connect(&self.engine, &seal).await;
        Ok(Run {
            seal,
            caller: guest.id.to_string(),
            _open: Box::new((guest, rx)),
        })
    }

    async fn start(&self, value: Value, config_override: Value) -> Run {
        self.start_of(("shop", "api", ID), Some(value), Some(config_override))
            .await
            .unwrap()
    }

    fn end(&self, run: &Run, reason: SealRevokeReason) {
        testing::revoke(&self.engine, &run.seal, reason);
    }

    async fn operator_set(&self, value: Value, flush: bool) {
        let set = json!({"id": ID, "value": value, "flush": flush});
        self.call("set", set, None).await.unwrap();
    }

    /// An edit of the file of the entry, as the watcher gives it.
    async fn edit(&self, value: Value) {
        let mut entry = self.worker.store.get(ID).await.unwrap();
        entry.value = value;
        let adapter = self.worker.store.adapter();
        adapter.register(entry.clone()).await.unwrap();
        self.worker
            .handle_external_change(ExternalChange::Updated { entry })
            .await;
    }

    async fn delete_file(&self) {
        let entry = self.worker.store.get(ID).await.unwrap();
        self.worker.store.adapter().delete(ID).await.unwrap();
        self.worker
            .handle_external_change(ExternalChange::Deleted { entry })
            .await;
    }

    async fn read(&self, id: &str, run: Option<&Run>, raw: bool) -> Result<Value, ErrorBody> {
        let get = json!({"id": id, "raw": raw});
        Ok(self.call("get", get, run).await?["value"].take())
    }

    /// The entry as the store holds it: the stored one, or the active one.
    async fn kept(&self, active: bool) -> Value {
        let store = &self.worker.store;
        let entry = if active {
            store.get_active(ID).await
        } else {
            store.get(ID).await
        };
        serde_json::to_value(entry.unwrap()).unwrap()
    }

    /// Each answer that gives `run` the value of its entry.
    async fn assert_reads(&self, run: &Run, expected: Value, step: &str) {
        for raw in [false, true] {
            let read = self.read(ID, Some(run), raw).await.unwrap();
            assert_eq!(read, expected, "{step}");
        }
        let ensure = json!({"id": ID, "name": ID, "description": "", "schema": schema()});
        let ensured = self.call("ensure", ensure, Some(run)).await.unwrap();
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
    let of_run = |port: u16| json!({"port": port, "token": "of-the-run"});
    setup.register(ID, schema(), stored(1)).await;
    let run = &setup.start(of_run(1), json!({"token": "of-the-run"})).await;
    setup.assert_reads(run, of_run(1), "the start").await;

    setup.edit(stored(2)).await;
    setup
        .assert_reads(run, of_run(2), "an edit of the file")
        .await;
    assert_eq!(setup.read(ID, None, true).await.unwrap(), stored(2));

    setup.operator_set(stored(3), true).await;
    setup
        .assert_reads(run, of_run(3), "a set of the operator")
        .await;
    setup.operator_set(stored(4), false).await;
    setup.assert_reads(run, of_run(4), "a set in memory").await;
    assert_eq!(setup.read(ID, None, true).await.unwrap(), stored(4));

    // The schema refuses the edit: the last value stays.
    let refused = json!({"port": "no number", "token": HIDDEN});
    setup.edit(refused).await;
    setup.assert_reads(run, of_run(4), "a refused edit").await;

    // The run writes: both values of the answer hold the override.
    setup.operator_set(stored(5), true).await;
    let write = json!({"id": ID, "value": {"port": 6}});
    let written = setup.call("set", write, Some(run)).await.unwrap();
    assert_eq!(
        written,
        json!({"old_value": of_run(5), "new_value": of_run(6)})
    );

    setup.delete_file().await;
    let gone = setup.read(ID, Some(run), true).await.unwrap_err();
    assert_eq!(gone.code, "NOT_FOUND");
    setup.register(ID, schema(), stored(7)).await;
    setup.assert_reads(run, of_run(7), "a new entry").await;

    setup.register("older", schema(), stored(8)).await;
    let migrate = json!({"from_id": "older", "to_id": ID});
    setup.call("migrate", migrate, None).await.unwrap();
    setup.assert_reads(run, of_run(8), "a migration").await;

    // Compose is gone: the guest is still connected, and the override still covers the entry.
    testing::suspend(&setup.engine, &run.seal);
    setup.edit(stored(9)).await;
    setup.assert_reads(run, of_run(9), "a lost control").await;
}

/// The same rules as at the start: `iii_compose_base::configuration::merge`.
#[tokio::test]
async fn the_override_wins_whatever_the_shape_of_the_stored_value() {
    let key = |key: &str| json!({"adapter": {"name": "redis", "config": {"key": key}}});
    let kv = json!({"adapter": {"name": "kv", "config": {"path": HIDDEN}}});
    for (config_override, stored, expected) in [
        (key("o"), json!({"adapter": HIDDEN}), key("o")),
        (key("o"), json!({"adapter": [HIDDEN]}), key("o")),
        (key("o"), key(HIDDEN), key("o")),
        (key("o"), kv, key("o")),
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
        let run = setup
            .start(config_override.clone(), config_override.clone())
            .await;
        setup.edit(stored.clone()).await;
        let read = setup.read(ID, Some(&run), true).await.unwrap();
        assert_eq!(read, expected, "{config_override} over {stored}");
    }
}

fn token_or_socket() -> Value {
    json!({"type": "object", "not": {"required": ["token", "socket"]}})
}

fn assert_mismatch(refused: Result<Value, ErrorBody>) {
    let error = refused.unwrap_err();
    assert_eq!(error.code, "SCHEMA_INVALID");
    let text = format!("{error:?}");
    for secret in [HIDDEN, "of-the-run"] {
        assert!(!text.contains(secret), "{text}");
    }
}

#[tokio::test]
async fn a_merge_that_the_schema_refuses_is_an_error_with_no_value() {
    let setup = setup().await;
    let start = json!({"token": "of-the-run"});
    let first = json!({"port": 1});
    setup.register(ID, token_or_socket(), first).await;
    let run = setup.start(start.clone(), start).await;
    setup.edit(json!({"socket": HIDDEN})).await;

    let ensure = json!({"id": ID, "name": ID, "description": "", "schema": token_or_socket()});
    for refused in [
        setup.read(ID, Some(&run), false).await,
        setup.read(ID, Some(&run), true).await,
        setup.call("ensure", ensure, Some(&run)).await,
    ] {
        assert_mismatch(refused);
    }
    let operator = setup.read(ID, None, false).await.unwrap();
    assert_eq!(operator, json!({"socket": HIDDEN}));
}

/// The check of the merged value comes before the write.
#[tokio::test]
async fn a_refused_merge_of_a_sealed_write_changes_nothing() {
    let setup = setup().await;
    let start = json!({"token": "of-the-run"});
    let own = |value: Value, function: &str| match function {
        "set" => json!({"id": ID, "value": value}),
        _ => {
            json!({"id": ID, "name": "changed", "description": "", "schema": token_or_socket(), "initial_value": value})
        }
    };
    setup.register(ID, json!({}), json!({})).await;
    let run = setup.start(start.clone(), start.clone()).await;
    setup.delete_file().await;

    // A seed of a new entry.
    let seed = own(json!({"socket": "x"}), "ensure");
    assert_mismatch(setup.call("ensure", seed, Some(&run)).await);
    let missing = setup.read(ID, None, true).await.unwrap_err();
    assert_eq!(missing.code, "NOT_FOUND", "the seed is stored");

    // A new schema for an entry that is there.
    setup.register(ID, json!({}), json!({"socket": "x"})).await;
    let before = setup.kept(false).await;
    let refresh = own(Value::Null, "ensure");
    assert_mismatch(setup.call("ensure", refresh, Some(&run)).await);
    assert_eq!(setup.kept(false).await, before);

    // A value.
    setup.register(ID, token_or_socket(), Value::Null).await;
    let before = setup.kept(false).await;
    for flush in [true, false] {
        let mut set = own(json!({"socket": "y"}), "set");
        set["flush"] = json!(flush);
        assert_mismatch(setup.call("set", set, Some(&run)).await);
        assert_eq!(setup.kept(false).await, before);
        assert_eq!(setup.kept(true).await, before);
    }
    let good = setup.call("set", own(json!({"port": 2}), "set"), Some(&run));
    let good = good.await.unwrap();
    assert_eq!(good["new_value"], json!({"port": 2, "token": "of-the-run"}));
}

#[tokio::test]
async fn an_override_dies_with_its_run() {
    for end in [
        SealRevokeReason::Stop,
        SealRevokeReason::Failed,
        SealRevokeReason::Reconfigure,
        SealRevokeReason::Lost,
    ] {
        let setup = setup().await;
        setup.register(ID, schema(), json!({"port": 1})).await;
        let old = json!({"token": "of-an-old-run"});
        let ended = setup.start(old.clone(), old).await;
        setup.end(&ended, end);
        setup.delete_file().await;

        // The operator took `config_override` away, and the package has no default.
        let run = setup.start_of(("shop", "api", ID), None, None).await;
        let run = run.unwrap();
        let seed = json!({"id": ID, "name": ID, "description": "", "schema": schema(), "initial_value": {"token": "new"}});
        let ensured = setup.call("ensure", seed, Some(&run)).await.unwrap();
        assert_eq!(ensured["entry"]["value"], json!({"token": "new"}));
        setup
            .assert_reads(&run, json!({"token": "new"}), "a new run")
            .await;
    }
}

/// The value of a start that the store refuses, or whose seal the engine refuses, is of no run.
#[tokio::test]
async fn a_refused_start_changes_no_override() {
    let setup = setup().await;
    let stored = |port: u16| json!({"port": port, "token": HIDDEN});
    let of_run = |port: u16| json!({"port": port, "token": "of-the-run"});
    let theirs = |port: u16| json!({"port": port, "token": "of-another-project"});
    setup.register(ID, schema(), stored(1)).await;
    let run = setup.start(of_run(1), json!({"token": "of-the-run"})).await;

    let other = ("other", "api", ID);
    let refused = setup
        .start_of(
            other,
            Some(theirs(2)),
            Some(json!({"token": "of-another-project"})),
        )
        .await;
    assert!(refused.is_err(), "two sealed runs on one entry");
    setup.assert_reads(&run, of_run(2), "a refused arm").await;
    setup.edit(stored(3)).await;
    setup
        .assert_reads(&run, of_run(3), "an edit after it")
        .await;

    // The store refuses the value of the next start: the start after it has no override.
    setup.end(&run, SealRevokeReason::Stop);
    let bad = json!({"port": "no number"});
    let failed = setup
        .start_of(("shop", "api", ID), Some(bad.clone()), Some(bad))
        .await;
    assert_eq!(failed.err().unwrap().code, "SCHEMA_INVALID");
    let next = setup
        .start_of(("shop", "api", ID), Some(stored(4)), None)
        .await;
    let next = next.unwrap();
    setup
        .assert_reads(&next, stored(4), "a start with no override")
        .await;
}

/// Two connections that read one entry at once: the last call of a run that ended, and the run
/// after it.
#[tokio::test]
async fn each_run_reads_its_own_override() {
    let setup = setup().await;
    setup.register(ID, schema(), json!({"token": HIDDEN})).await;
    let first = json!({"token": "first"});
    let ended = setup.start(first.clone(), first.clone()).await;
    setup.end(&ended, SealRevokeReason::Reconfigure);
    let second = json!({"token": "second"});
    let run = setup.start(second.clone(), second.clone()).await;
    let web = json!({"token": "web"});
    setup
        .register("shop-web", schema(), json!({"token": HIDDEN}))
        .await;
    let shop_web = ("shop", "web", "shop-web");
    let other = setup.start_of(shop_web, Some(web.clone()), Some(web.clone()));
    let other = other.await.unwrap();
    for id in [ID, "shop-web"] {
        let set = json!({"id": id, "value": {"token": HIDDEN}});
        setup.call("set", set, None).await.unwrap();
    }
    for (run, id, expected) in [
        (&ended, ID, first),
        (&run, ID, second),
        (&other, "shop-web", web),
    ] {
        assert_eq!(setup.read(id, Some(run), true).await.unwrap(), expected);
    }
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
    let setup = with_adapter(Arc::new(Remote));
    let change = |port: u16| ExternalChange::Updated {
        entry: remote_entry(ID, json!({"port": port, "token": HIDDEN})),
    };
    setup.worker.handle_external_change(change(1)).await;
    let of_run = |port: u16| json!({"port": port, "token": "of-the-run"});
    let run = setup.start(of_run(1), json!({"token": "of-the-run"})).await;
    setup.worker.handle_external_change(change(2)).await;
    for raw in [false, true] {
        let read = setup.read(ID, Some(&run), raw).await.unwrap();
        assert_eq!(read, of_run(2));
    }
    let write = json!({"id": ID, "value": {"port": 3}});
    let written = setup.call("set", write, Some(&run)).await.unwrap();
    assert_eq!(
        written,
        json!({"old_value": of_run(2), "new_value": of_run(3)})
    );
}
