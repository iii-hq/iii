// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! iii fx: the configuration entries that sealed runs write.
//!
//! Two containers of two namespaces can have one default configuration name: `a-b` + `c` and
//! `a` + `b-c` both give `a-b-c`. A sealed run writes its own entry, and the other worker must
//! never read what the guest wrote. So the first write of a sealed run (`ensure` or `set`)
//! claims its entry in [`SEALED_ENTRIES`], an entry that the store keeps across engine starts:
//!
//! ```text
//! sealed write of C by (N, W) ──► claim C for (N, W)
//!   C claimed for another (namespace, worker) ............ FORBIDDEN
//!   a connected worker other than (N, W) has default name C  FORBIDDEN
//!   the claim is not stored .............................. FORBIDDEN
//! any call of C by (N', W'), default name C, not (N, W) ... FORBIDDEN
//!   the claims are stored and cannot be read ............. ADAPTER_ERROR
//! ```
//!
//! A worker that names its entry with an explicit `config_name` is not seen: the operator
//! chose that name. The operator removes a claim with a `configuration::set` of
//! [`SEALED_ENTRIES`] without it.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::adapters::EnsureSupport;
use super::configuration::{ConfigurationWorker, store_error_to_failure};
use super::store::{StoreError, expand_value, validate_against_schema};
use super::structs::ConfigurationEntry;
use crate::fx::seal::SealBond;
use crate::protocol::{ErrorBody, FORBIDDEN};

/// The entry that holds the claims: `{ "<config name>": { "namespace", "worker" } }`.
pub const SEALED_ENTRIES: &str = "iii-fx-sealed-entries";

const MIGRATE: &str = "configuration::migrate";
/// How long a call of a claimed entry waits for its caller's worker name.
const NAME_WAIT: Duration = Duration::from_secs(3);

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct EntryOwner {
    pub namespace: String,
    pub worker: String,
}

pub(crate) type Claims = BTreeMap<String, EntryOwner>;

/// The claims in `value`; an item that does not parse is no claim.
pub(crate) fn claims_of(value: &Value) -> Claims {
    value
        .as_object()
        .into_iter()
        .flatten()
        .filter_map(|(name, owner)| {
            Some((name.clone(), serde_json::from_value(owner.clone()).ok()?))
        })
        .collect()
}

/// The refusal of a value under a `config_override`, which can hold a secret: no value, no key.
pub(crate) fn override_mismatch() -> ErrorBody {
    ErrorBody::new(
        "SCHEMA_INVALID",
        "the configuration entry with the config_override of this sealed worker over it does not \
         match the schema of the entry; correct the entry or the config_override",
    )
}

impl ConfigurationWorker {
    /// The claims, or the error of a stored entry that cannot be read: it may hold any claim.
    /// A remote store answers for its own files.
    async fn claims(&self) -> Result<Claims, ErrorBody> {
        let entry = match self.store.adapter().ensure_support() {
            EnsureSupport::Local => self
                .store
                .read_active(SEALED_ENTRIES)
                .await
                .map_err(store_error_to_failure)?,
            EnsureSupport::Delegated => self.store.get_active(SEALED_ENTRIES).await,
        };
        Ok(entry
            .map(|entry| claims_of(&entry.value))
            .unwrap_or_default())
    }

    /// The refusal of a configuration call of `ids` by `caller_worker_id` (the engine-injected
    /// `_caller_worker_id`), under the claims of sealed runs. A sealed run's `ensure` or `set`
    /// of its own entry claims it first. `None` for a call with no such caller.
    pub(crate) async fn sealed_entry_refusal(
        &self,
        caller_worker_id: Option<&str>,
        function_id: &str,
        ids: &[&str],
        writes: bool,
    ) -> Option<ErrorBody> {
        // A claimed entry moves nowhere: its values are the guest's. Nor do the claims.
        if function_id == MIGRATE && ids.first() == Some(&SEALED_ENTRIES) {
            return Some(ErrorBody::new(
                FORBIDDEN,
                format!(
                    "function '{function_id}' not allowed (the entry {SEALED_ENTRIES} holds \
                         the claims of sealed runs, and stays)"
                ),
            ));
        }
        if function_id == MIGRATE
            && let Some(from) = ids.first()
            && let Some(owner) = match self.claims().await {
                Ok(mut claims) => claims.remove(*from),
                Err(error) => return Some(error),
            }
        {
            return Some(ErrorBody::new(
                FORBIDDEN,
                format!(
                    "function '{function_id}' not allowed (the configuration entry {} holds \
                     values that the sealed run of {} in {} wrote; remove the claim from the \
                     entry {SEALED_ENTRIES} first)",
                    from, owner.worker, owner.namespace
                ),
            ));
        }
        let Some(caller) = self.engine.configuration_caller(caller_worker_id) else {
            // A write whose caller is gone may be a sealed run's: it claims the entry for the
            // run that the engine holds under that name, and two such runs refuse it.
            let gone = caller_worker_id.is_some_and(|id| uuid::Uuid::parse_str(id).is_ok());
            let [id] = ids else { return None };
            if !gone || !writes {
                return None;
            }
            return match self.engine.sealed_owners_of_entry(id).as_slice() {
                [] => None,
                [(namespace, worker)] => {
                    let owner = EntryOwner {
                        namespace: namespace.clone(),
                        worker: worker.clone(),
                    };
                    self.claim(function_id, id, owner).await
                }
                _ => Some(ErrorBody::new(
                    FORBIDDEN,
                    format!(
                        "function '{function_id}' not allowed (the calling connection is no \
                         longer connected, and sealed runs of two workers have the \
                         configuration name {id})"
                    ),
                )),
            };
        };
        if let Some(bond) = &caller.bond
            && writes
            && let [id] = ids
            && bond.config_name.as_deref() == Some(*id)
        {
            let owner = EntryOwner {
                namespace: bond.namespace.clone(),
                worker: bond.worker.clone(),
            };
            return self.claim(function_id, id, owner).await;
        }
        let claims = self.claims().await;
        if let Ok(claims) = &claims
            && !ids.iter().any(|id| claims.contains_key(*id))
        {
            return None;
        }
        // The worker name comes with `engine::workers::register`, which the engine may apply
        // after this call: wait for it. A connection that never names a worker (a client such
        // as `iii call`) is no Compose worker, and keeps the entry.
        let (namespace, worker) = match caller.worker {
            Some(worker) => (caller.namespace, worker),
            None => self.named_caller(caller_worker_id).await?,
        };
        let default_name = iii_sandbox_contract::default_config_name(&namespace, &worker);
        let id = ids.iter().find(|id| **id == default_name)?;
        let owner = match claims {
            Ok(mut claims) => claims.remove(*id)?,
            Err(error) => return Some(error),
        };
        if owner.namespace == namespace && owner.worker == worker {
            return None;
        }
        tracing::warn!(
            entry = %id,
            namespace = %namespace,
            worker = %worker,
            sealed_namespace = %owner.namespace,
            sealed_worker = %owner.worker,
            "configuration call refused: a sealed run of another namespace wrote this entry"
        );
        Some(ErrorBody::new(
            FORBIDDEN,
            format!(
                "function '{function_id}' not allowed (the configuration entry {id} holds values \
                 that the sealed run of {} in {} wrote, and {id} is also the default \
                 configuration name of {worker} in {}; give one of the containers a \
                 config_name, or remove the claim from the entry {SEALED_ENTRIES})",
                owner.worker, owner.namespace, namespace
            ),
        ))
    }

    /// Whether the caller gets the value of `configuration::get` in every answer, with the
    /// `config_override` of its start: a sealed run, or a connection that is gone and may have
    /// been one.
    pub(crate) fn reads_active_value_only(&self, caller_worker_id: Option<&str>) -> bool {
        caller_worker_id.is_some_and(|id| uuid::Uuid::parse_str(id).is_ok())
            && self
                .engine
                .configuration_caller(caller_worker_id)
                .is_none_or(|caller| caller.bond.is_some())
    }

    /// The bond of the sealed run of the caller. For a caller that is gone, the one of a run
    /// whose entry is `id`.
    pub(crate) fn bond_of_reader(&self, caller: Option<&str>, id: &str) -> Option<Arc<SealBond>> {
        match self.engine.configuration_caller(caller) {
            Some(caller) => caller.bond,
            None => self.engine.fx_seal.bond_of_entry(id),
        }
    }

    /// `value` of the entry `id` as the sealed run of `caller` gets it: with the
    /// `config_override` of the run merged over it, by the function that Compose uses at the start.
    pub(crate) fn with_override(
        &self,
        caller: Option<&str>,
        id: &str,
        value: Value,
    ) -> Result<Value, ErrorBody> {
        let bond = self.bond_of_reader(caller, id);
        let Some(config_override) = bond.and_then(|bond| bond.config_override.clone()) else {
            return Ok(value);
        };
        let yaml = |value: Value| serde_yaml::to_value(value).ok();
        yaml(value)
            .zip(yaml(config_override.0))
            .map(|(base, over)| iii_compose_base::configuration::merge(base, over))
            .and_then(|merged| serde_json::to_value(merged).ok())
            .ok_or_else(override_mismatch)
    }

    /// [`Self::with_override`], refused when the override changes `value` and `schema` refuses
    /// the result.
    pub(crate) fn checked_override(
        &self,
        caller: Option<&str>,
        id: &str,
        value: &Value,
        schema: &Value,
    ) -> Result<Value, ErrorBody> {
        let merged = self.with_override(caller, id, value.clone())?;
        if merged == *value || schema.is_null() {
            return Ok(merged);
        }
        // Only the references of the operator expand for the run, also in this check.
        let foreign = self.bond_of_reader(caller, id).is_none_or(|bond| {
            iii_sandbox_contract::first_unlisted_reference(&merged, &bond.config_references)
                .is_some()
        });
        let (applied, missing) = expand_value(&merged);
        if !foreign && missing.is_empty() && validate_against_schema(&applied, schema).is_err() {
            return Err(override_mismatch());
        }
        Ok(merged)
    }

    /// The active entry `id` as the sealed run of `caller` reads it.
    pub(crate) async fn sealed_entry(
        &self,
        caller: Option<&str>,
        id: &str,
    ) -> Result<Option<ConfigurationEntry>, ErrorBody> {
        let entry = self.store.read_active(id).await;
        let Some(mut entry) = entry.map_err(store_error_to_failure)? else {
            return Ok(None);
        };
        entry.value = self.checked_override(caller, id, &entry.value, &entry.schema)?;
        Ok(Some(entry))
    }

    /// The (namespace, worker) of a connection once it registered its name; `None` when it
    /// does not within [`NAME_WAIT`], or is gone.
    async fn named_caller(&self, caller_worker_id: Option<&str>) -> Option<(String, String)> {
        let deadline = tokio::time::Instant::now() + NAME_WAIT;
        loop {
            let caller = self.engine.configuration_caller(caller_worker_id)?;
            if let Some(worker) = caller.worker {
                return Some((caller.namespace, worker));
            }
            if tokio::time::Instant::now() >= deadline {
                return None;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// Registers [`SEALED_ENTRIES`] with its schema: the store keeps no schema across engine
    /// starts, and a saved set needs one.
    pub(crate) async fn ensure_claims_entry(&self) -> Result<(), StoreError> {
        self.store
            .ensure(
                SEALED_ENTRIES.to_owned(),
                "iii fx sealed entries".to_owned(),
                "The configuration entries that sealed runs write, with their namespace and \
                 worker."
                    .to_owned(),
                json!({ "type": "object" }),
                Some(json!({})),
                None,
            )
            .await
            .map(|_| ())
    }

    /// Claims `id` for `owner`, or refuses the write.
    async fn claim(&self, function_id: &str, id: &str, owner: EntryOwner) -> Option<ErrorBody> {
        let _claiming = self.claiming.lock().await;
        let mut claims = match self.claims().await {
            Ok(claims) => claims,
            Err(error) => return Some(error),
        };
        let refused = |reason: String| {
            Some(ErrorBody::new(
                FORBIDDEN,
                format!(
                    "function '{function_id}' not allowed (the fx seal of this sealed run writes \
                     its own configuration entry {id} only while {reason}; give the sealed \
                     container a config_name)"
                ),
            ))
        };
        match claims.get(id) {
            Some(held) if *held == owner => return None,
            Some(held) => {
                return refused(format!(
                    "no sealed run of another worker wrote it, and the sealed run of {} in {} \
                     did (or remove the claim from the entry {SEALED_ENTRIES})",
                    held.worker, held.namespace
                ));
            }
            None => {}
        }
        if let Some((namespace, worker)) =
            self.engine
                .default_name_holder(id, &owner.namespace, &owner.worker)
        {
            return refused(format!(
                "no other connected worker has it as its default configuration name, and \
                 {worker} in {namespace} has"
            ));
        }
        claims.insert(id.to_owned(), owner);
        let value = serde_json::to_value(&claims).unwrap_or_else(|_| json!({}));
        let stored = match self.ensure_claims_entry().await {
            Ok(_) => self.store.set(SEALED_ENTRIES, value).await.map(|_| ()),
            Err(error) => Err(error),
        };
        if let Err(error) = stored {
            tracing::error!(entry = %id, %error, "the claim of a sealed run's entry is not stored");
            return refused("the engine stores its claim, and the store refused it".to_owned());
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::engine::Engine;
    use crate::function::FunctionResult;
    use crate::fx::seal::testing;
    use crate::workers::configuration::adapters::{ExternalChange, fs::FsAdapter};
    use crate::workers::configuration::structs::{
        ConfigurationEnsureInput, ConfigurationEnsureResult, ConfigurationGetInput,
        ConfigurationSetInput, ConfigurationSetResult, EnsureAction,
    };

    const OWN: &str = "shop-api";

    fn schema() -> Value {
        json!({"type": "object", "properties": {"token": {"type": "string"}}})
    }

    async fn setup() -> (Engine, ConfigurationWorker, tempfile::TempDir) {
        crate::workers::observability::metrics::ensure_default_meter();
        let engine = Engine::new();
        testing::enable(&engine);
        let dir = tempfile::tempdir().expect("tempdir");
        let adapter = FsAdapter::new(Some(json!({ "directory": dir.path().to_str().unwrap() })))
            .await
            .expect("fs adapter");
        let worker = ConfigurationWorker::for_test(Arc::new(engine.clone()), Arc::new(adapter));
        (engine, worker, dir)
    }

    fn answered<T>(result: FunctionResult<T, ErrorBody>) -> T {
        match result {
            FunctionResult::Success(answer) => answer,
            FunctionResult::Failure(error) => panic!("refused: {error:?}"),
            _ => panic!("no answer"),
        }
    }

    async fn ensure(
        worker: &ConfigurationWorker,
        seed: Value,
        caller: Option<String>,
    ) -> ConfigurationEnsureResult {
        answered(
            worker
                .ensure_fn(ConfigurationEnsureInput {
                    id: OWN.into(),
                    name: "api".into(),
                    description: String::new(),
                    schema: schema(),
                    initial_value: Some(seed),
                    metadata: None,
                    caller_worker_id: caller,
                })
                .await,
        )
    }

    async fn set(
        worker: &ConfigurationWorker,
        value: Value,
        flush: bool,
        caller: Option<String>,
    ) -> ConfigurationSetResult {
        answered(
            worker
                .set_fn(ConfigurationSetInput {
                    id: OWN.into(),
                    value,
                    flush,
                    caller_worker_id: caller,
                })
                .await,
        )
    }

    async fn raw_get(worker: &ConfigurationWorker, caller: Option<String>) -> Value {
        answered(
            worker
                .get_fn(ConfigurationGetInput {
                    id: OWN.into(),
                    raw: true,
                    caller_worker_id: caller,
                })
                .await,
        )
        .value
    }

    /// `ensure` and `set` of a sealed run answer with the value that its `get` gives, not with the
    /// stored value under an injected override.
    #[tokio::test]
    async fn a_sealed_run_gets_the_value_of_get_in_each_answer() {
        let (engine, worker, _dir) = setup().await;
        let seal = testing::arm(&engine, "shop", "api", None);
        let (guest, _rx) = testing::connect(&engine, &seal).await;
        let caller = Some(guest.id.to_string());
        let stored = json!({"token": "stored-secret"});
        ensure(&worker, stored.clone(), None).await;
        set(&worker, json!({"token": "of-the-run"}), false, None).await;

        let answer = ensure(&worker, json!({"token": "seed"}), caller.clone()).await;
        assert_eq!(answer.action, EnsureAction::Preserved);
        assert_eq!(answer.entry.value, json!({"token": "of-the-run"}));
        assert_eq!(answer.entry.value, raw_get(&worker, caller.clone()).await);
        // A caller that is gone may have been sealed.
        let gone = ensure(&worker, json!({}), Some(uuid::Uuid::new_v4().to_string())).await;
        assert_eq!(gone.entry.value, json!({"token": "of-the-run"}));
        // Any other caller still gets the stored entry, which did not change.
        assert_eq!(ensure(&worker, json!({}), None).await.entry.value, stored);

        let written = set(&worker, json!({"token": "new"}), true, caller).await;
        assert_eq!(written.old_value, Some(json!({"token": "of-the-run"})));
    }

    /// A null base under an override: the seed goes to the base, and the answer is the override.
    #[tokio::test]
    async fn a_sealed_seed_under_an_override_answers_with_the_override() {
        let (engine, worker, _dir) = setup().await;
        let seal = testing::arm(&engine, "shop", "api", None);
        let (guest, _rx) = testing::connect(&engine, &seal).await;
        set(&worker, json!({"token": "of-the-run"}), false, None).await;
        let answer = ensure(
            &worker,
            json!({"token": "seed"}),
            Some(guest.id.to_string()),
        )
        .await;
        assert_eq!(answer.action, EnsureAction::Seeded);
        assert_eq!(answer.entry.value, json!({"token": "of-the-run"}));
    }

    /// A file edit that its schema refuses is in no `get`, so it is in no answer of `set`.
    #[tokio::test]
    async fn a_set_never_answers_with_a_refused_file_edit() {
        let (engine, worker, _dir) = setup().await;
        let seal = testing::arm(&engine, "shop", "api", None);
        let (guest, _rx) = testing::connect(&engine, &seal).await;
        let caller = Some(guest.id.to_string());
        let mut edited = ensure(&worker, json!({"token": "good"}), None).await.entry;
        // As the file watcher does: the adapter's cache takes the edit, then the worker checks it.
        edited.value = json!({"token": ["edit-secret"]});
        worker
            .store
            .adapter()
            .register(edited.clone())
            .await
            .unwrap();
        worker
            .handle_external_change(ExternalChange::Updated { entry: edited })
            .await;
        assert_eq!(
            raw_get(&worker, caller.clone()).await,
            json!({"token": "good"})
        );
        let written = set(&worker, json!({"token": "new"}), true, caller).await;
        assert_eq!(written.old_value, Some(json!({"token": "good"})));
    }

    /// The code of a refusal.
    fn refused<T>(result: FunctionResult<T, ErrorBody>) -> String {
        match result {
            FunctionResult::Failure(error) => error.code,
            _ => panic!("no refusal"),
        }
    }

    async fn on_files(engine: &Engine, dir: &std::path::Path) -> ConfigurationWorker {
        let config = json!({ "directory": dir.to_str().unwrap() });
        let adapter = FsAdapter::new(Some(config)).await.expect("fs adapter");
        ConfigurationWorker::for_test(Arc::new(engine.clone()), Arc::new(adapter))
    }

    /// A file that cannot be read is no missing entry: the run would start on its defaults.
    #[tokio::test]
    async fn a_sealed_run_gets_an_error_for_an_unreadable_entry() {
        const BROKEN: &str = "id: shop-api\nvalue: {token: [\n";
        let (engine, _, dir) = setup().await;
        let path = dir.path().join(format!("{OWN}.yaml"));
        std::fs::write(&path, BROKEN).unwrap();
        let worker = on_files(&engine, dir.path()).await;
        let seal = testing::arm(&engine, "shop", "api", None);
        let (guest, _rx) = testing::connect(&engine, &seal).await;
        let caller = Some(guest.id.to_string());

        for raw in [false, true] {
            let get = ConfigurationGetInput {
                id: OWN.into(),
                raw,
                caller_worker_id: caller.clone(),
            };
            assert_eq!(refused(worker.get_fn(get).await), "ADAPTER_ERROR");
        }
        let ensure = ConfigurationEnsureInput {
            id: OWN.into(),
            name: "api".into(),
            description: String::new(),
            schema: schema(),
            initial_value: Some(json!({"token": "seed"})),
            metadata: None,
            caller_worker_id: caller.clone(),
        };
        assert_eq!(refused(worker.ensure_fn(ensure).await), "ADAPTER_ERROR");
        let set = ConfigurationSetInput {
            id: OWN.into(),
            value: json!({"token": "new"}),
            flush: true,
            caller_worker_id: caller,
        };
        assert_eq!(refused(worker.set_fn(set).await), "ADAPTER_ERROR");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), BROKEN);
    }

    /// Claims that cannot be read may name the entry: a worker whose default name it is does not
    /// get it. A caller that no claim refuses keeps its access.
    #[tokio::test]
    async fn unreadable_claims_refuse_what_a_claim_could_refuse() {
        let (engine, worker, dir) = setup().await;
        let seal = testing::new_seal("a-b", "c", None);
        testing::rearm(&engine, &seal).expect("arm");
        let (guest, _rx) = testing::connect(&engine, &seal).await;
        let entry = |value: Value, caller: Option<String>| ConfigurationEnsureInput {
            id: "a-b-c".into(),
            name: "c".into(),
            description: String::new(),
            schema: schema(),
            initial_value: Some(value),
            metadata: None,
            caller_worker_id: caller,
        };
        let of_run = entry(json!({"token": "of-the-run"}), Some(guest.id.to_string()));
        answered(worker.ensure_fn(of_run).await);

        let plain = |namespace: &str, name: &str| {
            let (tx, _) = tokio::sync::mpsc::channel(8);
            let mut connection = crate::worker_connections::WorkerConnection::new(tx);
            connection.name = Some(name.into());
            connection.namespace = Some(namespace.into());
            engine.worker_registry.register_worker(connection.clone());
            Some(connection.id.to_string())
        };
        let get = |caller: &Option<String>| ConfigurationGetInput {
            id: "a-b-c".into(),
            raw: true,
            caller_worker_id: caller.clone(),
        };
        let (other, third) = (plain("a", "b-c"), plain("x", "y"));
        assert_eq!(refused(worker.get_fn(get(&other)).await), FORBIDDEN);

        // A slip in the file of the claims, then a new start of the engine.
        let claims = dir.path().join(format!("{SEALED_ENTRIES}.yaml"));
        std::fs::write(&claims, "value: {a-b-c: [\n").unwrap();
        let worker = on_files(&engine, dir.path()).await;
        assert_eq!(refused(worker.get_fn(get(&other)).await), "ADAPTER_ERROR");
        let write = entry(json!({"token": "x"}), other);
        assert_eq!(refused(worker.ensure_fn(write).await), "ADAPTER_ERROR");
        let migrate = worker
            .sealed_entry_refusal(None, MIGRATE, &["a-b-c", "copy"], true)
            .await;
        let migrate = migrate.expect("a refusal");
        assert_eq!(migrate.code, "ADAPTER_ERROR");
        // Without the file there is no claim, and each of them opens.
        assert!(migrate.message.contains("do not remove it"), "{migrate:?}");
        // The sealed run cannot claim its entry either: that writes the file of the claims.
        let of_run = entry(json!({"token": "y"}), Some(guest.id.to_string()));
        assert_eq!(refused(worker.ensure_fn(of_run).await), "ADAPTER_ERROR");
        assert_eq!(std::fs::read(&claims).unwrap(), b"value: {a-b-c: [\n");
        for caller in [None, third] {
            let read = answered(worker.get_fn(get(&caller)).await).value;
            assert_eq!(read, json!({"token": "of-the-run"}));
        }
    }

    #[test]
    fn a_claim_that_does_not_parse_is_no_claim() {
        let claims = claims_of(&json!({
            "a-b-c": { "namespace": "a-b", "worker": "c" },
            "bad": "text",
            "half": { "namespace": "a" },
        }));
        assert_eq!(
            claims,
            Claims::from([(
                "a-b-c".to_owned(),
                EntryOwner {
                    namespace: "a-b".into(),
                    worker: "c".into()
                }
            )])
        );
        assert!(claims_of(&json!([1])).is_empty());
    }
}
