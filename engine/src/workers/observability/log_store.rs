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
//! An answer is what the file holds and what still waits for it, so reading
//! never waits for the writer: not for a slow disk, and not for a full one.
//!
//! The numbering lives on with the file: the same `store_id`, and sequences
//! that go on where they were. An engine that didn't close the file may have
//! given out more numbers than it wrote, and readers may hold them. The next
//! one therefore goes on [`NUMBERS_PER_SECOND`] further for each second since
//! the last write, and reports the gap as evicted.

use std::cmp::Reverse;
use std::collections::VecDeque;
use std::fs::{File, TryLockError};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, mpsc};
use std::time::{Duration, Instant};

use rusqlite::{Connection, ToSql, Transaction, params, params_from_iter};

use super::config::LogStorageConfig;
use super::otel::{LogMatcher, LogsPage, StoredLog};
use super::trace_store::{
    checkpoint_truncate, configure_read_connection, directory_size, reclaim_free_pages,
    set_private_permissions,
};

pub(super) const DATABASE_FILE: &str = "logs.sqlite3";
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
const PENDING_MAX_BYTES: u64 = 64 * 1024 * 1024;
const RETENTION_INTERVAL: Duration = Duration::from_secs(60);
const DELETE_CHUNK: usize = 1000;
const CAP_HIGH_PERCENT: u64 = 90;
/// Little below, so that each time only a few make room and nobody waits long.
const CAP_LOW_PERCENT: u64 = 88;
/// A larger record is not kept on disk, nor one over this share of the cap.
const RECORD_MAX_BYTES: u64 = 8 * 1024 * 1024;
const LARGE_RECORD_DIVISOR: u64 = 16;
/// Between two tries to keep the limits.
const RETRY_INTERVAL: Duration = Duration::from_secs(1);
/// Pages given back to the disk at a time.
const SHRINK_PAGES: u64 = 2048;
const BACKOFF_MIN: Duration = Duration::from_secs(1);
const BACKOFF_MAX: Duration = Duration::from_secs(30);
const ANSWER_WAIT: Duration = Duration::from_secs(5);
/// How long another store may have to wait for the file. Longer than for an
/// answer: after it, that store would go without.
const CLOSE_WAIT: Duration = Duration::from_secs(30);
/// More than an engine can store.
const NUMBERS_PER_SECOND: u64 = 1 << 20;
/// From here on a count reads an index instead of the records.
const FAR_BEHIND: u64 = 50_000;

const SCHEMA_SQL: &str = "
    CREATE TABLE IF NOT EXISTS storage_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
    CREATE TABLE IF NOT EXISTS logs (
        sequence INTEGER PRIMARY KEY,
        time_ns INTEGER NOT NULL,
        effective_ns INTEGER NOT NULL,
        severity INTEGER NOT NULL,
        severity_text TEXT NOT NULL,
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
    fn one(log: &StoredLog) -> Self {
        Self {
            count: 1,
            newest_time: log.timestamp_unix_nano,
            newest_sequence: log.sequence,
        }
    }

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

    fn sum<'a>(all: impl IntoIterator<Item = &'a Self>) -> Self {
        let mut sum = Self::default();
        all.into_iter().for_each(|one| sum.add(*one));
        sum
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
    #[cfg(test)]
    Flush(mpsc::Sender<Result<(), String>>),
    /// Drop the records up to this sequence.
    Clear(u64, mpsc::Sender<Result<(), String>>),
    /// Close the file; `true` when no more numbers will be given out for it.
    Stop(bool, mpsc::Sender<Result<(), String>>),
}

impl Command {
    fn refuse(self) {
        let answer = match self {
            #[cfg(test)]
            Self::Flush(answer) => answer,
            Self::Clear(_, answer) | Self::Stop(_, answer) => answer,
        };
        let _ = answer.send(Err("the log store is closing".to_string()));
    }
}

/// What the writer commits at once.
#[derive(Clone)]
struct Batch {
    records: Vec<Arc<StoredLog>>,
    gaps: Vec<Evicted>,
    /// Every record up to this sequence is in the file with this batch, or
    /// counted as evicted there.
    through: u64,
}

#[derive(Default)]
struct Pending {
    /// Shared, so that a query copies them without holding everybody up.
    records: VecDeque<Arc<StoredLog>>,
    bytes: u64,
    /// Records that never reach the disk. Each waits at its place among the
    /// others, or the file would know of it before the records in front of
    /// it. Those with no record in between are one.
    gaps: VecDeque<Evicted>,
    /// What the writer has in hand, until it is in the file or given back.
    writing: Option<Arc<Batch>>,
    /// Every record up to this sequence is in the file, or counted there.
    through: u64,
    commands: VecDeque<Command>,
    limits_changed: bool,
    /// Records had to go before they were written, and since then there was
    /// always another batch waiting.
    overflowed: bool,
    stopped: bool,
}

/// How the file was found.
#[derive(Debug, Clone, Copy)]
pub struct OpenedAt {
    pub last_sequence: u64,
    /// Where another store than the one that wrote last has to go on, when
    /// that one didn't close the file.
    pub continue_after: Option<u64>,
    pub newest_time: u64,
    /// When that was. What is missing before `continue_after` is older.
    pub opened_time: u64,
}

pub struct LogDiskStore {
    directory: PathBuf,
    database_path: PathBuf,
    store_id: String,
    opened: OpenedAt,
    /// Whether the sequences given out are known to go on from the file.
    numbered: AtomicBool,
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
    const STRING: usize = std::mem::size_of::<String>();
    let attributes: usize = log
        .attributes
        .iter()
        .map(|(key, value)| STRING + key.len() + json_weight(value))
        .sum();
    let resource: usize = log
        .resource
        .iter()
        .map(|(key, value)| 2 * STRING + key.len() + value.len())
        .sum();
    let names = [
        &log.trace_id,
        &log.span_id,
        &log.instrumentation_scope_name,
        &log.instrumentation_scope_version,
    ];
    let names: usize = names.into_iter().flatten().map(String::len).sum();
    // The service stands there twice, once to search by.
    let names = names + 2 * log.service_name.len() + 2 * log.severity_text.len();
    (log.body.len() + attributes + resource + names + 256) as u64
}

/// With what a value takes that holds nothing: a million empty strings are no
/// small list.
fn json_weight(value: &serde_json::Value) -> usize {
    const SLOT: usize = std::mem::size_of::<serde_json::Value>();
    const KEY: usize = std::mem::size_of::<String>();
    SLOT + match value {
        serde_json::Value::String(text) => text.len(),
        serde_json::Value::Array(items) => items.iter().map(json_weight).sum(),
        serde_json::Value::Object(fields) => fields
            .iter()
            .map(|(key, value)| KEY + key.len() + json_weight(value))
            .sum(),
        _ => 0,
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
        if directory.join("traces.sqlite3").exists() {
            // Each store deletes by the size of its whole directory.
            return Err(failed("open", "traces are kept there".to_string()));
        }
        let lock =
            File::create(directory.join(LOCK_FILE)).map_err(|e| failed("lock", e.to_string()))?;
        match lock.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => {
                return Err(failed(
                    "lock",
                    "it is in use, by another engine?".to_string(),
                ));
            }
            Err(TryLockError::Error(error)) => tracing::warn!(
                %error,
                directory = %directory.display(),
                "this file system has no locks: don't start a second engine on these logs"
            ),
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
            opened: opened.at,
            numbered: AtomicBool::new(opened.at.continue_after.is_none()),
            max_disk_bytes: AtomicU64::new(config.max_disk_bytes),
            retention_seconds: AtomicU64::new(config.retention_seconds),
            pending: Mutex::new(Pending {
                // What is missing in the gap counts as one.
                through: opened.at.continue_after.unwrap_or(opened.at.last_sequence),
                ..Pending::default()
            }),
            work: Condvar::new(),
            evicted: Mutex::new(opened.evicted),
            last_error: Mutex::default(),
        });
        let weak = Arc::downgrade(&store);
        std::thread::Builder::new()
            .name("iii-log-store".to_string())
            .spawn(move || {
                let mut writer = Writer::new(connection, lock);
                let mut closed = None;
                while closed.is_none()
                    && let Some(store) = weak.upgrade()
                {
                    closed = writer.turn(&store);
                }
                // The file and its lock are free before anybody hears so.
                drop(writer);
                if let Some((answer, outcome)) = closed {
                    let _ = answer.send(outcome);
                }
            })
            .map_err(|error| format!("cannot start the log writer: {error}"))?;
        Ok(store)
    }

    pub fn store_id(&self) -> &str {
        &self.store_id
    }

    pub fn directory(&self) -> &Path {
        &self.directory
    }

    pub fn opened(&self) -> OpenedAt {
        self.opened
    }

    /// Back at the store that has been numbering on, the file is only as far
    /// as it was found.
    pub fn go_on_from_file(&self) {
        lock(&self.pending).through = self.opened.last_sequence;
    }

    /// The last sequence whose record is in the file or counted there.
    pub fn through(&self) -> u64 {
        lock(&self.pending).through
    }

    /// The store that hands its records over goes on from the file's numbers.
    pub fn set_numbered(&self) {
        self.numbered.store(true, Ordering::Relaxed);
    }

    /// What is gone for good.
    pub fn evicted(&self) -> Evicted {
        let pending = lock(&self.pending);
        let mut evicted = *lock(&self.evicted);
        evicted.add(Evicted::sum(&pending.gaps));
        if let Some(batch) = &pending.writing {
            evicted.add(Evicted::sum(&batch.gaps));
        }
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
        let share = self.max_disk_bytes.load(Ordering::Relaxed) / LARGE_RECORD_DIVISOR;
        if weight > share.min(RECORD_MAX_BYTES) {
            pending.leave_out(Evicted::one(&log));
            return;
        }
        pending.bytes += weight;
        pending.records.push_back(Arc::new(log));
        pending.keep_bound();
        let waiting = pending.records.len();
        if waiting == 1 || pending.is_batch() {
            self.work.notify_one();
        }
    }

    /// Records the store numbered that this archive never got, behind those it
    /// has got so far.
    pub fn note_missing(&self, evicted: Evicted) {
        lock(&self.pending).leave_out(evicted);
    }

    fn ask(
        &self,
        wait: Duration,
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
            .recv_timeout(wait)
            .map_err(|_| "timed out waiting for the log writer".to_string())?
    }

    #[cfg(test)]
    pub fn flush(&self) -> Result<(), String> {
        self.ask(ANSWER_WAIT, Command::Flush)
    }

    /// Drops the records up to `sequence`; later ones stay.
    pub fn clear(&self, sequence: u64) -> Result<(), String> {
        self.ask(ANSWER_WAIT, |answer| Command::Clear(sequence, answer))
    }

    /// Writes what waits and closes the file. Takes nothing more afterwards.
    /// `for_good` when the store that numbers the records ends as well;
    /// otherwise it may give out more numbers, and the file says so.
    /// An error when it isn't closed after a while; the writer goes on.
    pub fn close(&self, for_good: bool) -> Result<(), String> {
        if self.is_closed() {
            return Ok(());
        }
        let wait = if for_good { ANSWER_WAIT } else { CLOSE_WAIT };
        let closed = self.ask(wait, |answer| Command::Stop(for_good, answer));
        lock(&self.pending).stopped = true;
        closed.inspect_err(|error| tracing::warn!(%error, "log storage did not close cleanly"))
    }

    pub fn is_closed(&self) -> bool {
        lock(&self.pending).stopped
    }

    pub fn status(&self) -> LogStorageStatus {
        let overflowed = lock(&self.pending).overflowed;
        let last_error = lock(&self.last_error).clone().or_else(|| {
            overflowed.then(|| {
                "logs come faster than the disk takes them, and the oldest that wait are lost"
                    .to_string()
            })
        });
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
    /// what is gone for good, in one snapshot. Doesn't wait for the writer.
    pub fn page(
        &self,
        matcher: &LogMatcher<'_>,
        offset: usize,
        limit: usize,
    ) -> Result<LogsPage, String> {
        // Before the file is read: what is written in between is then in
        // both, and `Waiting::beyond` sorts that out.
        let waiting = lock(&self.pending).waiting();
        let mut connection =
            Connection::open(&self.database_path).map_err(|error| error.to_string())?;
        configure_read_connection(&mut connection)?;
        let snapshot = connection.transaction().map_err(|e| e.to_string())?;
        self.read_page(&snapshot, matcher, waiting, offset, limit)
            .map_err(|error| format!("cannot read stored logs: {error}"))
    }

    fn read_page(
        &self,
        snapshot: &Transaction<'_>,
        matcher: &LogMatcher<'_>,
        waiting: Waiting,
        offset: usize,
        limit: usize,
    ) -> rusqlite::Result<LogsPage> {
        let through = read_number(snapshot, "last_sequence")?;
        let last_sequence = through.max(waiting.last_sequence);
        let (waiting, lost) = waiting.beyond(through, matcher);
        let mut evicted = read_evicted(snapshot)?;
        evicted.add(lost);
        // Each record to add may move the page by one. So the file is read from
        // that much earlier, and the page cut from both together.
        let skip = offset.saturating_sub(waiting.len());
        let offset = offset - skip;
        let take = limit.saturating_add(offset);

        let (condition, values) = condition(matcher);
        let order = if matcher.after.is_some() {
            "sequence"
        } else {
            "time_ns DESC, sequence"
        };
        let bound = || params_from_iter(values.iter().map(AsRef::as_ref));
        let mut logs = Vec::new();
        let mut total = 0;
        // SQLite's integers end in the year 2262. A bound past that finds
        // everything past it; if there is such a record, it says the rest.
        let past = [matcher.start_time_ns, matcher.end_time_ns]
            .into_iter()
            .flatten()
            .any(|bound| i64::try_from(bound).is_err())
            && snapshot.query_row(
                "SELECT EXISTS(SELECT 1 FROM logs WHERE time_ns = ?1)",
                [i64::MAX],
                |row| row.get(0),
            )?;
        if past || matcher.reads_attributes() {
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
                if total >= skip && logs.len() < take {
                    logs.push(log);
                }
                total += 1;
            }
        } else {
            // `+` keeps SQLite from counting by sequence, which reads the
            // records themselves.
            let far = matcher
                .after
                .is_some_and(|after| through.saturating_sub(after) > FAR_BEHIND);
            let counted = if far {
                condition.replace("sequence > ?", "+sequence > ?")
            } else {
                condition.clone()
            };
            total = snapshot.query_row(
                &format!("SELECT COUNT(*) FROM logs WHERE {counted}"),
                bound(),
                |row| row.get::<_, i64>(0),
            )? as usize;
            let mut statement = snapshot.prepare(&format!(
                "SELECT payload FROM logs WHERE {condition} ORDER BY {order} LIMIT {} OFFSET {}",
                sql(take as u64),
                sql(skip as u64),
            ))?;
            let mut rows = statement.query(bound())?;
            while let Some(row) = rows.next()? {
                logs.extend(decode(row.get_ref(0)?.as_str()?));
            }
        }
        if !waiting.is_empty() {
            total += waiting.len();
            logs.extend(waiting);
            if matcher.after.is_some() {
                logs.sort_by_key(|log| log.sequence);
            } else {
                logs.sort_by_key(|log| (Reverse(log.timestamp_unix_nano), log.sequence));
            }
            logs = logs.into_iter().skip(offset).take(limit).collect();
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

/// What a query has to add to the file, as it was before the file was read.
struct Waiting {
    records: Vec<Arc<StoredLog>>,
    /// The newest sequence of all of them.
    last_sequence: u64,
    gaps: Vec<Evicted>,
}

impl Waiting {
    /// What a file that holds everything up to `through` doesn't have yet: the
    /// records that match, and what is lost.
    fn beyond(self, through: u64, matcher: &LogMatcher<'_>) -> (Vec<StoredLog>, Evicted) {
        let missing = self.gaps.iter().filter(|gap| gap.newest_sequence > through);
        let lost = Evicted::sum(missing);
        let records = self
            .records
            .into_iter()
            .filter(|log| log.sequence > through && matcher.matches(log))
            .map(|log| (*log).clone())
            .collect();
        (records, lost)
    }
}

impl Pending {
    /// Counts what is missing behind all that came so far.
    fn leave_out(&mut self, gone: Evicted) {
        let last = self.records.back().map_or(0, |log| log.sequence);
        match self.gaps.back_mut() {
            Some(gap) if gap.newest_sequence > last => gap.add(gone),
            _ => self.gaps.push_back(gone),
        }
    }

    /// Takes the gaps in front of the next record that waits.
    fn gaps_in_front(&mut self) -> Vec<Evicted> {
        let next = self.records.front().map_or(u64::MAX, |log| log.sequence);
        let end = self.gaps.partition_point(|gap| gap.newest_sequence < next);
        self.gaps.drain(..end).collect()
    }

    /// Drops the oldest records until the rest fits.
    fn keep_bound(&mut self) {
        while self.bytes > PENDING_MAX_BYTES && self.records.len() > 1 {
            self.overflowed = true;
            self.drop_oldest();
        }
    }

    /// Whether there is enough to write without waiting for more.
    fn is_batch(&self) -> bool {
        self.records.len() >= BATCH_MAX_RECORDS || self.bytes >= BATCH_MAX_BYTES
    }

    /// Hands the writer what comes next, if anything does.
    fn next_batch(&mut self) -> Option<Arc<Batch>> {
        if self.is_written() {
            return None;
        }
        let mut records = Vec::new();
        let mut bytes = 0;
        while records.len() < BATCH_MAX_RECORDS && bytes < BATCH_MAX_BYTES {
            let Some(log) = self.records.pop_front() else {
                break;
            };
            bytes += weight(&log);
            records.push(log);
        }
        self.bytes = self.bytes.saturating_sub(bytes);
        let mut batch = Batch {
            through: records.last().map_or(0, |log| log.sequence),
            records,
            gaps: self.gaps_in_front(),
        };
        batch.through = batch.through.max(Evicted::sum(&batch.gaps).newest_sequence);
        let batch = Arc::new(batch);
        self.writing = Some(batch.clone());
        Some(batch)
    }

    /// The writer couldn't: the batch waits again, before what came meanwhile.
    fn give_back(&mut self, batch: Arc<Batch>) {
        self.writing = None;
        let batch = Arc::unwrap_or_clone(batch);
        for gap in batch.gaps.into_iter().rev() {
            self.gaps.push_front(gap);
        }
        for log in batch.records.into_iter().rev() {
            self.bytes += weight(&log);
            self.records.push_front(log);
        }
        self.keep_bound();
    }

    fn waiting(&self) -> Waiting {
        let writing = self.writing.as_deref();
        Waiting {
            records: writing
                .map_or(&[][..], |batch| &batch.records)
                .iter()
                .chain(&self.records)
                .cloned()
                .collect(),
            last_sequence: self
                .records
                .back()
                .map_or(0, |log| log.sequence)
                .max(self.gaps.back().map_or(0, |gap| gap.newest_sequence))
                .max(writing.map_or(0, |batch| batch.through)),
            gaps: writing
                .map_or(&[][..], |batch| &batch.gaps)
                .iter()
                .chain(&self.gaps)
                .copied()
                .collect(),
        }
    }

    /// Forgets the records up to `sequence`, in a batch without records: a list
    /// or a count beside the writer still finds what it drops.
    fn clear(&mut self, sequence: u64) -> Arc<Batch> {
        while self
            .records
            .front()
            .is_some_and(|log| log.sequence <= sequence)
        {
            self.drop_oldest();
        }
        let gaps = self.gaps_in_front();
        let batch = Arc::new(Batch {
            records: Vec::new(),
            // A gap may be newer. Nothing waits in front of it.
            through: sequence.max(Evicted::sum(&gaps).newest_sequence),
            gaps,
        });
        self.writing = Some(batch.clone());
        batch
    }

    fn drop_oldest(&mut self) {
        if let Some(oldest) = self.records.pop_front() {
            self.bytes = self.bytes.saturating_sub(weight(&oldest));
            let mut gap = Evicted::sum(&self.gaps_in_front());
            gap.add(Evicted::one(&oldest));
            self.gaps.push_front(gap);
        }
    }

    /// Somebody waits for an answer.
    fn is_asked(&self) -> bool {
        !self.commands.is_empty()
    }

    fn is_written(&self) -> bool {
        self.records.is_empty() && self.gaps.is_empty()
    }

    fn is_idle(&self) -> bool {
        !self.is_asked() && !self.limits_changed && self.is_written()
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
        add("severity_text = ?", Box::new(text.to_ascii_lowercase()));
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
    at: OpenedAt,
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
    let opened = open_file(connection).map_err(|error| error.to_string())?;
    // On the disk before the first number is given out: a power cut must not
    // take back that the file is in use.
    checkpoint_truncate(connection);
    Ok(opened)
}

fn open_file(connection: &mut Connection) -> rusqlite::Result<Opened> {
    connection.execute_batch(SCHEMA_SQL)?;
    connection.pragma_update(None, "user_version", SCHEMA_VERSION)?;
    let transaction = connection.transaction()?;
    let mut store_id = match read_meta(&transaction, "store_id")? {
        Some(id) => id,
        None => {
            let id = uuid::Uuid::new_v4().simple().to_string();
            write_meta(&transaction, "store_id", &id)?;
            write_meta(&transaction, "clean", "1")?;
            id
        }
    };
    let evicted = read_evicted(&transaction)?;
    let (highest, newest): (i64, i64) = transaction.query_row(
        "SELECT IFNULL(MAX(sequence), 0), IFNULL(MAX(time_ns), 0) FROM logs",
        [],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    let last_sequence = read_number(&transaction, "last_sequence")?
        .max(highest as u64)
        .max(evicted.newest_sequence);
    let now = now_ns();
    let written_at = read_number(&transaction, "written_at")?;
    let mut continue_after = None;
    if read_meta(&transaction, "clean")?.as_deref() != Some("1") {
        if now < written_at {
            // The clock was set back, so nobody can tell how far the numbers
            // went. As another store, readers start over and miss nothing.
            store_id = uuid::Uuid::new_v4().simple().to_string();
            write_meta(&transaction, "store_id", &store_id)?;
        }
        let silent = now.saturating_sub(written_at) / 1_000_000_000;
        // Kept as well: this engine may end the same way before it writes.
        let from = last_sequence.max(read_number(&transaction, "continue_after")?);
        let after = from + NUMBERS_PER_SECOND * (silent + 1);
        write_meta(&transaction, "continue_after", &after.to_string())?;
        continue_after = Some(after);
    }
    write_meta(&transaction, "last_sequence", &last_sequence.to_string())?;
    write_meta(&transaction, "written_at", &now.to_string())?;
    write_meta(&transaction, "clean", "0")?;
    transaction.commit()?;
    Ok(Opened {
        store_id,
        at: OpenedAt {
            last_sequence,
            continue_after,
            newest_time: (newest as u64).max(evicted.newest_time),
            opened_time: now,
        },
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
    /// The limits are not kept yet: somebody asked meanwhile, or a reader
    /// holds the file.
    unfinished: bool,
    /// Held as long as the connection is open.
    _lock: File,
}

/// Who waits to hear that the file is closed, and how it went.
type Closed = (mpsc::Sender<Result<(), String>>, Result<(), String>);

impl Writer {
    fn new(connection: Connection, lock: File) -> Self {
        Self {
            connection,
            aged: None,
            retry: None,
            unfinished: false,
            _lock: lock,
        }
    }

    /// Waits for work and does it. Answers once the store is to be closed.
    fn turn(&mut self, store: &LogDiskStore) -> Option<Closed> {
        let command = {
            let (pending, _) = store
                .work
                .wait_timeout_while(lock(&store.pending), RETENTION_INTERVAL, |p| p.is_idle())
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            // Let a batch gather, or after an error the disk recover.
            let (wait, recovering) = match self.retry {
                Some((at, _)) => (at.saturating_duration_since(Instant::now()), true),
                None if self.unfinished => (RETRY_INTERVAL, false),
                None => (BATCH_INTERVAL, false),
            };
            let (mut pending, _) = store
                .work
                .wait_timeout_while(pending, wait, |p| {
                    p.commands.is_empty() && (recovering || !p.is_batch())
                })
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            pending.commands.pop_front()
        };
        // One at a time: what stands behind a stop is still there to be refused.
        match command {
            None => {
                let _ = self.attempt(store, |writer| writer.work_off(store));
            }
            #[cfg(test)]
            Some(Command::Flush(answer)) => {
                let _ = answer.send(self.attempt(store, |writer| writer.work_off(store)));
            }
            Some(Command::Clear(sequence, answer)) => {
                let cleared = self.attempt(store, |writer| writer.clear(store, sequence));
                let done = cleared.is_ok();
                let _ = answer.send(cleared);
                if done {
                    self.shrink();
                }
            }
            Some(Command::Stop(for_good, answer)) => {
                let outcome = self.attempt(store, |writer| writer.close(store, for_good));
                return Some((answer, outcome));
            }
        }
        None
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

    /// Writes what waits and keeps to the limits. A command that comes
    /// meanwhile is not kept waiting for all of it.
    fn work_off(&mut self, store: &LogDiskStore) -> rusqlite::Result<()> {
        self.unfinished = false;
        loop {
            let (batch, limits_changed, urgent) = {
                let mut pending = lock(&store.pending);
                (
                    pending.next_batch(),
                    std::mem::take(&mut pending.limits_changed),
                    pending.is_asked(),
                )
            };
            let wrote = batch.is_some();
            if let Some(batch) = batch {
                let written = self.write(&batch);
                let mut pending = lock(&store.pending);
                match written {
                    Ok(evicted) => {
                        pending.writing = None;
                        pending.through = pending.through.max(batch.through);
                        pending.overflowed &= pending.is_batch();
                        *lock(&store.evicted) = evicted;
                    }
                    Err(error) => {
                        pending.give_back(batch);
                        pending.limits_changed |= limits_changed;
                        return Err(error);
                    }
                }
            }
            if wrote || limits_changed {
                self.finish(store, |writer| writer.keep_size(store))?;
            }
            if !wrote || urgent {
                break;
            }
        }
        self.finish(store, |writer| writer.keep_age(store))
    }

    /// Runs `upkeep`, which answers whether it got through. What is left is
    /// done next time, also when no record comes any more.
    fn finish(
        &mut self,
        store: &LogDiskStore,
        upkeep: impl FnOnce(&mut Self) -> rusqlite::Result<bool>,
    ) -> rusqlite::Result<()> {
        let outcome = upkeep(self);
        if !matches!(outcome, Ok(true)) {
            self.unfinished = true;
            lock(&store.pending).limits_changed = true;
        }
        outcome.map(|_| ())
    }

    /// Runs `work` in one transaction with what it evicts, and answers what
    /// the file has evicted by then.
    fn evicting(
        &mut self,
        work: impl FnOnce(&Transaction<'_>, &mut Evicted) -> rusqlite::Result<()>,
    ) -> rusqlite::Result<Evicted> {
        let transaction = self.connection.transaction()?;
        let mut evicted = read_evicted(&transaction)?;
        let before = evicted;
        work(&transaction, &mut evicted)?;
        if evicted != before {
            write_evicted(&transaction, evicted)?;
        }
        transaction.commit()?;
        Ok(evicted)
    }

    fn write(&mut self, batch: &Batch) -> rusqlite::Result<Evicted> {
        self.evicting(|transaction, evicted| {
            evicted.add(Evicted::sum(&batch.gaps));
            let mut insert = transaction.prepare_cached(
                "INSERT OR REPLACE INTO logs(sequence, time_ns, effective_ns, severity,
                    severity_text, service, trace_id, span_id, payload)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            )?;
            for log in &batch.records {
                let payload = serde_json::to_string(log.as_ref())
                    .map_err(|error| rusqlite::Error::ToSqlConversionFailure(error.into()))?;
                insert.execute(params![
                    sql(log.sequence),
                    sql(log.timestamp_unix_nano),
                    sql(log.effective_time()),
                    log.severity_number,
                    log.severity_text.to_ascii_lowercase(),
                    log.service_name.to_lowercase(),
                    log.trace_id,
                    log.span_id,
                    payload,
                ])?;
            }
            if batch.through > read_number(transaction, "last_sequence")? {
                write_meta(transaction, "last_sequence", &batch.through.to_string())?;
            }
            write_meta(transaction, "written_at", &now_ns().to_string())
        })
    }

    /// Empties the file up to `sequence` in one step: deleting record by
    /// record takes far longer than anybody waits.
    fn clear(&mut self, store: &LogDiskStore, sequence: u64) -> rusqlite::Result<()> {
        let batch = lock(&store.pending).clear(sequence);
        let cleared = self.evicting(|transaction, evicted| {
            evicted.add(Evicted::sum(&batch.gaps));
            let (count, time, last): (i64, i64, i64) = transaction.query_row(
                "SELECT COUNT(*), IFNULL(MAX(time_ns), 0), IFNULL(MAX(sequence), 0)
                 FROM logs INDEXED BY logs_by_time WHERE +sequence <= ?1",
                [sql(sequence)],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )?;
            evicted.add(Evicted {
                count: count as u64,
                newest_time: time as u64,
                newest_sequence: last as u64,
            });
            let settled = read_number(transaction, "last_sequence")?.max(batch.through);
            write_meta(transaction, "last_sequence", &settled.to_string())?;
            // What arrived since, at most a batch or two, is set aside.
            transaction.execute(
                "CREATE TEMP TABLE later AS SELECT * FROM logs WHERE sequence > ?1",
                [sql(sequence)],
            )?;
            transaction.execute_batch(
                "DELETE FROM logs;
                 INSERT INTO logs SELECT * FROM later;
                 DROP TABLE later;",
            )
        });
        let mut pending = lock(&store.pending);
        match cleared {
            Ok(evicted) => {
                pending.writing = None;
                pending.through = pending.through.max(batch.through);
                pending.overflowed &= pending.is_batch();
                *lock(&store.evicted) = evicted;
                Ok(())
            }
            Err(error) => {
                pending.give_back(batch);
                Err(error)
            }
        }
    }

    /// Gives the disk its space back after [`Self::clear`]. Little is left to
    /// copy, so this is faster than freeing page by page.
    fn shrink(&self) {
        if self.connection.execute_batch("VACUUM").is_err() {
            let _ = reclaim_free_pages(&self.connection);
        }
        checkpoint_truncate(&self.connection);
    }

    fn close(&mut self, store: &LogDiskStore, for_good: bool) -> rusqlite::Result<()> {
        // First of all, so that there is an end to what has to be written.
        let late = {
            let mut pending = lock(&store.pending);
            pending.stopped = true;
            std::mem::take(&mut pending.commands)
        };
        for command in late {
            command.refuse();
        }
        while !lock(&store.pending).is_written() {
            self.work_off(store)?;
        }
        if for_good && store.numbered.load(Ordering::Relaxed) {
            write_meta(&self.connection, "clean", "1")?;
        }
        checkpoint_truncate(&self.connection);
        Ok(())
    }

    /// Deletes one chunk of the records `which` selects, in its order.
    fn delete(&mut self, store: &LogDiskStore, which: &str, bound: i64) -> rusqlite::Result<usize> {
        let mut deleted = 0;
        let evicted = self.evicting(|transaction, evicted| {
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
        *lock(&store.evicted) = evicted;
        Ok(deleted)
    }

    fn keep_age(&mut self, store: &LogDiskStore) -> rusqlite::Result<bool> {
        let retention = store.retention_seconds.load(Ordering::Relaxed);
        let done = self
            .aged
            .is_some_and(|(at, checked)| checked == retention && at.elapsed() < RETENTION_INTERVAL);
        if retention == 0 || done {
            return Ok(true);
        }
        let cutoff = now_ns().saturating_sub(retention.saturating_mul(1_000_000_000));
        let which = "effective_ns < ?1 ORDER BY effective_ns";
        while self.delete(store, which, sql(cutoff))? == DELETE_CHUNK {
            if lock(&store.pending).is_asked() {
                return Ok(false);
            }
        }
        // A few free pages are for the next records. More than that were
        // freed by a shorter limit.
        let (file, used) = self.file_and_used_bytes()?;
        if file - used > file / 4 && !self.shrink_file(store)? {
            return Ok(false);
        }
        self.aged = Some((Instant::now(), retention));
        Ok(true)
    }

    fn keep_size(&mut self, store: &LogDiskStore) -> rusqlite::Result<bool> {
        let max = store.max_disk_bytes.load(Ordering::Relaxed);
        let physical = directory_size(&store.directory).unwrap_or(0);
        if physical <= max / 100 * CAP_HIGH_PERCENT {
            return Ok(true);
        }
        let (file, used) = self.file_and_used_bytes()?;
        if physical.saturating_sub(file) > max / 20 {
            // The journal, after a burst or while a reader held it.
            checkpoint_truncate(&self.connection);
        }
        if used > max / 100 * CAP_HIGH_PERCENT {
            loop {
                let (_, used) = self.file_and_used_bytes()?;
                let excess = used.saturating_sub(max / 100 * CAP_LOW_PERCENT);
                let Some(last) = self.oldest_worth(excess)? else {
                    break;
                };
                self.delete(store, "sequence <= ?1 ORDER BY sequence", last)?;
                if lock(&store.pending).is_asked() {
                    return Ok(false);
                }
            }
        }
        // Free pages stay in the file for the next records, unless the limit
        // became lower: giving them back moves the newest ones into the holes.
        if directory_size(&store.directory).unwrap_or(0) > max {
            return self.shrink_file(store);
        }
        Ok(true)
    }

    /// Gives free pages back to the disk, some at a time. `false` when
    /// somebody asked meanwhile, or a reader holds the file.
    fn shrink_file(&self, store: &LogDiskStore) -> rusqlite::Result<bool> {
        let step = format!("PRAGMA incremental_vacuum({SHRINK_PAGES})");
        loop {
            let (before, used) = self.file_and_used_bytes()?;
            if before > used {
                let mut vacuum = self.connection.prepare_cached(&step)?;
                let mut rows = vacuum.query([])?;
                while rows.next()?.is_some() {}
            }
            let busy: i64 =
                self.connection
                    .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| row.get(0))?;
            let (after, used) = self.file_and_used_bytes()?;
            if after == used && busy == 0 {
                return Ok(true);
            }
            if busy != 0 || after >= before || lock(&store.pending).is_asked() {
                return Ok(false);
            }
        }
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

    fn file_and_used_bytes(&self) -> rusqlite::Result<(u64, u64)> {
        let number = |pragma: &str| -> rusqlite::Result<u64> {
            self.connection
                .query_row(&format!("PRAGMA {pragma}"), [], |row| row.get::<_, i64>(0))
                .map(|value| value as u64)
        };
        let page = number("page_size")?;
        let pages = number("page_count")?;
        Ok((pages * page, (pages - number("freelist_count")?) * page))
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
        let _ = archive.close(true);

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
        let _ = archive.close(true);
    }

    #[test]
    fn after_a_crash_no_number_is_given_out_twice() {
        let directory = tempfile::tempdir().unwrap();
        let (memory, archive) = start(directory.path(), 10);
        memory.store(log("one", now_ns()));
        let _ = archive.close(true);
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
        let second = page.logs[1].sequence;
        assert_eq!(found(&page), [(1, "one"), (second, "two")]);
        // Past all the first engine could have given out.
        assert!(second > NUMBERS_PER_SECOND);
        // A reader that had reached 1 learns that it may have missed some.
        assert_eq!(page.newest_evicted_sequence, second - 1);
        // And one that goes by time, for all of the time until now.
        assert!(page.newest_evicted.unwrap() > page.logs[0].timestamp_unix_nano);
        assert_eq!(page.evicted, 1);

        // Once more, before anything was written: further still.
        let _ = archive.close(false);
        let again = open(directory.path());
        assert!(again.opened().continue_after.unwrap() > second);
        let _ = again.close(false);
        let again = open(directory.path());
        assert!(again.opened().continue_after.unwrap() > second + NUMBERS_PER_SECOND);
        let _ = again.close(false);
    }

    #[test]
    fn disk_and_memory_answer_alike() {
        let directory = tempfile::tempdir().unwrap();
        let (memory, archive) = start(directory.path(), 1000);
        let base = now_ns() / 1_000_000 * 1_000_000;
        for index in 0..40u64 {
            let mut log = log(&format!("record {index}"), base + index / 3 * 1_000_000);
            log.severity_number = (index % 24) as i32;
            log.severity_text = ["info", "WARN", "Warn\0two"][index as usize % 3].to_string();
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
                severity_text: Some("warn\0TWO"),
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
        let _ = archive.close(true);
    }

    #[test]
    fn an_archive_joined_later_gets_what_memory_holds() {
        let directory = tempfile::tempdir().unwrap();
        let (memory, archive) = start(directory.path(), 10);
        memory.store(log("earlier", now_ns()));
        let _ = archive.close(true);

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
        let _ = archive.close(false);
        memory.set_max_logs(1);
        memory.store(log("missed", now_ns()));
        memory.store(log("caught up", now_ns()));
        let archive = open(directory.path());
        memory.attach_archive(&archive);
        let page = read(&archive, &after(4));
        assert_eq!(found(&page), [(5, "new"), (7, "caught up")]);
        assert_eq!((page.evicted, page.newest_evicted_sequence), (2, 6));

        // Another directory is another store and starts with what comes; back
        // in the first one nothing stands twice.
        let elsewhere = tempfile::tempdir().unwrap();
        memory.detach_archive();
        let _ = archive.close(false);
        let other = open(elsewhere.path());
        memory.attach_archive(&other);
        memory.store(log("elsewhere", now_ns()));
        assert_eq!(found(&read(&other, &after(0))), [(1, "elsewhere")]);
        memory.detach_archive();
        let _ = other.close(false);
        let archive = open(directory.path());
        memory.attach_archive(&archive);
        memory.store(log("back", now_ns()));
        let page = read(&archive, &after(6));
        assert_eq!(page.logs.len(), 2);
        assert_eq!(page.logs[0].body, "caught up");
        assert_eq!(page.logs[1].body, "back");
        assert!(page.logs[1].sequence > NUMBERS_PER_SECOND);
        let _ = archive.close(true);
    }

    #[test]
    fn numbers_given_out_while_switched_off_are_not_given_out_again() {
        let directory = tempfile::tempdir().unwrap();
        let (memory, archive) = start(directory.path(), 10);
        memory.store(log("one", now_ns()));
        memory.detach_archive();
        let _ = archive.close(false);
        memory.store(log("only in memory", now_ns()));
        assert_eq!(memory.last_sequence(), 2);

        // The next engine has it on.
        let (memory, archive) = start(directory.path(), 10);
        memory.store(log("two", now_ns()));
        assert!(memory.last_sequence() > NUMBERS_PER_SECOND);
        let _ = archive.close(true);
        let (memory, archive) = start(directory.path(), 10);
        let last = memory.last_sequence();
        memory.store(log("three", now_ns()));
        assert_eq!(memory.last_sequence(), last + 1);
        let _ = archive.close(true);
    }

    /// Readers that come while records arrive, are written and cleared see
    /// each one once, wherever it is just then.
    #[test]
    fn a_reader_misses_nothing_while_records_move_to_the_disk() {
        let directory = tempfile::tempdir().unwrap();
        let (memory, archive) = start(directory.path(), 5);
        const RECORDS: u64 = 20_000;
        std::thread::scope(|scope| {
            scope.spawn(|| {
                for index in 0..RECORDS {
                    memory.store(log(&index.to_string(), now_ns()));
                }
            });
            let mut cursor = 0;
            while cursor < RECORDS {
                let page = read(&archive, &after(cursor));
                assert_eq!((page.evicted, page.total), (0, page.logs.len()));
                for log in &page.logs {
                    cursor += 1;
                    assert_eq!(log.sequence, cursor);
                }
                assert_eq!(page.last_sequence, cursor);
            }
        });
        let _ = archive.close(true);
    }

    #[test]
    fn a_burst_waits_for_the_disk_and_is_not_dropped() {
        let directory = tempfile::tempdir().unwrap();
        let (memory, archive) = start(directory.path(), 10);
        let burst = (0..500).map(|_| log(&"x".repeat(40_000), now_ns()));
        memory.add_logs(burst.collect());
        let page = read(&archive, &after(0));
        assert_eq!((page.total, page.evicted), (500, 0));
        let _ = archive.close(true);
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
        archive.flush().unwrap();
        let page = read(&archive, &after(0));
        assert!(directory_size(directory.path()).unwrap() <= max_disk_bytes);
        let first = page.logs.first().unwrap().sequence;
        assert!(first > 200 && page.logs.last().unwrap().sequence == 300);
        assert_eq!(page.evicted, first - 1 + 1);
        assert_eq!(page.newest_evicted_sequence, 301);
        let _ = archive.close(true);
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
        archive.flush().unwrap();
        let page = read(&archive, &after(0));
        assert_eq!(found(&page), [(1, "new")]);
        assert_eq!(page.newest_evicted, Some(now - 100 * SECOND));

        let (last, _) = memory.clear_until_now();
        memory.store(log("after", now));
        archive.clear(last).unwrap();
        let page = read(&archive, &after(0));
        assert_eq!(found(&page), [(4, "after")]);
        assert_eq!((page.evicted, page.newest_evicted_sequence), (3, 3));
        let _ = archive.close(true);
    }

    #[test]
    fn a_full_disk_leaves_everything_readable() {
        let directory = tempfile::tempdir().unwrap();
        let (memory, archive) = start(directory.path(), 1);
        memory.store(log("one", now_ns()));
        archive.flush().unwrap();
        // Refuses each new record, as a full disk does.
        Connection::open(directory.path().join(DATABASE_FILE))
            .unwrap()
            .execute_batch(
                "CREATE TRIGGER full BEFORE INSERT ON logs
                 BEGIN SELECT RAISE(ABORT, 'disk full'); END",
            )
            .unwrap();
        memory.store(log("two", now_ns()));
        memory.store(log("three", now_ns()));
        assert!(archive.flush().is_err());
        let page = read(&archive, &after(0));
        assert_eq!(found(&page), [(1, "one"), (2, "two"), (3, "three")]);
        assert_eq!((page.evicted, page.last_sequence), (0, 3));
        let newest = archive
            .page(&LogMatcher::new(&LogsFilter::default()).unwrap(), 1, 1)
            .unwrap();
        assert_eq!((newest.total, newest.logs[0].body.as_str()), (3, "two"));

        // So it goes to another disk: what waited comes along, as far as
        // memory still has it, and the rest counts.
        let elsewhere = tempfile::tempdir().unwrap();
        memory.detach_archive();
        let _ = archive.close(false);
        memory.set_archived_through(archive.through());
        let other = open(elsewhere.path());
        memory.attach_archive(&other);
        let page = read(&other, &after(0));
        assert_eq!(found(&page), [(2, "three")]);
        assert_eq!((page.evicted, page.newest_evicted_sequence), (1, 1));
        let _ = other.close(true);
    }

    /// The same pages, whether nothing, some or all of it is in the file.
    #[test]
    fn a_page_is_the_same_wherever_its_records_are() {
        let directory = tempfile::tempdir().unwrap();
        let (memory, archive) = start(directory.path(), 100);
        let now = now_ns();
        for index in 0..30 {
            // Out of order in time, so that both parts mix.
            memory.store(log(&index.to_string(), now + index * 7 % 30));
            if index == 19 {
                archive.flush().unwrap();
            }
        }
        for filter in [LogsFilter::default(), after(0), after(12)] {
            for (offset, limit) in [(0, 5), (3, 10), (14, 9), (25, 50), (40, 5), (7, 0)] {
                let here = memory.get_logs_page(&filter, Some(offset), Some(limit));
                let there = archive
                    .page(&LogMatcher::new(&filter).unwrap(), offset, limit)
                    .unwrap();
                assert_eq!(found(&there), found(&here), "{offset}, {limit}");
                assert_eq!(there.total, here.total);
            }
        }
        let _ = archive.close(true);
    }

    #[test]
    fn a_command_behind_a_stop_hears_that_the_store_closes() {
        let directory = tempfile::tempdir().unwrap();
        let (_memory, archive) = start(directory.path(), 10);
        let (stop, stopped) = mpsc::channel();
        let (clear, cleared) = mpsc::channel();
        {
            let mut pending = lock(&archive.pending);
            pending.commands.push_back(Command::Stop(true, stop));
            pending.commands.push_back(Command::Clear(0, clear));
        }
        archive.work.notify_one();
        assert_eq!(stopped.recv_timeout(ANSWER_WAIT).unwrap(), Ok(()));
        let answer = cleared.recv_timeout(ANSWER_WAIT).unwrap();
        assert_eq!(answer, Err("the log store is closing".to_string()));
    }

    /// The file is another engine's by now, under the same id.
    #[test]
    fn records_from_while_somebody_else_wrote_the_file_are_kept() {
        let directory = tempfile::tempdir().unwrap();
        let (memory, archive) = start(directory.path(), 10);
        memory.store(log("one", now_ns()));
        memory.detach_archive();
        archive.close(false).unwrap();
        memory.set_archived_through(archive.through());
        memory.store(log("meanwhile", now_ns()));
        let (other, archive) = start(directory.path(), 10);
        assert_eq!(other.store_id(), memory.store_id());
        other.store(log("the other's", now_ns()));
        archive.close(true).unwrap();

        let archive = open(directory.path());
        memory.attach_archive(&archive);
        archive.flush().unwrap();
        let page = read(&archive, &after(0));
        let bodies: Vec<_> = page.logs.iter().map(|log| log.body.as_str()).collect();
        assert_eq!(bodies, ["one", "the other's", "meanwhile"]);
        assert_eq!(page.last_sequence, page.logs[2].sequence);
        assert_eq!(memory.last_sequence(), page.last_sequence);
        let _ = archive.close(true);
    }

    #[test]
    fn numbers_nobody_can_tell_any_more_make_another_store() {
        let directory = tempfile::tempdir().unwrap();
        let (memory, archive) = start(directory.path(), 10);
        memory.store(log("one", now_ns()));
        let id = memory.store_id();
        let _ = archive.close(false);
        // Written tomorrow, by the clock of then.
        Connection::open(directory.path().join(DATABASE_FILE))
            .unwrap()
            .execute(
                "UPDATE storage_meta SET value = ?1 WHERE key = 'written_at'",
                [(now_ns() + 86_400 * SECOND).to_string()],
            )
            .unwrap();
        let (memory, archive) = start(directory.path(), 10);
        assert_ne!(memory.store_id(), id);
        assert_eq!(read(&archive, &after(0)).total, 1);
        let _ = archive.close(true);
        let (memory, archive) = start(directory.path(), 10);
        assert_ne!(memory.store_id(), id);
        let _ = archive.close(true);
    }

    #[test]
    fn a_time_past_what_sqlite_counts_is_compared_all_the_same() {
        let directory = tempfile::tempdir().unwrap();
        let (memory, archive) = start(directory.path(), 10);
        let bound = i64::MAX as u64 / 1_000_000 + 1;
        memory.store(log("before", bound * 1_000_000 - 1));
        memory.store(log("after", bound * 1_000_000));
        for filter in [
            LogsFilter {
                start_time: Some(bound),
                ..LogsFilter::default()
            },
            LogsFilter {
                start_time: Some(0),
                end_time: Some(bound),
                ..LogsFilter::default()
            },
        ] {
            archive.flush().unwrap();
            let here = memory.get_logs_page(&filter, None, None);
            assert_eq!(read(&archive, &filter).total, here.total);
        }
        let _ = archive.close(true);
    }

    /// A list that copied what waited just before a clear, and reads the file
    /// just after it.
    #[test]
    fn what_a_clear_took_from_a_list_beside_it_counts() {
        let directory = tempfile::tempdir().unwrap();
        let (memory, archive) = start(directory.path(), 10);
        memory.store(log("written", now_ns()));
        archive.flush().unwrap();
        memory.store(log("waits", now_ns()));
        let copied = lock(&archive.pending).waiting();
        let (last, _) = memory.clear_until_now();
        archive.clear(last).unwrap();

        let mut connection = Connection::open(&archive.database_path).unwrap();
        let snapshot = connection.transaction().unwrap();
        let filter = after(1);
        let matcher = LogMatcher::new(&filter).unwrap();
        let page = archive
            .read_page(&snapshot, &matcher, copied, 0, 10)
            .unwrap();
        assert_eq!((page.total, page.last_sequence), (0, 2));
        assert_eq!((page.evicted, page.newest_evicted_sequence), (2, 2));
        let _ = archive.close(true);
    }

    #[test]
    fn a_loss_after_a_clear_is_not_part_of_it() {
        let directory = tempfile::tempdir().unwrap();
        let (memory, archive) = start(directory.path(), 10);
        memory.store(log("cleared", now_ns()));
        let (last, _) = memory.clear_until_now();
        memory.store(log("kept", now_ns()));
        memory.store(log(&"x".repeat(9_000_000), now_ns()));
        archive.clear(last).unwrap();
        let page = read(&archive, &after(0));
        assert_eq!(found(&page), [(2, "kept")]);
        assert_eq!((page.evicted, page.newest_evicted_sequence), (2, 3));
        assert_eq!(page.last_sequence, 3);
        let _ = archive.close(true);
    }

    /// `count` records that wait, from number 1, and behind them one that is
    /// too large.
    fn a_gap_behind(count: u64) -> Pending {
        let mut pending = Pending::default();
        let mut log = log("small", 1);
        for sequence in 1..=count {
            log.sequence = sequence;
            pending.records.push_back(Arc::new(log.clone()));
        }
        log.sequence = count + 1;
        pending.leave_out(Evicted::one(&log));
        pending
    }

    /// How many are lost, and the newest of them.
    fn lost(gaps: &[Evicted]) -> (u64, u64) {
        let sum = Evicted::sum(gaps);
        (sum.count, sum.newest_sequence)
    }

    /// The loss comes after more records than one batch takes.
    #[test]
    fn the_file_knows_of_no_loss_before_the_records_in_front_of_it() {
        let batch = BATCH_MAX_RECORDS as u64;
        let mut pending = a_gap_behind(batch + 1);
        pending.drop_oldest();
        let first = pending.next_batch().unwrap();
        assert_eq!(first.records.len(), BATCH_MAX_RECORDS);
        assert_eq!(
            (lost(&first.gaps), first.through),
            ((2, batch + 2), batch + 2)
        );
        assert!(pending.next_batch().is_none());

        let mut pending = a_gap_behind(batch + 1);
        let first = pending.next_batch().unwrap();
        assert_eq!((lost(&first.gaps), first.through), ((0, 0), batch));
        // Handed back, everything is at its place again.
        pending.give_back(first);
        let first = pending.next_batch().unwrap();
        assert_eq!((lost(&first.gaps), first.through), ((0, 0), batch));
        let second = pending.next_batch().unwrap();
        assert_eq!((second.records.len(), second.through), (1, batch + 2));
        assert_eq!(lost(&second.gaps), (1, batch + 2));
        assert!(pending.next_batch().is_none());
    }

    #[test]
    fn losses_wait_at_their_places() {
        let mut pending = a_gap_behind(1);
        let mut log = log("small", 1);
        log.sequence = 3;
        pending.leave_out(Evicted::one(&log));
        assert_eq!(pending.gaps.len(), 1);
        log.sequence = 4;
        pending.records.push_back(Arc::new(log.clone()));
        log.sequence = 5;
        pending.leave_out(Evicted::one(&log));
        assert_eq!(pending.waiting().last_sequence, 5);
        // The first record goes, and is one with what stood behind it.
        pending.drop_oldest();
        assert_eq!(pending.gaps.len(), 2);
        assert_eq!(lost(&[pending.gaps[0]]), (3, 3));
        // While a clear is written, a list still finds what it drops.
        let batch = pending.clear(4);
        assert_eq!((lost(&batch.gaps), batch.through), ((5, 5), 5));
        let waiting = pending.waiting();
        assert_eq!((waiting.records.len(), waiting.last_sequence), (0, 5));
        assert_eq!(lost(&waiting.gaps), (5, 5));
        pending.give_back(batch);
        assert_eq!(lost(&pending.waiting().gaps), (5, 5));
    }

    /// The disk is slow, records are dropped behind the batch it has, and then
    /// it fails.
    #[test]
    fn a_batch_handed_back_waits_in_front_of_what_was_dropped_meanwhile() {
        let mut pending = Pending::default();
        let mut log = log("small", 1);
        let mut take = |pending: &mut Pending, sequence| {
            log.sequence = sequence;
            pending.records.push_back(Arc::new(log.clone()));
        };
        take(&mut pending, 1);
        take(&mut pending, 2);
        let batch = pending.next_batch().unwrap();
        take(&mut pending, 3);
        take(&mut pending, 4);
        pending.drop_oldest();
        pending.give_back(batch);
        let cleared = pending.clear(1);
        assert_eq!((lost(&cleared.gaps), cleared.through), ((1, 1), 1));
        let rest = pending.next_batch().unwrap();
        assert_eq!((rest.records.len(), rest.through), (2, 4));
        assert_eq!(lost(&rest.gaps), (1, 3));
    }

    /// Records leave memory by their age, so from the middle too.
    #[test]
    fn what_memory_lost_while_the_archive_was_off_is_missing_there() {
        let directory = tempfile::tempdir().unwrap();
        let (memory, archive) = start(directory.path(), 10);
        memory.store(log("written", now_ns()));
        memory.detach_archive();
        archive.close(false).unwrap();
        for (body, time) in [("a", now_ns()), ("old", 1), ("b", now_ns()), ("old", 1)] {
            memory.store(log(body, time));
        }
        memory.apply_retention(3_600 * SECOND);
        let archive = open(directory.path());
        memory.attach_archive(&archive);
        for _ in 0..2 {
            let page = read(&archive, &after(1));
            assert_eq!(found(&page), [(2, "a"), (4, "b")]);
            assert_eq!((page.evicted, page.newest_evicted_sequence), (2, 5));
            assert_eq!(page.last_sequence, 5);
            archive.flush().unwrap();
        }
        assert_eq!(archive.through(), 5);
        let _ = archive.close(true);
    }

    /// A list that copied what waited, and reads the file one batch later,
    /// when the loss still waits for its own.
    #[test]
    fn a_list_beside_a_batch_counts_the_loss_behind_it() {
        let directory = tempfile::tempdir().unwrap();
        let (memory, archive) = start(directory.path(), 10);
        let gap = BATCH_MAX_RECORDS as u64 + 2;
        let mut waiting = a_gap_behind(gap - 1);
        let copied = waiting.waiting();
        let first = waiting.next_batch().unwrap();
        {
            // As the writer stores it.
            let connection = Connection::open(&archive.database_path).unwrap();
            write_meta(&connection, "last_sequence", &first.through.to_string()).unwrap();
        }
        let mut connection = Connection::open(&archive.database_path).unwrap();
        let snapshot = connection.transaction().unwrap();
        let filter = after(first.through);
        let matcher = LogMatcher::new(&filter).unwrap();
        let page = archive
            .read_page(&snapshot, &matcher, copied, 0, 10)
            .unwrap();
        assert_eq!((page.total, page.last_sequence), (1, gap));
        assert_eq!((page.evicted, page.newest_evicted_sequence), (1, gap));
        drop((memory, snapshot));
        let _ = archive.close(true);
    }

    #[test]
    fn logs_that_come_too_fast_show_until_the_queue_is_worked_off() {
        let mut pending = Pending::default();
        for _ in 0..2 {
            pending.records.push_back(Arc::new(log("large", 1)));
        }
        pending.keep_bound();
        assert!(!pending.overflowed);
        pending.bytes = PENDING_MAX_BYTES + 1;
        pending.keep_bound();
        assert!(pending.overflowed && lost(&[pending.gaps[0]]).0 == 1);

        let directory = tempfile::tempdir().unwrap();
        let (memory, archive) = start(directory.path(), 1);
        lock(&archive.pending).overflowed = true;
        let status = archive.status();
        assert_eq!(status.archive, "degraded");
        assert!(status.last_error.unwrap().contains("faster than the disk"));
        archive.clear(memory.last_sequence()).unwrap();
        assert_eq!(archive.status().archive, "healthy");
        lock(&archive.pending).overflowed = true;
        memory.store(log("the last that waits", now_ns()));
        archive.flush().unwrap();
        assert_eq!(archive.status().archive, "healthy");
        let _ = archive.close(true);
    }

    /// The same beside a list that copied the loss before the clear.
    #[test]
    fn a_list_beside_a_clear_counts_the_loss_that_stays() {
        let directory = tempfile::tempdir().unwrap();
        let (memory, archive) = start(directory.path(), 10);
        memory.store(log("written", now_ns()));
        archive.flush().unwrap();
        let (last, _) = memory.clear_until_now();
        memory.store(log(&"x".repeat(9_000_000), now_ns()));
        let copied = lock(&archive.pending).waiting();
        archive.clear(last).unwrap();

        let mut connection = Connection::open(&archive.database_path).unwrap();
        let snapshot = connection.transaction().unwrap();
        let filter = after(0);
        let matcher = LogMatcher::new(&filter).unwrap();
        let page = archive
            .read_page(&snapshot, &matcher, copied, 0, 10)
            .unwrap();
        assert_eq!((page.evicted, page.newest_evicted_sequence), (2, 2));
        assert_eq!((page.total, page.last_sequence), (0, 2));
        let _ = archive.close(true);
    }

    /// An engine that ends while everything still logs.
    #[test]
    fn ending_in_the_middle_of_it_gives_no_number_out_twice() {
        let directory = tempfile::tempdir().unwrap();
        for round in 0..10 {
            let (memory, archive) = start(directory.path(), 10);
            let id = archive.store_id().to_string();
            let mut last_of_this = 0;
            std::thread::scope(|scope| {
                let writer = scope.spawn(|| {
                    // The last number that was this store's.
                    let mut last = 0;
                    for _ in 0..3_000 {
                        let numbered = || (memory.store_id(), memory.last_sequence());
                        let (store, sequence) =
                            memory.store_and(log("another", now_ns()), numbered);
                        if store == id {
                            last = sequence;
                        }
                    }
                    last
                });
                std::thread::sleep(Duration::from_millis(round));
                memory.leave_archive();
                archive.close(true).unwrap();
                last_of_this = writer.join().unwrap();
            });
            let (memory, archive) = start(directory.path(), 10);
            assert_eq!(memory.store_id(), id);
            assert!(memory.last_sequence() >= last_of_this);
            assert_eq!(read(&archive, &after(0)).evicted, 0);
            let _ = archive.close(true);
        }
    }

    /// An engine that ends: what is numbered after that is another store's.
    #[test]
    fn numbers_given_out_after_the_end_are_nobodys() {
        let directory = tempfile::tempdir().unwrap();
        let (memory, archive) = start(directory.path(), 10);
        memory.store(log("one", now_ns()));
        let id = memory.store_id();
        memory.leave_archive();
        archive.close(true).unwrap();
        memory.store(log("late", now_ns()));
        assert_ne!(memory.store_id(), id);

        let (memory, archive) = start(directory.path(), 10);
        assert_eq!((memory.store_id(), memory.last_sequence()), (id, 1));
        let _ = archive.close(true);
    }

    #[test]
    fn a_lower_limit_is_kept_without_a_new_record() {
        let directory = tempfile::tempdir().unwrap();
        let (memory, archive) = start(directory.path(), 1);
        for index in 0..400 {
            memory.store(log(&format!("{index} {}", "x".repeat(10_000)), now_ns()));
        }
        archive.flush().unwrap();
        // A reader in the middle of it holds the file for a moment.
        let mut reader = Connection::open(&archive.database_path).unwrap();
        let held = reader.transaction().unwrap();
        let _: i64 = held
            .query_row("SELECT COUNT(*) FROM logs", [], |row| row.get(0))
            .unwrap();
        let max_disk_bytes = 1024 * 1024;
        archive.update_limits(&LogStorageConfig {
            max_disk_bytes,
            ..config(directory.path())
        });
        std::thread::sleep(Duration::from_millis(1500));
        drop(held);
        let deadline = Instant::now() + Duration::from_secs(20);
        while directory_size(directory.path()).unwrap() > max_disk_bytes {
            assert!(Instant::now() < deadline, "still too large");
            std::thread::sleep(Duration::from_millis(50));
        }
        let _ = archive.close(true);
    }

    #[test]
    fn a_long_name_counts_towards_what_may_wait() {
        let mut named = log("short", 1);
        let without = weight(&named);
        named.service_name = "x".repeat(10_000);
        assert!(weight(&named) >= without + 10_000);

        let mut listed = log("short", 1);
        listed
            .attributes
            .insert("list".to_string(), json!(vec![""; 10_000]));
        assert!(weight(&listed) >= without + 10_000 * 24);
    }

    /// Commands come through while records arrive without end.
    #[test]
    fn clearing_and_closing_do_not_wait_for_the_last_record() {
        let directory = tempfile::tempdir().unwrap();
        let (memory, archive) = start(directory.path(), 10);
        struct Done<'a>(&'a AtomicBool);
        impl Drop for Done<'_> {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Relaxed);
            }
        }
        let done = AtomicBool::new(false);
        std::thread::scope(|scope| {
            // Also when something below fails, or the test would never end.
            let _done = Done(&done);
            scope.spawn(|| {
                while !done.load(Ordering::Relaxed) {
                    memory.store(log("another", now_ns()));
                }
            });
            for _ in 0..5 {
                std::thread::sleep(Duration::from_millis(50));
                let (last, _) = memory.clear_until_now();
                archive.clear(last).unwrap();
                let left = read(&archive, &LogsFilter::default());
                assert!(left.logs.iter().all(|log| log.sequence > last));
            }
            let started = Instant::now();
            let _ = archive.close(true);
            assert!(started.elapsed() < ANSWER_WAIT);
        });
    }

    #[test]
    fn two_engines_never_share_an_archive() {
        let directory = tempfile::tempdir().unwrap();
        let archive = open(directory.path());
        let refused = LogDiskStore::open(&config(directory.path())).unwrap_err();
        assert!(refused.contains("in use"), "{refused}");
        let _ = archive.close(true);
        let _ = open(directory.path()).close(true);

        std::fs::write(directory.path().join("traces.sqlite3"), "").unwrap();
        assert!(LogDiskStore::open(&config(directory.path())).is_err());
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

        other
            .execute_batch("ALTER TABLE gone RENAME TO logs")
            .unwrap();
        // Readable again, and written only at the next try.
        assert_eq!(found(&read(&archive, &after(0))), [(1, "one"), (2, "two")]);
        archive.flush().unwrap();
        assert_eq!(archive.status().archive, "healthy");
        let _ = archive.close(true);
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
        let mut longest = Duration::ZERO;
        const RECORDS: u64 = 1_500_000;
        for index in 0..RECORDS {
            let mut log = log(&text, now_ns());
            log.trace_id = Some(format!("{:032x}", index / 10));
            log.span_id = Some(format!("{index:016x}"));
            log.attributes.insert("order".to_string(), json!(index));
            memory.store(log);
            if index % 2000 == 0 {
                let started = Instant::now();
                archive.flush().unwrap();
                longest = longest.max(started.elapsed());
            }
        }
        archive.flush().unwrap();
        // Far above what it takes today, and far below what anybody would bear.
        assert!(longest < Duration::from_secs(2), "a write took {longest:?}");
        assert!(written.elapsed() < Duration::from_secs(150));
        println!(
            "{RECORDS} records written in {:?}, 2000 of them in {longest:?} at most",
            written.elapsed()
        );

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
            ("from the start", after(0)),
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
            let budget = if name == "one attribute" { 15_000 } else { 750 };
            assert!(started.elapsed() < Duration::from_millis(budget), "{name}");
        }
        let status = archive.status();
        println!("{} bytes on disk", status.physical_bytes);
        assert!(status.physical_bytes <= status.max_disk_bytes);
        assert!(archive.evicted().count > 0);
        let started = Instant::now();
        archive.clear(memory.clear_until_now().0).unwrap();
        println!("cleared in {:?}", started.elapsed());
        assert_eq!(read(&archive, &after(0)).total, 0);
        println!("read again after {:?}", started.elapsed());
        let _ = archive.close(true);
    }
}
