// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! Durable log storage, beside the trace archive.
//!
//! The in-memory store stays the way in: it numbers the records and answers
//! what it still holds. This module takes a copy of each record, writes them
//! to SQLite in batches on a thread of its own, and answers queries that reach
//! further back. A record is one row, so unlike the trace archive nothing has
//! to be grouped or judged before it is written.
//!
//! The numbering lives on with the file: the same `store_id`, and sequences
//! that go on where they were. After a crash the last records may be missing,
//! and numbers readers have seen must not be given out again, so an unclean
//! file continues [`CRASH_GAP`] further on and reports the gap as evicted.

use std::collections::VecDeque;
use std::fs::{File, TryLockError};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, mpsc};
use std::time::{Duration, Instant};

use rusqlite::{Connection, ToSql, Transaction, params, params_from_iter};

use super::config::LogStorageConfig;
use super::otel::{LogMatcher, LogsPage, StoredLog};
use super::trace_store::{
    checkpoint_truncate, configure_read_connection, directory_size, reclaim_free_pages,
    set_private_permissions,
};

const DATABASE_FILE: &str = "logs.sqlite3";
const SCHEMA_VERSION: i64 = 1;
/// Held by the engine that writes here, so that two never number one file.
const LOCK_FILE: &str = "logs.lock";
/// Longest a record waits for the disk.
const BATCH_INTERVAL: Duration = Duration::from_millis(250);
const BATCH_MAX_RECORDS: usize = 2048;
/// Small beside the smallest limit, because a batch is written before the
/// oldest records make room for it.
const BATCH_MAX_BYTES: u64 = 2 * 1024 * 1024;
/// What may wait for a slow or full disk. Beyond it the oldest are dropped,
/// and counted as evicted.
const PENDING_MAX_BYTES: u64 = 16 * 1024 * 1024;
const RETENTION_INTERVAL: Duration = Duration::from_secs(60);
const DELETE_CHUNK: usize = 1000;
const CAP_HIGH_PERCENT: u64 = 90;
const CAP_LOW_PERCENT: u64 = 80;
/// A record larger than this share of the cap is not kept on disk.
const LARGE_RECORD_DIVISOR: u64 = 16;
const BACKOFF_MIN: Duration = Duration::from_secs(1);
const BACKOFF_MAX: Duration = Duration::from_secs(30);
const ANSWER_WAIT: Duration = Duration::from_secs(5);
/// More records than can be on their way to the disk at once.
const CRASH_GAP: u64 = 1 << 20;

const SCHEMA_SQL: &str = "
    CREATE TABLE IF NOT EXISTS storage_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
    CREATE TABLE IF NOT EXISTS logs (
        sequence INTEGER PRIMARY KEY,
        time_ns INTEGER NOT NULL,
        effective_ns INTEGER NOT NULL,
        severity INTEGER NOT NULL,
        severity_text TEXT NOT NULL COLLATE NOCASE,
        service TEXT NOT NULL,
        trace_id TEXT,
        span_id TEXT,
        payload TEXT NOT NULL
    );
    CREATE INDEX IF NOT EXISTS logs_by_time ON logs(time_ns, severity, severity_text, service);
    CREATE INDEX IF NOT EXISTS logs_by_effective_time ON logs(effective_ns);
    CREATE INDEX IF NOT EXISTS logs_by_trace ON logs(trace_id) WHERE trace_id IS NOT NULL;";

/// What a store no longer has, as `engine::logs::list` reports it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Evicted {
    pub count: u64,
    /// The newest `timestamp_unix_nano` among them, 0 when none had one.
    pub newest_time: u64,
    pub newest_sequence: u64,
}

impl Evicted {
    fn note(&mut self, time: u64, sequence: u64) {
        self.add(Self {
            count: 1,
            newest_time: time,
            newest_sequence: sequence,
        });
    }

    fn add(&mut self, other: Self) {
        self.count = self.count.saturating_add(other.count);
        self.newest_time = self.newest_time.max(other.newest_time);
        self.newest_sequence = self.newest_sequence.max(other.newest_sequence);
    }
}

/// The archive's part of `engine::health::check`.
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct LogStorageStatus {
    /// `healthy`, `degraded` or `disabled`.
    pub archive: String,
    pub physical_bytes: u64,
    pub max_disk_bytes: u64,
    pub last_error: Option<String>,
}

enum Command {
    /// Everything taken so far is on disk, or the reason why not.
    Flush(mpsc::Sender<Result<(), String>>),
    /// Drop the records up to this sequence.
    Clear(u64, mpsc::Sender<Result<(), String>>),
    Stop(mpsc::Sender<Result<(), String>>),
}

#[derive(Default)]
struct Pending {
    records: VecDeque<StoredLog>,
    bytes: u64,
    /// Dropped before they reached the disk; written with the next batch.
    lost: Evicted,
    commands: VecDeque<Command>,
    limits_changed: bool,
    stopped: bool,
}

pub struct LogDiskStore {
    directory: PathBuf,
    database_path: PathBuf,
    store_id: String,
    /// The last sequence and the newest time in the file when it was opened.
    opened_at: (u64, u64),
    lock: Mutex<Option<File>>,
    max_disk_bytes: AtomicU64,
    retention_seconds: AtomicU64,
    pending: Mutex<Pending>,
    work: Condvar,
    evicted: Mutex<Evicted>,
    last_error: Mutex<Option<String>>,
}

impl std::fmt::Debug for LogDiskStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LogDiskStore")
            .field("database_path", &self.database_path)
            .field("store_id", &self.store_id)
            .finish_non_exhaustive()
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// SQLite's integers are signed.
fn sql(value: u64) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

/// About what a record takes in memory and on disk.
fn weight(log: &StoredLog) -> u64 {
    let attributes: usize = log
        .attributes
        .iter()
        .map(|(key, value)| key.len() + json_weight(value))
        .sum();
    let resource: usize = log.resource.iter().map(|(k, v)| k.len() + v.len()).sum();
    (log.body.len() + attributes + resource + 256) as u64
}

fn json_weight(value: &serde_json::Value) -> usize {
    match value {
        serde_json::Value::String(text) => text.len(),
        serde_json::Value::Array(items) => items.iter().map(json_weight).sum::<usize>() + 16,
        serde_json::Value::Object(fields) => {
            fields
                .iter()
                .map(|(k, v)| k.len() + json_weight(v))
                .sum::<usize>()
                + 16
        }
        _ => 16,
    }
}

impl LogDiskStore {
    pub fn open(config: &LogStorageConfig) -> Result<Arc<Self>, String> {
        let directory = PathBuf::from(&config.directory);
        let failed = |action: &str, error: String| {
            format!(
                "cannot {action} log storage '{}': {error}",
                directory.display()
            )
        };
        std::fs::create_dir_all(&directory).map_err(|e| failed("create", e.to_string()))?;
        set_private_permissions(&directory, true)?;
        let lock =
            File::create(directory.join(LOCK_FILE)).map_err(|e| failed("lock", e.to_string()))?;
        if let Err(TryLockError::WouldBlock) = lock.try_lock() {
            return Err(failed("lock", "another engine is using it".to_string()));
        }
        let database_path = directory.join(DATABASE_FILE);
        let mut connection =
            Connection::open(&database_path).map_err(|e| failed("open", e.to_string()))?;
        set_private_permissions(&database_path, false)?;
        let opened = prepare(&mut connection).map_err(|e| failed("prepare", e))?;

        let store = Arc::new(Self {
            directory,
            database_path,
            store_id: opened.store_id,
            opened_at: (opened.last_sequence, opened.newest_time),
            lock: Mutex::new(Some(lock)),
            max_disk_bytes: AtomicU64::new(config.max_disk_bytes),
            retention_seconds: AtomicU64::new(config.retention_seconds),
            pending: Mutex::default(),
            work: Condvar::new(),
            evicted: Mutex::new(opened.evicted),
            last_error: Mutex::default(),
        });
        let weak = Arc::downgrade(&store);
        std::thread::Builder::new()
            .name("iii-log-store".to_string())
            .spawn(move || {
                let mut writer = Writer::new(connection);
                while let Some(store) = weak.upgrade() {
                    if writer.turn(&store) {
                        break;
                    }
                }
            })
            .map_err(|error| format!("cannot start the log writer: {error}"))?;
        Ok(store)
    }

    pub fn store_id(&self) -> &str {
        &self.store_id
    }

    /// The last sequence given out before this file was opened, and the newest
    /// time in it.
    pub fn opened_at(&self) -> (u64, u64) {
        self.opened_at
    }

    pub fn evicted(&self) -> Evicted {
        let mut evicted = *lock(&self.evicted);
        evicted.add(lock(&self.pending).lost);
        evicted
    }

    pub fn update_limits(&self, config: &LogStorageConfig) {
        let limits = (config.max_disk_bytes, config.retention_seconds);
        let old = (
            self.max_disk_bytes.swap(limits.0, Ordering::Relaxed),
            self.retention_seconds.swap(limits.1, Ordering::Relaxed),
        );
        if limits != old {
            lock(&self.pending).limits_changed = true;
            self.work.notify_one();
        }
    }

    /// Takes a numbered record. Never waits for the disk.
    pub fn take(&self, log: StoredLog) {
        let weight = weight(&log);
        let mut pending = lock(&self.pending);
        if pending.stopped {
            return;
        }
        if weight > self.max_disk_bytes.load(Ordering::Relaxed) / LARGE_RECORD_DIVISOR {
            pending.lost.note(log.timestamp_unix_nano, log.sequence);
            return;
        }
        pending.bytes += weight;
        pending.records.push_back(log);
        pending.keep_bound();
        let waiting = pending.records.len();
        if waiting == 1 || waiting >= BATCH_MAX_RECORDS {
            self.work.notify_one();
        }
    }

    /// Records the store numbered that this archive never got.
    pub fn note_missing(&self, evicted: Evicted) {
        lock(&self.pending).lost.add(evicted);
    }

    fn ask(
        &self,
        command: impl FnOnce(mpsc::Sender<Result<(), String>>) -> Command,
    ) -> Result<(), String> {
        let (answer, answered) = mpsc::channel();
        {
            let mut pending = lock(&self.pending);
            if pending.stopped {
                return Err("the log writer is not running".to_string());
            }
            pending.commands.push_back(command(answer));
        }
        self.work.notify_one();
        answered
            .recv_timeout(ANSWER_WAIT)
            .map_err(|_| "timed out waiting for the log writer".to_string())?
    }

    pub fn flush(&self) -> Result<(), String> {
        self.ask(Command::Flush)
    }

    /// Drops the records up to `sequence`; later ones stay.
    pub fn clear(&self, sequence: u64) -> Result<(), String> {
        self.ask(|answer| Command::Clear(sequence, answer))
    }

    /// Writes what waits and closes. Takes nothing more afterwards.
    pub fn shutdown(&self) {
        if self.is_stopped() {
            return;
        }
        if let Err(error) = self.ask(Command::Stop) {
            tracing::warn!(%error, "log storage did not shut down cleanly");
        }
        lock(&self.pending).stopped = true;
        lock(&self.lock).take();
    }

    pub fn is_stopped(&self) -> bool {
        lock(&self.pending).stopped
    }

    pub fn status(&self) -> LogStorageStatus {
        let last_error = lock(&self.last_error).clone();
        LogStorageStatus {
            archive: if last_error.is_some() {
                "degraded"
            } else {
                "healthy"
            }
            .to_string(),
            physical_bytes: directory_size(&self.directory).unwrap_or(0),
            max_disk_bytes: self.max_disk_bytes.load(Ordering::Relaxed),
            last_error,
        }
    }

    /// The records `matcher` selects, as the in-memory store answers them, and
    /// what the archive had evicted, in one snapshot.
    pub fn page(
        &self,
        matcher: &LogMatcher<'_>,
        offset: usize,
        limit: usize,
    ) -> Result<LogsPage, String> {
        self.flush()?;
        let mut connection =
            Connection::open(&self.database_path).map_err(|error| error.to_string())?;
        configure_read_connection(&mut connection)?;
        let snapshot = connection.transaction().map_err(|e| e.to_string())?;
        self.read_page(&snapshot, matcher, offset, limit)
            .map_err(|error| format!("cannot read stored logs: {error}"))
    }

    fn read_page(
        &self,
        snapshot: &Transaction<'_>,
        matcher: &LogMatcher<'_>,
        offset: usize,
        limit: usize,
    ) -> rusqlite::Result<LogsPage> {
        let evicted = read_evicted(snapshot)?;
        let last_sequence = read_number(snapshot, "last_sequence")?;
        let (condition, values) = condition(matcher);
        let order = if matcher.after.is_some() {
            "sequence"
        } else {
            "time_ns DESC, sequence"
        };
        let bound = || params_from_iter(values.iter().map(AsRef::as_ref));

        let mut logs = Vec::new();
        let mut total = 0;
        if matcher.reads_attributes() {
            // Only the record itself can tell, so each candidate is read.
            let mut statement = snapshot.prepare(&format!(
                "SELECT payload FROM logs WHERE {condition} ORDER BY {order}"
            ))?;
            let mut rows = statement.query(bound())?;
            while let Some(row) = rows.next()? {
                let Some(log) = decode(row.get_ref(0)?.as_str()?) else {
                    continue;
                };
                if !matcher.matches(&log) {
                    continue;
                }
                if total >= offset && logs.len() < limit {
                    logs.push(log);
                }
                total += 1;
            }
        } else {
            total = snapshot.query_row(
                &format!("SELECT COUNT(*) FROM logs WHERE {condition}"),
                bound(),
                |row| row.get::<_, i64>(0),
            )? as usize;
            let mut statement = snapshot.prepare(&format!(
                "SELECT payload FROM logs WHERE {condition} ORDER BY {order} LIMIT {} OFFSET {}",
                sql(limit as u64),
                sql(offset as u64),
            ))?;
            let mut rows = statement.query(bound())?;
            while let Some(row) = rows.next()? {
                logs.extend(decode(row.get_ref(0)?.as_str()?));
            }
        }
        Ok(LogsPage {
            total,
            logs,
            evicted: evicted.count,
            newest_evicted: (evicted.newest_time > 0).then_some(evicted.newest_time),
            newest_evicted_sequence: evicted.newest_sequence,
            last_sequence,
            store_id: self.store_id.clone(),
        })
    }
}

impl Pending {
    /// Drops the oldest records until the rest fits.
    fn keep_bound(&mut self) {
        while self.bytes > PENDING_MAX_BYTES && self.records.len() > 1 {
            let Some(oldest) = self.records.pop_front() else {
                break;
            };
            self.bytes = self.bytes.saturating_sub(weight(&oldest));
            self.lost.note(oldest.timestamp_unix_nano, oldest.sequence);
        }
    }

    fn next_batch(&mut self) -> Vec<StoredLog> {
        let mut batch = Vec::new();
        let mut bytes = 0;
        while batch.len() < BATCH_MAX_RECORDS && bytes < BATCH_MAX_BYTES {
            let Some(log) = self.records.pop_front() else {
                break;
            };
            bytes += weight(&log);
            batch.push(log);
        }
        self.bytes = self.bytes.saturating_sub(bytes);
        batch
    }

    fn is_idle(&self) -> bool {
        self.commands.is_empty()
            && self.records.is_empty()
            && !self.limits_changed
            && self.lost == Evicted::default()
    }
}

fn decode(payload: &str) -> Option<StoredLog> {
    serde_json::from_str(payload)
        .inspect_err(|error| tracing::warn!(%error, "skipping a stored log that cannot be read"))
        .ok()
}

/// The part of `matcher` SQLite can decide, and for attributes a first sieve:
/// the value looked for has to stand in the record's JSON somewhere.
fn condition(matcher: &LogMatcher<'_>) -> (String, Vec<Box<dyn ToSql>>) {
    let mut parts = vec!["1"];
    let mut values: Vec<Box<dyn ToSql>> = Vec::new();
    let mut add = |part, value: Box<dyn ToSql>| {
        parts.push(part);
        values.push(value);
    };
    if let Some(after) = matcher.after {
        add("sequence > ?", Box::new(sql(after)));
    }
    if let Some(trace_id) = matcher.trace_id {
        add("trace_id = ?", Box::new(trace_id.to_string()));
    }
    if let Some(span_id) = matcher.span_id {
        add("span_id = ?", Box::new(span_id.to_string()));
    }
    if let Some(severity) = matcher.severity_min {
        add("severity >= ?", Box::new(severity));
    }
    if let Some(text) = matcher.severity_text {
        add("severity_text = ?", Box::new(text.to_string()));
    }
    if let Some(start) = matcher.start_time_ns {
        add("time_ns >= ?", Box::new(sql(start)));
    }
    if let Some(end) = matcher.end_time_ns {
        add("time_ns <= ?", Box::new(sql(end)));
    }
    if let Some(service) = &matcher.service_name {
        add("instr(service, ?) > 0", Box::new(service.clone()));
    }
    for value in matcher.wanted_attribute_values() {
        // A string stands there escaped, anything else as it is written.
        let quoted = serde_json::Value::from(value).to_string();
        let escaped = quoted[1..quoted.len() - 1].to_string();
        parts.push("(instr(payload, ?) > 0 OR instr(payload, ?) > 0)");
        values.push(Box::new(escaped));
        values.push(Box::new(value.to_string()));
    }
    (parts.join(" AND "), values)
}

struct Opened {
    store_id: String,
    last_sequence: u64,
    newest_time: u64,
    evicted: Evicted,
}

/// Brings the file up to this version and marks it as in use.
fn prepare(connection: &mut Connection) -> Result<Opened, String> {
    // `auto_vacuum` has to come before the journal mode, see `trace_store`.
    connection
        .execute_batch(
            "PRAGMA auto_vacuum=INCREMENTAL;
             PRAGMA journal_mode=WAL;
             PRAGMA synchronous=NORMAL;
             PRAGMA busy_timeout=1000;",
        )
        .map_err(|error| error.to_string())?;
    let version: i64 = connection
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .map_err(|error| error.to_string())?;
    if version > SCHEMA_VERSION {
        return Err(format!(
            "its version {version} is newer than this engine's {SCHEMA_VERSION}"
        ));
    }
    open_file(connection).map_err(|error| error.to_string())
}

fn open_file(connection: &mut Connection) -> rusqlite::Result<Opened> {
    connection.execute_batch(SCHEMA_SQL)?;
    connection.pragma_update(None, "user_version", SCHEMA_VERSION)?;
    let transaction = connection.transaction()?;
    let store_id = match read_meta(&transaction, "store_id")? {
        Some(id) => id,
        None => {
            let id = uuid::Uuid::new_v4().simple().to_string();
            write_meta(&transaction, "store_id", &id)?;
            write_meta(&transaction, "clean", "1")?;
            id
        }
    };
    let mut evicted = read_evicted(&transaction)?;
    let (highest, newest): (i64, i64) = transaction.query_row(
        "SELECT IFNULL(MAX(sequence), 0), IFNULL(MAX(time_ns), 0) FROM logs",
        [],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    let mut last_sequence = read_number(&transaction, "last_sequence")?.max(highest as u64);
    if read_meta(&transaction, "clean")?.as_deref() != Some("1") {
        last_sequence += CRASH_GAP;
        evicted.note(now_ns(), last_sequence);
        write_evicted(&transaction, evicted)?;
    }
    write_meta(&transaction, "last_sequence", &last_sequence.to_string())?;
    write_meta(&transaction, "clean", "0")?;
    transaction.commit()?;
    Ok(Opened {
        store_id,
        last_sequence,
        newest_time: (newest as u64).max(evicted.newest_time),
        evicted,
    })
}

fn now_ns() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos() as u64
}

fn read_meta(connection: &Connection, key: &str) -> rusqlite::Result<Option<String>> {
    use rusqlite::OptionalExtension;
    connection
        .query_row(
            "SELECT value FROM storage_meta WHERE key = ?1",
            [key],
            |row| row.get(0),
        )
        .optional()
}

fn read_number(connection: &Connection, key: &str) -> rusqlite::Result<u64> {
    Ok(read_meta(connection, key)?
        .and_then(|value| value.parse().ok())
        .unwrap_or(0))
}

fn write_meta(connection: &Connection, key: &str, value: &str) -> rusqlite::Result<()> {
    connection
        .prepare_cached(
            "INSERT INTO storage_meta(key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        )?
        .execute([key, value])
        .map(|_| ())
}

fn read_evicted(connection: &Connection) -> rusqlite::Result<Evicted> {
    Ok(Evicted {
        count: read_number(connection, "evicted")?,
        newest_time: read_number(connection, "newest_evicted_time")?,
        newest_sequence: read_number(connection, "newest_evicted_sequence")?,
    })
}

fn write_evicted(connection: &Connection, evicted: Evicted) -> rusqlite::Result<()> {
    write_meta(connection, "evicted", &evicted.count.to_string())?;
    write_meta(
        connection,
        "newest_evicted_time",
        &evicted.newest_time.to_string(),
    )?;
    write_meta(
        connection,
        "newest_evicted_sequence",
        &evicted.newest_sequence.to_string(),
    )
}

/// The one connection that writes, on its own thread.
struct Writer {
    connection: Connection,
    /// When records were last checked for their age, and against what limit.
    aged: Option<(Instant, u64)>,
    /// After an error: not before then, and how long the wait after the next.
    retry: Option<(Instant, Duration)>,
}

impl Writer {
    fn new(connection: Connection) -> Self {
        Self {
            connection,
            aged: None,
            retry: None,
        }
    }

    /// Waits for work and does it. `true` once the store is shut down.
    fn turn(&mut self, store: &LogDiskStore) -> bool {
        let commands = {
            let (pending, _) = store
                .work
                .wait_timeout_while(lock(&store.pending), RETENTION_INTERVAL, |p| p.is_idle())
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            // Let a batch gather, or after an error the disk recover.
            let (wait, full) = match self.retry {
                Some((at, _)) => (at.saturating_duration_since(Instant::now()), usize::MAX),
                None => (BATCH_INTERVAL, BATCH_MAX_RECORDS),
            };
            let (mut pending, _) = store
                .work
                .wait_timeout_while(pending, wait, |p| {
                    p.commands.is_empty() && p.records.len() < full
                })
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            std::mem::take(&mut pending.commands)
        };
        if commands.is_empty() {
            let _ = self.attempt(store, |writer| writer.work_off(store));
        }
        for command in commands {
            match command {
                Command::Flush(answer) => {
                    let _ = answer.send(self.attempt(store, |writer| writer.work_off(store)));
                }
                Command::Clear(sequence, answer) => {
                    let _ = answer.send(self.attempt(store, |writer| {
                        writer.work_off(store)?;
                        writer.clear(store, sequence)
                    }));
                }
                Command::Stop(answer) => {
                    let _ = answer.send(self.attempt(store, |writer| {
                        writer.work_off(store)?;
                        write_meta(&writer.connection, "clean", "1")?;
                        checkpoint_truncate(&writer.connection);
                        Ok(())
                    }));
                    return true;
                }
            }
        }
        false
    }

    /// Runs `work`, and keeps the outcome for the health check and the next
    /// try.
    fn attempt(
        &mut self,
        store: &LogDiskStore,
        work: impl FnOnce(&mut Self) -> rusqlite::Result<()>,
    ) -> Result<(), String> {
        let outcome = work(self).map_err(|error| error.to_string());
        match &outcome {
            Ok(()) => {
                self.retry = None;
                *lock(&store.last_error) = None;
            }
            Err(error) => {
                let wait = self.retry.map_or(BACKOFF_MIN, |(_, wait)| wait);
                self.retry = Some((Instant::now() + wait, (wait * 2).min(BACKOFF_MAX)));
                // Said once: a line for every try would feed the store that
                // is failing.
                if lock(&store.last_error).replace(error.clone()).is_none() {
                    tracing::warn!(
                        %error,
                        "logs can't be kept on disk right now; the newest stay in memory"
                    );
                }
            }
        }
        outcome
    }

    /// Writes what waits and keeps to the limits.
    fn work_off(&mut self, store: &LogDiskStore) -> rusqlite::Result<()> {
        let mut limits_changed = false;
        loop {
            let (batch, lost) = {
                let mut pending = lock(&store.pending);
                limits_changed |= std::mem::take(&mut pending.limits_changed);
                (pending.next_batch(), std::mem::take(&mut pending.lost))
            };
            if batch.is_empty() && lost == Evicted::default() {
                break;
            }
            if let Err(error) = self.write(store, &batch, lost) {
                // They wait for the next try, before what came meanwhile.
                let mut pending = lock(&store.pending);
                pending.lost.add(lost);
                for log in batch.into_iter().rev() {
                    pending.bytes += weight(&log);
                    pending.records.push_front(log);
                }
                pending.keep_bound();
                return Err(error);
            }
            self.keep_size(store)?;
        }
        self.keep_age(store)?;
        if limits_changed {
            self.keep_size(store)?;
        }
        Ok(())
    }

    /// Runs `work` in one transaction with what it evicts.
    fn evicting(
        &mut self,
        store: &LogDiskStore,
        work: impl FnOnce(&Transaction<'_>, &mut Evicted) -> rusqlite::Result<()>,
    ) -> rusqlite::Result<()> {
        let transaction = self.connection.transaction()?;
        let mut evicted = read_evicted(&transaction)?;
        let before = evicted;
        work(&transaction, &mut evicted)?;
        if evicted != before {
            write_evicted(&transaction, evicted)?;
        }
        transaction.commit()?;
        *lock(&store.evicted) = evicted;
        Ok(())
    }

    fn write(
        &mut self,
        store: &LogDiskStore,
        batch: &[StoredLog],
        lost: Evicted,
    ) -> rusqlite::Result<()> {
        self.evicting(store, |transaction, evicted| {
            evicted.add(lost);
            let mut insert = transaction.prepare_cached(
                "INSERT OR REPLACE INTO logs(sequence, time_ns, effective_ns, severity,
                    severity_text, service, trace_id, span_id, payload)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            )?;
            for log in batch {
                let payload = serde_json::to_string(log)
                    .map_err(|error| rusqlite::Error::ToSqlConversionFailure(error.into()))?;
                insert.execute(params![
                    sql(log.sequence),
                    sql(log.timestamp_unix_nano),
                    sql(log.effective_time()),
                    log.severity_number,
                    log.severity_text,
                    log.service_name.to_lowercase(),
                    log.trace_id,
                    log.span_id,
                    payload,
                ])?;
            }
            let last = batch.last().map_or(0, |log| log.sequence);
            let last = last.max(lost.newest_sequence);
            if last > read_number(transaction, "last_sequence")? {
                write_meta(transaction, "last_sequence", &last.to_string())?;
            }
            Ok(())
        })
    }

    fn clear(&mut self, store: &LogDiskStore, sequence: u64) -> rusqlite::Result<()> {
        while self.delete(store, "sequence <= ?1 ORDER BY sequence", sql(sequence))? == DELETE_CHUNK
        {
        }
        reclaim_free_pages(&self.connection)
    }

    /// Deletes one chunk of the records `which` selects, in its order.
    fn delete(&mut self, store: &LogDiskStore, which: &str, bound: i64) -> rusqlite::Result<usize> {
        let mut deleted = 0;
        self.evicting(store, |transaction, evicted| {
            let mut statement = transaction.prepare_cached(&format!(
                "DELETE FROM logs WHERE sequence IN
                    (SELECT sequence FROM logs WHERE {which} LIMIT {DELETE_CHUNK})
                 RETURNING time_ns, sequence"
            ))?;
            let mut rows = statement.query([bound])?;
            while let Some(row) = rows.next()? {
                evicted.note(row.get::<_, i64>(0)? as u64, row.get::<_, i64>(1)? as u64);
                deleted += 1;
            }
            Ok(())
        })?;
        Ok(deleted)
    }

    fn keep_age(&mut self, store: &LogDiskStore) -> rusqlite::Result<()> {
        let retention = store.retention_seconds.load(Ordering::Relaxed);
        let done = self
            .aged
            .is_some_and(|(at, checked)| checked == retention && at.elapsed() < RETENTION_INTERVAL);
        if retention == 0 || done {
            return Ok(());
        }
        let cutoff = now_ns().saturating_sub(retention.saturating_mul(1_000_000_000));
        let which = "effective_ns < ?1 ORDER BY effective_ns";
        let mut deleted = self.delete(store, which, sql(cutoff))?;
        if deleted > 0 {
            while deleted == DELETE_CHUNK {
                deleted = self.delete(store, which, sql(cutoff))?;
            }
            reclaim_free_pages(&self.connection)?;
        }
        self.aged = Some((Instant::now(), retention));
        Ok(())
    }

    fn keep_size(&mut self, store: &LogDiskStore) -> rusqlite::Result<()> {
        let max = store.max_disk_bytes.load(Ordering::Relaxed);
        let physical = directory_size(&store.directory).unwrap_or(0);
        if physical <= max / 100 * CAP_HIGH_PERCENT {
            return Ok(());
        }
        // The journal may be most of it.
        checkpoint_truncate(&self.connection);
        loop {
            let excess = self
                .used_bytes()?
                .saturating_sub(max / 100 * CAP_LOW_PERCENT);
            let Some(last) = self.oldest_worth(excess)? else {
                break;
            };
            self.delete(store, "sequence <= ?1 ORDER BY sequence", last)?;
        }
        reclaim_free_pages(&self.connection)
    }

    /// The last of the oldest records that take `bytes` together, or of one
    /// chunk of them.
    fn oldest_worth(&self, bytes: u64) -> rusqlite::Result<Option<i64>> {
        let mut statement = self.connection.prepare_cached(&format!(
            "SELECT sequence, octet_length(payload) FROM logs ORDER BY sequence LIMIT {DELETE_CHUNK}"
        ))?;
        let mut rows = statement.query([])?;
        let (mut last, mut found) = (None, 0);
        while found < bytes
            && let Some(row) = rows.next()?
        {
            last = Some(row.get(0)?);
            found += row.get::<_, i64>(1)? as u64;
        }
        Ok(last)
    }

    fn used_bytes(&self) -> rusqlite::Result<u64> {
        let number = |pragma: &str| -> rusqlite::Result<u64> {
            self.connection
                .query_row(&format!("PRAGMA {pragma}"), [], |row| row.get::<_, i64>(0))
                .map(|value| value as u64)
        };
        Ok((number("page_count")? - number("freelist_count")?) * number("page_size")?)
    }
}

#[cfg(test)]
mod tests {
    use super::super::otel::{InMemoryLogStorage, LogsFilter};
    use super::*;
    use serde_json::json;

    fn config(directory: &std::path::Path) -> LogStorageConfig {
        LogStorageConfig {
            directory: directory.to_string_lossy().into_owned(),
            ..LogStorageConfig::default()
        }
    }

    fn open(directory: &std::path::Path) -> Arc<LogDiskStore> {
        LogDiskStore::open(&config(directory)).expect("open the archive")
    }

    /// An engine's start: a new memory with room for `room`, on the archive.
    fn start(directory: &std::path::Path, room: usize) -> (InMemoryLogStorage, Arc<LogDiskStore>) {
        let memory = InMemoryLogStorage::new(room);
        let archive = open(directory);
        memory.attach_archive(&archive);
        (memory, archive)
    }

    fn log(body: &str, time: u64) -> StoredLog {
        StoredLog {
            timestamp_unix_nano: time,
            observed_timestamp_unix_nano: time,
            severity_number: 9,
            severity_text: "INFO".to_string(),
            body: body.to_string(),
            attributes: Default::default(),
            trace_id: None,
            span_id: None,
            resource: Default::default(),
            service_name: "test".to_string(),
            instrumentation_scope_name: None,
            instrumentation_scope_version: None,
            sequence: 0,
            observe_depth: 0,
        }
    }

    fn read(archive: &LogDiskStore, filter: &LogsFilter<'_>) -> LogsPage {
        archive
            .page(&LogMatcher::new(filter).unwrap(), 0, usize::MAX)
            .expect("read the archive")
    }

    fn after(sequence: u64) -> LogsFilter<'static> {
        LogsFilter {
            after: Some(sequence),
            ..LogsFilter::default()
        }
    }

    fn found(page: &LogsPage) -> Vec<(u64, &str)> {
        page.logs
            .iter()
            .map(|log| (log.sequence, log.body.as_str()))
            .collect()
    }

    /// Retention goes by the clock, so records need a time of today.
    const SECOND: u64 = 1_000_000_000;

    #[test]
    fn records_ids_and_numbers_outlive_the_engine() {
        let directory = tempfile::tempdir().unwrap();
        let (memory, archive) = start(directory.path(), 2);
        let now = now_ns();
        for (index, body) in ["one", "two", "three"].into_iter().enumerate() {
            memory.store(log(body, now + index as u64));
        }
        let id = memory.store_id();
        assert_eq!(found(&read(&archive, &after(0))).len(), 3);
        archive.shutdown();

        let (memory, archive) = start(directory.path(), 2);
        assert_eq!(memory.store_id(), id);
        memory.store(log("four", now + 9));
        let page = read(&archive, &after(1));
        assert_eq!(found(&page), [(2, "two"), (3, "three"), (4, "four")]);
        assert_eq!((page.total, page.evicted, page.last_sequence), (3, 0, 4));
        // Memory alone can only answer from the fourth on.
        assert!(memory.archive_for(&after(2)).is_some());
        assert!(memory.archive_for(&after(3)).is_none());
        let held = memory.get_logs_page(&after(3), None, None);
        assert_eq!((found(&held), held.evicted), (vec![(4, "four")], 0));
        archive.shutdown();
    }

    #[test]
    fn after_a_crash_no_number_is_given_out_twice() {
        let directory = tempfile::tempdir().unwrap();
        let (memory, archive) = start(directory.path(), 10);
        memory.store(log("one", now_ns()));
        archive.shutdown();
        Connection::open(directory.path().join(DATABASE_FILE))
            .unwrap()
            .execute(
                "UPDATE storage_meta SET value = '0' WHERE key = 'clean'",
                [],
            )
            .unwrap();

        let (memory, archive) = start(directory.path(), 10);
        memory.store(log("two", now_ns()));
        let page = read(&archive, &after(0));
        assert_eq!(found(&page), [(1, "one"), (CRASH_GAP + 2, "two")]);
        // A reader that had reached 1 learns that it may have missed some.
        assert!(page.newest_evicted_sequence > 1);
        archive.shutdown();
    }

    #[test]
    fn disk_and_memory_answer_alike() {
        let directory = tempfile::tempdir().unwrap();
        let (memory, archive) = start(directory.path(), 1000);
        let base = now_ns() / 1_000_000 * 1_000_000;
        for index in 0..40u64 {
            let mut log = log(&format!("record {index}"), base + index / 3 * 1_000_000);
            log.severity_number = (index % 24) as i32;
            log.severity_text = ["info", "WARN", "Error"][index as usize % 3].to_string();
            log.service_name =
                ["Billing-API", "mail", "bill\u{e9}"][index as usize % 3].to_string();
            log.trace_id = (index % 2 == 0).then(|| format!("trace-{}", index % 5));
            log.span_id = (index % 4 == 0).then(|| format!("span-{}", index % 3));
            log.attributes
                .insert("status".to_string(), json!(index % 4));
            log.attributes.insert(
                "log.data".to_string(),
                json!({ "say": format!("a \"quoted\" {}\n", index % 3), "list": [index % 2] }),
            );
            if index % 7 == 0 {
                log.timestamp_unix_nano = 0;
            }
            memory.store(log);
        }

        let pair = |key: &str, value: &str| vec![key.to_string(), value.to_string()];
        let one = [pair("status", "2")];
        let two = [
            pair("log\\.data.say", "a \"quoted\" 1\n"),
            pair("log\\.data.list.0", "1"),
        ];
        let object = [pair("log\\.data.list", "[1]")];
        let malformed = [vec!["status".to_string()]];
        let none = LogsFilter::default();
        let filters = [
            none,
            LogsFilter {
                after: Some(0),
                ..none
            },
            LogsFilter {
                after: Some(17),
                severity_min: Some(12),
                ..none
            },
            LogsFilter {
                trace_id: Some("trace-2"),
                ..none
            },
            LogsFilter {
                trace_id: Some("trace-4"),
                span_id: Some("span-1"),
                ..none
            },
            LogsFilter {
                severity_text: Some("wArN"),
                ..none
            },
            LogsFilter {
                service_name: Some("BILL"),
                ..none
            },
            LogsFilter {
                service_name: Some("\u{c9}"),
                ..none
            },
            LogsFilter {
                service_name: Some(""),
                ..none
            },
            LogsFilter {
                start_time: Some(base / 1_000_000 + 4),
                ..none
            },
            LogsFilter {
                start_time: Some(0),
                end_time: Some(base / 1_000_000 + 4),
                ..none
            },
            LogsFilter {
                attributes: Some(&one),
                ..none
            },
            LogsFilter {
                attributes: Some(&two),
                ..none
            },
            LogsFilter {
                attributes: Some(&object),
                ..none
            },
            LogsFilter {
                attributes: Some(&[]),
                ..none
            },
            LogsFilter {
                attributes: Some(&malformed),
                ..none
            },
            LogsFilter {
                exclude_attributes: Some(&one),
                ..none
            },
            LogsFilter {
                exclude_attributes: Some(&malformed),
                ..none
            },
            LogsFilter {
                attributes: Some(&object),
                exclude_attributes: Some(&one),
                after: Some(3),
                ..none
            },
        ];
        let mut matched = 0;
        for filter in &filters {
            for (offset, limit) in [(0, usize::MAX), (0, 3), (2, 5), (100, 5)] {
                let from_memory = memory.get_logs_page(filter, Some(offset), Some(limit));
                let from_disk = archive
                    .page(&LogMatcher::new(filter).unwrap(), offset, limit)
                    .unwrap();
                assert_eq!(
                    serde_json::to_value(&from_disk.logs).unwrap(),
                    serde_json::to_value(&from_memory.logs).unwrap(),
                    "{filter:?} from {offset}, {limit} at most"
                );
                assert_eq!(from_disk.total, from_memory.total, "{filter:?}");
                assert_eq!(from_disk.last_sequence, from_memory.last_sequence);
                assert_eq!(from_disk.store_id, from_memory.store_id);
                matched += usize::from(from_disk.total > 0);
            }
        }
        // Only the malformed pair selects nothing.
        assert_eq!(matched, (filters.len() - 1) * 4);
        archive.shutdown();
    }

    #[test]
    fn an_archive_joined_later_gets_what_memory_holds() {
        let directory = tempfile::tempdir().unwrap();
        let (memory, archive) = start(directory.path(), 10);
        memory.store(log("earlier", now_ns()));
        archive.shutdown();

        let memory = InMemoryLogStorage::new(2);
        let alone = memory.store_id();
        for body in ["lost", "held", "too"] {
            memory.store(log(body, now_ns()));
        }
        let archive = open(directory.path());
        memory.attach_archive(&archive);
        memory.store(log("new", now_ns()));
        assert_ne!(memory.store_id(), alone);
        let page = read(&archive, &after(0));
        assert_eq!(
            found(&page),
            [(1, "earlier"), (3, "held"), (4, "too"), (5, "new")]
        );
        assert_eq!((page.evicted, page.newest_evicted_sequence), (1, 2));

        // Switched off for two records, of which memory keeps the second.
        memory.detach_archive();
        archive.shutdown();
        memory.set_max_logs(1);
        memory.store(log("missed", now_ns()));
        memory.store(log("caught up", now_ns()));
        let archive = open(directory.path());
        memory.attach_archive(&archive);
        let page = read(&archive, &after(4));
        assert_eq!(found(&page), [(5, "new"), (7, "caught up")]);
        assert_eq!((page.evicted, page.newest_evicted_sequence), (2, 6));
        archive.shutdown();
    }

    #[test]
    fn the_oldest_records_go_when_the_directory_is_full() {
        let directory = tempfile::tempdir().unwrap();
        let max_disk_bytes = 1024 * 1024;
        let archive = LogDiskStore::open(&LogStorageConfig {
            max_disk_bytes,
            ..config(directory.path())
        })
        .unwrap();
        let memory = InMemoryLogStorage::new(1);
        memory.attach_archive(&archive);
        for index in 0..300 {
            memory.store(log(&format!("{index} {}", "x".repeat(10_000)), now_ns()));
        }
        // Too large for this limit: dropped, and no reason to drop others.
        memory.store(log(&"x".repeat(300_000), now_ns()));
        let page = read(&archive, &after(0));
        assert!(directory_size(directory.path()).unwrap() <= max_disk_bytes);
        let first = page.logs.first().unwrap().sequence;
        assert!(first > 200 && page.logs.last().unwrap().sequence == 300);
        assert_eq!(page.evicted, first - 1 + 1);
        assert_eq!(page.newest_evicted_sequence, 301);
        archive.shutdown();
    }

    #[test]
    fn records_past_their_age_go_and_cleared_ones_too() {
        let directory = tempfile::tempdir().unwrap();
        let (memory, archive) = start(directory.path(), 10);
        let now = now_ns();
        memory.store(log("new", now));
        memory.store(log("old", now - 100 * SECOND));
        let mut untimed = log("observed long ago", now - 100 * SECOND);
        untimed.timestamp_unix_nano = 0;
        memory.store(untimed);
        assert_eq!(read(&archive, &after(0)).total, 3);
        archive.update_limits(&LogStorageConfig {
            retention_seconds: 50,
            ..config(directory.path())
        });
        let page = read(&archive, &after(0));
        assert_eq!(found(&page), [(1, "new")]);
        assert_eq!(page.newest_evicted, Some(now - 100 * SECOND));

        let last = memory.clear();
        memory.store(log("after", now));
        archive.clear(last).unwrap();
        let page = read(&archive, &after(0));
        assert_eq!(found(&page), [(4, "after")]);
        assert_eq!((page.evicted, page.newest_evicted_sequence), (3, 3));
        archive.shutdown();
    }

    #[test]
    fn two_engines_never_share_an_archive() {
        let directory = tempfile::tempdir().unwrap();
        let archive = open(directory.path());
        let refused = LogDiskStore::open(&config(directory.path())).unwrap_err();
        assert!(refused.contains("another engine"), "{refused}");
        archive.shutdown();
        open(directory.path()).shutdown();
    }

    #[test]
    fn records_wait_while_the_disk_fails() {
        let directory = tempfile::tempdir().unwrap();
        let (memory, archive) = start(directory.path(), 10);
        memory.store(log("one", now_ns()));
        archive.flush().unwrap();
        let other = Connection::open(directory.path().join(DATABASE_FILE)).unwrap();
        other.busy_timeout(Duration::from_secs(2)).unwrap();
        other
            .execute_batch("ALTER TABLE logs RENAME TO gone")
            .unwrap();

        memory.store(log("two", now_ns()));
        assert!(archive.flush().is_err());
        assert_eq!(archive.status().archive, "degraded");
        // Memory answers, and says what it can't show.
        assert_eq!(memory.get_logs_page(&after(0), None, None).total, 2);

        other
            .execute_batch("ALTER TABLE gone RENAME TO logs")
            .unwrap();
        assert_eq!(found(&read(&archive, &after(0))), [(1, "one"), (2, "two")]);
        assert_eq!(archive.status().archive, "healthy");
        archive.shutdown();
    }

    /// How long answers take from an archive that is full by default limits.
    /// `cargo test -p iii --release --lib -- full_archive_answers --ignored --nocapture`
    #[test]
    #[ignore = "writes more than 1 GiB"]
    fn full_archive_answers() {
        let directory = tempfile::tempdir().unwrap();
        let (memory, archive) = start(directory.path(), 1000);
        let text = "a line of about the length one has, with some detail. ".repeat(6);
        let written = Instant::now();
        const RECORDS: u64 = 1_500_000;
        for index in 0..RECORDS {
            let mut log = log(&text, now_ns());
            log.trace_id = Some(format!("{:032x}", index / 10));
            log.span_id = Some(format!("{index:016x}"));
            log.attributes.insert("order".to_string(), json!(index));
            memory.store(log);
            if index % 2000 == 0 {
                archive.flush().unwrap();
            }
        }
        archive.flush().unwrap();
        println!("{RECORDS} records written in {:?}", written.elapsed());

        let trace = format!("{:032x}", (RECORDS - 5000) / 10);
        let order = [vec!["order".to_string(), (RECORDS - 5000).to_string()]];
        let none = LogsFilter::default();
        for (name, filter) in [
            ("newest", none),
            (
                "one trace",
                LogsFilter {
                    trace_id: Some(&trace),
                    ..none
                },
            ),
            (
                "one service",
                LogsFilter {
                    service_name: Some("tes"),
                    ..none
                },
            ),
            (
                "one attribute",
                LogsFilter {
                    attributes: Some(&order),
                    ..none
                },
            ),
            ("after a cursor", after(RECORDS - 5000)),
        ] {
            let started = Instant::now();
            let page = archive
                .page(&LogMatcher::new(&filter).unwrap(), 0, 1000)
                .unwrap();
            println!(
                "{name}: {} of {} in {:?}",
                page.logs.len(),
                page.total,
                started.elapsed()
            );
            assert!(page.total > 0, "{name}");
        }
        let status = archive.status();
        println!("{} bytes on disk", status.physical_bytes);
        assert!(status.physical_bytes <= status.max_disk_bytes);
        assert!(archive.evicted().count > 0);
        archive.shutdown();
    }
}
