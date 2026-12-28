// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! Config reload machinery.
//!
//! The types here track per-worker registrations so that when a worker is
//! destroyed (on shutdown or during reload) the engine can roll back the
//! functions it wrote into global registries.

use std::collections::HashMap;
use std::sync::Arc;

use tokio::sync::watch;

use super::config::{
    EngineConfig, WorkerEntry, WorkerRegistry, normalize_worker_entries,
    runtime_worker_info_from_registration,
};
use super::registry::WorkerRegistration;
use super::traits::Worker;
use crate::engine::Engine;

/// Everything a single worker registered into engine-global state while its
/// scope was active. On destroy, these IDs are removed from the registries.
#[derive(Debug, Default, Clone)]
pub struct WorkerRegistrations {
    pub function_ids: Vec<String>,
}

/// Internal state for the currently-active `begin_worker_scope` window.
///
/// Not part of the public API -- only the `Engine` scope methods construct,
/// mutate, and consume these.
#[derive(Debug, Default)]
pub(crate) struct ScopeBuilder {
    pub function_ids: Vec<String>,
}

impl ScopeBuilder {
    pub fn new() -> Self {
        Self {
            function_ids: Vec::new(),
        }
    }

    pub fn into_registrations(self) -> WorkerRegistrations {
        WorkerRegistrations {
            function_ids: self.function_ids,
        }
    }
}

/// A worker currently being managed by the engine. The `entry` is the
/// `WorkerEntry` that produced it -- used for diffing during reload. The
/// `shutdown_tx` is unique to this worker, allowing individual reload-time
/// stop/start without affecting other workers. `registrations` are the
/// engine-global registrations made during `register_functions`, tracked so
/// they can be removed if the worker is destroyed during reload.
pub struct RunningWorker {
    pub entry: WorkerEntry,
    pub worker: Arc<dyn Worker>,
    pub shutdown_tx: watch::Sender<bool>,
    pub registrations: WorkerRegistrations,
}

/// The result of diffing a new config entry set against the currently-running
/// set. Each entry goes into exactly one of the four buckets. `added` and
/// `changed` carry full `WorkerEntry` values (needed by the commit phase).
/// `removed` and `unchanged` carry only the names.
#[derive(Debug, Default)]
pub struct ReloadDiff {
    pub added: Vec<WorkerEntry>,
    pub removed: Vec<String>,
    pub changed: Vec<WorkerEntry>,
    pub unchanged: Vec<String>,
}

/// Partitions `new` against `old` into added/removed/changed/unchanged. Pure
/// function. Equality uses `WorkerEntry::PartialEq` which compares `name`
/// and `config` structurally.
pub fn diff_entries(old: &[WorkerEntry], new: &[WorkerEntry]) -> ReloadDiff {
    let old_map: HashMap<&str, &WorkerEntry> = old.iter().map(|e| (e.name.as_str(), e)).collect();
    let new_map: HashMap<&str, &WorkerEntry> = new.iter().map(|e| (e.name.as_str(), e)).collect();

    let mut diff = ReloadDiff::default();

    for new_entry in new {
        match old_map.get(new_entry.name.as_str()) {
            None => diff.added.push(new_entry.clone()),
            Some(old_entry) => {
                if **old_entry == *new_entry {
                    diff.unchanged.push(new_entry.name.clone());
                } else {
                    diff.changed.push(new_entry.clone());
                }
            }
        }
    }

    for old_entry in old {
        if !new_map.contains_key(old_entry.name.as_str()) {
            diff.removed.push(old_entry.name.clone());
        }
    }

    diff
}

/// Orchestrates config file reload. Watches for file changes and runs the
/// full reload pipeline: parse, normalize, diff, commit.
pub struct ReloadManager;

impl ReloadManager {
    /// Parse the YAML from `path`, expand env vars, flatten the `workers` +
    /// `modules` lists, auto-inject any missing mandatory workers, and assign
    /// unique instance IDs to duplicate names. Read-only -- does not touch
    /// running state.
    pub async fn parse_and_normalize(path: &str) -> anyhow::Result<Vec<WorkerEntry>> {
        let cfg = EngineConfig::config_file(path)
            .map_err(|e| anyhow::anyhow!("reload: parse failed: {}", e))?;

        Ok(normalize_worker_entries(cfg))
    }

    /// Refuse removal of mandatory workers.
    pub fn enforce_guards(diff: &ReloadDiff) -> anyhow::Result<()> {
        let mandatory_names: std::collections::HashSet<&'static str> =
            inventory::iter::<WorkerRegistration>
                .into_iter()
                .filter(|r| r.mandatory)
                .map(|r| r.name)
                .collect();

        for name in &diff.removed {
            if mandatory_names.contains(name.as_str()) {
                let msg = format!("reload: refused to remove mandatory worker '{}'", name);
                tracing::error!("{}", msg);
                return Err(anyhow::anyhow!(msg));
            }
        }
        Ok(())
    }

    /// Apply the diff to `running`. For each changed/added entry, creates,
    /// initializes, and starts the worker directly — no dry-run staging.
    ///
    /// Order:
    /// 1. CHANGED: destroy old worker, create + start replacement.
    /// 2. REMOVED: destroy old worker.
    /// 3. ADDED: create + start new worker.
    pub async fn commit(
        diff: &ReloadDiff,
        engine: Arc<Engine>,
        registry: Arc<WorkerRegistry>,
        running: &mut Vec<RunningWorker>,
        global_shutdown_tx: watch::Sender<bool>,
    ) -> anyhow::Result<()> {
        // The ids the listeners call stay reserved while one is replaced.
        let _listeners = engine.listeners();

        // 1. CHANGED: destroy old, start new
        for entry in &diff.changed {
            if let Some(idx) = running.iter().position(|rw| rw.entry.name == entry.name) {
                let old = running.swap_remove(idx);
                let _ = old.shutdown_tx.send(true);
                if let Err(e) = old.worker.destroy().await {
                    tracing::error!(
                        "reload: destroy failed for changed worker '{}': {}",
                        entry.name,
                        e
                    );
                }
                engine.remove_worker_registrations(&old.registrations);
                engine.remove_runtime_worker(&old.entry.name);
            }

            let rw =
                Self::start_worker(entry, engine.clone(), &registry, global_shutdown_tx.clone())
                    .await?;
            running.push(rw);
        }

        // 2. REMOVED: destroy
        for name in &diff.removed {
            if let Some(idx) = running.iter().position(|rw| &rw.entry.name == name) {
                let removed = running.swap_remove(idx);
                let _ = removed.shutdown_tx.send(true);
                if let Err(e) = removed.worker.destroy().await {
                    tracing::error!(
                        "reload: destroy failed for removed worker '{}': {}",
                        name,
                        e
                    );
                }
                engine.remove_worker_registrations(&removed.registrations);
                engine.remove_runtime_worker(&removed.entry.name);
            }
        }

        // 3. ADDED: start new
        for entry in &diff.added {
            let rw =
                Self::start_worker(entry, engine.clone(), &registry, global_shutdown_tx.clone())
                    .await?;
            running.push(rw);
        }

        Ok(())
    }

    /// Create, initialize, start background tasks, and register a worker.
    async fn start_worker(
        entry: &WorkerEntry,
        engine: Arc<Engine>,
        registry: &Arc<WorkerRegistry>,
        global_shutdown_tx: watch::Sender<bool>,
    ) -> anyhow::Result<RunningWorker> {
        let worker = entry
            .create_worker(engine.clone(), registry)
            .await
            .map_err(|e| {
                anyhow::anyhow!("reload: failed to create worker '{}': {}", entry.name, e)
            })?;

        worker.initialize().await.map_err(|e| {
            anyhow::anyhow!(
                "reload: failed to initialize worker '{}': {}",
                entry.name,
                e
            )
        })?;

        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let worker_arc: Arc<dyn Worker> = Arc::from(worker);

        worker_arc
            .start_background_tasks(shutdown_rx, global_shutdown_tx)
            .await
            .map_err(|e| {
                anyhow::anyhow!(
                    "reload: failed to start background tasks for '{}': {}",
                    entry.name,
                    e
                )
            })?;

        engine.begin_worker_scope(&entry.name);
        worker_arc.register_functions(engine.clone());
        let registrations = engine.end_worker_scope();

        engine.upsert_runtime_worker(runtime_worker_info_from_registration(
            entry,
            worker_arc.as_ref(),
            &registrations,
        ));

        Ok(RunningWorker {
            entry: entry.clone(),
            worker: worker_arc,
            shutdown_tx,
            registrations,
        })
    }

    /// Full config reload pipeline:
    ///
    /// 1. **Parse & normalize** the config file.
    /// 2. **Diff** against the current `running` set.
    /// 3. **Enforce guards** (refuse mandatory removal).
    /// 4. **Commit** — destroy old workers, create + start new ones.
    ///
    /// On any failure the error is returned so `serve()` can exit the process.
    pub async fn reload(
        config_path: Option<&str>,
        engine: Arc<Engine>,
        registry: Arc<WorkerRegistry>,
        running: &mut Vec<RunningWorker>,
        global_shutdown_tx: watch::Sender<bool>,
    ) -> anyhow::Result<()> {
        let path = match config_path {
            Some(p) => p,
            None => {
                tracing::info!("reload: ignored, running with in-memory config (no file)");
                return Ok(());
            }
        };

        tracing::info!("reload: config changed, reloading from {}", path);

        let new_entries = Self::parse_and_normalize(path).await.map_err(|e| {
            tracing::error!("reload: FATAL: {}", e);
            e
        })?;

        let old_entries: Vec<WorkerEntry> = running.iter().map(|rw| rw.entry.clone()).collect();
        let diff = diff_entries(&old_entries, &new_entries);

        tracing::info!(
            "reload: diff +{} added, -{} removed, ~{} changed, ={} unchanged",
            diff.added.len(),
            diff.removed.len(),
            diff.changed.len(),
            diff.unchanged.len(),
        );

        Self::enforce_guards(&diff).map_err(|e| {
            tracing::error!("reload: FATAL: {}", e);
            e
        })?;

        Self::commit(&diff, engine.clone(), registry, running, global_shutdown_tx)
            .await
            .map_err(|e| {
                tracing::error!("reload: FATAL: {}", e);
                e
            })?;

        tracing::info!("reload: success");
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    use serde_json::{Value, json};

    use super::*;
    use crate::workers::worker::WorkerManager;

    static RESERVED_BETWEEN: AtomicBool = AtomicBool::new(false);

    /// Is created after a removed listener ended and before an added one
    /// starts, and notes whether the id both call is reserved.
    struct Between;

    #[async_trait::async_trait]
    impl Worker for Between {
        fn name(&self) -> &'static str {
            "Between"
        }

        async fn create(engine: Arc<Engine>, _: Option<Value>) -> anyhow::Result<Box<dyn Worker>> {
            // Lets the server task of the removed listener end.
            tokio::time::sleep(Duration::from_millis(50)).await;
            let reserved = engine.a_listener_calls("default", "svc::auth");
            RESERVED_BETWEEN.store(reserved, Ordering::SeqCst);
            Ok(Box::new(Between))
        }

        async fn initialize(&self) -> anyhow::Result<()> {
            Ok(())
        }
    }

    fn listener(name: &str, auth_function_id: &str) -> WorkerEntry {
        WorkerEntry {
            name: name.to_string(),
            config: Some(json!({
                "host": "127.0.0.1",
                "port": 0,
                "rbac": { "auth_function_id": auth_function_id },
            })),
        }
    }

    async fn is_released(engine: &Engine, function_id: &str) -> bool {
        for _ in 0..500 {
            if !engine.a_listener_calls("default", function_id) {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        false
    }

    /// The ids a listener calls stay reserved while a reload replaces it, and
    /// are free once no listener calls them.
    #[tokio::test]
    async fn a_reload_neither_loses_nor_keeps_the_ids_a_listener_calls() {
        crate::workers::observability::metrics::ensure_default_meter();
        let engine = Arc::new(Engine::new());
        let registry = Arc::new(WorkerRegistry::new());
        registry.register::<WorkerManager>("iii-worker-manager");
        registry.register::<Between>("between");
        let (shutdown_tx, _shutdown_rx) = watch::channel(false);
        let mut running = Vec::new();

        let start = ReloadDiff {
            added: vec![listener("iii-worker-manager#a", "svc::auth")],
            ..ReloadDiff::default()
        };
        let replace = ReloadDiff {
            removed: vec!["iii-worker-manager#a".to_string()],
            added: vec![
                WorkerEntry {
                    name: "between".to_string(),
                    config: None,
                },
                listener("iii-worker-manager#b", "svc::auth"),
            ],
            ..ReloadDiff::default()
        };
        for diff in [start, replace] {
            ReloadManager::commit(
                &diff,
                engine.clone(),
                registry.clone(),
                &mut running,
                shutdown_tx.clone(),
            )
            .await
            .unwrap();
            assert!(engine.a_listener_calls("default", "svc::auth"));
        }
        assert!(RESERVED_BETWEEN.load(Ordering::SeqCst));

        let change = ReloadDiff {
            changed: vec![listener("iii-worker-manager#b", "svc::other")],
            ..ReloadDiff::default()
        };
        ReloadManager::commit(
            &change,
            engine.clone(),
            registry.clone(),
            &mut running,
            shutdown_tx.clone(),
        )
        .await
        .unwrap();
        assert!(engine.a_listener_calls("default", "svc::other"));
        assert!(is_released(&engine, "svc::auth").await);

        let remove = ReloadDiff {
            removed: vec!["iii-worker-manager#b".to_string()],
            ..ReloadDiff::default()
        };
        ReloadManager::commit(&remove, engine.clone(), registry, &mut running, shutdown_tx)
            .await
            .unwrap();
        assert!(is_released(&engine, "svc::other").await);
    }
}
