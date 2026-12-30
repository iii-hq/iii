// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! Disposal records for replay. An observer id is unique among live observers,
//! but a restart may reuse it while an earlier connection still needs its answer.

use std::{
    collections::{BTreeSet, HashMap},
    sync::{Arc, Mutex},
    time::Instant,
};

use uuid::Uuid;

use super::{ByConnection, lifecycle::lock};
use crate::protocol::ErrorBody;

pub(super) const MAX_TOMBSTONES: usize = 10_000;

#[derive(Clone)]
pub(super) struct Tombstone {
    pub reason: Arc<ErrorBody>,
    pub until: Instant,
    /// Once answered, the connection can reuse this id (decision 56).
    /// Reattach clears this flag in case the last answer was lost.
    pub heard: bool,
    /// The grace record already holds the answer. A buffered replay can
    /// still read it here until reattach or the end of grace.
    saved_at_close: bool,
}

type Expiry = (Instant, Uuid, Arc<str>);

/// Keep one answer per distinct id ahead of extra generations of any id.
/// Otherwise a succession of workers reusing one id can evict an unrelated
/// worker's only replay answer. Within each group discard the earliest
/// deadline first. The total number of records stays bounded.
#[derive(Default)]
struct Retention {
    expiry: BTreeSet<Expiry>,
    owners: HashMap<Arc<str>, BTreeSet<(Instant, Uuid)>>,
    /// Earliest deadline of each id with more than one owner.
    shared: BTreeSet<Expiry>,
}

impl Retention {
    fn update_owners(&mut self, key: &Expiry, insert: bool) {
        let (until, owner, id) = key;
        let owners = self.owners.entry(id.clone()).or_default();
        if owners.len() > 1 {
            let (deadline, first) = *owners.first().unwrap();
            self.shared.remove(&(deadline, first, id.clone()));
        }
        if insert {
            owners.insert((*until, *owner));
        } else {
            owners.remove(&(*until, *owner));
        }
        if owners.len() > 1 {
            let (deadline, first) = *owners.first().unwrap();
            self.shared.insert((deadline, first, id.clone()));
        } else if owners.is_empty() {
            self.owners.remove(id);
        }
    }

    fn insert(&mut self, key: Expiry) {
        self.update_owners(&key, true);
        self.expiry.insert(key);
    }

    fn remove(&mut self, key: &Expiry) {
        self.update_owners(key, false);
        self.expiry.remove(key);
    }

    fn evict(&mut self, now: Instant) -> Option<Expiry> {
        let oldest = self.expiry.first()?;
        let key = if oldest.0 <= now {
            oldest
        } else if self.expiry.len() > MAX_TOMBSTONES {
            self.shared.first().unwrap_or(oldest)
        } else {
            return None;
        }
        .clone();
        self.remove(&key);
        Some(key)
    }
}

/// The connection index serves both replay and disconnect. Writes take the
/// retention lock first and hold at most one connection shard at a time. Replay
/// only needs its own shard. Each retained answer has one expiry entry.
#[derive(Default)]
pub(super) struct Tombstones {
    by_connection: ByConnection<HashMap<Arc<str>, Tombstone>>,
    retention: Mutex<Retention>,
}

impl Tombstones {
    pub fn remember(
        &self,
        connection: Uuid,
        id: Arc<str>,
        reason: Arc<ErrorBody>,
        until: Instant,
        heard: bool,
    ) {
        let mut retention = lock(&self.retention);
        let old = self.by_connection.entry(connection).or_default().insert(
            id.clone(),
            Tombstone {
                reason,
                until,
                heard,
                saved_at_close: false,
            },
        );
        if let Some(old) = old {
            retention.remove(&(old.until, connection, id.clone()));
        }
        retention.insert((until, connection, id));
        let now = Instant::now();
        while let Some((_, owner, id)) = retention.evict(now) {
            self.by_connection.remove_if_mut(&owner, |_, records| {
                records.remove(&id);
                records.is_empty()
            });
        }
    }

    /// Consume the answer once, under the same lock as the lookup.
    pub fn answer(&self, connection: Uuid, id: &str) -> Option<ErrorBody> {
        let mut records = self.by_connection.get_mut(&connection)?;
        let record = records.get_mut(id)?;
        if record.heard || record.until <= Instant::now() {
            return None;
        }
        record.heard = true;
        Some((*record.reason).clone())
    }

    pub fn remove(&self, connection: Uuid, id: &str) {
        let mut retention = lock(&self.retention);
        self.by_connection.remove_if_mut(&connection, |_, records| {
            if let Some((id, record)) = records.remove_entry(id) {
                retention.remove(&(record.until, connection, id));
            }
            records.is_empty()
        });
    }

    /// Save each answer at most once across repeated closes. A buffered
    /// observe can still be draining on another task after close begins.
    pub fn save_at_close(&self, connection: Uuid) -> Vec<(Arc<str>, Arc<ErrorBody>)> {
        let Some(mut records) = self.by_connection.get_mut(&connection) else {
            return Vec::new();
        };
        let now = Instant::now();
        let mut saved = Vec::new();
        for (id, record) in records.iter_mut() {
            if !record.saved_at_close && record.until > now {
                record.saved_at_close = true;
                saved.push((id.clone(), record.reason.clone()));
            }
        }
        saved
    }

    /// Drain the old connection when reattaching or ending grace. Only
    /// disposals during grace still need to join the answers saved at close.
    pub fn take(&self, connection: Uuid) -> HashMap<Arc<str>, Tombstone> {
        let mut retention = lock(&self.retention);
        let Some((_, mut records)) = self.by_connection.remove(&connection) else {
            return HashMap::new();
        };
        let now = Instant::now();
        records.retain(|id, record| {
            retention.remove(&(record.until, connection, id.clone()));
            !record.saved_at_close && record.until > now
        });
        records
    }

    #[cfg(test)]
    pub fn get(&self, connection: Uuid, id: &str) -> Option<Tombstone> {
        self.by_connection.get(&connection)?.get(id).cloned()
    }

    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.by_connection.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::protocol::observe_codes;

    #[test]
    fn removal_and_expiry_are_local_to_one_connection() {
        let records = Tombstones::default();
        let first = Uuid::new_v4();
        let second = Uuid::new_v4();
        let reason = Arc::new(ErrorBody::new(observe_codes::EXPIRED, "expired"));
        let until = Instant::now() + Duration::from_secs(60);
        for owner in [first, second] {
            records.remember(owner, Arc::from("watch"), reason.clone(), until, false);
        }
        records.remove(first, "watch");
        assert!(records.answer(first, "watch").is_none());
        records.remember(first, Arc::from("watch"), reason, Instant::now(), false);
        assert!(records.take(first).is_empty());
        assert_eq!(
            records.answer(second, "watch").unwrap().code,
            observe_codes::EXPIRED
        );
        assert!(records.answer(second, "watch").is_none());
    }

    /// Puts `records`, which holds `held` answers, one past its limit with
    /// distinct ids of one connection, which it returns. They expire before
    /// `until`, `0` first of all.
    fn overfill(records: &Tombstones, held: usize, until: Instant) -> Uuid {
        let connection = Uuid::new_v4();
        let reason = Arc::new(ErrorBody::new(observe_codes::EXPIRED, "expired"));
        let first = until - Duration::from_secs(30);
        for n in 0..=(MAX_TOMBSTONES - held) as u64 {
            records.remember(
                connection,
                Arc::from(n.to_string()),
                reason.clone(),
                first + Duration::from_micros(n),
                false,
            );
        }
        connection
    }

    /// Past the limit, an answer for an id that another connection has one
    /// for too goes first, the earliest of them. Which ids those are follows
    /// what is remembered again, removed and moved by a `Reattach`.
    #[test]
    fn a_shared_id_gives_way_first_as_its_answers_change() {
        let [first, second, back] = [(); 3].map(|()| Uuid::new_v4());
        let reason = Arc::new(ErrorBody::new(observe_codes::EXPIRED, "expired"));
        let until = Instant::now() + Duration::from_secs(60);
        let after = |seconds| until + Duration::from_secs(seconds);
        let remember = |records: &Tombstones, connection, until| {
            records.remember(connection, Arc::from("watch"), reason.clone(), until, false);
        };
        let shared = || {
            let records = Tombstones::default();
            remember(&records, first, until);
            remember(&records, second, after(1));
            records
        };

        let records = shared();
        let others = overfill(&records, 2, until);
        assert!(records.answer(first, "watch").is_none(), "the earliest");
        assert!(records.answer(second, "watch").is_some());
        assert!(records.answer(others, "0").is_some());

        let records = shared();
        remember(&records, first, after(2));
        let others = overfill(&records, 2, until);
        assert!(
            records.answer(second, "watch").is_none(),
            "now the earliest"
        );
        assert!(records.answer(first, "watch").is_some());
        assert!(records.answer(others, "0").is_some());

        // No longer shared: the earliest of all goes instead.
        let records = shared();
        records.remove(second, "watch");
        let others = overfill(&records, 1, until);
        assert!(records.answer(first, "watch").is_some());
        assert!(records.answer(others, "0").is_none());

        let records = shared();
        assert_eq!(records.take(first).len(), 1);
        remember(&records, back, after(2));
        let others = overfill(&records, 2, until);
        assert!(records.answer(second, "watch").is_none());
        assert!(records.answer(back, "watch").is_some());
        assert!(records.answer(others, "0").is_some());
    }

    #[test]
    fn the_limit_counts_disposals_even_when_every_worker_reuses_one_id() {
        let records = Tombstones::default();
        let oldest = Uuid::new_v4();
        let reason = Arc::new(ErrorBody::new(observe_codes::EXPIRED, "expired"));
        let until = Instant::now() + Duration::from_secs(60);
        records.remember(oldest, Arc::from("watch"), reason.clone(), until, false);
        let later = until + Duration::from_secs(60);
        for _ in 0..MAX_TOMBSTONES {
            records.remember(
                Uuid::new_v4(),
                Arc::from("watch"),
                reason.clone(),
                later,
                false,
            );
        }
        assert!(records.get(oldest, "watch").is_none());
        assert_eq!(records.by_connection.len(), MAX_TOMBSTONES);
        assert_eq!(lock(&records.retention).expiry.len(), MAX_TOMBSTONES);
    }
}
