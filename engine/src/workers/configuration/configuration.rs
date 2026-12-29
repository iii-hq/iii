// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

use std::{
    collections::HashMap,
    sync::{Arc, RwLock as SyncRwLock},
};

use function_macros::{function, service};
use once_cell::sync::Lazy;
use serde_json::Value;
use tokio::sync::Mutex as TokioMutex;

use crate::{
    engine::{Engine, EngineTrait, Handler, RegisterFunctionRequest},
    function::FunctionResult,
    observer::FunctionOptions,
    protocol::{DEFAULT_NAMESPACE, ErrorBody},
    workers::{
        configuration::{
            adapters::{ConfigurationAdapter, ExternalChange, RegisterKind},
            config::ConfigurationModuleConfig,
            store::{
                ConfigurationStore, ExternalApply, StoreError, expand_value,
                validate_against_schema,
            },
            structs::{
                ConfigurationEnsureInput, ConfigurationEnsureResult, ConfigurationEntry,
                ConfigurationEventData, ConfigurationEventType, ConfigurationGetInput,
                ConfigurationGetResult, ConfigurationListInput, ConfigurationListResult,
                ConfigurationMigrateInput, ConfigurationMigrateResult, ConfigurationRegisterInput,
                ConfigurationSchemaInput, ConfigurationSchemaView, ConfigurationSetInput,
                ConfigurationSetResult, MigrateAction,
            },
        },
        traits::{AdapterFactory, ConfigurableWorker, Worker},
    },
};

#[derive(Clone)]
pub struct ConfigurationWorker {
    pub(crate) store: Arc<ConfigurationStore>,
    pub(crate) engine: Arc<Engine>,
    /// Holds the watcher loop handle so destroy() can stop external-edit
    /// fan-out before the adapter is torn down.
    watch_task: Arc<TokioMutex<Option<tokio::task::JoinHandle<()>>>>,
    /// One claim of a sealed run's entry at a time (see `sealed_entries`).
    pub(crate) claiming: Arc<TokioMutex<()>>,
}

#[async_trait::async_trait]
impl Worker for ConfigurationWorker {
    fn name(&self) -> &'static str {
        "ConfigurationWorker"
    }

    async fn create(engine: Arc<Engine>, config: Option<Value>) -> anyhow::Result<Box<dyn Worker>> {
        Self::create_with_adapters(engine, config).await
    }

    fn register_functions(&self, engine: Arc<Engine>) {
        // Their input or output is a configuration value, secrets included,
        // which an observer would copy. Set before registering, so an observer
        // already waiting for one is refused too.
        for function_id in [
            "configuration::register",
            "configuration::ensure",
            "configuration::set",
            "configuration::get",
            "configuration::migrate",
        ] {
            engine.observers.set_options(
                DEFAULT_NAMESPACE,
                function_id,
                FunctionOptions {
                    observable: false,
                    ..FunctionOptions::default()
                },
            );
        }
        self.register_functions(engine);
    }

    fn hosted_sources(&self) -> Vec<&'static str> {
        vec![crate::observer::events::CONFIGURATION_ON_UPDATED]
    }

    async fn initialize(&self) -> anyhow::Result<()> {
        tracing::info!("Initializing ConfigurationWorker");

        // Pull existing entries off the adapter into the in-memory cache so
        // `list` / `get` work without an extra round-trip per call.
        if let Err(err) = self.store.prime_from_adapter().await {
            tracing::warn!(
                error = %err,
                "Failed to prime configuration cache from adapter; starting empty"
            );
        }

        crate::observer::events::register_configuration_event_source(&self.engine);

        // Start the adapter's external-change watcher (no-op for adapters
        // without an out-of-band edit path).
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<ExternalChange>();
        if let Err(err) = self.store.adapter().watch(tx).await {
            tracing::warn!(
                error = %err,
                "Adapter watch failed; external edits will not reach listeners or observers"
            );
        } else {
            let worker = self.clone();
            let handle = iii_compose_base::task::spawn(async move {
                while let Some(change) = rx.recv().await {
                    worker.handle_external_change(change).await;
                }
            });
            *self.watch_task.lock().await = Some(handle);
        }

        Ok(())
    }

    async fn destroy(&self) -> anyhow::Result<()> {
        tracing::info!("Destroying ConfigurationWorker");
        if let Some(handle) = self.watch_task.lock().await.take() {
            handle.abort();
        }
        self.store.adapter().destroy().await?;
        Ok(())
    }
}

#[async_trait::async_trait]
impl ConfigurableWorker for ConfigurationWorker {
    type Config = ConfigurationModuleConfig;
    type Adapter = dyn ConfigurationAdapter;
    type AdapterRegistration = super::registry::ConfigurationAdapterRegistration;
    const DEFAULT_ADAPTER_NAME: &'static str = super::adapters::fs::ADAPTER_NAME;

    async fn registry() -> &'static SyncRwLock<HashMap<String, AdapterFactory<Self::Adapter>>> {
        static REGISTRY: Lazy<
            SyncRwLock<HashMap<String, AdapterFactory<dyn ConfigurationAdapter>>>,
        > = Lazy::new(|| SyncRwLock::new(ConfigurationWorker::build_registry()));
        &REGISTRY
    }

    fn build(engine: Arc<Engine>, config: Self::Config, adapter: Arc<Self::Adapter>) -> Self {
        if config.ttl_seconds != 0 {
            tracing::warn!(
                ttl_seconds = config.ttl_seconds,
                "configuration: `ttl_seconds` is ignored; entries persist until they are deleted"
            );
        }
        Self {
            store: Arc::new(ConfigurationStore::new(adapter)),
            engine,
            watch_task: Arc::new(TokioMutex::new(None)),
            claiming: Arc::new(TokioMutex::new(())),
        }
    }

    fn adapter_name_from_config(config: &Self::Config) -> Option<String> {
        config.adapter.as_ref().map(|a| a.name.clone())
    }

    fn adapter_config_from_config(config: &Self::Config) -> Option<Value> {
        config.adapter.as_ref().and_then(|a| a.config.clone())
    }
}

impl ConfigurationWorker {
    /// Construct a worker with explicit pieces — used by tests so they don't
    /// have to round-trip through `create_with_adapters`. Exposed publicly
    /// (with `#[doc(hidden)]`) so integration tests in `engine/tests/` can
    /// drive the worker without booting the full engine.
    #[doc(hidden)]
    pub fn for_test(engine: Arc<Engine>, adapter: Arc<dyn ConfigurationAdapter>) -> Self {
        Self {
            store: Arc::new(ConfigurationStore::new(adapter)),
            engine,
            watch_task: Arc::new(TokioMutex::new(None)),
            claiming: Arc::new(TokioMutex::new(())),
        }
    }

    /// Broadcasts an event already produced by the worker (register/set) or
    /// surfaced by the adapter watcher (file edit): to the engine's in-process
    /// listeners, then to the observers of `configuration::on-updated` (the
    /// event is built only when one needs it).
    pub(crate) async fn fan_out(&self, event: ConfigurationEventData) {
        self.engine.configuration_listeners.notify(&event);
        self.engine.observers.emit(
            crate::protocol::DEFAULT_NAMESPACE,
            crate::observer::events::CONFIGURATION_ON_UPDATED,
            || event_value(&event),
        );
    }

    /// Reconcile a watcher-surfaced change into the cache and broadcast it.
    ///
    /// A hand-edit of a `<id>.yaml` file must not be able to clobber the running
    /// config with an invalid value. For create/update edits we validate the
    /// APPLIED (env-expanded + coerced) value against the cached schema (the
    /// adapter's watcher carries the real schema forward, disk never holds it);
    /// on failure we log a WARNING and drop the edit, leaving the previous good
    /// value in the store. We never write the file back here, so this path can't
    /// feed the watcher and create a save->reload->save loop.
    ///
    /// The change was captured by the watcher and queued, so a newer local
    /// mutation may have committed before it arrives.
    /// [`ConfigurationStore::apply_external`] reconciles it against the
    /// authoritative adapter and reports [`ExternalApply::Suppressed`] when the
    /// queued snapshot was superseded; we then skip the fan-out so no stale
    /// `configuration:*` event is emitted (the superseding local mutation
    /// already emitted its own).
    pub(crate) async fn handle_external_change(&self, change: ExternalChange) {
        let edited = match &change {
            ExternalChange::Registered(entry) | ExternalChange::Updated { entry, .. } => {
                Some(entry)
            }
            ExternalChange::Deleted { .. } => None,
        };
        if let Some(entry) = edited
            && !entry.schema.is_null()
        {
            let (applied, missing) = expand_value(&entry.value);
            if !missing.is_empty() {
                tracing::warn!(
                    id = %entry.id,
                    vars = %missing.join(", "),
                    "Configuration file edit references unset environment variable(s) with no default; keeping the previous value"
                );
                return;
            }
            if let Err(errs) = validate_against_schema(&applied, &entry.schema) {
                tracing::warn!(
                    id = %entry.id,
                    errors = %errs.join("; "),
                    "Configuration file edit is invalid against its schema; keeping the previous value"
                );
                return;
            }
        }

        // Reconcile against the authoritative adapter. A queued snapshot a newer
        // local mutation already superseded is dropped there; skip the fan-out
        // so we never emit a stale `configuration:*` event for it.
        if self.store.apply_external(&change).await == ExternalApply::Suppressed {
            return;
        }
        let event = match change {
            ExternalChange::Registered(entry) => {
                entry_to_event(&entry, ConfigurationEventType::Registered)
            }
            ExternalChange::Updated { entry } => {
                entry_to_event(&entry, ConfigurationEventType::Updated)
            }
            ExternalChange::Deleted { entry } => {
                entry_to_event(&entry, ConfigurationEventType::Deleted)
            }
        };
        // Make hot-reload observable: an operator who edits a file on disk
        // should see that the engine picked it up.
        match event.event_type {
            ConfigurationEventType::Registered => tracing::info!(
                id = %event.id,
                "Loaded new configuration '{}' from a file added on disk",
                event.id
            ),
            ConfigurationEventType::Updated => tracing::info!(
                id = %event.id,
                "Reloaded configuration '{}' from an external file edit",
                event.id
            ),
            ConfigurationEventType::Deleted => tracing::info!(
                id = %event.id,
                "Dropped configuration '{}' whose file was removed from disk",
                event.id
            ),
        }
        self.fan_out(event).await;
    }
}

/// The event as `configuration::on-updated` observers get it.
fn event_value(event: &ConfigurationEventData) -> Option<Value> {
    // Counted (tests) where it is built: unobserved, nothing should be.
    crate::observer::events::payload_built();
    serde_json::to_value(event).ok()
}

/// Build a `ConfigurationEventData` from an entry + event semantics. The value
/// stays out: it may hold secrets, and subscribers read it with `get`.
fn entry_to_event(
    entry: &ConfigurationEntry,
    event_type: ConfigurationEventType,
) -> ConfigurationEventData {
    ConfigurationEventData {
        message_type: "configuration".to_string(),
        event_type,
        id: entry.id.clone(),
        name: entry.name.clone(),
        description: entry.description.clone(),
        schema: entry.schema.clone(),
        metadata: entry.metadata.clone(),
    }
}

pub(super) fn store_error_to_failure(err: StoreError) -> ErrorBody {
    let code = match &err {
        StoreError::NotRegistered(_) => "NOT_REGISTERED",
        StoreError::InvalidId(_) => "INVALID_ID",
        StoreError::SchemaInvalid(_) => "SCHEMA_INVALID",
        StoreError::SchemaUnavailable(_) => "SCHEMA_UNAVAILABLE",
        StoreError::Adapter(_) => "ADAPTER_ERROR",
    };
    ErrorBody {
        message: err.to_string(),
        code: code.to_string(),
        stacktrace: None,
        details: None,
    }
}

#[service(name = "configuration")]
impl ConfigurationWorker {
    #[function(
        id = "configuration::migration-capabilities",
        description = "Read-only migration contract negotiation. Revision 1 guarantees source priority and source archival; it does not migrate or write configuration."
    )]
    pub async fn migration_capabilities_fn(
        &self,
        _input: Value,
    ) -> FunctionResult<Value, ErrorBody> {
        FunctionResult::Success(serde_json::json!({"source_priority_archive_revision": 1}))
    }

    #[function(
        id = "configuration::migrate",
        description = "Move an exact legacy configuration id at the authority, replacing the destination with the source and archiving the source as .yaml.bak. Active memory follows a successful move without being persisted. An absent persisted source leaves the destination unchanged and retires orphan source memory. The response contains the persisted entry. Stop consumers before migrating."
    )]
    pub async fn migrate_fn(
        &self,
        input: ConfigurationMigrateInput,
    ) -> FunctionResult<ConfigurationMigrateResult, ErrorBody> {
        if let Some(refused) = self
            .sealed_entry_refusal(
                input.caller_worker_id.as_deref(),
                "configuration::migrate",
                &[&input.from_id, &input.to_id],
                true,
            )
            .await
        {
            return FunctionResult::Failure(refused);
        }
        let outcome = match self
            .store
            .migrate_with_active(&input.from_id, &input.to_id)
            .await
        {
            Ok(outcome) => outcome,
            Err(err) => return FunctionResult::Failure(store_error_to_failure(err)),
        };
        if outcome.persisted.action == MigrateAction::Migrated
            && self.store.adapter().ensure_support()
                == crate::workers::configuration::adapters::EnsureSupport::Local
            && let Some(entry) = &outcome.active_entry
        {
            let mut previous = entry.clone();
            previous.id = input.from_id;
            self.fan_out(entry_to_event(&previous, ConfigurationEventType::Deleted))
                .await;
            self.fan_out(entry_to_event(entry, ConfigurationEventType::Registered))
                .await;
        }
        FunctionResult::Success(outcome.persisted)
    }

    #[function(
        id = "configuration::register",
        description = "Register a configuration id with a name, description, and JSON Schema. Idempotent — re-registering replaces metadata and (when initial_value is provided) the value. Validates initial_value against the schema."
    )]
    /// Apply explicit legacy registration semantics and notify subscribers after the store commits.
    pub async fn register_fn(
        &self,
        input: ConfigurationRegisterInput,
    ) -> FunctionResult<ConfigurationEntry, ErrorBody> {
        if let Some(refused) = self
            .sealed_entry_refusal(
                input.caller_worker_id.as_deref(),
                "configuration::register",
                &[&input.id],
                true,
            )
            .await
        {
            return FunctionResult::Failure(refused);
        }
        let outcome = match self
            .store
            .register(
                input.id,
                input.name,
                input.description,
                input.schema,
                input.initial_value,
                input.metadata,
            )
            .await
        {
            Ok(o) => o,
            Err(err) => return FunctionResult::Failure(store_error_to_failure(err)),
        };

        let event_type = match outcome.kind {
            RegisterKind::Created => ConfigurationEventType::Registered,
            RegisterKind::Replaced => ConfigurationEventType::Updated,
        };
        let event = entry_to_event(&outcome.entry, event_type);
        if !self.store.is_injected(&outcome.entry.id).await {
            self.fan_out(event).await;
        }

        FunctionResult::Success(outcome.entry)
    }

    #[function(
        id = "configuration::ensure",
        description = "Atomically ensure a configuration id exists with a schema, name, description, and metadata, seeding initial_value ONLY when no non-null value is stored yet. An existing non-null value (including false, 0, or empty string) is preserved verbatim and the candidate seed is ignored (and not validated). Unlike configuration::register, ensure never overwrites a stored value, so it is the race-free way for one or many workers to seed a default. Fires configuration:registered on first creation or configuration:updated when an existing entry is refreshed."
    )]
    /// Initialize conditionally at the authoritative store and emit only locally owned events.
    pub async fn ensure_fn(
        &self,
        input: ConfigurationEnsureInput,
    ) -> FunctionResult<ConfigurationEnsureResult, ErrorBody> {
        if let Some(refused) = self
            .sealed_entry_refusal(
                input.caller_worker_id.as_deref(),
                "configuration::ensure",
                &[&input.id],
                true,
            )
            .await
        {
            return FunctionResult::Failure(refused);
        }
        let caller = input.caller_worker_id.as_deref();
        let reads_active = self.reads_active_value_only(caller);
        if reads_active {
            // Before the write: a refusal changes nothing.
            let active = self.store.get_active(&input.id).await;
            let active = active.map(|entry| entry.value).filter(|v| !v.is_null());
            let value = active.as_ref().or(input.initial_value.as_ref());
            let value = value.unwrap_or(&Value::Null);
            if let Err(refused) = self.checked_override(caller, &input.id, value, &input.schema) {
                return FunctionResult::Failure(refused);
            }
        }
        let mut outcome = match self
            .store
            .ensure(
                input.id,
                input.name,
                input.description,
                input.schema,
                input.initial_value,
                input.metadata,
            )
            .await
        {
            Ok(o) => o,
            Err(err) => return FunctionResult::Failure(store_error_to_failure(err)),
        };

        // Only fan out locally when THIS store owns the event. For a delegated
        // (bridge) adapter register_kind is `None`: the authoritative remote
        // engine emits its own `configuration:*` event, relayed to local
        // subscribers via the bridge watcher, so firing here would duplicate it.
        if let Some(kind) = outcome.register_kind
            && !self.store.is_injected(&outcome.entry.id).await
        {
            let event_type = match kind {
                RegisterKind::Created => ConfigurationEventType::Registered,
                RegisterKind::Replaced => ConfigurationEventType::Updated,
            };
            let event = entry_to_event(&outcome.entry, event_type);
            self.fan_out(event).await;
        }

        if reads_active {
            let caller = input.caller_worker_id.as_deref();
            outcome.entry.value = match self.sealed_entry(caller, &outcome.entry.id).await {
                Ok(active) => active.map_or(Value::Null, |active| active.value),
                Err(refused) => return FunctionResult::Failure(refused),
            };
        }
        FunctionResult::Success(ConfigurationEnsureResult {
            action: outcome.action,
            entry: outcome.entry,
        })
    }

    #[function(
        id = "configuration::set",
        description = "Replace the active configuration and notify consumers. flush=true (default) validates and persists the complete value for a registered id. flush=false updates memory only and may precede registration; validation uses the schema when available. No automatic later flush."
    )]
    pub async fn set_fn(
        &self,
        input: ConfigurationSetInput,
    ) -> FunctionResult<ConfigurationSetResult, ErrorBody> {
        // Before the store expands the value to check it against the schema.
        if let Some(refused) = self.engine.sealed_write_refusal(
            input.caller_worker_id.as_deref(),
            &input.id,
            &input.value,
        ) {
            return FunctionResult::Failure(refused);
        }
        if let Some(refused) = self
            .sealed_entry_refusal(
                input.caller_worker_id.as_deref(),
                "configuration::set",
                &[&input.id],
                true,
            )
            .await
        {
            return FunctionResult::Failure(refused);
        }
        let caller = input.caller_worker_id.as_deref();
        let sealed = self.reads_active_value_only(caller);
        if sealed {
            // Before the write: a refusal changes nothing.
            let active = self.store.get_active(&input.id).await;
            let schema = active.map_or(Value::Null, |entry| entry.schema);
            let checked = self.checked_override(caller, &input.id, &input.value, &schema);
            if let Err(refused) = checked {
                return FunctionResult::Failure(refused);
            }
        }
        // A write of the claims waits for a claim in flight, and needs the entry's schema.
        let _claiming = if input.id == super::SEALED_ENTRIES {
            let claiming = self.claiming.clone().lock_owned().await;
            if let Err(err) = self.ensure_claims_entry().await {
                return FunctionResult::Failure(store_error_to_failure(err));
            }
            Some(claiming)
        } else {
            None
        };
        let result = if input.flush {
            self.store.set(&input.id, input.value).await
        } else {
            self.store.set_memory(&input.id, input.value).await
        };
        let mut outcome = match result {
            Ok(o) => o,
            Err(err) => return FunctionResult::Failure(store_error_to_failure(err)),
        };

        let event = entry_to_event(&outcome.entry, ConfigurationEventType::Updated);
        self.fan_out(event).await;

        if sealed {
            let covered = |value| self.with_override(caller, &input.id, value);
            let old_value = outcome.old_value.map(covered).transpose();
            match (old_value, covered(outcome.entry.value)) {
                (Ok(old_value), Ok(new_value)) => {
                    outcome.old_value = old_value;
                    outcome.entry.value = new_value;
                }
                (Err(refused), _) | (_, Err(refused)) => return FunctionResult::Failure(refused),
            }
        }
        FunctionResult::Success(ConfigurationSetResult {
            old_value: outcome.old_value,
            new_value: outcome.entry.value,
        })
    }

    #[function(
        id = "configuration::get",
        description = "Read the active configuration by id (execution injection when present, otherwise the persistent base). Expands ${VAR:default} placeholders against the live process env unless raw=true is passed."
    )]
    pub async fn get_fn(
        &self,
        input: ConfigurationGetInput,
    ) -> FunctionResult<ConfigurationGetResult, ErrorBody> {
        if let Some(refused) = self
            .sealed_entry_refusal(
                input.caller_worker_id.as_deref(),
                "configuration::get",
                &[&input.id],
                false,
            )
            .await
        {
            return FunctionResult::Failure(refused);
        }
        let caller = input.caller_worker_id.as_deref();
        let sealed = self.reads_active_value_only(caller);
        let active = if sealed {
            match self.sealed_entry(caller, &input.id).await {
                Ok(active) => active,
                Err(refused) => return FunctionResult::Failure(refused),
            }
        } else {
            match self.store.read_active(&input.id).await {
                Ok(active) => active,
                Err(err) => return FunctionResult::Failure(store_error_to_failure(err)),
            }
        };
        match active {
            Some(entry) => {
                if input.raw {
                    return FunctionResult::Success(ConfigurationGetResult {
                        id: entry.id,
                        value: entry.value,
                    });
                }
                if let Some(refused) = self
                    .engine
                    .sealed_reference_refusal(input.caller_worker_id.as_deref(), &entry.value)
                {
                    return FunctionResult::Failure(refused);
                }

                // Validate the APPLIED (env-expanded + type-coerced) value, not
                // the raw template. On failure we do NOT hand back a broken
                // value (it would deserialize-fail in the consumer and silently
                // fall back to defaults); instead we log an ERROR naming the id
                // and return a Failure so the consumer keeps its previous /
                // default config. Consumers only special-case NOT_FOUND, so any
                // other code resolves to "not loaded".
                let (applied, missing) = expand_value(&entry.value);
                if !missing.is_empty() {
                    tracing::error!(
                        id = %entry.id,
                        vars = %missing.join(", "),
                        "Configuration references environment variable(s) with no value and no default; it will not be loaded"
                    );
                    return FunctionResult::Failure(ErrorBody {
                        message: format!(
                            "configuration '{}' references unset environment variable(s) with no default: {}",
                            entry.id,
                            missing.join(", ")
                        ),
                        code: "EXPAND_FAILED".to_string(),
                        stacktrace: None,
                        details: None,
                    });
                }
                if !entry.schema.is_null()
                    && let Err(errs) = validate_against_schema(&applied, &entry.schema)
                {
                    // The schema error shows the value, and so the override in it.
                    if sealed
                        && self
                            .bond_of_reader(caller, &entry.id)
                            .is_some_and(|bond| bond.config_override.is_some())
                    {
                        return FunctionResult::Failure(super::sealed_entries::override_mismatch());
                    }
                    tracing::error!(
                        id = %entry.id,
                        errors = %errs.join("; "),
                        "Configuration is invalid after environment expansion; it will not be loaded"
                    );
                    return FunctionResult::Failure(ErrorBody {
                        message: format!("schema validation failed: {}", errs.join("; ")),
                        code: "SCHEMA_INVALID".to_string(),
                        stacktrace: None,
                        details: None,
                    });
                }
                FunctionResult::Success(ConfigurationGetResult {
                    id: entry.id,
                    value: applied,
                })
            }
            None => FunctionResult::Failure(ErrorBody {
                message: format!("configuration '{}' not found", input.id),
                code: "NOT_FOUND".to_string(),
                stacktrace: None,
                details: None,
            }),
        }
    }

    #[function(
        id = "configuration::list",
        description = "List every registered configuration with id, name, description, and schema. Sorted by id; never returns the stored value."
    )]
    pub async fn list_fn(
        &self,
        _input: ConfigurationListInput,
    ) -> FunctionResult<ConfigurationListResult, ErrorBody> {
        let configurations = self.store.list().await;
        FunctionResult::Success(ConfigurationListResult { configurations })
    }

    #[function(
        id = "configuration::schema",
        description = "Retrieve the schema, name, and description for a configuration id. Mirrors a single entry from configuration::list."
    )]
    pub async fn schema_fn(
        &self,
        input: ConfigurationSchemaInput,
    ) -> FunctionResult<ConfigurationSchemaView, ErrorBody> {
        match self.store.schema_view(&input.id).await {
            Ok(Some(view)) => FunctionResult::Success(view),
            Ok(None) => FunctionResult::Failure(ErrorBody {
                message: format!("configuration '{}' not found", input.id),
                code: "NOT_FOUND".to_string(),
                stacktrace: None,
                details: None,
            }),
            Err(err) => FunctionResult::Failure(store_error_to_failure(err)),
        }
    }
}

crate::register_worker!(
    "configuration",
    ConfigurationWorker,
    description = "Register, store, and watch typed configuration values for the engine.",
    mandatory
);

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workers::configuration::adapters::fs::FsAdapter;
    use serde_json::json;

    async fn setup() -> (Arc<Engine>, ConfigurationWorker, tempfile::TempDir) {
        crate::workers::observability::metrics::ensure_default_meter();
        let dir = tempfile::tempdir().expect("tempdir");
        let adapter = Arc::new(
            FsAdapter::new(Some(json!({ "directory": dir.path().to_str().unwrap() })))
                .await
                .expect("fs adapter"),
        ) as Arc<dyn ConfigurationAdapter>;
        let engine = Arc::new(Engine::new());
        let worker = ConfigurationWorker::for_test(engine.clone(), adapter);
        (engine, worker, dir)
    }

    fn schema_object_required_port() -> Value {
        json!({
            "type": "object",
            "required": ["port"],
            "properties": { "port": { "type": "integer" } },
        })
    }

    fn register_input(id: &str, initial: Option<Value>) -> ConfigurationRegisterInput {
        ConfigurationRegisterInput {
            caller_worker_id: None,
            id: id.into(),
            name: format!("{} display", id),
            description: "test".into(),
            schema: schema_object_required_port(),
            initial_value: initial,
            metadata: None,
        }
    }

    /// `configuration::on-updated` observers get each change, filtered on the
    /// configuration id.
    #[tokio::test]
    async fn configuration_on_updated_observers_get_each_change() {
        use crate::observer::events::{
            CONFIGURATION_ON_UPDATED, register_configuration_event_source, test_support,
        };
        let (engine, worker, _dir) = setup().await;
        register_configuration_event_source(&engine);
        let before = crate::observer::events::payloads_built();
        let _ = worker
            .register_fn(register_input("iii-early", Some(json!({ "port": 1 }))))
            .await;
        assert_eq!(
            crate::observer::events::payloads_built(),
            before,
            "unobserved: zero cost"
        );
        let mut sink = test_support::capture(&engine, "test::config-sink");
        let _socket = test_support::observe_input(
            &engine,
            "obs-config",
            CONFIGURATION_ON_UPDATED,
            "test::config-sink",
            Some(json!({ "input.id": { "$eq": "iii-stream" } })),
        )
        .await;

        let _ = worker
            .register_fn(register_input("iii-other", Some(json!({ "port": 1 }))))
            .await;
        let _ = worker
            .register_fn(register_input("iii-stream", Some(json!({ "port": 3112 }))))
            .await;
        let event = test_support::next(&mut sink).await;
        assert_eq!(event["type"], "configuration");
        assert_eq!(event["id"], "iii-stream", "the filter skipped iii-other");
        assert_eq!(event["event_type"], "configuration:registered");
        assert!(sink.try_recv().is_err());
    }

    /// The engine's in-process listeners hear the changes of the entry they
    /// listen to, whether anything observes `configuration::on-updated` or
    /// not.
    #[tokio::test]
    async fn in_process_listeners_hear_their_entry() {
        use crate::workers::configuration::structs::ConfigurationEventType;
        let (engine, worker, _dir) = setup().await;
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        engine.configuration_listeners.listen(
            "test::listener",
            "iii-stream",
            &[ConfigurationEventType::Updated],
            Arc::new(move |event| {
                let _ = tx.send(event.id.clone());
            }),
        );
        let _ = worker
            .register_fn(register_input("iii-stream", Some(json!({ "port": 1 }))))
            .await;
        let _ = worker
            .set_fn(ConfigurationSetInput {
                id: "iii-stream".into(),
                value: json!({ "port": 2 }),
                flush: true,
                caller_worker_id: None,
            })
            .await;
        assert_eq!(rx.recv().await.as_deref(), Some("iii-stream"));
        assert!(rx.try_recv().is_err(), "the registration is not an update");
    }

    /// An event says which configuration changed, never its value: whoever may
    /// observe events would otherwise read every secret a configuration holds.
    #[tokio::test]
    async fn configuration_events_carry_no_values() {
        use crate::observer::events::{
            CONFIGURATION_ON_UPDATED, register_configuration_event_source, test_support,
        };
        let (engine, worker, _dir) = setup().await;
        register_configuration_event_source(&engine);
        let mut sink = test_support::capture(&engine, "test::config-sink");
        let _socket = test_support::observe_input(
            &engine,
            "obs-values",
            CONFIGURATION_ON_UPDATED,
            "test::config-sink",
            None,
        )
        .await;

        let _ = worker
            .register_fn(register_input("iii-stream", Some(json!({ "port": 3112 }))))
            .await;
        let _ = worker
            .set_fn(ConfigurationSetInput {
                id: "iii-stream".into(),
                value: json!({ "port": 4242 }),
                flush: true,
                caller_worker_id: None,
            })
            .await;
        for event_type in ["configuration:registered", "configuration:updated"] {
            let event = test_support::next(&mut sink).await;
            assert_eq!(event["event_type"], event_type);
            assert!(event.get("old_value").is_none(), "{event}");
            assert!(event.get("new_value").is_none(), "{event}");
        }
    }

    /// Sends `request` from `observer` and returns the error code of its
    /// `observeresult`, `None` when it was accepted.
    async fn observe_error_code(
        engine: &Arc<Engine>,
        observer: &crate::worker_connections::WorkerConnection,
        socket: &mut tokio::sync::mpsc::Receiver<crate::engine::Outbound>,
        request: crate::observer::ObserveRequest,
    ) -> Option<String> {
        use crate::{engine::Outbound, protocol::Message};
        engine.observers.observe(engine, observer, request).await;
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if let Some(Outbound::Protocol(Message::ObserveResult { error, .. })) =
                    socket.recv().await
                {
                    break error.map(|e| e.code);
                }
            }
        })
        .await
        .expect("an observe result")
    }

    /// The functions that read or write a configuration's value refuse
    /// observers, which would otherwise copy that value, secrets included.
    #[tokio::test]
    async fn value_functions_refuse_observers() {
        use crate::{observer::events::test_support, protocol::observe_codes};
        let (engine, worker, _dir) = setup().await;
        <ConfigurationWorker as Worker>::register_functions(&worker, engine.clone());
        let _sink = test_support::capture(&engine, "test::config-sink");
        let (observer, mut socket) = test_support::worker(&engine);
        for function in [
            "configuration::register",
            "configuration::ensure",
            "configuration::set",
            "configuration::get",
            "configuration::migrate",
        ] {
            let request = test_support::request(function, function, "test::config-sink", None);
            assert_eq!(
                observe_error_code(&engine, &observer, &mut socket, request)
                    .await
                    .as_deref(),
                Some(observe_codes::NOT_OBSERVABLE),
                "{function}"
            );
        }
    }

    /// An observer that asked for a value function before it registered is
    /// refused once it does: the opt-out is in place before the function lands.
    #[tokio::test]
    async fn a_waiting_observer_is_refused_when_value_functions_register() {
        use crate::{
            observer::events::test_support,
            protocol::{ObserverState, observe_codes},
        };
        let (engine, worker, _dir) = setup().await;
        let _sink = test_support::capture(&engine, "test::config-sink");
        let (observer, _socket) = test_support::worker(&engine);
        let request =
            test_support::request("early", "configuration::set", "test::config-sink", None);
        engine.observers.observe(&engine, &observer, request).await;
        let early = engine.observers.get("early").expect("stored while waiting");
        assert_eq!(early.state(), ObserverState::Pending);

        <ConfigurationWorker as Worker>::register_functions(&worker, engine.clone());
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while early.state() == ObserverState::Pending {
                tokio::time::sleep(std::time::Duration::from_millis(2)).await;
            }
        })
        .await
        .expect("left pending");
        assert_eq!(early.state(), ObserverState::Error);
        assert_eq!(
            early.reason().map(|e| e.code).as_deref(),
            Some(observe_codes::NOT_OBSERVABLE)
        );
    }

    /// Listing ids and reading schemas carry no value: they stay observable.
    #[tokio::test]
    async fn listing_functions_stay_observable() {
        use crate::observer::events::test_support;
        let (engine, worker, _dir) = setup().await;
        <ConfigurationWorker as Worker>::register_functions(&worker, engine.clone());
        let _sink = test_support::capture(&engine, "test::config-sink");
        let (observer, _socket) = test_support::worker(&engine);
        for function in ["configuration::list", "configuration::schema"] {
            let request = test_support::request(function, function, "test::config-sink", None);
            test_support::observe_request(&engine, &observer, request).await;
        }
    }

    /// A filter on a value the event no longer carries is refused instead of
    /// silently matching nothing.
    #[tokio::test]
    async fn an_observer_filtering_on_a_value_is_refused() {
        use crate::{
            observer::events::{
                CONFIGURATION_ON_UPDATED, register_configuration_event_source, test_support,
            },
            protocol::observe_codes,
        };
        let (engine, _worker, _dir) = setup().await;
        register_configuration_event_source(&engine);
        let _sink = test_support::capture(&engine, "test::config-sink");
        let (observer, mut socket) = test_support::worker(&engine);
        let request = test_support::request(
            "by-value",
            CONFIGURATION_ON_UPDATED,
            "test::config-sink",
            Some(json!({ "input.new_value.port": { "$eq": 3112 } })),
        );
        assert_eq!(
            observe_error_code(&engine, &observer, &mut socket, request)
                .await
                .as_deref(),
            Some(observe_codes::INVALID_FILTER_PATH)
        );
    }

    #[tokio::test]
    async fn register_creates_entry_and_returns_it() {
        let (_engine, worker, _dir) = setup().await;
        let result = worker
            .register_fn(register_input("iii-stream", Some(json!({ "port": 3112 }))))
            .await;
        match result {
            FunctionResult::Success(entry) => {
                assert_eq!(entry.id, "iii-stream");
                assert_eq!(entry.value, json!({ "port": 3112 }));
            }
            _ => panic!("expected register success"),
        }
    }

    #[tokio::test]
    async fn register_without_initial_value_seeds_null() {
        let (_engine, worker, _dir) = setup().await;
        let result = worker.register_fn(register_input("iii-stream", None)).await;
        match result {
            FunctionResult::Success(entry) => assert!(entry.value.is_null()),
            _ => panic!("expected register success without initial_value"),
        }
    }

    #[tokio::test]
    async fn register_rejects_initial_value_violating_schema() {
        let (_engine, worker, _dir) = setup().await;
        let result = worker
            .register_fn(register_input(
                "iii-stream",
                Some(json!({ "port": "not-an-integer" })),
            ))
            .await;
        match result {
            FunctionResult::Failure(err) => assert_eq!(err.code, "SCHEMA_INVALID"),
            _ => panic!("expected schema validation failure"),
        }
    }

    #[tokio::test]
    async fn memory_only_set_precedes_registration_and_default_set_flushes() {
        let (_engine, worker, dir) = setup().await;
        let input: ConfigurationSetInput = serde_json::from_value(json!({
            "id": "iii-stream", "value": {"port": 4242}, "flush": false
        }))
        .unwrap();
        match worker.set_fn(input).await {
            FunctionResult::Success(result) => {
                assert_eq!(result.old_value, None);
                assert_eq!(result.new_value, json!({"port": 4242}));
            }
            _ => panic!("memory-only set must work before registration"),
        }
        assert!(!dir.path().join("iii-stream.yaml").exists());
        worker
            .ensure_fn(ConfigurationEnsureInput {
                caller_worker_id: None,
                id: "iii-stream".into(),
                name: "Stream".into(),
                description: "test".into(),
                schema: schema_object_required_port(),
                initial_value: Some(json!({"port": 3112})),
                metadata: None,
            })
            .await;
        match worker
            .get_fn(ConfigurationGetInput {
                id: "iii-stream".into(),
                raw: false,
                caller_worker_id: None,
            })
            .await
        {
            FunctionResult::Success(result) => assert_eq!(result.value, json!({"port": 4242})),
            _ => panic!("ensure must retain active value"),
        }
        let input: ConfigurationSetInput = serde_json::from_value(json!({
            "id": "iii-stream", "value": {"port": 4242}
        }))
        .unwrap();
        assert!(input.flush, "existing callers must persist by default");
        assert!(matches!(
            worker.set_fn(input).await,
            FunctionResult::Success(_)
        ));
        let disk: Value =
            serde_yaml::from_slice(&std::fs::read(dir.path().join("iii-stream.yaml")).unwrap())
                .unwrap();
        assert_eq!(disk["value"], json!({"port": 4242}));
    }

    #[tokio::test]
    async fn set_validates_against_registered_schema() {
        let (_engine, worker, _dir) = setup().await;
        worker
            .register_fn(register_input("iii-stream", Some(json!({ "port": 3112 }))))
            .await;

        let bad = worker
            .set_fn(ConfigurationSetInput {
                flush: true,
                id: "iii-stream".into(),
                value: json!({ "port": "wrong" }),
                caller_worker_id: None,
            })
            .await;
        match bad {
            FunctionResult::Failure(err) => assert_eq!(err.code, "SCHEMA_INVALID"),
            _ => panic!("expected schema validation failure on set"),
        }

        let good = worker
            .set_fn(ConfigurationSetInput {
                flush: true,
                id: "iii-stream".into(),
                value: json!({ "port": 4242 }),
                caller_worker_id: None,
            })
            .await;
        match good {
            FunctionResult::Success(s) => {
                assert_eq!(s.old_value, Some(json!({ "port": 3112 })));
                assert_eq!(s.new_value, json!({ "port": 4242 }));
            }
            _ => panic!("expected set success"),
        }
    }

    #[tokio::test]
    async fn set_on_unregistered_id_returns_not_registered() {
        let (_engine, worker, _dir) = setup().await;
        let result = worker
            .set_fn(ConfigurationSetInput {
                flush: true,
                id: "missing".into(),
                value: json!({}),
                caller_worker_id: None,
            })
            .await;
        match result {
            FunctionResult::Failure(err) => assert_eq!(err.code, "NOT_REGISTERED"),
            _ => panic!("expected NOT_REGISTERED"),
        }
    }

    #[tokio::test]
    async fn set_without_available_schema_returns_schema_unavailable() {
        let (_engine, worker, _dir) = setup().await;
        // Register with a null schema (the shape a disk-loaded entry has before
        // its worker re-registers); no initial_value is validated.
        worker
            .register_fn(ConfigurationRegisterInput {
                caller_worker_id: None,
                id: "iii-stream".into(),
                name: "iii-stream display".into(),
                description: "test".into(),
                schema: Value::Null,
                initial_value: None,
                metadata: None,
            })
            .await;
        let result = worker
            .set_fn(ConfigurationSetInput {
                flush: true,
                id: "iii-stream".into(),
                value: json!({ "port": 4242 }),
                caller_worker_id: None,
            })
            .await;
        match result {
            FunctionResult::Failure(err) => assert_eq!(err.code, "SCHEMA_UNAVAILABLE"),
            _ => panic!("expected SCHEMA_UNAVAILABLE"),
        }
    }

    #[tokio::test]
    async fn get_expands_env_var_placeholders_by_default() {
        let (_engine, worker, _dir) = setup().await;
        unsafe {
            std::env::set_var("CFG_GET_HOST", "db.local");
        }

        // Schema accepts strings under host so the placeholder set passes validation.
        let mut input = register_input("svc", None);
        input.schema = json!({
            "type": "object",
            "properties": { "host": { "type": "string" } },
        });
        input.initial_value = Some(json!({ "host": "${CFG_GET_HOST:fallback}" }));
        worker.register_fn(input).await;

        let expanded = worker
            .get_fn(ConfigurationGetInput {
                id: "svc".into(),
                raw: false,
                caller_worker_id: None,
            })
            .await;
        match expanded {
            FunctionResult::Success(out) => assert_eq!(out.value["host"], "db.local"),
            _ => panic!("expected get success"),
        }

        let raw = worker
            .get_fn(ConfigurationGetInput {
                id: "svc".into(),
                raw: true,
                caller_worker_id: None,
            })
            .await;
        match raw {
            FunctionResult::Success(out) => {
                assert_eq!(out.value["host"], "${CFG_GET_HOST:fallback}")
            }
            _ => panic!("expected raw get success"),
        }
    }

    // #1916: a templated integer field must register (validation runs on the
    // APPLIED value) and `get` must coerce it to a real integer.
    #[tokio::test]
    /// Validate the expanded integer while retaining the raw environment template in storage.
    async fn register_and_get_coerces_templated_integer_port() {
        let (_engine, worker, _dir) = setup().await;
        unsafe {
            std::env::remove_var("CFG_GET_TPORT");
        }
        let result = worker
            .register_fn(register_input(
                "iii-stream",
                Some(json!({ "port": "${CFG_GET_TPORT:3111}" })),
            ))
            .await;
        assert!(
            matches!(result, FunctionResult::Success(_)),
            "a templated integer port must pass register (validated against the coerced value)"
        );

        let got = worker
            .get_fn(ConfigurationGetInput {
                id: "iii-stream".into(),
                raw: false,
                caller_worker_id: None,
            })
            .await;
        match got {
            FunctionResult::Success(out) => {
                assert_eq!(out.value["port"], json!(3111));
                assert!(out.value["port"].is_i64(), "must be coerced to an integer");
            }
            _ => panic!("expected get success with a coerced integer"),
        }

        // The raw template is preserved on disk / for re-evaluation.
        let raw = worker
            .get_fn(ConfigurationGetInput {
                id: "iii-stream".into(),
                raw: true,
                caller_worker_id: None,
            })
            .await;
        match raw {
            FunctionResult::Success(out) => {
                assert_eq!(out.value["port"], json!("${CFG_GET_TPORT:3111}"))
            }
            _ => panic!("expected raw get success"),
        }
    }

    // #1916: when the applied value violates the schema, `get` must log + fail
    // with SCHEMA_INVALID ("won't be loaded"), not hand back a broken value.
    // Disk-loaded entries skip register validation, then the worker re-registers
    // the schema — replicated here by injecting the entry directly.
    #[tokio::test]
    /// Revalidate externally applied values against the schema instead of returning invalid data.
    async fn get_fails_schema_invalid_when_applied_value_violates_schema() {
        let (_engine, worker, _dir) = setup().await;
        unsafe {
            std::env::remove_var("CFG_GET_BADPORT");
        }
        let entry = ConfigurationEntry {
            id: "iii-stream".into(),
            name: "iii-stream".into(),
            description: String::new(),
            schema: schema_object_required_port(),
            value: json!({ "port": "${CFG_GET_BADPORT:notaport}" }),
            metadata: None,
        };
        // The watcher updates the adapter's authoritative state before surfacing
        // the change; mirror that so `apply_external` reconciles against it.
        worker
            .store
            .adapter()
            .register(entry.clone())
            .await
            .unwrap();
        worker
            .store
            .apply_external(&ExternalChange::Registered(entry))
            .await;

        let got = worker
            .get_fn(ConfigurationGetInput {
                id: "iii-stream".into(),
                raw: false,
                caller_worker_id: None,
            })
            .await;
        match got {
            FunctionResult::Failure(err) => assert_eq!(err.code, "SCHEMA_INVALID"),
            _ => panic!("expected SCHEMA_INVALID failure"),
        }
    }

    // #1916: a `${VAR}` with no env value and no default can't be evaluated at
    // read time — `get` must fail with EXPAND_FAILED (and not panic).
    #[tokio::test]
    /// A raw external template remains stored, but an applied read requires its environment value.
    async fn get_fails_expand_failed_when_required_var_missing() {
        let (_engine, worker, _dir) = setup().await;
        unsafe {
            std::env::remove_var("CFG_GET_REQUIRED");
        }
        let entry = ConfigurationEntry {
            id: "iii-stream".into(),
            name: "iii-stream".into(),
            description: String::new(),
            schema: schema_object_required_port(),
            value: json!({ "port": "${CFG_GET_REQUIRED}" }),
            metadata: None,
        };
        // The watcher updates the adapter's authoritative state before surfacing
        // the change; mirror that so `apply_external` reconciles against it.
        worker
            .store
            .adapter()
            .register(entry.clone())
            .await
            .unwrap();
        worker
            .store
            .apply_external(&ExternalChange::Registered(entry))
            .await;

        let got = worker
            .get_fn(ConfigurationGetInput {
                id: "iii-stream".into(),
                raw: false,
                caller_worker_id: None,
            })
            .await;
        match got {
            FunctionResult::Failure(err) => assert_eq!(err.code, "EXPAND_FAILED"),
            _ => panic!("expected EXPAND_FAILED failure"),
        }
    }

    // --- hot-reload: external file-edit validation ---

    /// Build a queued watcher update with matching schema and value for reconciliation tests.
    fn updated_change(value: Value) -> ExternalChange {
        ExternalChange::Updated {
            entry: ConfigurationEntry {
                id: "iii-stream".into(),
                name: "iii-stream".into(),
                description: String::new(),
                schema: schema_object_required_port(),
                value,
                metadata: None,
            },
        }
    }

    #[tokio::test]
    /// Mirror the watcher's adapter-first update and reconcile the live cache to that value.
    async fn external_change_applies_valid_edit() {
        let (_engine, worker, _dir) = setup().await;
        worker
            .register_fn(register_input("iii-stream", Some(json!({ "port": 1 }))))
            .await;

        // Mirror the watcher: the adapter's authoritative state already holds
        // the new value before the change is surfaced.
        worker
            .store
            .adapter()
            .set("iii-stream", json!({ "port": 2 }))
            .await
            .unwrap();
        worker
            .handle_external_change(updated_change(json!({ "port": 2 })))
            .await;

        let entry = worker.store.get("iii-stream").await.expect("entry");
        assert_eq!(
            entry.value,
            json!({ "port": 2 }),
            "a valid file edit must hot-reload into the store"
        );
    }

    #[tokio::test]
    async fn external_change_rejects_invalid_edit_and_keeps_previous() {
        let (_engine, worker, _dir) = setup().await;
        worker
            .register_fn(register_input("iii-stream", Some(json!({ "port": 1 }))))
            .await;

        worker
            .handle_external_change(updated_change(json!({ "port": "not-an-integer" })))
            .await;

        let entry = worker.store.get("iii-stream").await.expect("entry");
        assert_eq!(
            entry.value,
            json!({ "port": 1 }),
            "an invalid file edit must be dropped (warned), keeping the previous value"
        );
    }

    #[tokio::test]
    /// A live external edit with missing required environment values cannot replace the applied cache.
    async fn external_change_rejects_unresolved_env_var() {
        let (_engine, worker, _dir) = setup().await;
        unsafe {
            std::env::remove_var("CFG_EXT_MISSING");
        }
        worker
            .register_fn(register_input("iii-stream", Some(json!({ "port": 1 }))))
            .await;

        worker
            .handle_external_change(updated_change(json!({ "port": "${CFG_EXT_MISSING}" })))
            .await;

        let entry = worker.store.get("iii-stream").await.expect("entry");
        assert_eq!(
            entry.value,
            json!({ "port": 1 }),
            "an edit referencing an unresolved env var must be dropped"
        );
    }

    #[tokio::test]
    /// External entries can enter the cache before their owning worker refreshes the schema.
    async fn external_change_applies_when_schema_unknown() {
        let (_engine, worker, _dir) = setup().await;
        // A brand-new file the owning worker hasn't claimed yet: schema is null,
        // so it can't be validated here — apply it and let `get` validate later
        // once the owner registers a real schema.
        let fresh = ConfigurationEntry {
            id: "fresh".into(),
            name: "fresh".into(),
            description: String::new(),
            schema: Value::Null,
            value: json!({ "port": "anything" }),
            metadata: None,
        };
        // The watcher creates the adapter entry before surfacing the change, so
        // `apply_external` reconciles against an adapter that already holds it.
        worker
            .store
            .adapter()
            .register(fresh.clone())
            .await
            .unwrap();
        worker
            .handle_external_change(ExternalChange::Registered(fresh))
            .await;

        let entry = worker.store.get("fresh").await.expect("entry applied");
        assert_eq!(entry.value, json!({ "port": "anything" }));
    }

    // End-to-end hot-reload: register → initialize (starts the watcher) → edit
    // the file on disk → the store reflects the new value. Covers the full
    // `initialize → watcher → handle_external_change` wiring the per-handler
    // tests above don't exercise (the gap behind the "edit did nothing" report).
    #[tokio::test]
    async fn external_file_edit_hot_reloads_through_the_watcher() {
        let (_engine, worker, dir) = setup().await;
        worker
            .register_fn(register_input("iii-stream", Some(json!({ "port": 1 }))))
            .await;
        // initialize() primes the cache, registers configuration::on-updated,
        // and starts the directory watcher — exactly as a real boot does.
        worker
            .initialize()
            .await
            .expect("initialize starts the watcher");

        // Edit the file the way an operator would, in the value-only on-disk
        // format `write_entry` produces (no schema key).
        let path = dir.path().join("iii-stream.yaml");
        tokio::fs::write(
            &path,
            "id: iii-stream\nname: iii-stream display\ndescription: test\nvalue:\n  port: 3114\n",
        )
        .await
        .expect("write the external edit");

        // The watcher debounces ~500ms; poll the store until it reflects the edit.
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            if let Some(entry) = worker.store.get("iii-stream").await
                && entry.value == json!({ "port": 3114 })
            {
                break;
            }
            if tokio::time::Instant::now() > deadline {
                panic!("hot-reload did not apply the external file edit within 5s");
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }

        worker.destroy().await.expect("destroy stops the watcher");
    }

    #[tokio::test]
    async fn get_unknown_id_returns_not_found() {
        let (_engine, worker, _dir) = setup().await;
        let result = worker
            .get_fn(ConfigurationGetInput {
                id: "missing".into(),
                raw: false,
                caller_worker_id: None,
            })
            .await;
        match result {
            FunctionResult::Failure(err) => assert_eq!(err.code, "NOT_FOUND"),
            _ => panic!("expected NOT_FOUND"),
        }
    }

    #[tokio::test]
    async fn list_returns_registered_entries_sorted_without_value() {
        let (_engine, worker, _dir) = setup().await;
        worker
            .register_fn(register_input("zebra", Some(json!({ "port": 1 }))))
            .await;
        worker
            .register_fn(register_input("alpha", Some(json!({ "port": 2 }))))
            .await;

        let result = worker.list_fn(ConfigurationListInput {}).await;
        match result {
            FunctionResult::Success(out) => {
                let ids: Vec<String> = out.configurations.iter().map(|c| c.id.clone()).collect();
                assert_eq!(ids, vec!["alpha".to_string(), "zebra".to_string()]);
                let serialised = serde_json::to_value(&out.configurations[0]).unwrap();
                assert!(
                    serialised.get("value").is_none(),
                    "list must not leak the stored value"
                );
            }
            _ => panic!("expected list success"),
        }
    }

    #[tokio::test]
    async fn schema_returns_registered_schema() {
        let (_engine, worker, _dir) = setup().await;
        worker
            .register_fn(register_input("iii-stream", Some(json!({ "port": 3112 }))))
            .await;

        let result = worker
            .schema_fn(ConfigurationSchemaInput {
                id: "iii-stream".into(),
            })
            .await;
        match result {
            FunctionResult::Success(view) => {
                assert_eq!(view.id, "iii-stream");
                assert_eq!(view.schema, schema_object_required_port());
            }
            _ => panic!("expected schema success"),
        }

        let missing = worker
            .schema_fn(ConfigurationSchemaInput {
                id: "missing".into(),
            })
            .await;
        match missing {
            FunctionResult::Failure(err) => assert_eq!(err.code, "NOT_FOUND"),
            _ => panic!("expected NOT_FOUND"),
        }
    }

    #[tokio::test]
    /// Metadata-only legacy registration preserves the current value while refreshing form metadata.
    async fn re_register_replaces_metadata_keeps_value_when_initial_omitted() {
        let (_engine, worker, _dir) = setup().await;
        worker
            .register_fn(register_input("iii-stream", Some(json!({ "port": 3112 }))))
            .await;

        let mut update = register_input("iii-stream", None);
        update.description = "updated".into();
        worker.register_fn(update).await;

        let entry = worker.store.get("iii-stream").await.expect("entry");
        assert_eq!(entry.description, "updated");
        assert_eq!(entry.value, json!({ "port": 3112 }));
    }

    use crate::workers::configuration::structs::EnsureAction;

    #[tokio::test]
    /// The public handler returns a seeded outcome for first initialization.
    async fn ensure_fn_seeds_when_absent_and_reports_seeded() {
        let (_engine, worker, _dir) = setup().await;
        let result = worker
            .ensure_fn(ConfigurationEnsureInput {
                caller_worker_id: None,
                id: "iii-stream".into(),
                name: "Stream".into(),
                description: "test".into(),
                schema: schema_object_required_port(),
                initial_value: Some(json!({ "port": 3112 })),
                metadata: None,
            })
            .await;
        match result {
            FunctionResult::Success(out) => {
                assert_eq!(out.action, EnsureAction::Seeded);
                assert_eq!(out.entry.value, json!({ "port": 3112 }));
            }
            _ => panic!("expected ensure success"),
        }
    }

    #[tokio::test]
    /// Refreshing entry metadata cannot replace an existing non-null operator value.
    async fn ensure_fn_preserves_existing_value_but_refreshes_metadata() {
        let (_engine, worker, _dir) = setup().await;
        worker
            .register_fn(register_input("iii-stream", Some(json!({ "port": 3112 }))))
            .await;

        let result = worker
            .ensure_fn(ConfigurationEnsureInput {
                caller_worker_id: None,
                id: "iii-stream".into(),
                name: "Stream".into(),
                description: "changed".into(),
                schema: schema_object_required_port(),
                initial_value: Some(json!({ "port": 9999 })),
                metadata: None,
            })
            .await;
        match result {
            FunctionResult::Success(out) => {
                assert_eq!(out.action, EnsureAction::Preserved);
                assert_eq!(out.entry.value, json!({ "port": 3112 }));
                assert_eq!(out.entry.description, "changed");
            }
            _ => panic!("expected ensure success"),
        }
        let entry = worker.store.get("iii-stream").await.expect("entry");
        assert_eq!(entry.value, json!({ "port": 3112 }));
    }

    #[tokio::test]
    /// Surface schema rejection when a first-boot candidate would persist an invalid applied value.
    async fn ensure_fn_rejects_invalid_applied_seed() {
        let (_engine, worker, _dir) = setup().await;
        let result = worker
            .ensure_fn(ConfigurationEnsureInput {
                caller_worker_id: None,
                id: "iii-stream".into(),
                name: "Stream".into(),
                description: "test".into(),
                schema: schema_object_required_port(),
                initial_value: Some(json!({ "port": "nope" })),
                metadata: None,
            })
            .await;
        match result {
            FunctionResult::Failure(err) => assert_eq!(err.code, "SCHEMA_INVALID"),
            _ => panic!("expected SCHEMA_INVALID"),
        }
    }

    // Schema / wire contract for the new `configuration::ensure` surface.
    #[test]
    /// Pin required input fields and outcome action names used by worker callers.
    fn ensure_input_schema_and_action_wire_contract() {
        // Input shape mirrors register: id/name/description/schema/
        // initial_value/metadata.
        let schema_str =
            serde_json::to_string(&schemars::schema_for!(ConfigurationEnsureInput)).unwrap();
        for key in [
            "id",
            "name",
            "description",
            "schema",
            "initial_value",
            "metadata",
        ] {
            assert!(
                schema_str.contains(key),
                "ensure input schema must expose `{key}`"
            );
        }
        // The action wire values are the stable contract callers branch on.
        for (action, wire) in [
            (EnsureAction::Seeded, "seeded"),
            (EnsureAction::Preserved, "preserved"),
            (EnsureAction::Registered, "registered"),
        ] {
            assert_eq!(serde_json::to_value(action).unwrap(), json!(wire));
        }
    }
}
