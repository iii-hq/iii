// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! `engine::fx::audit`: who called what, and what each call could touch.
//!
//! One row per caller, function, and agent turn, with a count. So a worker that repeats a call does
//! not push out what others did, and the cost of a call is one look in a table. A row keeps the view
//! of the function that was current at the call: a later registration does not change what the audit
//! says of it, and its calls get a row of their own.

use std::{
    collections::{HashMap, hash_map::Entry},
    hash::{BuildHasher, RandomState},
    sync::{Arc, Mutex, PoisonError},
};

use iii_fx_policy::FunctionId;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::{
    Engine, Session,
    fx_changed::grade_name,
    fx_graph::FxGraphs,
    fx_needs::{Found, Touch},
};
use crate::{
    fx::graph::FunctionView,
    protocol::{Caller, DEFAULT_NAMESPACE, ErrorBody},
};

/// How many rows are kept in all.
const MOST_ROWS: usize = 20_000;
const MOST_ANSWERED: usize = 1_000;

#[derive(Default)]
pub(super) struct Audit {
    hasher: RandomState,
    table: Mutex<Table>,
}

#[derive(Default)]
struct Table {
    rows: HashMap<u64, Row>,
    /// The rows that each caller has.
    of: HashMap<Option<Uuid>, usize>,
    dropped: u64,
}

#[derive(Clone)]
struct Row {
    caller: Option<Uuid>,
    worker: Option<String>,
    caller_function: Option<String>,
    session: Option<String>,
    turn: Option<String>,
    namespace: String,
    function_id: String,
    view: Option<Arc<FunctionView>>,
    /// The code, when the engine refused the calls for their effects.
    refused: Option<String>,
    calls: u64,
    failed: u64,
    first_at_ms: u64,
    last_at_ms: u64,
}

/// The value of `key` in a W3C baggage header, as it is there.
fn member<'b>(baggage: Option<&'b str>, key: &str) -> Option<&'b str> {
    baggage?.split(',').find_map(|member| {
        let (name, value) = member.split_once('=')?;
        (name.trim() == key).then(|| value.split(';').next().unwrap_or_default().trim())
    })
}

/// A call to note down.
pub(crate) struct Noted<'a> {
    /// The connection that calls. `None`: the engine itself.
    pub(crate) caller: Option<Uuid>,
    /// What the SDK of the caller says about the call.
    pub(crate) said: Option<&'a Caller>,
    pub(crate) namespace: &'a str,
    pub(crate) function_id: &'a str,
    pub(crate) baggage: Option<&'a str>,
}

impl Table {
    /// Makes room in the rows of whoever has the most, so nobody pushes out what others did
    /// before its own.
    fn make_room(&mut self) {
        while self.rows.len() >= MOST_ROWS {
            let Some(most) = self
                .of
                .iter()
                .max_by_key(|(_, rows)| **rows)
                .map(|(of, _)| *of)
            else {
                return;
            };
            // Many at once: to look for the oldest takes a pass over all.
            let mut old: Vec<(u64, u64)> = self
                .rows
                .iter()
                .filter(|(_, row)| row.caller == most)
                .map(|(key, row)| (row.last_at_ms, *key))
                .collect();
            old.sort_unstable();
            old.truncate((old.len() / 4).max(1));
            for (_, key) in &old {
                self.rows.remove(key);
            }
            self.dropped += old.len() as u64;
            match self.of.get_mut(&most) {
                Some(rows) if *rows > old.len() => *rows -= old.len(),
                _ => {
                    self.of.remove(&most);
                }
            }
        }
    }
}

impl FxGraphs {
    /// Notes a call that starts, or that the engine refused for its effects. Returns what
    /// [`Self::note_failed`] takes.
    pub(crate) fn note_call(&self, call: &Noted<'_>, refused: Option<&str>) -> u64 {
        let id = FunctionId::new(call.function_id).ok();
        let view = id.and_then(|id| {
            let state = self.snapshot_of(call.namespace)?;
            state.function(&id).filter(|view| view.live).cloned()
        });
        let session = member(call.baggage, "iii.session.id");
        let turn = member(call.baggage, "iii.message.id");
        let function = call.said.and_then(|said| said.function_id.as_deref());
        // The row holds the view, so no other one gets its address while the row is there.
        let key = self.audit.hasher.hash_one((
            (call.caller, function, session, turn),
            (call.namespace, call.function_id, refused),
            view.as_ref().map(|view| Arc::as_ptr(view) as usize),
        ));
        let now = crate::workers::calls_record::now_ms();
        let mut table = self
            .audit
            .table
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if !table.rows.contains_key(&key) {
            table.make_room();
            *table.of.entry(call.caller).or_default() += 1;
        }
        match table.rows.entry(key) {
            Entry::Occupied(mut row) => {
                let row = row.get_mut();
                row.calls += 1;
                row.last_at_ms = now;
            }
            Entry::Vacant(free) => {
                free.insert(Row {
                    caller: call.caller,
                    worker: call.caller.and_then(|id| self.worker_name(&id)),
                    caller_function: function.map(str::to_owned),
                    session: session.map(str::to_owned),
                    turn: turn.map(str::to_owned),
                    namespace: call.namespace.to_owned(),
                    function_id: call.function_id.to_owned(),
                    view,
                    refused: refused.map(str::to_owned),
                    calls: 1,
                    failed: 0,
                    first_at_ms: now,
                    last_at_ms: now,
                });
            }
        }
        key
    }

    /// The call that [`Self::note_call`] gave `key` for has an error for an answer, or none.
    pub(crate) fn note_failed(&self, key: u64) {
        let mut table = self
            .audit
            .table
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(row) = table.rows.get_mut(&key) {
            row.failed += 1;
        }
    }
}

#[derive(Default, Deserialize, JsonSchema)]
pub(crate) struct FxAuditInput {
    /// Only the calls of this agent session.
    session_id: Option<String>,
    /// Only the calls of this turn of it.
    turn_id: Option<String>,
    /// Only the calls that the worker of this name made.
    worker: Option<String>,
    /// Only calls of this function.
    function_id: Option<String>,
    /// Only calls that could do this: `read`, `write`, `delete`, `connect`, `io`, or `unknown`.
    kind: Option<String>,
    /// Only calls that could touch this, such as `orders:Order`.
    name: Option<String>,
    /// `true`: only what the engine refused for its effects. `false`: only what ran.
    refused: Option<bool>,
    /// Only rows with a call at this time or later, in milliseconds since 1970.
    since_ms: Option<u64>,
    /// How many rows at most, 100 when left out, and never more than 1,000.
    limit: Option<usize>,
}

#[derive(Serialize, JsonSchema)]
pub(crate) struct FxAuditOutput {
    /// The last one first.
    calls: Vec<Audited>,
    /// What all the matching calls that ran could touch together, also the ones past `limit`.
    touches: Vec<Touch>,
    /// How many rows matched.
    matched: usize,
    /// How many old rows the engine let go since it started. 0: the audit is whole.
    dropped: u64,
}

#[derive(Serialize, JsonSchema)]
struct Audited {
    /// The worker that called, by its connection. Absent: the engine itself.
    #[serde(skip_serializing_if = "Option::is_none")]
    worker: Option<String>,
    /// The function that called, as its worker says.
    #[serde(skip_serializing_if = "Option::is_none")]
    caller_function: Option<String>,
    /// The agent session and turn that the call belongs to, as its caller says.
    #[serde(skip_serializing_if = "Option::is_none")]
    session_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    turn_id: Option<String>,
    function_id: String,
    namespace: String,
    /// What the call could touch when it was made, itself and through others.
    touches: Vec<Touch>,
    /// How sure that is.
    grade: String,
    /// The code of the refusal. The calls did not run.
    #[serde(skip_serializing_if = "Option::is_none")]
    refused: Option<String>,
    calls: u64,
    /// How many of them got an error, or no answer.
    failed: u64,
    first_at_ms: u64,
    last_at_ms: u64,
}

impl Row {
    fn add_to(&self, found: &mut Found) {
        match &self.view {
            Some(view) => found.summary(&view.entry, None),
            // What the engine serves, and what nobody serves.
            None => found.add("unknown", Some(&self.function_id), None),
        }
    }
}

impl Engine {
    pub(crate) fn fx_audit(
        &self,
        input: FxAuditInput,
        session: Option<&Session>,
    ) -> Result<FxAuditOutput, ErrorBody> {
        const KINDS: [&str; 6] = ["read", "write", "delete", "connect", "io", "unknown"];
        if let Some(kind) = &input.kind
            && !KINDS.contains(&kind.as_str())
        {
            return Err(super::invalid_fx_call(format!(
                "`kind` is one of {}",
                KINDS.join(", ")
            )));
        }
        let is = |asked: &Option<String>, has: Option<&str>| {
            asked.as_deref().is_none_or(|asked| has == Some(asked))
        };
        // No lock of the registry is taken under the one of the table.
        let mut found: Vec<(Row, Found)> = Vec::new();
        let dropped = {
            let table = self.fx_graphs.audit.table.lock();
            let table = table.unwrap_or_else(PoisonError::into_inner);
            for row in table.rows.values() {
                if !(is(&input.session_id, row.session.as_deref())
                    && is(&input.turn_id, row.turn.as_deref())
                    && is(&input.worker, row.worker.as_deref())
                    && is(&input.function_id, Some(&row.function_id))
                    && input
                        .refused
                        .is_none_or(|asked| asked == row.refused.is_some())
                    && input.since_ms.is_none_or(|since| row.last_at_ms >= since))
                {
                    continue;
                }
                let mut touched = Found::default();
                row.add_to(&mut touched);
                if touched.has(input.kind.as_deref(), input.name.as_deref()) {
                    found.push((row.clone(), touched));
                }
            }
            table.dropped
        };
        found.retain(|(row, _)| {
            session.is_none_or(|session| {
                let namespace = Some(row.namespace.as_str()).filter(|ns| *ns != DEFAULT_NAMESPACE);
                let none = &serde_json::Value::Null;
                self.check_invoke_permission(session, namespace, &row.function_id, none, false)
                    .is_ok()
            })
        });
        found.sort_by(|(a, _), (b, _)| b.last_at_ms.cmp(&a.last_at_ms));
        let mut together = Found::default();
        for (row, _) in found.iter().filter(|(row, _)| row.refused.is_none()) {
            row.add_to(&mut together);
        }
        let matched = found.len();
        found.truncate(input.limit.unwrap_or(100).min(MOST_ANSWERED));
        Ok(FxAuditOutput {
            calls: found
                .into_iter()
                .map(|(row, touched)| Audited {
                    worker: row.worker,
                    caller_function: row.caller_function,
                    session_id: row.session,
                    turn_id: row.turn,
                    function_id: row.function_id,
                    namespace: row.namespace,
                    touches: touched.list(&self.functions, &[]),
                    grade: row.view.map_or("unknown".to_owned(), |view| {
                        grade_name(view.entry.effective_grade())
                    }),
                    refused: row.refused,
                    calls: row.calls,
                    failed: row.failed,
                    first_at_ms: row.first_at_ms,
                    last_at_ms: row.last_at_ms,
                })
                .collect(),
            touches: together.list(&self.functions, &[]),
            matched,
            dropped,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_member_of_the_baggage_is_found_by_its_whole_name() {
        let baggage = Some("xiii.session.id=no, iii.session.id=s-1;p=2,iii.message.id=t");
        assert_eq!(member(baggage, "iii.session.id"), Some("s-1"));
        assert_eq!(member(baggage, "iii.message.id"), Some("t"));
        assert_eq!(member(baggage, "iii.tag.kind"), None);
        assert_eq!(member(None, "iii.session.id"), None);
    }

    #[test]
    fn who_calls_a_lot_pushes_out_its_own_rows_only() {
        let graphs = FxGraphs::default();
        let (quiet, loud) = (Uuid::new_v4(), Uuid::new_v4());
        let call = |caller, function_id: &str| {
            graphs.note_call(
                &Noted {
                    caller: Some(caller),
                    said: None,
                    namespace: DEFAULT_NAMESPACE,
                    function_id,
                    baggage: None,
                },
                None,
            )
        };
        call(quiet, "orders::drop");
        for at in 0..MOST_ROWS + 10 {
            call(loud, &format!("loud::{at}"));
        }
        for _ in 0..100 {
            call(loud, "loud::again");
        }
        let table = graphs.audit.table.lock().unwrap();
        assert!(table.rows.len() <= MOST_ROWS && table.dropped > 0);
        let rows_of = |of| {
            table
                .rows
                .values()
                .filter(|row| row.caller == Some(of))
                .count()
        };
        assert_eq!(rows_of(quiet), 1);
        assert_eq!(table.of[&Some(loud)], rows_of(loud));
        let again = table
            .rows
            .values()
            .find(|row| row.function_id == "loud::again");
        assert_eq!(again.unwrap().calls, 100);
    }
}
