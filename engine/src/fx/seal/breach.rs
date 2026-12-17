// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The breach table: the one fx state the engine persists. A sealed run that tried to
//! reach a destination outside its seal, or whose adapter lost events, breaches its
//! (namespace, worker): every function of the worker counts as Unknown, on every
//! connection, until a sealed start from a new package or the operator clears it.
//!
//! ```text
//!  page with refusals / dropped ─► record ─► write table ─► views (sync_fx_seal) ─► on-fx-breach
//!  ready, pre and post package both new ─► clear new-package ─┐
//!  engine::fx::clear-breach (operator) ─► clear operator ──────┴► write table ─► views
//!  unreadable table at start ─► kept aside, every worker breached until the operator clears it
//! ```

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use iii_sandbox_contract::{
    ContentDigest, FX_BREACH_NOT_PERSISTED, FxBreachClear, FxBreachClearReason, FxBreachEvent,
    FxBreachRecord, FxBreachSighting, FxBreachTable, FxBreachesRequest, FxBreachesResponse,
    ON_FX_BREACH, SealEvent,
};
use uuid::Uuid;

use super::WorkerKey;
use crate::engine::Engine;
use crate::protocol::{DEFAULT_NAMESPACE, ErrorBody};

const TABLE_VERSION: u32 = 1;
const CLEAR_BREACH: &str = "engine::fx::clear-breach";
const CLEARS_KEPT: usize = 64;

/// What one page adds to a breach.
#[derive(Debug, Clone)]
pub(crate) struct PageBreach {
    /// The package identities of the run: before the start, and after it when known.
    pub packages: Vec<ContentDigest>,
    pub events: Vec<SealEvent>,
    pub dropped: u64,
}

#[derive(Default)]
struct Book {
    table: FxBreachTable,
    /// Workers the operator cleared since the table became unreadable.
    exempt: HashSet<WorkerKey>,
    /// While the table is behind the memory: workers whose breach changed since, with why the
    /// table was not written.
    unwritten: HashMap<WorkerKey, String>,
}

impl Book {
    fn record_of(&self, namespace: &str, worker: &str) -> Option<usize> {
        self.table
            .breaches
            .iter()
            .position(|record| record.namespace == namespace && record.worker == worker)
    }

    fn is_breached(&self, namespace: &str, worker: &str) -> bool {
        self.record_of(namespace, worker).is_some() || self.unreadable_for(namespace, worker)
    }

    /// The table was unreadable at start, and no operator clear names the worker since.
    fn unreadable_for(&self, namespace: &str, worker: &str) -> bool {
        self.table.unreadable_since_ms.is_some()
            && !self
                .exempt
                .contains(&(namespace.to_owned(), worker.to_owned()))
    }

    fn push_clear(&mut self, clear: FxBreachClear) {
        let since = self.table.unreadable_since_ms;
        self.table.cleared.push(clear);
        // An operator clear since the table became unreadable is the worker's exemption:
        // it is never dropped.
        let keeps = |clear: &FxBreachClear| {
            since.is_some_and(|since| {
                clear.reason == FxBreachClearReason::Operator && clear.at_ms >= since
            })
        };
        while self.table.cleared.len() > CLEARS_KEPT {
            match self.table.cleared.iter().position(|clear| !keeps(clear)) {
                Some(oldest) => {
                    self.table.cleared.remove(oldest);
                }
                None => break,
            }
        }
    }
}

/// The breach table of the engine, and where it is written. Without a path (no Compose
/// bootstrap) it lives in memory only.
#[derive(Default)]
pub(crate) struct BreachBook {
    path: OnceLock<PathBuf>,
    book: Mutex<Book>,
    /// The unreadable table could not be kept aside: it is never written over.
    held: std::sync::atomic::AtomicBool,
    /// A write failed and the table could not be emptied either: it is readable and older
    /// than the memory, so a breach since its last write survives only until a restart.
    behind: std::sync::atomic::AtomicBool,
    /// Tests: every write to the table fails.
    #[cfg(test)]
    pub(crate) fail_writes: std::sync::atomic::AtomicBool,
    /// Tests: a write replaces the table, then fails (a folder sync that fails).
    #[cfg(test)]
    pub(crate) fail_after_writes: std::sync::atomic::AtomicBool,
    /// Tests: emptying the table fails too.
    #[cfg(test)]
    pub(crate) fail_empties: std::sync::atomic::AtomicBool,
    /// Tests: reading the table back after a failed write fails.
    #[cfg(test)]
    pub(crate) fail_reads: std::sync::atomic::AtomicBool,
    /// Tests: the folder sync after the table file is made empty fails.
    #[cfg(test)]
    pub(crate) fail_folder_syncs: std::sync::atomic::AtomicBool,
    /// Tests: an unreadable table cannot be kept aside.
    #[cfg(test)]
    pub(crate) fail_keep_asides: std::sync::atomic::AtomicBool,
}

pub(crate) fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as u64)
}

impl BreachBook {
    fn lock(&self) -> std::sync::MutexGuard<'_, Book> {
        self.book
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Reads the table at `path`, before any listener accepts. Missing: empty. Unreadable
    /// or corrupt: kept aside as `<path>.corrupt-<ms>`, and every worker counts as breached
    /// until the operator clears it. The unreadable file stays at `path` until the new
    /// table replaces it: a start after a failed write fails closed again. An empty file is
    /// what a failed write leaves (see [`Self::write`]).
    pub(crate) fn load(&self, path: &Path, now_ms: u64) {
        if self.path.set(path.to_path_buf()).is_err() {
            return;
        }
        let read = std::fs::read(path);
        let empty = read.as_ref().is_ok_and(Vec::is_empty);
        let table = match read {
            Ok(bytes) => serde_json::from_slice::<FxBreachTable>(&bytes)
                .ok()
                .filter(|table| table.version == TABLE_VERSION),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Some(FxBreachTable {
                version: TABLE_VERSION,
                ..FxBreachTable::default()
            }),
            Err(_) => None,
        };
        let mut book = self.lock();
        match table {
            Some(table) => {
                book.exempt = exemptions(&table);
                book.table = table;
            }
            None => {
                let aside = PathBuf::from(format!("{}.corrupt-{now_ms}", path.display()));
                let kept = keep_aside(path, &aside);
                #[cfg(test)]
                let kept = if self
                    .fail_keep_asides
                    .load(std::sync::atomic::Ordering::SeqCst)
                {
                    Err(std::io::Error::other(
                        "the test refuses to keep the table aside",
                    ))
                } else {
                    kept
                };
                tracing::error!(
                    path = %path.display(),
                    kept_as = %aside.display(),
                    kept = kept.is_ok(),
                    empty,
                    "The iii fx breach table is unreadable (empty when an earlier write failed): every worker counts as breached until the operator clears it with `iii call engine::fx::clear-breach --json '{{\"namespace\":\"<namespace>\",\"worker\":\"<worker>\"}}'`"
                );
                book.table = FxBreachTable {
                    version: TABLE_VERSION,
                    unreadable_since_ms: Some(now_ms),
                    ..FxBreachTable::default()
                };
                book.exempt.clear();
                if kept.is_err() {
                    self.held.store(true, std::sync::atomic::Ordering::SeqCst);
                } else if let Err(reason) = self.write(&book.table) {
                    tracing::error!(%reason, "The iii fx breach table could not be written");
                }
            }
        }
    }

    /// Writes `table` in place of the one on disk. When that fails, the table on disk is
    /// older than the memory: it is emptied in place, so the next start finds it unreadable
    /// and breaches every worker until the operator clears it (C8).
    fn write(&self, table: &FxBreachTable) -> Result<(), String> {
        let Some(path) = self.path.get() else {
            return Ok(());
        };
        if self.held.load(std::sync::atomic::Ordering::SeqCst) {
            // The table may be unreadable for a passing reason: the memory is ahead of it.
            self.behind.store(true, std::sync::atomic::Ordering::SeqCst);
            return Err(
                "the unreadable breach table could not be kept aside, so it is not written over"
                    .into(),
            );
        }
        let reason = match self.replace(path, table) {
            Ok(()) => {
                self.behind
                    .store(false, std::sync::atomic::Ordering::SeqCst);
                return Ok(());
            }
            Err(reason) => reason,
        };
        // A file that does not read as a table fails closed already. It can be the unreadable
        // table kept aside by a link, which emptying would empty too. Whether its name is
        // durable is as `behind` already says.
        match self.on_disk(path) {
            OnDisk::Table => {}
            OnDisk::NotATable => return Err(reason),
            OnDisk::Unread(error) => {
                self.behind.store(true, std::sync::atomic::Ordering::SeqCst);
                tracing::error!(
                    path = %path.display(),
                    code = ?error.raw_os_error(),
                    kind = %error.kind(),
                    %error,
                    "The iii fx breach table could not be written or read back: a breach since its last write survives only until the engine restarts"
                );
                return Err(format!(
                    "{reason}; the table could not be read back ({error}), so it is not emptied \
                     and a breach since its last write survives only until the engine restarts"
                ));
            }
        }
        match self.empty(path) {
            Ok(()) => {
                self.behind
                    .store(false, std::sync::atomic::Ordering::SeqCst);
                Err(format!(
                    "{reason}; the table was emptied, so at the next start every worker counts \
                     as breached until the operator clears each one with `iii call \
                     engine::fx::clear-breach --json \
                     '{{\"namespace\":\"<namespace>\",\"worker\":\"<worker>\"}}'`"
                ))
            }
            Err(error) => {
                self.behind.store(true, std::sync::atomic::Ordering::SeqCst);
                tracing::error!(
                    path = %path.display(),
                    code = ?error.raw_os_error(),
                    kind = %error.kind(),
                    %error,
                    "The iii fx breach table could not be written or emptied: a breach since its last write survives only until the engine restarts"
                );
                Err(format!(
                    "{reason}; the table could not be emptied durably either ({error}), so a \
                     breach since its last write survives only until the engine restarts"
                ))
            }
        }
    }

    fn replace(&self, path: &Path, table: &FxBreachTable) -> Result<(), String> {
        #[cfg(test)]
        if self.fail_writes.load(std::sync::atomic::Ordering::SeqCst) {
            return Err("the test refuses the write".into());
        }
        let bytes = serde_json::to_vec_pretty(table).map_err(|error| error.to_string())?;
        iii_compose::engine_update::record::write_atomically_with_mode(path, &bytes, Some(0o600))
            .map_err(|error| error.to_string())?;
        #[cfg(test)]
        if self
            .fail_after_writes
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            return Err("the test fails the write after the table is replaced".into());
        }
        Ok(())
    }

    /// Truncates the table at `path` in place: no folder write is needed, and a full disk
    /// gets its space back. A missing table is made empty. Either way its folder is synced:
    /// the name may be new, or come from a rename whose folder sync failed.
    fn empty(&self, path: &Path) -> std::io::Result<()> {
        #[cfg(test)]
        if self.fail_empties.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(std::io::Error::other("the test refuses to empty the table"));
        }
        let mut options = std::fs::OpenOptions::new();
        options.write(true).truncate(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        match options.open(path) {
            Ok(file) => file.sync_all()?,
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(error),
            Err(_) => options.create(true).open(path)?.sync_all()?,
        }
        self.sync_folder(path)
    }

    fn sync_folder(&self, path: &Path) -> std::io::Result<()> {
        #[cfg(test)]
        if self
            .fail_folder_syncs
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            return Err(std::io::Error::other("the test fails the folder sync"));
        }
        #[cfg(unix)]
        {
            // The folder of the file itself: the table may be a link.
            let path = std::fs::canonicalize(path)?;
            let folder = path
                .parent()
                .filter(|folder| !folder.as_os_str().is_empty())
                .unwrap_or(Path::new("."));
            std::fs::File::open(folder)?.sync_all()
        }
        #[cfg(not(unix))]
        {
            let _ = path;
            Ok(())
        }
    }

    pub(crate) fn is_breached(&self, namespace: &str, worker: &str) -> bool {
        self.lock().is_breached(namespace, worker)
    }

    /// `None` when (`namespace`, `worker`) is not breached; `Some(true)` while only the
    /// operator ends its breach (the table was unreadable at start).
    pub(crate) fn breach_of(&self, namespace: &str, worker: &str) -> Option<bool> {
        let book = self.lock();
        book.is_breached(namespace, worker)
            .then(|| book.unreadable_for(namespace, worker))
    }

    /// Adds `page` to the breach of (`namespace`, `worker`), in memory first, then in the
    /// table. Returns whether the worker was not breached before, and the write.
    pub(crate) fn record(
        &self,
        namespace: &str,
        worker: &str,
        page: &PageBreach,
        now_ms: u64,
    ) -> (bool, Result<(), String>) {
        let mut book = self.lock();
        let newly = !book.is_breached(namespace, worker);
        let index = match book.record_of(namespace, worker) {
            Some(index) => index,
            None => {
                book.table.breaches.push(FxBreachRecord {
                    namespace: namespace.to_owned(),
                    worker: worker.to_owned(),
                    packages: Vec::new(),
                    count: 0,
                    dropped: 0,
                    first: None,
                    last: None,
                    recorded_at_ms: now_ms,
                });
                book.table.breaches.len() - 1
            }
        };
        let record = &mut book.table.breaches[index];
        for package in &page.packages {
            if !record.packages.contains(package) {
                record.packages.push(package.clone());
            }
        }
        record.count += page.events.len() as u64;
        record.dropped += page.dropped;
        for event in &page.events {
            let sighting = FxBreachSighting {
                at_ms: event.at_ms,
                host: event.host.clone(),
                port: event.port,
            };
            record.first.get_or_insert_with(|| sighting.clone());
            record.last = Some(sighting);
        }
        record.recorded_at_ms = now_ms;
        let written = self.write(&book.table);
        if let Err(reason) = &written
            && self.behind.load(std::sync::atomic::Ordering::SeqCst)
        {
            book.unwritten
                .insert((namespace.to_owned(), worker.to_owned()), reason.clone());
        }
        self.forget_written(&mut book);
        (newly, written)
    }

    /// A table that is not behind the memory, written or failing closed, holds every breach.
    fn forget_written(&self, book: &mut Book) {
        if !self.behind.load(std::sync::atomic::Ordering::SeqCst) {
            book.unwritten.clear();
        }
    }

    /// Why the breach of (`namespace`, `worker`) is in memory only: a write failed and the
    /// table is still behind. Every page of the worker answers it, so a lost answer is never
    /// the only one.
    pub(crate) fn unwritten(&self, namespace: &str, worker: &str) -> Option<String> {
        // Under the lock, as every write: a page never reads past a write in flight. An entry
        // stays only while `behind` is true.
        let book = self.lock();
        book.record_of(namespace, worker)?;
        book.unwritten
            .get(&(namespace.to_owned(), worker.to_owned()))
            .cloned()
    }

    /// Why a new start of (`namespace`, `worker`) must wait: its breach is in memory only. The
    /// table is written again first, so the first write that goes through lets it start.
    pub(crate) fn unwritten_after_a_write(&self, namespace: &str, worker: &str) -> Option<String> {
        let mut book = self.lock();
        book.record_of(namespace, worker)?;
        let key = (namespace.to_owned(), worker.to_owned());
        book.unwritten.get(&key)?;
        let written = self.write(&book.table);
        if let Err(reason) = &written {
            tracing::error!(
                namespace,
                worker,
                %reason,
                "An iii fx breach table write before a sealed start failed"
            );
        }
        self.forget_written(&mut book);
        let reason = book.unwritten.get_mut(&key)?;
        if let Err(now) = written {
            *reason = now;
        }
        Some(reason.clone())
    }

    /// Ends the breach of (`namespace`, `worker`). The table is written first: a failed write
    /// changes nothing. Returns whether the worker was breached.
    pub(crate) fn clear(&self, clear: FxBreachClear) -> Result<bool, String> {
        let mut book = self.lock();
        self.clear_locked(&mut book, clear)
    }

    fn clear_locked(&self, book: &mut Book, clear: FxBreachClear) -> Result<bool, String> {
        if !book.is_breached(&clear.namespace, &clear.worker) {
            return Ok(false);
        }
        let mut next = Book {
            table: book.table.clone(),
            exempt: book.exempt.clone(),
            unwritten: HashMap::new(),
        };
        if let Some(index) = next.record_of(&clear.namespace, &clear.worker) {
            next.table.breaches.remove(index);
        }
        if clear.reason == FxBreachClearReason::Operator && next.table.unreadable_since_ms.is_some()
        {
            next.exempt
                .insert((clear.namespace.clone(), clear.worker.clone()));
        }
        next.push_clear(clear);
        let written = self.write(&next.table);
        self.forget_written(book);
        written?;
        next.unwritten = std::mem::take(&mut book.unwritten);
        *book = next;
        Ok(true)
    }

    /// Clears the breach for a sealed start whose packages, before and after, are both outside
    /// the breached set. A table that was unreadable knows no set: only the operator clears.
    pub(crate) fn clear_for_new_package(
        &self,
        namespace: &str,
        worker: &str,
        pre: &ContentDigest,
        post: &ContentDigest,
        now_ms: u64,
    ) -> Result<bool, String> {
        // One lock: a breach recorded meanwhile is never cleared by a check it did not see.
        let mut book = self.lock();
        let Some(index) = book.record_of(namespace, worker) else {
            return Ok(false);
        };
        if book.unreadable_for(namespace, worker) {
            return Ok(false);
        }
        let packages = &book.table.breaches[index].packages;
        if packages.contains(pre) || packages.contains(post) {
            return Ok(false);
        }
        self.clear_locked(
            &mut book,
            FxBreachClear {
                namespace: namespace.to_owned(),
                worker: worker.to_owned(),
                reason: FxBreachClearReason::NewPackage,
                package: Some(post.clone()),
                by: None,
                at_ms: now_ms,
            },
        )
    }

    /// The active breaches and the last clear of each worker, filtered.
    pub(crate) fn list(&self, request: &FxBreachesRequest) -> FxBreachesResponse {
        let book = self.lock();
        let wanted = |namespace: &str, worker: &str| {
            request
                .namespace
                .as_deref()
                .is_none_or(|ns| ns == namespace)
                && request.worker.as_deref().is_none_or(|name| name == worker)
        };
        let breaches = book
            .table
            .breaches
            .iter()
            .filter(|record| wanted(&record.namespace, &record.worker))
            .cloned()
            .collect();
        let mut clears: Vec<FxBreachClear> = Vec::new();
        for clear in book.table.cleared.iter().rev() {
            if wanted(&clear.namespace, &clear.worker)
                && !clears
                    .iter()
                    .any(|seen| seen.namespace == clear.namespace && seen.worker == clear.worker)
            {
                clears.push(clear.clone());
            }
        }
        clears.reverse();
        FxBreachesResponse {
            breaches,
            clears,
            unreadable_since_ms: book.table.unreadable_since_ms,
            not_persisted: self.behind.load(std::sync::atomic::Ordering::SeqCst),
        }
    }
}

/// A second name for the unreadable table at `path`, which stays in place: a link, or a
/// copy of its bytes (a symlink, or a file system without links).
fn keep_aside(path: &Path, aside: &Path) -> std::io::Result<()> {
    let plain = std::fs::symlink_metadata(path).is_ok_and(|meta| !meta.file_type().is_symlink());
    if plain && std::fs::hard_link(path, aside).is_ok() {
        return Ok(());
    }
    std::fs::copy(path, aside).map(drop)
}

/// The table file as a failed write finds it.
enum OnDisk {
    /// A table, or no file: the next start reads it, so it is emptied.
    Table,
    /// It does not read as a table: the next start fails closed already.
    NotATable,
    /// It cannot be read now: it is never emptied, and it may still read as a table.
    Unread(std::io::Error),
}

impl BreachBook {
    fn on_disk(&self, path: &Path) -> OnDisk {
        match self.read_back(path) {
            Ok(bytes) => {
                match serde_json::from_slice::<FxBreachTable>(&bytes)
                    .ok()
                    .filter(|table| table.version == TABLE_VERSION)
                {
                    Some(_) => OnDisk::Table,
                    None => OnDisk::NotATable,
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => OnDisk::Table,
            Err(error) => OnDisk::Unread(error),
        }
    }

    fn read_back(&self, path: &Path) -> std::io::Result<Vec<u8>> {
        #[cfg(test)]
        if self.fail_reads.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(std::io::Error::other("the test refuses the read"));
        }
        std::fs::read(path)
    }
}

fn exemptions(table: &FxBreachTable) -> HashSet<WorkerKey> {
    let Some(since) = table.unreadable_since_ms else {
        return HashSet::new();
    };
    table
        .cleared
        .iter()
        .filter(|clear| clear.reason == FxBreachClearReason::Operator && clear.at_ms >= since)
        .map(|clear| (clear.namespace.clone(), clear.worker.clone()))
        .collect()
}

/// Who calls `engine::fx::clear-breach`: the calling connection, or for an observer
/// activation the observing worker, with the session the call runs under.
pub(crate) struct BreachClearer {
    pub connection: Uuid,
    /// (namespace, name) of the worker, for an observing worker whose connection may be gone.
    pub worker: Option<(String, String)>,
    pub session: Option<std::sync::Arc<crate::workers::worker::rbac_session::Session>>,
}

#[cfg(test)]
impl BreachClearer {
    /// A caller known by its connection only, with no session.
    pub(crate) fn connection(connection: Uuid) -> Self {
        Self {
            connection,
            worker: None,
            session: None,
        }
    }
}

fn not_persisted(reason: String) -> ErrorBody {
    ErrorBody::new(
        FX_BREACH_NOT_PERSISTED,
        format!(
            "the breach is kept in memory, but the breach table could not be written ({reason}): stop the worker"
        ),
    )
}

fn clear_not_persisted(reason: String) -> ErrorBody {
    ErrorBody::new(
        FX_BREACH_NOT_PERSISTED,
        format!("the breach table could not be written ({reason}): the breach stays"),
    )
}

impl Engine {
    /// The views of every connection of (`namespace`, `worker`) read its breach again.
    fn fx_breach_changed(&self, namespace: &str, worker: &str) {
        let owners = self.worker_registry.fx_owners_of(namespace, worker);
        self.sync_fx_seal(namespace, &owners);
    }

    /// FX_BREACH_NOT_PERSISTED for a page of (`namespace`, `worker`) while its breach is in
    /// memory only, whatever the page holds.
    pub(crate) fn fx_breach_unwritten(&self, namespace: &str, worker: &str) -> Option<ErrorBody> {
        self.fx_seal
            .breaches
            .unwritten(namespace, worker)
            .map(not_persisted)
    }

    /// FX_BREACH_NOT_PERSISTED for a new start of (`namespace`, `worker`) while its breach is
    /// in memory only and the table still cannot be written.
    pub(crate) fn fx_breach_unwritten_start(
        &self,
        namespace: &str,
        worker: &str,
    ) -> Option<ErrorBody> {
        let reason = self
            .fx_seal
            .breaches
            .unwritten_after_a_write(namespace, worker)?;
        Some(ErrorBody::new(
            FX_BREACH_NOT_PERSISTED,
            format!(
                "the breach of this worker is kept in memory, but the breach table could not be \
                 written ({reason}): no sealed start of it until a write works"
            ),
        ))
    }

    /// Records `page` against (`namespace`, `worker`): table, views, then one
    /// `engine::on-fx-breach` per refused connection and one for lost events.
    pub(crate) fn fx_breach_intake(
        &self,
        namespace: &str,
        worker: &str,
        page: &PageBreach,
    ) -> Result<(), ErrorBody> {
        let (newly, written) = self
            .fx_seal
            .breaches
            .record(namespace, worker, page, now_ms());
        if let Err(reason) = &written {
            tracing::error!(namespace, worker, %reason, "An iii fx breach was not persisted");
        }
        if newly {
            self.fx_breach_changed(namespace, worker);
        }
        let event = |host, port, dropped| FxBreachEvent {
            namespace: namespace.to_owned(),
            worker: worker.to_owned(),
            host,
            port,
            dropped,
        };
        let mut events: Vec<FxBreachEvent> = page
            .events
            .iter()
            .map(|refused| event(Some(refused.host.clone()), Some(refused.port), None))
            .collect();
        if page.dropped > 0 {
            events.push(event(None, None, Some(page.dropped)));
        }
        for event in events {
            self.observers.emit(DEFAULT_NAMESPACE, ON_FX_BREACH, || {
                serde_json::to_value(event).ok()
            });
        }
        written.map_err(not_persisted)
    }

    /// The breach clear of a sealed start: `ready` with both packages new.
    pub(crate) fn fx_breach_new_package(
        &self,
        namespace: &str,
        worker: &str,
        pre: &ContentDigest,
        post: &ContentDigest,
    ) {
        match self
            .fx_seal
            .breaches
            .clear_for_new_package(namespace, worker, pre, post, now_ms())
        {
            Ok(true) => self.fx_breach_changed(namespace, worker),
            Ok(false) => {}
            Err(reason) => {
                tracing::error!(namespace, worker, %reason, "A new-package breach clear was not persisted: the breach stays");
            }
        }
    }

    /// `engine::fx::clear-breach`: the operator ends the breach of (`namespace`, `worker`).
    /// `caller` is who asks, recorded as `by`: a clear without one is refused. A sealed
    /// worker, or the breached worker itself, is never the operator. An RBAC session also
    /// needs a grant for the function in `namespace`.
    pub(crate) fn fx_clear_breach(
        &self,
        namespace: String,
        worker: String,
        caller: Option<BreachClearer>,
    ) -> Result<bool, ErrorBody> {
        let forbidden = |message: String| ErrorBody::new(crate::protocol::FORBIDDEN, message);
        let Some(caller) = caller else {
            return Err(forbidden(
                "a breach is cleared only by a known caller: the engine records who cleared it"
                    .into(),
            ));
        };
        let connection = self.worker_registry.get_worker(&caller.connection);
        let session = caller.session.clone().or_else(|| {
            connection
                .as_ref()
                .and_then(|connection| connection.session.clone())
        });
        if connection
            .as_ref()
            .is_some_and(|connection| connection.fx_seal.is_some())
            || session
                .as_ref()
                .is_some_and(|session| session.fx_seal.is_some())
        {
            return Err(forbidden("a sealed worker cannot clear a breach".into()));
        }
        let key = self
            .worker_registry
            .fx_worker_of(&caller.connection)
            .or(caller.worker);
        if key
            .as_ref()
            .is_some_and(|(ns, name)| *ns == namespace && *name == worker)
        {
            return Err(forbidden("a worker cannot clear its own breach".into()));
        }
        if let Some(session) = &session
            && session.config.rbac.is_some()
            && !self.is_function_allowed(session, Some(&namespace), CLEAR_BREACH)
        {
            return Err(forbidden(format!(
                "this session may not clear a breach in namespace {namespace}: it needs a grant \
                 for {CLEAR_BREACH} in {namespace}"
            )));
        }
        let by = Some(match (&connection, &key) {
            (Some(connection), _) => match &connection.name {
                Some(name) => format!("{name} ({})", connection.id),
                None => connection.id.to_string(),
            },
            (None, Some((_, name))) => format!("{name} ({})", caller.connection),
            (None, None) => caller.connection.to_string(),
        });
        let cleared = self
            .fx_seal
            .breaches
            .clear(FxBreachClear {
                namespace: namespace.clone(),
                worker: worker.clone(),
                reason: FxBreachClearReason::Operator,
                package: None,
                by,
                at_ms: now_ms(),
            })
            .map_err(clear_not_persisted)?;
        if cleared {
            self.fx_breach_changed(&namespace, &worker);
        }
        Ok(cleared)
    }
}
