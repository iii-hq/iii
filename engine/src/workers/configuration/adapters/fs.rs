// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! File-system adapter — one YAML file per configuration id.
//!
//! Layout: `<directory>/<id>.yaml` holding the entry's id/name/description,
//! `value`, and optional `metadata`. The JSON Schema is deliberately NOT
//! persisted on ordinary writes. Migration retains any available schema for
//! restart; workers re-register it on every boot. Normally the
//! disk file stays focused on the value a human edits. The adapter watches the
//! directory with `notify`
//! and surfaces external edits through the `ExternalChange` channel so the
//! worker can broadcast `configuration::on-updated` events without depending
//! on the source of the change.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use serde_json::Value;
use tokio::sync::{Mutex as TokioMutex, RwLock};

use crate::engine::Engine;
use crate::workers::configuration::SEALED_ENTRIES;
use crate::workers::configuration::adapters::{
    ConfigurationAdapter, EnsureSupport, ExternalChange, ExternalChangeSender, RegisterKind,
    RegisterOutcome, SetOutcome,
};
use crate::workers::configuration::registry::{
    ConfigurationAdapterFuture, ConfigurationAdapterRegistration,
};
use crate::workers::configuration::structs::{
    ConfigurationEntry, ConfigurationMigrateResult, MigrateAction,
};

/// Registered name of the file-backed configuration adapter, and the default
/// adapter the configuration worker selects when none is configured. Exposed so
/// the boot-time persisted-config read (`crate::logging`) resolves the same
/// adapter/dir/extension this adapter actually uses, instead of duplicating the
/// literals and risking silent drift.
pub(crate) const ADAPTER_NAME: &str = "fs";
// `DEFAULT_DIRECTORY` / `FILE_EXTENSION` are `pub(crate)` so boot-time
// persisted-config readers (e.g. the `iii-state` boot-read) resolve the same
// on-disk location the configuration worker persists entries under.
pub(crate) const DEFAULT_DIRECTORY: &str = "./config";
pub(crate) const FILE_EXTENSION: &str = "yaml";
/// The previous default store location. When the resolved directory is the
/// current default and this legacy folder still holds entries, `new` migrates
/// them across once (a soft transition) so upgrading doesn't silently start the
/// store from empty. An explicit `directory:` override is never touched.
const LEGACY_DEFAULT_DIRECTORY: &str = "./data/configuration";

pub struct FsAdapter {
    directory: PathBuf,
    /// In-adapter cache, used by the watcher loop to diff disk state.
    /// The store holds its own cache too — they are intentionally redundant
    /// so the watcher can detect "what changed" without locking the worker.
    cache: Arc<RwLock<HashMap<String, ConfigurationEntry>>>,
    watcher: TokioMutex<Option<RecommendedWatcher>>,
    left_behind: LeftBehind,
    #[cfg(test)]
    migration_failure: std::sync::Mutex<Option<&'static str>>,
}

/// What the legacy default folder still holds after the migration.
#[derive(Debug, Default)]
struct LeftBehind {
    /// The files that could not be moved, by id.
    files: HashMap<String, PathBuf>,
    /// The folder, when it is there and could not be listed: it can hold any id.
    folder: Option<PathBuf>,
}

impl LeftBehind {
    fn path(&self, id: &str) -> Option<PathBuf> {
        let in_folder = |folder: &PathBuf| folder.join(format!("{id}.{FILE_EXTENSION}"));
        self.files
            .get(id)
            .cloned()
            .or_else(|| self.folder.as_ref().map(in_folder))
    }
}

/// The keys a configuration file can have.
const ENTRY_KEYS: [&str; 6] = ["id", "name", "description", "schema", "value", "metadata"];

/// What a configuration directory holds.
#[derive(Default)]
struct DirectorySnapshot {
    entries: HashMap<String, ConfigurationEntry>,
    /// Ids, from the file names, whose file is there and cannot be used.
    unreadable: HashSet<String>,
}

/// The error for a file that is there and cannot be used. `reason` must not
/// quote the file: its values can be secrets.
fn unreadable(path: &Path, reason: impl std::fmt::Display) -> anyhow::Error {
    let claims = FsAdapter::id_from_path(path).as_deref() == Some(SEALED_ENTRIES);
    let repair = if claims {
        "repair the file, and do not remove it: it holds the claims of sealed runs"
    } else {
        "repair the file, or remove it and restart to start from the defaults"
    };
    anyhow::anyhow!(
        "configuration file '{}' cannot be used: {reason}; {repair} (it was left as it is)",
        path.display()
    )
}

/// Reads one configuration file. `None` means there is none: a file that is
/// there and cannot be used is an error, never an absent one, or a caller's
/// defaults would replace what it holds.
fn read_config_file(path: &Path) -> anyhow::Result<Option<(Vec<u8>, ConfigurationEntry)>> {
    use std::io::ErrorKind;
    match std::fs::metadata(path) {
        Ok(metadata) if metadata.is_file() => {}
        Ok(_) => return Err(unreadable(path, "it is not a file")),
        // A link to a missing file is there, though.
        Err(err) if err.kind() == ErrorKind::NotFound && !path.is_symlink() => return Ok(None),
        // No file can have this name (a NUL byte, too long).
        Err(err)
            if matches!(
                err.kind(),
                ErrorKind::InvalidInput | ErrorKind::InvalidFilename
            ) =>
        {
            return Ok(None);
        }
        Err(err) => return Err(unreadable(path, err)),
    }
    let bytes = std::fs::read(path).map_err(|err| unreadable(path, err))?;
    // Where the parser stopped, not its message, which can quote a value.
    let at = |err: serde_yaml::Error| match err.location() {
        Some(at) => format!(" (line {}, column {})", at.line(), at.column()),
        None => String::new(),
    };
    let document: serde_yaml::Value = serde_yaml::from_slice(&bytes)
        .map_err(|err| unreadable(path, format!("it is not valid YAML{}", at(err))))?;
    let entry: ConfigurationEntry = serde_yaml::from_slice(&bytes)
        .map_err(|err| unreadable(path, format!("it is not a configuration entry{}", at(err))))?;
    // An entry without a value has `value: null`. No key at all is a typo or
    // a file cut short.
    if document.get("value").is_none() {
        return Err(unreadable(path, "it has no `value` key"));
    }
    // A line under `value` that lost its indentation is no longer in the value,
    // which can be all there is to an `auth_function`.
    let known = |key: &serde_yaml::Value| key.as_str().is_some_and(|k| ENTRY_KEYS.contains(&k));
    if !document
        .as_mapping()
        .is_some_and(|map| map.keys().all(known))
    {
        return Err(unreadable(
            path,
            "it has a top-level key that is not one of an entry; settings go under `value`, \
             indented",
        ));
    }
    Ok(Some((bytes, entry)))
}

impl FsAdapter {
    pub async fn new(config: Option<Value>) -> anyhow::Result<Self> {
        let directory = config
            .as_ref()
            .and_then(|c| c.get("directory"))
            .and_then(|v| v.as_str())
            .unwrap_or(DEFAULT_DIRECTORY)
            .to_string();
        let directory = PathBuf::from(directory);
        tokio::fs::create_dir_all(&directory).await.map_err(|e| {
            anyhow::anyhow!(
                "failed to create configuration directory '{}': {}",
                directory.display(),
                e
            )
        })?;

        // Soft transition: when running on the current default location, move any
        // entries left in the legacy default folder across once. Guarded on the
        // default dir, so an explicit `directory:` override is never disturbed.
        let left_behind = if directory.as_path() == Path::new(DEFAULT_DIRECTORY) {
            Self::migrate_legacy_default(&directory).await
        } else {
            LeftBehind::default()
        };

        let cache = Self::load_directory(&directory).await?.entries;
        tracing::info!(
            directory = %directory.display(),
            entries = cache.len(),
            "FsAdapter initialised"
        );

        Ok(Self {
            directory,
            cache: Arc::new(RwLock::new(cache)),
            watcher: TokioMutex::new(None),
            left_behind,
            #[cfg(test)]
            migration_failure: std::sync::Mutex::new(None),
        })
    }

    #[cfg(test)]
    fn fail_migration_at(&self, stage: &'static str) -> anyhow::Result<()> {
        anyhow::ensure!(
            *self.migration_failure.lock().unwrap() != Some(stage),
            "injected migration {stage} failure"
        );
        Ok(())
    }

    fn entry_path(&self, id: &str) -> PathBuf {
        self.directory.join(format!("{}.{}", id, FILE_EXTENSION))
    }

    /// One-time soft migration of `*.yaml` entries from the legacy default
    /// store location ([`LEGACY_DEFAULT_DIRECTORY`]) into `target`.
    async fn migrate_legacy_default(target: &Path) -> LeftBehind {
        Self::migrate_dir(Path::new(LEGACY_DEFAULT_DIRECTORY), target).await
    }

    /// Move every `*.yaml` entry from `legacy` into `target`. Best-effort: a
    /// file already present in `target` is left in place (WARNING, the legacy
    /// copy is kept so the operator can reconcile); any I/O error is logged and
    /// the file is skipped. Never fails the adapter. Returns the files that
    /// should have moved and did not: they still hold those entries.
    async fn migrate_dir(legacy: &Path, target: &Path) -> LeftBehind {
        let mut left_behind = LeftBehind::default();
        if legacy == target {
            return left_behind;
        }
        let mut read_dir = match tokio::fs::read_dir(legacy).await {
            Ok(rd) => rd,
            // Legacy folder absent (a fresh install) — nothing to migrate.
            Err(err)
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                ) =>
            {
                return left_behind;
            }
            Err(err) => {
                tracing::warn!(
                    error = %err,
                    "Cannot read the legacy '{}' folder; its configuration files are not migrated",
                    LEGACY_DEFAULT_DIRECTORY,
                );
                // Only a folder that is there holds ids: `./data` can be the
                // closed volume of another program, and tells nothing.
                if tokio::fs::symlink_metadata(legacy).await.is_ok() {
                    left_behind.folder = Some(legacy.to_path_buf());
                }
                return left_behind;
            }
        };

        let mut moved = 0usize;
        loop {
            let entry = match read_dir.next_entry().await {
                Ok(Some(entry)) => entry,
                Ok(None) => break,
                Err(err) => {
                    tracing::warn!(
                        error = %err,
                        "Cannot list all of the legacy '{}' folder; some of its configuration files may not be migrated",
                        LEGACY_DEFAULT_DIRECTORY,
                    );
                    left_behind.folder = Some(legacy.to_path_buf());
                    break;
                }
            };
            let path = entry.path();
            let (Some(id), Some(name)) = (Self::id_from_path(&path), path.file_name()) else {
                continue;
            };
            let dest = target.join(name);
            // Not `try_exists`: a link to a missing file is there too.
            if tokio::fs::symlink_metadata(&dest).await.is_ok() {
                tracing::warn!(
                    file = %name.to_string_lossy(),
                    location = %target.display(),
                    "Skipped migrating configuration file from the legacy '{}' folder: a file with that name already exists in the new location; the legacy copy was left untouched",
                    LEGACY_DEFAULT_DIRECTORY,
                );
                continue;
            }
            match tokio::fs::rename(&path, &dest).await {
                Ok(()) => moved += 1,
                Err(err) => {
                    tracing::warn!(
                        file = %name.to_string_lossy(),
                        error = %err,
                        "Failed to migrate configuration file from the legacy '{}' folder; leaving it in place",
                        LEGACY_DEFAULT_DIRECTORY,
                    );
                    left_behind.files.insert(id, path);
                }
            }
        }

        if moved > 0 {
            tracing::info!(
                from = %legacy.display(),
                to = %target.display(),
                count = moved,
                "The configuration store now defaults to '{}'; migrated existing entries out of the legacy '{}' folder",
                DEFAULT_DIRECTORY,
                LEGACY_DEFAULT_DIRECTORY,
            );
        }
        left_behind
    }

    fn is_config_path(path: &Path) -> bool {
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            return false;
        };
        name.ends_with(".yaml") && !name.ends_with(".bak.yaml") && !name.ends_with(".bkup.yaml")
    }

    async fn load_directory(dir: &Path) -> anyhow::Result<DirectorySnapshot> {
        let mut snapshot = DirectorySnapshot::default();
        let mut misnamed = Vec::new();
        let mut read_dir = tokio::fs::read_dir(dir).await?;
        while let Some(dir_entry) = read_dir.next_entry().await? {
            let path = dir_entry.path();
            let Some(id) = Self::id_from_path(&path) else {
                continue;
            };
            match Self::read_entry(&path).await {
                Ok(Some(entry)) if entry.id == id => {
                    snapshot.entries.insert(id, entry);
                }
                Ok(Some(entry)) => {
                    tracing::warn!(
                        path = %path.display(),
                        "Configuration file named after another id than the one in it"
                    );
                    snapshot.unreadable.insert(id);
                    misnamed.push(entry);
                }
                // Removed since the directory was listed.
                Ok(None) => {}
                Err(err) => {
                    tracing::warn!(
                        error = %err,
                        "Skipping a configuration file that cannot be used; its id answers an error until it is repaired"
                    );
                    snapshot.unreadable.insert(id);
                }
            }
        }
        // The id inside counts only when no file is named after it: a copy must
        // not stand in for the original.
        for entry in misnamed {
            if !snapshot.unreadable.contains(&entry.id) {
                snapshot.entries.entry(entry.id.clone()).or_insert(entry);
            }
        }
        Ok(snapshot)
    }

    async fn read_entry(path: &Path) -> anyhow::Result<Option<ConfigurationEntry>> {
        let path = path.to_path_buf();
        let read = tokio::task::spawn_blocking(move || read_config_file(&path)).await??;
        Ok(read.map(|(_, entry)| entry))
    }

    /// The entry of `id` as it is on disk now, whatever the cache holds. As
    /// [`read_config_file`], a file that cannot be used is an error.
    async fn read_stored(&self, id: &str) -> anyhow::Result<Option<ConfigurationEntry>> {
        let path = self.entry_path(id);
        // `get` takes any id: one that is not a file name must not lead out of
        // the directory.
        if Self::id_from_path(&path).as_deref() != Some(id) {
            return Ok(None);
        }
        match Self::read_entry(&path).await? {
            Some(entry) if entry.id != id => {
                Err(unreadable(&path, "the `id` in it is not its file name"))
            }
            None => {
                self.check_left_behind(id)?;
                Ok(None)
            }
            entry => Ok(entry),
        }
    }

    /// Refuses an id that has no file because it is still in the legacy folder.
    fn check_left_behind(&self, id: &str) -> anyhow::Result<()> {
        let Some(legacy) = self.left_behind.path(id) else {
            return Ok(());
        };
        match legacy.symlink_metadata() {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            _ => Err(unreadable(
                &legacy,
                format!("it could not be moved to '{}'", self.directory.display()),
            )),
        }
    }

    async fn write_entry(&self, entry: &ConfigurationEntry) -> anyhow::Result<()> {
        // Never over a file that cannot be used: its content would be lost.
        self.read_stored(&entry.id).await?;
        // schema omitted — see module doc; rebuilt from re-registration.
        let path = self.entry_path(&entry.id);
        let mut doc = serde_yaml::to_value(entry)
            .map_err(|e| anyhow::anyhow!("failed to serialise entry: {}", e))?;
        if let Some(map) = doc.as_mapping_mut() {
            map.remove("schema");
        }
        let yaml = serde_yaml::to_string(&doc)
            .map_err(|e| anyhow::anyhow!("failed to serialise entry: {}", e))?;
        let tmp = path.with_extension(format!("{}.tmp", FILE_EXTENSION));
        tokio::fs::write(&tmp, yaml.as_bytes()).await?;
        tokio::fs::rename(&tmp, &path).await?;
        Ok(())
    }

    /// The configuration id a file path with the adapter's `.yaml` extension
    /// stands for. Returns `None` for paths that don't match the expected
    /// layout.
    fn id_from_path(path: &Path) -> Option<String> {
        if !Self::is_config_path(path) {
            return None;
        }
        let file = path.file_name()?.to_str()?;
        let stripped = file.strip_suffix(&format!(".{}", FILE_EXTENSION))?;
        if stripped.is_empty() {
            return None;
        }
        Some(stripped.to_string())
    }
}

impl FsAdapter {
    async fn migrate_entry(
        &self,
        from_id: &str,
        to_id: &str,
    ) -> anyhow::Result<ConfigurationMigrateResult> {
        use std::io::Write;
        let mut cache = self.cache.write().await;
        let source = self.entry_path(from_id);
        let target = self.entry_path(to_id);
        // No await after taking the lock: cancellation cannot interrupt the
        // short disk/cache commit sequence. The watcher takes the same lock.
        let read = |path: &Path, id: &str| -> anyhow::Result<Option<ConfigurationEntry>> {
            let Some((_, mut entry)) = read_config_file(path)? else {
                return Ok(None);
            };
            if entry.id != id {
                return Err(unreadable(path, "the `id` in it is not its file name"));
            }
            if entry.schema.is_null()
                && let Some(cached) = cache.get(id)
            {
                entry.schema = cached.schema.clone();
            }
            Ok(Some(entry))
        };
        let prior = read(&target, to_id)?;
        if prior.is_none() {
            self.check_left_behind(to_id)?;
        }
        if let Some(entry) = &prior
            && from_id == to_id
        {
            cache.insert(to_id.to_string(), entry.clone());
            return Ok(ConfigurationMigrateResult {
                action: MigrateAction::Preserved,
                entry: Some(entry.clone()),
            });
        }
        anyhow::ensure!(
            prior.is_some() || !cache.contains_key(to_id),
            "configuration destination disappeared from disk; retry after reconciliation"
        );
        let (original, mut entry) = match read_config_file(&source)? {
            Some(read) => read,
            None => {
                self.check_left_behind(from_id)?;
                anyhow::ensure!(
                    !cache.contains_key(from_id),
                    "configuration source disappeared from disk; refusing to discard cached state"
                );
                if let Some(entry) = &prior {
                    cache.insert(to_id.to_string(), entry.clone());
                }
                return Ok(ConfigurationMigrateResult {
                    action: if prior.is_some() {
                        MigrateAction::Preserved
                    } else {
                        MigrateAction::Missing
                    },
                    entry: prior,
                });
            }
        };
        if entry.id != from_id && entry.id != to_id {
            return Err(unreadable(&source, "the `id` in it is not its file name"));
        }
        if entry.schema.is_null()
            && let Some(cached) = cache.get(&entry.id)
        {
            entry.schema = cached.schema.clone();
        }
        // A partially migrated file may already carry the destination id.
        // Do not invent a source cache entry with a mismatched internal id.
        if entry.id == from_id {
            cache.insert(from_id.to_string(), entry.clone());
        }
        let mut document: serde_yaml::Value = serde_yaml::from_slice(&original)?;
        let map = document
            .as_mapping_mut()
            .ok_or_else(|| anyhow::anyhow!("configuration must be a mapping"))?;
        map.insert("id".into(), to_id.into());
        // Persist the live schema for restart.
        if !entry.schema.is_null() {
            map.insert("schema".into(), serde_yaml::to_value(&entry.schema)?);
        }
        entry.id = to_id.to_string();
        let yaml = serde_yaml::to_string(&document)?;
        let temporary = self
            .directory
            .join(format!(".migration-{}.tmp", uuid::Uuid::new_v4()));
        let persist = (|| -> anyhow::Result<()> {
            let mut options = std::fs::OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            #[cfg(test)]
            self.fail_migration_at("write")?;
            let mut file = options.open(&temporary)?;
            file.write_all(yaml.as_bytes())?;
            file.sync_all()?;
            #[cfg(test)]
            self.fail_migration_at("publish")?;
            std::fs::rename(&temporary, &target)?;
            Ok(())
        })();
        let _ = std::fs::remove_file(&temporary);
        persist?;
        cache.insert(to_id.to_string(), entry.clone());
        #[cfg(unix)]
        std::fs::File::open(&self.directory)?.sync_all()?;
        // Once target publication succeeds, any cleanup error leaves TWO valid
        // copies. Report failure (never first boot) and reconcile both caches.
        anyhow::ensure!(
            std::fs::read(&source)? == original,
            "configuration source changed during migration; both copies retained"
        );
        let backup = source.with_extension("yaml.bak");
        #[cfg(test)]
        self.fail_migration_at("backup")?;
        // Publish the original bytes without replacing any previous backup.
        // An identical backup permits recovery after interrupted cleanup.
        match std::fs::hard_link(&source, &backup) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                anyhow::ensure!(
                    std::fs::read(&backup)? == original,
                    "existing backup differs; preserve or relocate it before retrying migration"
                );
            }
            Err(err) => return Err(err.into()),
        }
        #[cfg(unix)]
        std::fs::File::open(&self.directory)?.sync_all()?;
        #[cfg(test)]
        self.fail_migration_at("delete")?;
        std::fs::remove_file(&source)?;
        cache.remove(from_id);
        Ok(ConfigurationMigrateResult {
            action: MigrateAction::Migrated,
            entry: Some(entry),
        })
    }
}

#[async_trait]
impl ConfigurationAdapter for FsAdapter {
    /// The owning store serializes local filesystem initialization with its other mutations.
    fn ensure_support(&self) -> EnsureSupport {
        // The fs adapter's on-disk store is the sole authority the local cache
        // mirrors, so the store may make the seed-vs-preserve decision itself
        // under its `write_lock` and persist it through `register`.
        EnsureSupport::Local
    }

    /// Persist a complete legacy registration and refresh the filesystem cache used for echo suppression.
    async fn register(&self, entry: ConfigurationEntry) -> anyhow::Result<RegisterOutcome> {
        // Hold the write lock across the disk write so a `write_entry`
        // failure leaves the in-memory cache untouched. Without this, a
        // failed I/O would leave readers observing a value that disappears
        // on restart.
        let mut cache = self.cache.write().await;
        let kind = if cache.contains_key(&entry.id) {
            RegisterKind::Replaced
        } else {
            RegisterKind::Created
        };
        let stored = self.read_stored(&entry.id).await?;
        let mut on_disk = entry.clone();
        // What this registration does not change stays as it is in the file: an
        // edit that the watcher has not seen yet, and will report.
        if let Some(stored) = &stored
            && let Some(cached) = cache.get(&entry.id)
        {
            if cached.name == entry.name {
                on_disk.name = stored.name.clone();
            }
            if cached.description == entry.description {
                on_disk.description = stored.description.clone();
            }
            if cached.value == entry.value {
                on_disk.value = stored.value.clone();
            }
            if cached.metadata == entry.metadata {
                on_disk.metadata = stored.metadata.clone();
            }
        }
        // Most registrations bring back what is stored. The file stays as it is
        // then, comments included.
        let up_to_date = stored.is_some_and(|stored| {
            stored.schema.is_null()
                && stored.name == on_disk.name
                && stored.description == on_disk.description
                && stored.value == on_disk.value
                && stored.metadata == on_disk.metadata
        });
        if !up_to_date {
            self.write_entry(&on_disk).await?;
        }
        cache.insert(entry.id.clone(), entry.clone());
        Ok(RegisterOutcome { kind, entry })
    }

    async fn migrate(
        &self,
        from_id: &str,
        to_id: &str,
    ) -> anyhow::Result<ConfigurationMigrateResult> {
        self.migrate_entry(from_id, to_id).await
    }

    async fn set(&self, id: &str, value: Value) -> anyhow::Result<SetOutcome> {
        // Same ordering as `register` — disk first, cache second, both under
        // the same write lock. Read traffic blocks on this lock while the
        // I/O is in flight, which is acceptable for a configuration store.
        let mut cache = self.cache.write().await;
        let Some(mut entry) = cache.get(id).cloned() else {
            self.read_stored(id).await?;
            anyhow::bail!("configuration '{}' not registered", id);
        };
        let old_value = Some(entry.value.clone());
        entry.value = value;
        self.write_entry(&entry).await?;
        cache.insert(id.to_string(), entry.clone());
        Ok(SetOutcome { entry, old_value })
    }

    async fn get(&self, id: &str) -> anyhow::Result<Option<ConfigurationEntry>> {
        if let Some(entry) = self.cache.read().await.get(id).cloned() {
            return Ok(Some(entry));
        }
        // Absent only if the disk says so: the file may be one that could not
        // be loaded, or repaired since.
        self.read_stored(id).await
    }

    async fn delete(&self, id: &str) -> anyhow::Result<Option<ConfigurationEntry>> {
        let mut cache = self.cache.write().await;
        let stored = self.read_stored(id).await?;
        let removed = cache.get(id).cloned().or(stored);
        if removed.is_some() {
            let path = self.entry_path(id);
            match tokio::fs::remove_file(&path).await {
                Ok(()) => {}
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => {
                    return Err(anyhow::anyhow!(
                        "failed to delete configuration file '{}': {}",
                        path.display(),
                        err
                    ));
                }
            }
        }
        cache.remove(id);
        Ok(removed)
    }

    async fn list(&self) -> anyhow::Result<Vec<ConfigurationEntry>> {
        Ok(self.cache.read().await.values().cloned().collect())
    }

    async fn watch(&self, sender: ExternalChangeSender) -> anyhow::Result<()> {
        let directory = self.directory.clone();
        let cache = self.cache.clone();

        // Channel used to bridge the synchronous notify callback into our
        // async debounce loop.
        let (raw_tx, mut raw_rx) = tokio::sync::mpsc::unbounded_channel::<()>();

        let mut watcher = notify::recommended_watcher(move |res: notify::Result<Event>| {
            if let Ok(event) = res {
                match event.kind {
                    EventKind::Modify(_) | EventKind::Create(_) | EventKind::Remove(_) => {
                        let _ = raw_tx.send(());
                    }
                    _ => {}
                }
            }
        })
        .map_err(|e| anyhow::anyhow!("failed to create configuration watcher: {}", e))?;
        // Watch an absolute path: the macOS FSEvents backend can silently fail
        // to deliver events for a relative path like `./config`, which is
        // exactly the default. Canonicalize (the dir always exists by now —
        // `new` created it) and fall back to the raw path only if that fails.
        let watch_path = std::fs::canonicalize(&directory).unwrap_or_else(|_| directory.clone());
        watcher
            .watch(&watch_path, RecursiveMode::NonRecursive)
            .map_err(|e| {
                anyhow::anyhow!(
                    "failed to watch configuration directory '{}': {}",
                    watch_path.display(),
                    e
                )
            })?;
        *self.watcher.lock().await = Some(watcher);
        tracing::info!(
            directory = %watch_path.display(),
            "Watching configuration directory for external edits (hot-reload enabled)"
        );

        // Debounce loop: drains every queued raw event in a 500ms window
        // and then diffs the directory snapshot against the cache, emitting
        // one ExternalChange per id that actually changed.
        iii_compose_base::task::spawn(async move {
            while let Some(()) = raw_rx.recv().await {
                tokio::time::sleep(Duration::from_millis(500)).await;
                while raw_rx.try_recv().is_ok() {}

                // Register/set hold this lock across their disk writes. Take it
                // before reading the directory so the snapshot and cache always
                // describe the same point in the internal write sequence.
                let mut cache_guard = cache.write().await;
                let snapshot = match Self::load_directory(&directory).await {
                    Ok(s) => s,
                    Err(err) => {
                        tracing::warn!(
                            directory = %directory.display(),
                            error = %err,
                            "Failed to read configuration directory during watch"
                        );
                        continue;
                    }
                };

                let mut events: Vec<ExternalChange> = Vec::new();

                for (id, fresh) in snapshot.entries.iter() {
                    match cache_guard.get(id) {
                        None => {
                            // New file with no cached entry; its schema stays
                            // null until the owning worker registers it.
                            events.push(ExternalChange::Registered(fresh.clone()));
                        }
                        // `schema` is intentionally absent from this diff: it no
                        // longer lives on disk, so an external edit can't change
                        // it. Comparing it would flag every write as changed
                        // (cached real schema vs disk's null).
                        Some(existing)
                            if existing.value != fresh.value
                                || existing.name != fresh.name
                                || existing.description != fresh.description
                                || existing.metadata != fresh.metadata =>
                        {
                            // Carry the cached schema forward so the event (and
                            // the cache update below) keep the real schema rather
                            // than blanking it to the disk's null.
                            let mut entry = fresh.clone();
                            entry.schema = existing.schema.clone();
                            events.push(ExternalChange::Updated { entry });
                        }
                        _ => {}
                    }
                }
                // A file that broke, or that somebody is still writing, is not
                // a removed one: its last value stays.
                let removed_ids: Vec<String> = cache_guard
                    .keys()
                    .filter(|id| {
                        !snapshot.entries.contains_key(*id) && !snapshot.unreadable.contains(*id)
                    })
                    .cloned()
                    .collect();
                for id in removed_ids {
                    if let Some(prior) = cache_guard.remove(&id) {
                        events.push(ExternalChange::Deleted { entry: prior });
                    }
                }
                for event in &events {
                    match event {
                        ExternalChange::Registered(e)
                        | ExternalChange::Updated { entry: e, .. } => {
                            cache_guard.insert(e.id.clone(), e.clone());
                        }
                        ExternalChange::Deleted { .. } => {}
                    }
                }
                drop(cache_guard);

                for event in events {
                    if sender.send(event).is_err() {
                        // Receiver dropped — stop the watcher loop.
                        return;
                    }
                }
            }
        });
        Ok(())
    }

    async fn destroy(&self) -> anyhow::Result<()> {
        // Drop the watcher so its background thread exits.
        *self.watcher.lock().await = None;
        Ok(())
    }
}

fn make_adapter(_engine: Arc<Engine>, config: Option<Value>) -> ConfigurationAdapterFuture {
    Box::pin(
        async move { Ok(Arc::new(FsAdapter::new(config).await?) as Arc<dyn ConfigurationAdapter>) },
    )
}

crate::register_adapter!(<ConfigurationAdapterRegistration> name: ADAPTER_NAME, make_adapter);

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn temp_dir() -> tempfile::TempDir {
        tempfile::tempdir().expect("create tempdir")
    }

    fn sample_entry(id: &str) -> ConfigurationEntry {
        ConfigurationEntry {
            id: id.into(),
            name: format!("{} display", id),
            description: "test".into(),
            schema: json!({ "type": "object" }),
            value: json!({ "port": 3112 }),
            metadata: None,
        }
    }

    #[tokio::test]
    async fn migration_preserves_raw_document_and_schema_across_reload_without_echo() {
        let dir = temp_dir();
        let config = Some(json!({ "directory": dir.path() }));
        let adapter = FsAdapter::new(config.clone()).await.unwrap();
        let from = "default-harness-a14f3656efb8d5ea";
        let to = "default-harness";
        let mut entry = sample_entry(from);
        entry.value = json!({ "token": "${TOKEN}", "enabled": false, "count": 0, "empty": null });
        entry.metadata = Some(json!({ "manual": [false, 0, null, "${TOKEN}"] }));
        adapter.register(entry.clone()).await.unwrap();
        let source = adapter.entry_path(from);
        // Simulate an edit still inside the watcher's debounce window.
        let mut doc: serde_yaml::Value =
            serde_yaml::from_slice(&std::fs::read(&source).unwrap()).unwrap();
        doc["value"]["manual"] = "retained".into();
        std::fs::write(&source, serde_yaml::to_string(&doc).unwrap()).unwrap();
        entry.value["manual"] = json!("retained");
        entry.id = to.into();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        adapter.watch(tx).await.unwrap();
        let result = adapter.migrate(from, to).await.unwrap();
        assert_eq!(result.action, MigrateAction::Migrated);
        assert_eq!(
            serde_json::to_value(result.entry.unwrap()).unwrap(),
            serde_json::to_value(&entry).unwrap()
        );
        assert!(!source.exists());
        assert!(adapter.get(from).await.unwrap().is_none());
        let target = adapter.entry_path(to);
        let bytes = std::fs::read(&target).unwrap();
        let modified = std::fs::metadata(&target).unwrap().modified().unwrap();
        let doc: serde_yaml::Value = serde_yaml::from_slice(&bytes).unwrap();
        assert_eq!(doc["value"]["manual"], "retained");
        assert_eq!(
            adapter.migrate(from, to).await.unwrap().action,
            MigrateAction::Preserved
        );
        assert_eq!(std::fs::read(&target).unwrap(), bytes);
        assert_eq!(
            std::fs::metadata(&target).unwrap().modified().unwrap(),
            modified
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(1200), rx.recv())
                .await
                .is_err()
        );
        adapter.destroy().await.unwrap();
        let reloaded = FsAdapter::new(config).await.unwrap();
        assert_eq!(
            serde_json::to_value(reloaded.get(to).await.unwrap().unwrap()).unwrap(),
            serde_json::to_value(entry).unwrap()
        );
        assert_eq!(reloaded.list().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn replacement_preserves_source_and_destination_on_failure() {
        use crate::workers::configuration::store::ConfigurationStore;
        for stage in ["write", "publish", "backup", "delete"] {
            let dir = temp_dir();
            let adapter = Arc::new(
                FsAdapter::new(Some(json!({"directory": dir.path()})))
                    .await
                    .unwrap(),
            );
            let mut source = sample_entry("state");
            source.value = json!({"raw": "${TOKEN}", "zero": 0, "null": null});
            adapter.register(source.clone()).await.unwrap();
            adapter
                .register(sample_entry("default-state"))
                .await
                .unwrap();
            let before = std::fs::read(adapter.entry_path("default-state")).unwrap();
            let store = ConfigurationStore::new(adapter.clone());
            store.prime_from_adapter().await.unwrap();
            *adapter.migration_failure.lock().unwrap() = Some(stage);
            assert!(store.migrate("state", "default-state").await.is_err());
            assert_eq!(store.get("state").await.unwrap().value, source.value);
            let committed = matches!(stage, "backup" | "delete");
            assert_eq!(
                store.get("default-state").await.unwrap().value,
                if committed {
                    source.value.clone()
                } else {
                    json!({"port": 3112})
                }
            );
            if !committed {
                assert_eq!(
                    std::fs::read(adapter.entry_path("default-state")).unwrap(),
                    before
                );
            }
            *adapter.migration_failure.lock().unwrap() = None;
            store.migrate("state", "default-state").await.unwrap();
            assert!(store.get("state").await.is_none());
            let target = adapter.entry_path("default-state");
            let bytes = std::fs::read(&target).unwrap();
            let modified = std::fs::metadata(&target).unwrap().modified().unwrap();
            let count = std::fs::read_dir(dir.path()).unwrap().count();
            assert_eq!(
                store
                    .migrate("state", "default-state")
                    .await
                    .unwrap()
                    .action,
                MigrateAction::Preserved
            );
            assert_eq!(std::fs::read(&target).unwrap(), bytes);
            assert_eq!(
                std::fs::metadata(&target).unwrap().modified().unwrap(),
                modified
            );
            assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), count);
            let reloaded = FsAdapter::new(Some(json!({"directory": dir.path()})))
                .await
                .unwrap();
            assert_eq!(reloaded.list().await.unwrap().len(), 1);
            assert_eq!(
                reloaded.get("default-state").await.unwrap().unwrap().value,
                source.value
            );
        }
    }

    #[tokio::test]
    async fn migration_preserves_top_level_false_zero_and_null() {
        for value in [json!(false), json!(0), Value::Null] {
            let dir = temp_dir();
            let config = Some(json!({ "directory": dir.path() }));
            let adapter = FsAdapter::new(config.clone()).await.unwrap();
            let mut entry = sample_entry("old");
            entry.value = value.clone();
            adapter.register(entry).await.unwrap();
            assert_eq!(
                adapter
                    .migrate("old", "new")
                    .await
                    .unwrap()
                    .entry
                    .unwrap()
                    .value,
                value
            );
            let reloaded = FsAdapter::new(config).await.unwrap();
            assert_eq!(reloaded.get("new").await.unwrap().unwrap().value, value);
        }
    }

    #[tokio::test]
    async fn migration_archives_source_and_replaces_target_even_if_null() {
        let dir = temp_dir();
        let adapter = FsAdapter::new(Some(json!({ "directory": dir.path() })))
            .await
            .unwrap();
        adapter.register(sample_entry("old")).await.unwrap();
        let mut target = sample_entry("new");
        target.value = Value::Null;
        adapter.register(target).await.unwrap();
        let original = std::fs::read(adapter.entry_path("old")).unwrap();
        assert_eq!(
            adapter.migrate("old", "new").await.unwrap().action,
            MigrateAction::Migrated
        );
        assert!(!adapter.entry_path("old").exists());
        assert_eq!(
            std::fs::read(dir.path().join("old.yaml.bak")).unwrap(),
            original
        );
        assert_eq!(
            adapter.get("new").await.unwrap().unwrap().value,
            json!({"port": 3112})
        );
        assert_eq!(
            adapter.migrate("new", "new").await.unwrap().action,
            MigrateAction::Preserved
        );
    }

    #[tokio::test]
    async fn migration_failures_leave_recoverable_data_and_truthful_caches() {
        use crate::workers::configuration::store::ConfigurationStore;
        for stage in ["write", "publish", "backup", "delete"] {
            let dir = temp_dir();
            let adapter = Arc::new(
                FsAdapter::new(Some(json!({ "directory": dir.path() })))
                    .await
                    .unwrap(),
            );
            adapter.register(sample_entry("old")).await.unwrap();
            let original = std::fs::read(adapter.entry_path("old")).unwrap();
            let store = ConfigurationStore::new(adapter.clone());
            store.prime_from_adapter().await.unwrap();
            store
                .set_memory("old", json!({"port": 4242}))
                .await
                .unwrap();
            store
                .set_memory("new", json!({"port": 9999}))
                .await
                .unwrap();
            *adapter.migration_failure.lock().unwrap() = Some(stage);
            assert!(store.migrate("old", "new").await.is_err(), "{stage}");
            assert_eq!(std::fs::read(adapter.entry_path("old")).unwrap(), original);
            assert_eq!(
                store.get("old").await.unwrap().value,
                json!({ "port": 3112 })
            );
            let published = stage == "backup" || stage == "delete";
            assert_eq!(
                store.get_active("old").await.unwrap().value,
                json!({"port": 4242}),
                "failed migration must preserve source memory: {stage}"
            );
            assert_eq!(
                store.get_active("new").await.unwrap().value,
                json!({"port": 9999}),
                "failed migration must preserve destination memory: {stage}"
            );
            assert_eq!(store.get("new").await.is_some(), published);
            assert_eq!(adapter.entry_path("new").exists(), published);
            assert_eq!(
                std::fs::read_dir(dir.path()).unwrap().count(),
                if stage == "delete" {
                    3
                } else if published {
                    2
                } else {
                    1
                }
            );
            *adapter.migration_failure.lock().unwrap() = None;
            assert_eq!(
                store.migrate("old", "new").await.unwrap().action,
                MigrateAction::Migrated
            );
            assert!(store.get_active("old").await.is_none());
            assert_eq!(
                store.get_active("new").await.unwrap().value,
                json!({"port": 4242})
            );
            assert_eq!(
                adapter.get("new").await.unwrap().unwrap().value,
                json!({"port": 3112}),
                "retry must not persist the runtime value"
            );
        }
    }

    #[tokio::test]
    async fn migration_missing_is_a_noop_and_invalid_source_never_becomes_first_boot() {
        let dir = temp_dir();
        let adapter = FsAdapter::new(Some(json!({ "directory": dir.path() })))
            .await
            .unwrap();
        assert_eq!(
            adapter.migrate("old", "new").await.unwrap().action,
            MigrateAction::Missing
        );
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
        std::fs::write(adapter.entry_path("old"), "invalid: [").unwrap();
        assert!(adapter.migrate("old", "new").await.is_err());
        assert!(!adapter.entry_path("new").exists());
    }

    #[tokio::test]
    async fn migration_accepts_destination_id_in_legacy_file_but_rejects_unrelated_ids() {
        use crate::workers::configuration::store::ConfigurationStore;
        for target_exists in [false, true] {
            let dir = temp_dir();
            let config = Some(json!({"directory": dir.path()}));
            let adapter = Arc::new(FsAdapter::new(config.clone()).await.unwrap());
            if target_exists {
                adapter
                    .register(sample_entry("default-state"))
                    .await
                    .unwrap();
            }
            let mut source = sample_entry("default-state");
            source.value = json!({"raw": "${TOKEN}", "enabled": false, "zero": 0, "empty": null});
            source.metadata = Some(json!({"manual": true}));
            let original = serde_yaml::to_string(&source).unwrap();
            std::fs::write(dir.path().join("state.yaml"), &original).unwrap();
            let store = ConfigurationStore::new(adapter.clone());
            store.prime_from_adapter().await.unwrap();
            store.migrate("state", "default-state").await.unwrap();
            assert!(store.get("state").await.is_none());
            assert_eq!(
                store.get("default-state").await.unwrap().value,
                source.value
            );
            assert_eq!(
                std::fs::read_to_string(dir.path().join("state.yaml.bak")).unwrap(),
                original
            );
            assert!(!dir.path().join("state.yaml").exists());
            let reloaded = FsAdapter::new(config).await.unwrap();
            let restored = reloaded.get("default-state").await.unwrap().unwrap();
            assert_eq!(restored.value, source.value);
            assert_eq!(restored.metadata, source.metadata);
            assert_eq!(
                store
                    .migrate("state", "default-state")
                    .await
                    .unwrap()
                    .action,
                MigrateAction::Preserved
            );
            source.id = "unrelated".into();
            std::fs::write(
                dir.path().join("state.yaml"),
                serde_yaml::to_string(&source).unwrap(),
            )
            .unwrap();
            assert!(store.migrate("state", "default-state").await.is_err());
            assert_eq!(
                std::fs::read_to_string(dir.path().join("state.yaml.bak")).unwrap(),
                original
            );
        }
    }

    #[tokio::test]
    async fn backups_are_ignored_on_load_watch_and_legacy_directory_migration() {
        let dir = temp_dir();
        let legacy = temp_dir();
        let yaml = serde_yaml::to_string(&sample_entry("state")).unwrap();
        for name in ["state.yaml.bak", "state.bak.yaml", "state.bkup.yaml"] {
            std::fs::write(dir.path().join(name), &yaml).unwrap();
            std::fs::write(legacy.path().join(name), &yaml).unwrap();
        }
        FsAdapter::migrate_dir(legacy.path(), dir.path()).await;
        assert_eq!(std::fs::read_dir(legacy.path()).unwrap().count(), 3);
        let adapter = FsAdapter::new(Some(json!({"directory": dir.path()})))
            .await
            .unwrap();
        assert!(adapter.list().await.unwrap().is_empty());
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        adapter.watch(tx).await.unwrap();
        for name in ["state.yaml.bak", "state.bak.yaml", "state.bkup.yaml"] {
            std::fs::write(dir.path().join(name), &yaml).unwrap();
        }
        assert!(
            tokio::time::timeout(Duration::from_millis(1200), rx.recv())
                .await
                .is_err()
        );
        assert!(adapter.list().await.unwrap().is_empty());
        adapter.destroy().await.unwrap();
    }

    #[tokio::test]
    async fn register_and_get_round_trip() {
        let dir = temp_dir();
        let adapter = FsAdapter::new(Some(json!({ "directory": dir.path().to_str().unwrap() })))
            .await
            .unwrap();

        let entry = sample_entry("iii-stream");
        let outcome = adapter.register(entry.clone()).await.unwrap();
        assert_eq!(outcome.kind, RegisterKind::Created);
        let read = adapter.get("iii-stream").await.unwrap().unwrap();
        assert_eq!(read.value, entry.value);

        let path = dir.path().join("iii-stream.yaml");
        assert!(path.exists(), "yaml file should be created on disk");

        let contents = tokio::fs::read_to_string(&path).await.unwrap();
        assert!(
            !contents.contains("schema"),
            "schema must not be persisted to disk; got:\n{contents}"
        );
        assert!(contents.contains("port"), "value must be persisted");
    }

    #[tokio::test]
    async fn second_register_replaces() {
        let dir = temp_dir();
        let adapter = FsAdapter::new(Some(json!({ "directory": dir.path().to_str().unwrap() })))
            .await
            .unwrap();

        adapter.register(sample_entry("iii-stream")).await.unwrap();
        let mut updated = sample_entry("iii-stream");
        updated.value = json!({ "port": 9999 });
        let outcome = adapter.register(updated.clone()).await.unwrap();
        assert_eq!(outcome.kind, RegisterKind::Replaced);
    }

    #[tokio::test]
    async fn set_updates_value_and_returns_old() {
        let dir = temp_dir();
        let adapter = FsAdapter::new(Some(json!({ "directory": dir.path().to_str().unwrap() })))
            .await
            .unwrap();
        adapter.register(sample_entry("iii-stream")).await.unwrap();

        let outcome = adapter
            .set("iii-stream", json!({ "port": 4242 }))
            .await
            .unwrap();
        assert_eq!(outcome.old_value, Some(json!({ "port": 3112 })));
        assert_eq!(outcome.entry.value, json!({ "port": 4242 }));
    }

    #[tokio::test]
    async fn set_unknown_id_returns_error() {
        let dir = temp_dir();
        let adapter = FsAdapter::new(Some(json!({ "directory": dir.path().to_str().unwrap() })))
            .await
            .unwrap();
        let err = adapter.set("missing", json!({})).await.unwrap_err();
        assert!(err.to_string().contains("not registered"));
    }

    #[tokio::test]
    async fn delete_removes_file_and_cache() {
        let dir = temp_dir();
        let adapter = FsAdapter::new(Some(json!({ "directory": dir.path().to_str().unwrap() })))
            .await
            .unwrap();
        adapter.register(sample_entry("iii-stream")).await.unwrap();
        let removed = adapter.delete("iii-stream").await.unwrap();
        assert!(removed.is_some());
        assert!(adapter.get("iii-stream").await.unwrap().is_none());
        assert!(!dir.path().join("iii-stream.yaml").exists());
    }

    #[tokio::test]
    async fn list_returns_every_registered_entry() {
        let dir = temp_dir();
        let adapter = FsAdapter::new(Some(json!({ "directory": dir.path().to_str().unwrap() })))
            .await
            .unwrap();
        adapter.register(sample_entry("a")).await.unwrap();
        adapter.register(sample_entry("b")).await.unwrap();
        let mut listed: Vec<String> = adapter
            .list()
            .await
            .unwrap()
            .into_iter()
            .map(|e| e.id)
            .collect();
        listed.sort();
        assert_eq!(listed, vec!["a".to_string(), "b".to_string()]);
    }

    #[tokio::test]
    async fn loading_existing_directory_picks_up_yaml_files() {
        let dir = temp_dir();
        let entry = sample_entry("preexisting");
        let yaml = serde_yaml::to_string(&entry).unwrap();
        tokio::fs::write(dir.path().join("preexisting.yaml"), yaml)
            .await
            .unwrap();

        let adapter = FsAdapter::new(Some(json!({ "directory": dir.path().to_str().unwrap() })))
            .await
            .unwrap();
        let read = adapter.get("preexisting").await.unwrap().unwrap();
        assert_eq!(read.value, entry.value);
    }

    #[tokio::test]
    async fn loading_schemaless_file_defaults_schema_to_null() {
        let dir = temp_dir();
        // A value-only file (no `schema:` key) is exactly what `write_entry`
        // now produces; loading it must default schema to null, not error.
        let yaml = "id: noschema\nname: No Schema\ndescription: test\nvalue:\n  port: 3112\n";
        tokio::fs::write(dir.path().join("noschema.yaml"), yaml)
            .await
            .unwrap();

        let adapter = FsAdapter::new(Some(json!({ "directory": dir.path().to_str().unwrap() })))
            .await
            .unwrap();
        let read = adapter.get("noschema").await.unwrap().unwrap();
        assert!(
            read.schema.is_null(),
            "missing schema should default to null"
        );
        assert_eq!(read.value, json!({ "port": 3112 }));
    }

    #[tokio::test]
    async fn watcher_emits_registered_event_on_external_create() {
        let dir = temp_dir();
        let adapter = FsAdapter::new(Some(json!({ "directory": dir.path().to_str().unwrap() })))
            .await
            .unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        adapter.watch(tx).await.unwrap();

        let entry = sample_entry("external");
        let yaml = serde_yaml::to_string(&entry).unwrap();
        tokio::fs::write(dir.path().join("external.yaml"), yaml)
            .await
            .unwrap();

        let evt = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("watcher should report an event")
            .expect("channel closed");
        match evt {
            ExternalChange::Registered(e) => assert_eq!(e.id, "external"),
            other => panic!("unexpected change: {:?}", other),
        }
    }

    #[tokio::test]
    async fn watcher_carries_cached_schema_forward_on_external_update() {
        let dir = temp_dir();
        let adapter = FsAdapter::new(Some(json!({ "directory": dir.path().to_str().unwrap() })))
            .await
            .unwrap();
        // Register so the adapter cache holds the real schema; the file on disk
        // is value-only (write_entry drops schema).
        adapter.register(sample_entry("watched")).await.unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        adapter.watch(tx).await.unwrap();

        // External edit changing only the value, in the value-only on-disk format.
        let edited =
            "id: watched\nname: watched display\ndescription: test\nvalue:\n  port: 9999\n";
        tokio::fs::write(dir.path().join("watched.yaml"), edited)
            .await
            .unwrap();

        let evt = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("watcher should report an event")
            .expect("channel closed");
        match evt {
            ExternalChange::Updated { entry } => {
                assert_eq!(entry.value, json!({ "port": 9999 }));
                // Schema is absent on disk but must be carried forward from cache,
                // not blanked to null — and the value edit must fire exactly one
                // Updated event (schema is no longer part of the diff).
                assert_eq!(
                    entry.schema,
                    json!({ "type": "object" }),
                    "cached schema must survive an external value edit"
                );
            }
            other => panic!("expected Updated, got {:?}", other),
        }
    }

    #[tokio::test]
    async fn internal_set_does_not_echo_through_watcher() {
        // An internal `set` writes the file AND updates the adapter cache, so
        // the watcher's diff sees disk == cache and emits nothing. This is what
        // stops a save → reload → save loop. (An *external* edit, where the
        // cache is stale relative to disk, still fires — see the tests above.)
        let dir = temp_dir();
        let adapter = FsAdapter::new(Some(json!({ "directory": dir.path().to_str().unwrap() })))
            .await
            .unwrap();
        adapter.register(sample_entry("looptest")).await.unwrap();

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        adapter.watch(tx).await.unwrap();

        adapter
            .set("looptest", json!({ "port": 4242 }))
            .await
            .unwrap();

        // Well past the 500ms debounce: the self-write must not surface as an
        // external change.
        let echoed = tokio::time::timeout(Duration::from_millis(1500), rx.recv()).await;
        assert!(
            echoed.is_err(),
            "an internal set must not echo back through the watcher (would loop)"
        );
    }

    #[tokio::test]
    async fn internal_write_during_watcher_reconcile_does_not_restore_stale_snapshot() {
        let dir = temp_dir();
        let adapter = FsAdapter::new(Some(json!({ "directory": dir.path().to_str().unwrap() })))
            .await
            .unwrap();
        adapter.register(sample_entry("race")).await.unwrap();

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        adapter.watch(tx).await.unwrap();

        // Keep the cache locked while the watcher handles a file event. The
        // watcher must take this lock before reading the directory; otherwise,
        // it can retain the old disk value and restore it after this simulated
        // internal write updates both disk and cache.
        let mut cache = adapter.cache.write().await;
        let current = cache.get("race").unwrap().clone();
        adapter.write_entry(&current).await.unwrap();
        tokio::time::sleep(Duration::from_millis(750)).await;

        let mut updated = current;
        updated.value = json!({ "port": 4242 });
        adapter.write_entry(&updated).await.unwrap();
        cache.insert(updated.id.clone(), updated);
        drop(cache);

        let echoed = tokio::time::timeout(Duration::from_millis(1500), rx.recv()).await;
        assert!(
            echoed.is_err(),
            "the watcher must not restore a snapshot read before an internal write"
        );
    }

    #[tokio::test]
    async fn migrate_dir_moves_yaml_entries_and_ignores_others() {
        let legacy = temp_dir();
        let target = temp_dir();
        let stream = "id: iii-stream\nvalue:\n  port: 1\n";
        tokio::fs::write(legacy.path().join("iii-stream.yaml"), stream)
            .await
            .unwrap();
        tokio::fs::write(legacy.path().join("iii-http.yaml"), "id: iii-http\n")
            .await
            .unwrap();
        // A non-yaml file must be left behind.
        tokio::fs::write(legacy.path().join("notes.txt"), "ignore me")
            .await
            .unwrap();

        FsAdapter::migrate_dir(legacy.path(), target.path()).await;

        assert!(target.path().join("iii-stream.yaml").exists());
        assert!(target.path().join("iii-http.yaml").exists());
        assert_eq!(
            tokio::fs::read_to_string(target.path().join("iii-stream.yaml"))
                .await
                .unwrap(),
            stream,
            "content must be preserved across the move"
        );
        // Moved, not copied.
        assert!(!legacy.path().join("iii-stream.yaml").exists());
        assert!(!legacy.path().join("iii-http.yaml").exists());
        // Non-yaml left untouched in the legacy folder.
        assert!(!target.path().join("notes.txt").exists());
        assert!(legacy.path().join("notes.txt").exists());
    }

    #[tokio::test]
    async fn migrate_dir_skips_conflicts_and_keeps_legacy_copy() {
        let legacy = temp_dir();
        let target = temp_dir();
        tokio::fs::write(
            legacy.path().join("iii-stream.yaml"),
            "id: iii-stream\nvalue:\n  port: 1\n",
        )
        .await
        .unwrap();
        tokio::fs::write(legacy.path().join("iii-http.yaml"), "id: iii-http\n")
            .await
            .unwrap();
        // The new location already has a file with the same name (different
        // content): the migration of THAT file must be skipped (WARNING).
        let existing = "id: iii-stream\nvalue:\n  port: 999\n";
        tokio::fs::write(target.path().join("iii-stream.yaml"), existing)
            .await
            .unwrap();

        FsAdapter::migrate_dir(legacy.path(), target.path()).await;

        // Conflict: target keeps its own content; legacy copy is left in place.
        assert_eq!(
            tokio::fs::read_to_string(target.path().join("iii-stream.yaml"))
                .await
                .unwrap(),
            existing,
            "a conflicting file must not be overwritten"
        );
        assert!(
            legacy.path().join("iii-stream.yaml").exists(),
            "the conflicting legacy copy is kept for the operator to reconcile"
        );
        // The non-conflicting file still migrates.
        assert!(target.path().join("iii-http.yaml").exists());
        assert!(!legacy.path().join("iii-http.yaml").exists());
    }

    #[tokio::test]
    async fn migrate_dir_is_a_noop_when_legacy_absent() {
        let target = temp_dir();
        let legacy = target.path().join("nonexistent-legacy");
        // Must not panic or create anything.
        FsAdapter::migrate_dir(&legacy, target.path()).await;
        assert!(
            tokio::fs::read_dir(target.path())
                .await
                .unwrap()
                .next_entry()
                .await
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn id_from_path_extracts_stem() {
        assert_eq!(
            FsAdapter::id_from_path(Path::new("/tmp/iii-stream.yaml")),
            Some("iii-stream".to_string())
        );
        assert_eq!(FsAdapter::id_from_path(Path::new("/tmp/no_ext")), None);
        assert_eq!(FsAdapter::id_from_path(Path::new("/tmp/.yaml")), None);
    }

    /// Contents that keep `<id>.yaml` from being a configuration entry. Each
    /// holds the secret an error must not repeat.
    const SECRET: &str = "hunter2-secret";
    fn unreadable_contents() -> Vec<(&'static str, Vec<u8>)> {
        let head = "id: broken\nname: n\ndescription: d\n";
        vec![
            (
                "invalid YAML",
                format!("{head}value:\n  token: {SECRET}\n  port: [45112\n").into_bytes(),
            ),
            ("empty", Vec::new()),
            ("a comment only", format!("# {SECRET}\n").into_bytes()),
            ("a scalar", SECRET.as_bytes().to_vec()),
            ("a list", format!("- {SECRET}\n").into_bytes()),
            (
                "a required field missing",
                format!("id: broken\nvalue: {SECRET}\n").into_bytes(),
            ),
            (
                "a field of the wrong type",
                format!("id: broken\nname: [{SECRET}]\ndescription: d\nvalue: 1\n").into_bytes(),
            ),
            (
                "no value key",
                format!("{head}Value:\n  token: {SECRET}\n").into_bytes(),
            ),
            ("cut short before the value", head.as_bytes().to_vec()),
            (
                "a value that lost its indentation",
                format!("{head}value:\ntoken: {SECRET}\n").into_bytes(),
            ),
            (
                "a line of the value that lost its indentation",
                format!("{head}value:\n  port: 1\ntoken: {SECRET}\n").into_bytes(),
            ),
            (
                "another id inside",
                format!("id: other\nname: n\ndescription: d\nvalue: {SECRET}\n").into_bytes(),
            ),
            (
                "not UTF-8",
                [head.as_bytes(), b"value: \xff\xfe\n"].concat(),
            ),
        ]
    }

    async fn adapter_in(dir: &Path) -> FsAdapter {
        FsAdapter::new(Some(json!({ "directory": dir })))
            .await
            .unwrap()
    }

    /// Every operation on `broken` answers an error that names its file, and
    /// not what is in it.
    async fn assert_refused(adapter: &FsAdapter, what: &str) {
        let errors = [
            ("get", adapter.get("broken").await.err()),
            (
                "register",
                adapter.register(sample_entry("broken")).await.err(),
            ),
            ("set", adapter.set("broken", json!(1)).await.err()),
            ("delete", adapter.delete("broken").await.err()),
            (
                "migrate from",
                adapter.migrate("broken", "elsewhere").await.err(),
            ),
            (
                "migrate to",
                adapter.migrate("source", "broken").await.err(),
            ),
            (
                "migrate onto itself",
                adapter.migrate("broken", "broken").await.err(),
            ),
        ];
        for (operation, error) in errors {
            let error = error
                .unwrap_or_else(|| panic!("{operation} must refuse a file with {what}"))
                .to_string();
            assert!(
                error.contains("broken.yaml") && error.contains("repair"),
                "{operation}, {what}: {error}"
            );
            assert!(!error.contains(SECRET), "{operation}, {what}: {error}");
        }
    }

    #[tokio::test]
    async fn an_unreadable_file_is_an_error_and_is_never_replaced() {
        for (what, content) in unreadable_contents() {
            let dir = temp_dir();
            let path = dir.path().join("broken.yaml");
            std::fs::write(&path, &content).unwrap();
            let adapter = adapter_in(dir.path()).await;
            adapter.register(sample_entry("source")).await.unwrap();

            assert_refused(&adapter, what).await;

            assert_eq!(std::fs::read(&path).unwrap(), content, "{what}");
            assert!(dir.path().join("source.yaml").exists(), "{what}");
            assert!(!dir.path().join("elsewhere.yaml").exists(), "{what}");
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_file_that_cannot_be_opened_is_an_error_and_is_never_replaced() {
        use std::os::unix::fs::PermissionsExt;

        // No permission to read it. Root reads it all the same.
        let dir = temp_dir();
        let path = dir.path().join("broken.yaml");
        let content = serde_yaml::to_string(&sample_entry("broken")).unwrap();
        std::fs::write(&path, &content).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
        if std::fs::read(&path).is_err() {
            let adapter = adapter_in(dir.path()).await;
            adapter.register(sample_entry("source")).await.unwrap();
            assert_refused(&adapter, "no read permission").await;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
            assert_eq!(std::fs::read_to_string(&path).unwrap(), content);
            assert_eq!(
                adapter.get("broken").await.unwrap().unwrap().value,
                json!({ "port": 3112 })
            );
        }

        // A link whose target is not there, such as a volume not mounted yet.
        let dir = temp_dir();
        let path = dir.path().join("broken.yaml");
        std::os::unix::fs::symlink(dir.path().join("missing"), &path).unwrap();
        let adapter = adapter_in(dir.path()).await;
        adapter.register(sample_entry("source")).await.unwrap();
        assert_refused(&adapter, "a dangling link").await;
        assert!(path.is_symlink());

        // A directory: what a container runtime makes of a missing bind mount.
        let dir = temp_dir();
        let path = dir.path().join("broken.yaml");
        std::fs::create_dir(&path).unwrap();
        let adapter = adapter_in(dir.path()).await;
        adapter.register(sample_entry("source")).await.unwrap();
        assert_refused(&adapter, "a directory").await;
        assert!(path.is_dir());
    }

    /// No watcher here: each call looks at the disk itself.
    #[tokio::test]
    async fn a_repaired_or_removed_file_works_without_a_restart() {
        let dir = temp_dir();
        let path = dir.path().join("broken.yaml");
        std::fs::write(&path, "port: [45112").unwrap();
        let adapter = adapter_in(dir.path()).await;
        assert!(adapter.get("broken").await.is_err());

        std::fs::write(
            &path,
            serde_yaml::to_string(&sample_entry("broken")).unwrap(),
        )
        .unwrap();
        let repaired = adapter.get("broken").await.unwrap().expect("repaired");
        assert_eq!(repaired.value, json!({ "port": 3112 }));

        std::fs::write(&path, "port: [45112").unwrap();
        assert!(adapter.get("broken").await.is_err());
        std::fs::remove_file(&path).unwrap();
        assert!(adapter.get("broken").await.unwrap().is_none());
        assert!(adapter.delete("broken").await.unwrap().is_none());
        adapter.register(sample_entry("broken")).await.unwrap();
        assert!(path.exists());
    }

    #[tokio::test]
    async fn the_watcher_reports_a_repaired_file_as_registered() {
        let dir = temp_dir();
        let path = dir.path().join("broken.yaml");
        std::fs::write(&path, "port: [45112").unwrap();
        let adapter = adapter_in(dir.path()).await;
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        adapter.watch(tx).await.unwrap();

        std::fs::write(
            &path,
            serde_yaml::to_string(&sample_entry("broken")).unwrap(),
        )
        .unwrap();
        let change = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("an event")
            .expect("an open channel");
        assert!(
            matches!(&change, ExternalChange::Registered(entry) if entry.id == "broken"),
            "{change:?}"
        );
    }

    /// Also what the watcher sees of a file somebody is still writing.
    #[tokio::test]
    async fn a_file_that_breaks_while_running_keeps_its_value() {
        let dir = temp_dir();
        let adapter = adapter_in(dir.path()).await;
        adapter.register(sample_entry("broken")).await.unwrap();
        let path = dir.path().join("broken.yaml");
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        adapter.watch(tx).await.unwrap();

        for (what, content) in unreadable_contents() {
            std::fs::write(&path, &content).unwrap();
            // The file "another id inside" also adds the entry `other`.
            while let Ok(change) = tokio::time::timeout(Duration::from_millis(900), rx.recv()).await
            {
                assert_eq!(change.expect("an open channel").id(), "other", "{what}");
            }
            assert_eq!(
                adapter.get("broken").await.unwrap().expect(what).value,
                json!({ "port": 3112 })
            );
            // Nothing writes over it meanwhile.
            assert!(
                adapter.register(sample_entry("broken")).await.is_err(),
                "{what}"
            );
            assert!(adapter.set("broken", json!(1)).await.is_err(), "{what}");
            assert!(adapter.delete("broken").await.is_err(), "{what}");
            assert!(adapter.migrate("broken", "elsewhere").await.is_err());
            assert_eq!(std::fs::read(&path).unwrap(), content, "{what}");
        }

        let mut repaired = sample_entry("broken");
        repaired.schema = Value::Null;
        repaired.value = json!({ "port": 4242 });
        std::fs::write(&path, serde_yaml::to_string(&repaired).unwrap()).unwrap();
        let updated = loop {
            let change = tokio::time::timeout(Duration::from_secs(5), rx.recv())
                .await
                .expect("an event")
                .expect("an open channel");
            if change.id() == "broken" {
                break change;
            }
        };
        match updated {
            ExternalChange::Updated { entry } => {
                assert_eq!(entry.value, json!({ "port": 4242 }));
                assert_eq!(entry.schema, json!({ "type": "object" }));
            }
            other => panic!("expected Updated, got {other:?}"),
        }
    }

    /// A copy of a file keeps the id it was made with. The file named after the
    /// id decides, whether it can be read or not.
    #[tokio::test]
    async fn a_copy_never_stands_in_for_the_file_of_the_id() {
        let mut copy = sample_entry("broken");
        copy.value = json!({ "port": 1 });
        let copy = serde_yaml::to_string(&copy).unwrap();
        let real = serde_yaml::to_string(&sample_entry("broken")).unwrap();

        // Several copies, so that the order of the directory cannot hide it.
        let dir = temp_dir();
        for n in 0..8 {
            std::fs::write(dir.path().join(format!("copy-{n}.yaml")), &copy).unwrap();
        }
        std::fs::write(dir.path().join("broken.yaml"), &real).unwrap();
        let adapter = adapter_in(dir.path()).await;
        assert_eq!(
            adapter.get("broken").await.unwrap().unwrap().value,
            json!({ "port": 3112 })
        );

        std::fs::write(dir.path().join("broken.yaml"), "port: [45112").unwrap();
        let adapter = adapter_in(dir.path()).await;
        assert!(adapter.get("broken").await.is_err());

        // Without a file of its own, the id is still found in the copy.
        std::fs::remove_file(dir.path().join("broken.yaml")).unwrap();
        let adapter = adapter_in(dir.path()).await;
        assert_eq!(
            adapter.get("broken").await.unwrap().unwrap().value,
            json!({ "port": 1 })
        );
    }

    /// `get` takes any id: one that is not a file name reads nothing.
    #[tokio::test]
    async fn an_id_that_is_not_a_file_name_reads_no_file() {
        let parent = temp_dir();
        let dir = parent.path().join("config");
        std::fs::create_dir(&dir).unwrap();
        std::fs::create_dir(dir.join("sub")).unwrap();
        for path in [parent.path().join("outside.yaml"), dir.join("sub/in.yaml")] {
            std::fs::write(path, "port: [45112").unwrap();
        }
        let adapter = adapter_in(&dir).await;
        let absolute = parent.path().join("outside").display().to_string();
        let long = "x".repeat(5000);
        for id in [
            "../outside",
            "sub/in",
            &absolute,
            "",
            ".",
            "..",
            "a\0b",
            &long,
            "my::worker",
        ] {
            assert!(adapter.get(id).await.unwrap().is_none(), "{id:?}");
        }

        // An id only a file made by hand can have is held to the same rule.
        std::fs::write(dir.join("my::worker.yaml"), "port: [45112").unwrap();
        assert!(adapter.get("my::worker").await.is_err());
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_file_whose_name_is_not_utf8_is_ignored() {
        use std::os::unix::ffi::OsStrExt;
        let dir = temp_dir();
        let name = std::ffi::OsStr::from_bytes(b"bro\xffken.yaml");
        std::fs::write(dir.path().join(name), "port: [45112").unwrap();
        let adapter = adapter_in(dir.path()).await;
        assert!(adapter.list().await.unwrap().is_empty());
        adapter.register(sample_entry("broken")).await.unwrap();
        assert_eq!(
            std::fs::read(dir.path().join(name)).unwrap(),
            b"port: [45112"
        );
    }

    /// The legacy folder's files move as they are. One that cannot move still
    /// holds its entry, so its id is not free.
    #[tokio::test]
    async fn a_legacy_file_is_never_taken_for_an_absent_one() {
        let (legacy, target) = (temp_dir(), temp_dir());
        std::fs::write(legacy.path().join("broken.yaml"), "port: [45112").unwrap();
        let left = FsAdapter::migrate_dir(legacy.path(), &target.path().join("missing")).await;
        let mut adapter = adapter_in(target.path()).await;
        adapter.left_behind = left;
        for error in [
            adapter.get("broken").await.err(),
            adapter.register(sample_entry("broken")).await.err(),
        ] {
            let error = error.expect("refused").to_string();
            assert!(error.contains("broken.yaml"), "{error}");
        }
        assert!(!target.path().join("broken.yaml").exists());

        FsAdapter::migrate_dir(legacy.path(), target.path()).await;
        assert!(!legacy.path().join("broken.yaml").exists());
        assert_eq!(
            std::fs::read(target.path().join("broken.yaml")).unwrap(),
            b"port: [45112"
        );
        assert!(adapter.get("broken").await.is_err());
        std::fs::remove_file(target.path().join("broken.yaml")).unwrap();
        adapter.register(sample_entry("broken")).await.unwrap();
    }

    /// `migrate` neither finds the source absent nor writes a second target.
    #[tokio::test]
    async fn migrate_refuses_an_id_whose_legacy_file_was_left_behind() {
        let (legacy, target) = (temp_dir(), temp_dir());
        let yaml = serde_yaml::to_string(&sample_entry("broken")).unwrap();
        std::fs::write(legacy.path().join("broken.yaml"), yaml).unwrap();
        let left = FsAdapter::migrate_dir(legacy.path(), &target.path().join("missing")).await;
        let mut adapter = adapter_in(target.path()).await;
        adapter.left_behind = left;
        adapter.register(sample_entry("source")).await.unwrap();
        for (from, to) in [
            ("broken", "elsewhere"),
            ("source", "broken"),
            ("broken", "broken"),
        ] {
            let error = adapter.migrate(from, to).await.expect_err("refused");
            assert!(error.to_string().contains("broken.yaml"), "{error}");
        }
        assert!(target.path().join("source.yaml").exists());
        assert!(!target.path().join("broken.yaml").exists());
    }

    /// A legacy folder that cannot be listed can hold any entry.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_legacy_folder_that_cannot_be_read_hides_no_file() {
        use std::os::unix::fs::PermissionsExt;

        for mode in [0o000, 0o300, 0o400] {
            let (legacy, target) = (temp_dir(), temp_dir());
            let yaml = serde_yaml::to_string(&sample_entry("broken")).unwrap();
            std::fs::write(legacy.path().join("broken.yaml"), yaml).unwrap();
            let set_mode = |mode| {
                std::fs::set_permissions(legacy.path(), std::fs::Permissions::from_mode(mode))
                    .unwrap()
            };
            set_mode(mode);
            // Root reads and moves it all the same.
            let left = FsAdapter::migrate_dir(legacy.path(), target.path()).await;
            let mut adapter = adapter_in(target.path()).await;
            adapter.left_behind = left;
            let read = adapter.get("broken").await;
            set_mode(0o700);
            if legacy.path().join("broken.yaml").exists() {
                let error = read.expect_err("refused").to_string();
                assert!(error.contains("broken.yaml"), "{mode:o}: {error}");
            }
        }
    }

    /// `./data` can be the closed volume of another program. Whether a legacy
    /// folder is in it is not known then, and no id is refused for it.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_closed_parent_of_the_legacy_folder_refuses_no_id() {
        use std::os::unix::fs::PermissionsExt;

        let (project, target) = (temp_dir(), temp_dir());
        let data = project.path().join("data");
        std::fs::create_dir(&data).unwrap();
        let set_mode =
            |mode| std::fs::set_permissions(&data, std::fs::Permissions::from_mode(mode)).unwrap();
        set_mode(0o000);
        let left = FsAdapter::migrate_dir(&data.join("configuration"), target.path()).await;
        let mut adapter = adapter_in(target.path()).await;
        adapter.left_behind = left;
        let read = adapter.get("new").await;
        let registered = adapter.register(sample_entry("new")).await;
        set_mode(0o700);
        assert!(read.expect("no entry, and no error").is_none());
        registered.expect("registered");
    }

    /// The registration at each start, and the one that gives a repaired file
    /// its schema again, change nothing in the file.
    #[tokio::test]
    async fn a_registration_that_changes_nothing_leaves_the_file_as_it_is() {
        let dir = temp_dir();
        let path = dir.path().join("kept.yaml");
        let mut entry = sample_entry("kept");
        // As the adapter writes it: the schema is not in the file.
        entry.schema = Value::Null;
        let yaml = format!("# by hand\n{}", serde_yaml::to_string(&entry).unwrap());
        std::fs::write(&path, &yaml).unwrap();
        let adapter = adapter_in(dir.path()).await;
        entry.schema = json!({ "type": "object", "title": "new" });
        adapter.register(entry.clone()).await.unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), yaml);
        assert_eq!(
            adapter.get("kept").await.unwrap().unwrap().schema,
            entry.schema
        );

        entry.description = "new".into();
        adapter.register(entry).await.unwrap();
        let written = std::fs::read_to_string(&path).unwrap();
        assert!(written.contains("description: new"), "{written}");
    }

    /// A registration that keeps the stored value does not undo an edit that
    /// the watcher has not seen yet.
    #[tokio::test]
    async fn a_registration_keeps_an_edit_the_watcher_has_not_seen() {
        let dir = temp_dir();
        let path = dir.path().join("edited.yaml");
        let adapter = adapter_in(dir.path()).await;
        adapter.register(sample_entry("edited")).await.unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        adapter.watch(tx).await.unwrap();

        let mut edited = sample_entry("edited");
        edited.value = json!({ "port": 4242 });
        edited.metadata = Some(json!({ "owner": "by hand" }));
        std::fs::write(&path, serde_yaml::to_string(&edited).unwrap()).unwrap();
        let mut refreshed = sample_entry("edited");
        refreshed.description = "new".into();
        adapter.register(refreshed).await.unwrap();

        let change = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("an event")
            .expect("an open channel");
        assert!(
            matches!(&change, ExternalChange::Updated { entry } if entry.value == edited.value),
            "{change:?}"
        );
        let stored: ConfigurationEntry =
            serde_yaml::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(stored.value, edited.value);
        assert_eq!(stored.metadata, edited.metadata);
        assert_eq!(stored.description, "new");

        // A new value replaces it, as before.
        std::fs::write(
            &path,
            serde_yaml::to_string(&sample_entry("edited")).unwrap(),
        )
        .unwrap();
        let mut replaced = sample_entry("edited");
        replaced.value = json!({ "port": 1 });
        adapter.register(replaced.clone()).await.unwrap();
        let stored: ConfigurationEntry =
            serde_yaml::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(stored.value, replaced.value);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn the_legacy_migration_does_not_replace_a_dangling_link() {
        let (legacy, target) = (temp_dir(), temp_dir());
        let yaml = serde_yaml::to_string(&sample_entry("linked")).unwrap();
        std::fs::write(legacy.path().join("linked.yaml"), yaml).unwrap();
        let link = target.path().join("linked.yaml");
        std::os::unix::fs::symlink(target.path().join("missing"), &link).unwrap();
        FsAdapter::migrate_dir(legacy.path(), target.path()).await;
        assert!(link.is_symlink());
        assert!(legacy.path().join("linked.yaml").exists());
    }
}
