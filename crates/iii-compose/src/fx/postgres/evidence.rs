// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! What a step did to the tables of a test database.
//!
//! ```text
//! two snapshots   the counters of each table (they miss TRUNCATE and DDL), its catalog rows,
//!                 and a hash of its rows (it misses an insert and a delete in one step). No
//!                 statement of a snapshot runs code of the worker as a superuser
//! the plans       of each statement, from the log (auto_explain): the tables that it reads, and
//!                 the ones that it changes, also when it finds no row
//! the ledger      each statement that ran (see `ledger`): one that neither of these explains
//!                 makes the step not complete
//! ```
//!
//! The counters also count a change that the worker rolled back: the list has it,
//! because the function did run it.
//!
//! A plan in the log has the literals of its statement. [`Plans`] takes the
//! table, the kind of access and the rows, and no text.

use std::collections::{BTreeMap, BTreeSet};

use serde::Deserialize;
use serde_json::Value;

use super::admin::{Copied, Row, identifier};
use super::sql::{Name, called};
use crate::fx::databases::shown_table;
use crate::fx::run::DbTable;

/// Each relation that is not of the server itself and not temporary, and the
/// table of the large objects. The columns are the ones that [`Relation::of`] reads.
///
/// A superuser runs it: it reads the catalog, and no table of the worker.
pub const RELATIONS: &str = r"
SELECT c.oid, n.nspname, c.relname, c.relkind, c.relfilenode,
  coalesce(
    CASE WHEN c.relispartition THEN pg_catalog.pg_partition_root(c.oid)::pg_catalog.oid END,
    (SELECT d.refobjid FROM pg_catalog.pg_depend d
      WHERE c.relkind = 'S' AND d.classid = 'pg_catalog.pg_class'::pg_catalog.regclass AND d.objid = c.oid
        AND d.refclassid = 'pg_catalog.pg_class'::pg_catalog.regclass AND d.deptype IN ('a', 'i') LIMIT 1)),
  pg_catalog.md5(row(c.relname, c.relnamespace, c.relowner, c.relam, c.reltablespace, c.relpersistence,
    c.relacl, c.reloptions, c.relrowsecurity, c.relforcerowsecurity, c.relreplident)::pg_catalog.text),
  pg_catalog.md5(pg_catalog.concat_ws('/',
    (SELECT pg_catalog.string_agg(pg_catalog.concat_ws(' ', xmin, ctid), ',' ORDER BY attnum) FROM pg_catalog.pg_attribute WHERE attrelid = c.oid),
    (SELECT pg_catalog.string_agg(pg_catalog.concat_ws(' ', xmin, ctid), ',' ORDER BY oid) FROM pg_catalog.pg_attrdef WHERE adrelid = c.oid),
    (SELECT pg_catalog.string_agg(pg_catalog.concat_ws(' ', xmin, ctid), ',' ORDER BY oid) FROM pg_catalog.pg_constraint WHERE conrelid = c.oid),
    (SELECT pg_catalog.string_agg(pg_catalog.concat_ws(' ', xmin, ctid), ',' ORDER BY indexrelid) FROM pg_catalog.pg_index WHERE indrelid = c.oid),
    (SELECT pg_catalog.string_agg(pg_catalog.concat_ws(' ', xmin, ctid), ',' ORDER BY oid) FROM pg_catalog.pg_trigger WHERE tgrelid = c.oid AND NOT tgisinternal),
    (SELECT pg_catalog.string_agg(pg_catalog.concat_ws(' ', xmin, ctid), ',' ORDER BY oid) FROM pg_catalog.pg_rewrite WHERE ev_class = c.oid),
    (SELECT pg_catalog.string_agg(pg_catalog.concat_ws(' ', xmin, ctid), ',' ORDER BY oid) FROM pg_catalog.pg_policy WHERE polrelid = c.oid))),
  pg_catalog.pg_stat_get_tuples_inserted(c.oid) + pg_catalog.pg_stat_get_tuples_updated(c.oid),
  pg_catalog.pg_stat_get_tuples_deleted(c.oid),
  pg_catalog.pg_stat_get_numscans(c.oid),
  pg_catalog.pg_stat_get_tuples_returned(c.oid),
  (SELECT coalesce(pg_catalog.sum(pg_catalog.pg_stat_get_numscans(indexrelid)), 0) FROM pg_catalog.pg_index WHERE indrelid = c.oid)
FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
WHERE c.relkind IN ('r', 'p', 'm', 'f', 'v', 'S') AND c.relpersistence <> 't'
  AND (n.nspname NOT IN ('pg_catalog', 'information_schema') AND n.nspname !~ '^pg_toast'
    OR c.oid = 'pg_catalog.pg_largeobject'::pg_catalog.regclass)
ORDER BY c.oid";

/// A table, view or sequence at one time.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Relation {
    schema: String,
    name: String,
    /// `relkind`: `r` table, `p` partitioned, `m` materialized view, `f` foreign, `v` view, `S` sequence.
    kind: char,
    /// The file of its rows: a TRUNCATE makes a new one.
    file: String,
    /// The table that it is a part of: the root of a partition, or the table with
    /// the column that owns a sequence.
    whole: Option<u32>,
    /// Its row in `pg_class`, and the rows of its columns, constraints, indexes, triggers.
    class: String,
    parts: String,
    written: u64,
    deleted: u64,
    scans: u64,
    scanned: u64,
    index_scans: u64,
    /// A table: the number of its rows and a hash of them. A sequence: 0 and its value.
    count: u64,
    content: String,
}

/// The relations of a database at one time, by oid.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Snapshot(BTreeMap<u32, Relation>);

impl Relation {
    fn of(row: &Row) -> Option<(u32, Relation)> {
        let text = |at: usize| row.get(at).cloned().flatten();
        let number = |at: usize| text(at).and_then(|n| n.parse().ok()).unwrap_or_default();
        Some((
            text(0)?.parse().ok()?,
            Relation {
                schema: text(1)?,
                name: text(2)?,
                kind: text(3)?.chars().next()?,
                file: text(4)?,
                whole: text(5).and_then(|oid| oid.parse().ok()),
                class: text(6)?,
                parts: text(7)?,
                written: number(8),
                deleted: number(9),
                scans: number(10),
                scanned: number(11),
                index_scans: number(12),
                ..Relation::default()
            },
        ))
    }

    fn shown(&self) -> String {
        shown_table(&self.schema, &self.name)
    }

    /// Its name in SQL.
    fn full_name(&self) -> String {
        format!("{}.{}", identifier(&self.schema), identifier(&self.name))
    }
}

impl Snapshot {
    /// The rows of [`RELATIONS`]. None: one cannot be read.
    pub fn of(rows: &[Row]) -> Option<Snapshot> {
        rows.iter()
            .map(Relation::of)
            .collect::<Option<_>>()
            .map(Snapshot)
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// The tables with rows, and the statement that reads each one, for [`Snapshot::copied`].
    ///
    /// It is a `COPY` as `pg_dump` does it: the server copies the file of a table with no
    /// plan. A `SELECT` runs code of the worker: the planner runs the functions in the index
    /// expressions of the table, and the row can have a cast.
    pub fn tables(&self) -> Vec<(u32, String)> {
        self.0
            .iter()
            .filter(|(_, relation)| relation.kind == 'r')
            .map(|(oid, relation)| (*oid, format!("COPY {} TO STDOUT", relation.full_name())))
            .collect()
    }

    /// Takes the rows of a table.
    pub fn copied(&mut self, oid: u32, rows: &Copied) {
        if let Some(relation) = self.0.get_mut(&oid) {
            relation.count = rows.count;
            relation.content = format!("{:x}", rows.hash);
        }
    }

    /// The statement that reads the value of each sequence, for [`Snapshot::values`]. None:
    /// no sequence.
    pub fn sequences(&self) -> Option<String> {
        let parts: Vec<String> = self
            .0
            .iter()
            .filter(|(_, relation)| relation.kind == 'S')
            .map(|(oid, relation)| {
                let name = relation.full_name();
                format!("SELECT {oid}, last_value, is_called FROM {name}")
            })
            .collect();
        (!parts.is_empty()).then(|| parts.join(" UNION ALL "))
    }

    /// Takes the rows of [`Snapshot::sequences`].
    pub fn values(&mut self, rows: &[Row]) {
        for row in rows {
            if let [Some(oid), Some(value), Some(called)] = row.as_slice()
                && let Some(relation) = oid.parse().ok().and_then(|oid| self.0.get_mut(&oid))
            {
                relation.content = format!("{value} {called}");
            }
        }
    }

    /// The name that the list gives to a relation: the one of the table it is a part of.
    fn name(&self, oid: u32) -> Option<String> {
        let relation = self.0.get(&oid)?;
        let whole = relation.whole.and_then(|whole| self.0.get(&whole));
        Some(whole.unwrap_or(relation).shown())
    }

    /// The name in the list of the table `schema`.`name`.
    fn named(&self, schema: &str, name: &str) -> Option<String> {
        let (oid, _) = self
            .0
            .iter()
            .find(|(_, relation)| relation.schema == schema && relation.name == name)?;
        self.name(*oid)
    }

    /// The names in the list that `name` of a statement can be.
    pub fn candidates(&self, name: &Name) -> BTreeSet<String> {
        self.0
            .iter()
            .filter(|(_, relation)| {
                relation.name == name.name
                    && name
                        .schema
                        .as_ref()
                        .is_none_or(|schema| *schema == relation.schema)
            })
            .filter_map(|(oid, _)| self.name(*oid))
            .collect()
    }
}

/// `read`, `write` or `delete` of a table, and its rows.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Tables(BTreeMap<(Access, String), Rows>);

/// None: a statement that can change the table ran, and it found no row.
pub type Rows = Option<u64>;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Access {
    Read,
    Write,
    Delete,
}

impl Tables {
    pub fn add(&mut self, access: Access, table: String, rows: u64) {
        let all = self.0.entry((access, table)).or_default();
        *all = Some(all.unwrap_or_default() + rows);
    }

    /// A statement that can change `table` ran. The counters say if it found a row.
    pub fn tried(&mut self, access: Access, table: String) {
        self.0.entry((access, table)).or_default();
    }

    pub fn into_list(self) -> Vec<DbTable> {
        self.0
            .into_iter()
            .map(|((access, table), rows)| DbTable {
                access: match access {
                    Access::Read => "read",
                    Access::Write => "write",
                    Access::Delete => "delete",
                }
                .into(),
                table,
                rows: rows.unwrap_or_default(),
                no_row: rows.is_none(),
            })
            .collect()
    }

    /// What was written and deleted between two snapshots.
    pub fn changed(before: &Snapshot, after: &Snapshot) -> Tables {
        let mut out = Tables::default();
        for (oid, now) in &after.0 {
            let Some(old) = before.0.get(oid) else {
                // A new table, view or sequence.
                let name = after.name(*oid).unwrap_or_else(|| now.shown());
                out.add(Access::Write, name, now.written.max(now.count));
                continue;
            };
            // A table keeps the name that the worker knew, also when it was renamed.
            let name = before.name(*oid).unwrap_or_else(|| old.shown());
            let mut add = |access, rows| out.add(access, name.clone(), rows);
            let same_rows = (old.count, &old.content) == (now.count, &now.content);
            let altered = old.class != now.class || old.parts != now.parts;
            if altered {
                add(Access::Write, 0);
            }
            if now.kind == 'S' {
                // `TRUNCATE ... RESTART IDENTITY` is a delete of its table, and no write.
                let restarted = old.file != now.file
                    && now.content.ends_with(" f")
                    && now
                        .whole
                        .is_some_and(|table| new_files(before, after, table));
                if !same_rows && !altered && !restarted {
                    add(Access::Write, 0);
                }
                continue;
            }
            let written = now.written.saturating_sub(old.written);
            let deleted = now.deleted.saturating_sub(old.deleted);
            let new_file = old.file != now.file && !altered;
            if now.kind == 'm' {
                // A REFRESH: a new file, or a delete and an insert of each row that changed.
                if new_file || written + deleted > 0 {
                    add(Access::Write, written);
                }
                continue;
            }
            if written > 0 {
                add(Access::Write, written);
            }
            if deleted > 0 {
                add(Access::Delete, deleted);
            }
            // A new file with the same rows is a VACUUM FULL or a CLUSTER.
            let kept = same_rows && now.count > 0 && written + deleted == 0;
            if new_file && !kept {
                add(Access::Delete, old.count);
            }
            // The counters missed it.
            if !same_rows && !altered && !new_file && written + deleted == 0 {
                if now.count < old.count {
                    add(Access::Delete, old.count - now.count);
                } else {
                    add(Access::Write, now.count - old.count);
                }
            }
        }
        for (oid, old) in &before.0 {
            if after.0.contains_key(oid) {
                continue;
            }
            let name = before.name(*oid).unwrap_or_else(|| old.shown());
            // A sequence that goes while its table stays changes the table.
            let table_stays =
                old.kind == 'S' && old.whole.is_some_and(|whole| after.0.contains_key(&whole));
            let access = if table_stays {
                Access::Write
            } else {
                Access::Delete
            };
            out.add(access, name, old.count);
        }
        out
    }

    /// Adds the tables of `plans`. `merges` says if a `MERGE` can write, and if it can delete.
    /// Gives the ones that no snapshot has.
    pub fn planned(
        &mut self,
        before: &Snapshot,
        after: &Snapshot,
        plans: &Plans,
        merges: impl Fn(i64) -> [bool; 2],
    ) -> Vec<(Access, Table, Rows)> {
        let reads = plans.reads.iter();
        let mut all: Vec<(Access, Table, Rows)> = reads
            .map(|(table, rows)| (Access::Read, table.clone(), Some(*rows)))
            .collect();
        let changes = plans.changes.iter();
        all.extend(changes.map(|(access, table)| (*access, table.clone(), None)));
        for (id, table) in &plans.merges {
            let [writes, deletes] = merges(*id);
            for (access, does) in [(Access::Write, writes), (Access::Delete, deletes)] {
                if does {
                    all.push((access, table.clone(), None));
                }
            }
        }
        all.retain(|(access, (schema, name), rows)| {
            let known = before
                .named(schema, name)
                .or_else(|| after.named(schema, name));
            // The tables of the server, and the temporary ones. No other schema starts with `pg_`.
            let own = schema.starts_with("pg_") || schema == "information_schema";
            let missing = known.is_none() && !own;
            if let Some(table) = known {
                self.planned_one(*access, table, *rows);
            }
            missing
        });
        all
    }

    pub fn planned_one(&mut self, access: Access, table: String, rows: Rows) {
        match rows {
            Some(rows) => self.add(access, table, rows),
            None => self.tried(access, table),
        }
    }

    /// Adds a delete for each table with a new file: a `TRUNCATE ... CASCADE` ran. False: none.
    pub fn truncated(&mut self, before: &Snapshot, after: &Snapshot) -> bool {
        let mut any = false;
        for (oid, now) in &after.0 {
            let Some(old) = before.0.get(oid) else {
                continue;
            };
            if now.kind == 'r'
                && old.file != now.file
                && let Some(name) = before.name(*oid)
            {
                self.add(Access::Delete, name, 0);
                any = true;
            }
        }
        any
    }

    /// The tables that a `COPY ... TO` scanned have no plan: the rows that it read of `name`.
    pub fn scanned(before: &Snapshot, after: &Snapshot, name: &str) -> u64 {
        let rows = |all: &Snapshot| -> u64 {
            let same = all
                .0
                .iter()
                .filter(|(_, relation)| relation.shown() == name);
            same.map(|(_, relation)| relation.scanned).sum()
        };
        rows(after).saturating_sub(rows(before))
    }

    fn has(&self, name: &str) -> bool {
        self.0.keys().any(|(_, table)| table == name)
    }
}

/// True when the table with this oid, or a partition of it, has a new file.
fn new_files(before: &Snapshot, after: &Snapshot, table: u32) -> bool {
    after.0.iter().any(|(oid, now)| {
        (*oid == table || now.whole == Some(table))
            && now.kind == 'r'
            && before.0.get(oid).is_some_and(|old| old.file != now.file)
    })
}

/// True when a table was scanned, and no plan and nothing in `tables` says why: a function of
/// the server that reads by itself. A change of the table itself can scan it, as `CREATE INDEX`
/// does.
pub fn scanned_unseen(before: &Snapshot, after: &Snapshot, plans: &Plans, tables: &Tables) -> bool {
    let scans = |table: &Relation| table.index_scans + table.scans;
    after.0.iter().any(|(oid, now)| {
        let old = before.0.get(oid);
        let altered = old.is_none_or(|old| (&old.class, &old.parts) != (&now.class, &now.parts));
        scans(now) > old.map_or(0, scans)
            && !altered
            && !plans
                .named
                .contains(&(now.schema.clone(), now.name.clone()))
            && !after.name(*oid).is_some_and(|name| tables.has(&name))
    })
}

/// A table of a plan: its schema and its name.
pub type Table = (String, String);

/// The plans of the statements of a step.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Plans {
    /// The rows that the statements read of each table.
    pub reads: BTreeMap<Table, u64>,
    /// The tables that they change, also with no row.
    changes: BTreeSet<(Access, Table)>,
    /// The tables of each `MERGE`, with the id of its statement.
    merges: BTreeSet<(i64, Table)>,
    /// Each table in a plan, also one that is not read.
    pub named: BTreeSet<Table>,
    /// How many plans each statement has, by its id in the ledger.
    pub by_id: BTreeMap<i64, u64>,
    /// The plans of cursors and of `CREATE TABLE ... AS`: the server gives them no id.
    pub without_id: u64,
    /// A function ran a statement.
    pub nested: bool,
    /// The functions that they call, of the ones that the check looks for.
    pub functions: BTreeSet<String>,
    /// A record of the log that cannot be read.
    pub broken: bool,
}

/// A line of the log (`jsonlog`).
#[derive(Deserialize)]
struct Record {
    #[serde(default)]
    dbname: String,
    #[serde(default)]
    message: String,
    #[serde(default)]
    context: String,
    /// The function of the server that wrote it: a `RAISE LOG` of the worker has another one.
    #[serde(default)]
    func_name: String,
}

/// The tables of the server with values of the rows of other tables: `pg_stats` reads them.
const STATISTICS: &[&str] = &["pg_statistic", "pg_statistic_ext_data"];

/// The function of `auto_explain` that writes a plan.
const WRITES_PLANS: &str = "explain_ExecutorEnd";

/// The keys of a plan that have a name as it is, and no expression.
const NAMES: &[&str] = &[
    "Alias",
    "CTE Name",
    "Function Name",
    "Index Name",
    "Relation Name",
    "Schema",
];

impl Plans {
    /// If a statement can read the values that the server keeps of the tables, for its plans.
    pub fn reads_statistics(&self) -> bool {
        let own =
            |(schema, name): &Table| schema == "pg_catalog" && STATISTICS.contains(&name.as_str());
        self.named.iter().any(own)
    }

    /// Reads the lines of the log from the last step to `mark`, the message of the
    /// check that ends this one, and says how many bytes that is. None: `mark` is
    /// not there yet. `watched`: the functions that the check looks for.
    pub fn of(
        log: &[u8],
        mark: &str,
        database: &str,
        watched: &BTreeSet<String>,
    ) -> Option<(Plans, usize)> {
        let mut out = Plans::default();
        let mut at = 0;
        for line in log.split_inclusive(|&byte| byte == b'\n') {
            at += line.len();
            let Ok(record) = serde_json::from_slice::<Record>(line) else {
                out.broken = true;
                continue;
            };
            if record.message == mark {
                return Some((out, at));
            }
            if record.dbname != database || record.func_name != WRITES_PLANS {
                continue;
            }
            let plan = record.message.split_once(" plan:\n");
            match plan.and_then(|(_, plan)| serde_json::from_str::<Value>(plan).ok()) {
                Some(plan) => out.add(&plan, &record, watched),
                None => out.broken = true,
            }
        }
        None
    }

    fn add(&mut self, plan: &Value, record: &Record, watched: &BTreeSet<String>) {
        let top = &plan["Plan"];
        // EXPLAIN with no ANALYZE ran nothing.
        if top.get("Actual Loops").is_none() {
            return;
        }
        let id = plan["Query Identifier"].as_i64();
        let text = plan["Query Text"].as_str().unwrap_or_default();
        match id {
            Some(id) => *self.by_id.entry(id).or_default() += 1,
            // The body of a function in standard SQL (`BEGIN ATOMIC`) has no id too, and no text:
            // the server has some of these, as `ts_debug`.
            None if text.is_empty() => {}
            None => self.without_id += 1,
        }
        self.nested |= !record.context.is_empty();
        let step = Walk {
            id,
            key_check: is_key_check(text, &record.context),
            watched,
        };
        self.walk(top, &step, &mut Vec::new());
    }

    /// `targets`: the tables that a node above changes, each with its alias.
    fn walk<'a>(&mut self, node: &'a Value, step: &Walk<'_>, targets: &mut Vec<[&'a str; 3]>) {
        let table = |node: &'a Value| {
            Some([
                node.get("Schema")?.as_str()?,
                node.get("Relation Name")?.as_str()?,
                node.get("Alias")?.as_str()?,
            ])
        };
        let list = |key: &str| {
            node.get(key)
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
        };
        let pair = |at: [&str; 3]| (at[0].to_string(), at[1].to_string());
        let above = targets.len();
        if node["Node Type"] == "ModifyTable" {
            let changed = table(node)
                .into_iter()
                .chain(list("Target Tables").filter_map(table));
            for at in changed {
                let table = pair(at);
                self.named.insert(table.clone());
                let operation = node["Operation"].as_str().unwrap_or_default();
                match (operation, step.id) {
                    ("Insert" | "Update", _) => {
                        self.changes.insert((Access::Write, table));
                    }
                    ("Delete", _) => {
                        self.changes.insert((Access::Delete, table));
                    }
                    ("Merge", Some(id)) => {
                        self.merges.insert((id, table));
                    }
                    _ => self.broken = true,
                }
                // An INSERT scans its target for no row: a scan of that table is a read.
                if operation != "Insert" {
                    targets.push(at);
                }
            }
        } else if let Some(at) = table(node) {
            let number = |key: &str| node[key].as_f64().unwrap_or_default();
            // A part of the plan that did not run (0 loops) reads its table with other rows.
            if !step.key_check && !targets.contains(&at) {
                *self.reads.entry(pair(at)).or_default() +=
                    (number("Actual Rows") * number("Actual Loops")).round() as u64;
            }
            self.named.insert(pair(at));
        }
        for (key, value) in node.as_object().into_iter().flatten() {
            if key != "Plans" && !NAMES.contains(&key.as_str()) {
                self.calls(value, step.watched);
            }
        }
        for child in list("Plans") {
            self.walk(child, step, targets);
        }
        targets.truncate(above);
    }

    /// The functions in the expressions of a node.
    fn calls(&mut self, value: &Value, watched: &BTreeSet<String>) {
        match value {
            Value::String(text) => self.functions.extend(
                called(text)
                    .filter(|name| watched.contains(*name))
                    .map(str::to_string),
            ),
            Value::Array(values) => values.iter().for_each(|value| self.calls(value, watched)),
            _ => {}
        }
    }
}

/// What is the same for each node of a plan.
struct Walk<'a> {
    id: Option<i64>,
    /// The server runs the statement by itself, for a foreign key.
    key_check: bool,
    watched: &'a BTreeSet<String>,
}

/// The statement of the server for a foreign key: each condition compares a column with a
/// parameter. A worker that sends the same text needs a caller that can give a parameter, and that
/// one is a function.
fn is_key_check(text: &str, context: &str) -> bool {
    let caller = context
        .strip_prefix("SQL statement \"")
        .and_then(|rest| rest.strip_prefix(text))
        .and_then(|rest| rest.strip_prefix('"'));
    let conditions = text
        .strip_prefix("SELECT 1 FROM ")
        .and_then(|rest| rest.strip_suffix(" FOR KEY SHARE OF x"))
        .and_then(|rest| rest.split_once(" x WHERE "));
    // `"id" OPERATOR(pg_catalog.=) $1`, also with a cast, and the other way around.
    let compares = |condition: &str| {
        let sides = condition
            .split_once(" OPERATOR(")
            .and_then(|(left, rest)| Some((left, rest.split_once(") ")?.1)));
        let cast =
            |rest: &str| rest.is_empty() || (rest.starts_with("::") && !rest.contains([' ', '\'']));
        let value = |side: &str| {
            side.strip_prefix('$').is_some_and(|number| {
                let rest = number.trim_start_matches(|c: char| c.is_ascii_digit());
                rest.len() < number.len() && cast(rest)
            })
        };
        let column = |side: &str| {
            let quoted = side
                .strip_prefix('"')
                .and_then(|name| name.rsplit_once('"'));
            quoted.is_some_and(|(name, rest)| cast(rest) && !name.replace("\"\"", "").contains('"'))
        };
        sides.is_some_and(|(left, right)| {
            (column(left) && value(right)) || (value(left) && column(right))
        })
    };
    conditions.is_some_and(|(_, conditions)| conditions.split(" AND ").all(compares))
        && caller.is_some_and(|rest| {
            rest.is_empty()
                || rest.starts_with("\nSQL statement \"")
                || rest.starts_with("\nSQL function \"")
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// A table for a [`Snapshot`]: the columns of [`RELATIONS`], and its content.
    fn table(oid: u32, name: &str) -> Relation {
        let row = [
            &oid.to_string(),
            "public",
            name,
            "r",
            "100",
            "",
            "class",
            "parts",
            "0",
            "0",
            "0",
            "0",
            "0",
        ];
        let row: Row = row
            .iter()
            .map(|text| Some(text.to_string()).filter(|text| !text.is_empty()))
            .collect();
        let (read, relation) = Relation::of(&row).expect("a row");
        assert_eq!(read, oid);
        Relation {
            count: 3,
            content: "abc".into(),
            ..relation
        }
    }

    fn snapshot(relations: &[(u32, Relation)]) -> Snapshot {
        Snapshot(relations.iter().cloned().collect())
    }

    fn shown(tables: Tables) -> Vec<String> {
        let list = tables.into_list();
        list.iter()
            .map(|t| match t.no_row {
                true => format!("{} {} none", t.access, t.table),
                false => format!("{} {} {}", t.access, t.table, t.rows),
            })
            .collect()
    }

    /// What `change` does to the table `orders`.
    fn changed(change: impl FnOnce(&mut Relation)) -> Vec<String> {
        let before = table(1, "orders");
        let mut after = before.clone();
        change(&mut after);
        shown(Tables::changed(
            &snapshot(&[(1, before)]),
            &snapshot(&[(1, after)]),
        ))
    }

    #[test]
    fn a_table_that_changed() {
        assert_eq!(changed(|_| {}), Vec::<String>::new());
        assert_eq!(
            changed(|t| (t.written, t.count) = (2, 5)),
            ["write orders 2"]
        );
        assert_eq!(
            changed(|t| (t.deleted, t.count) = (1, 2)),
            ["delete orders 1"]
        );
        // An insert and a delete in one call, or one that was rolled back: the same content.
        assert_eq!(
            changed(|t| (t.written, t.deleted) = (1, 1)),
            ["write orders 1", "delete orders 1"]
        );
        // TRUNCATE has no counter. With the same rows after it, it is a VACUUM FULL.
        let empty = |t: &mut Relation| (t.file, t.count, t.content) = ("101".into(), 0, "0".into());
        assert_eq!(changed(empty), ["delete orders 3"]);
        assert_eq!(changed(|t| t.file = "101".into()), Vec::<String>::new());
        assert_eq!(
            changed(|t| (t.file, t.written) = ("101".into(), 3)),
            ["write orders 3", "delete orders 3"]
        );
        // DDL, also when it writes each row again.
        assert_eq!(changed(|t| t.parts = "more".into()), ["write orders 0"]);
        assert_eq!(
            changed(|t| (t.parts, t.file, t.content) = ("more".into(), "101".into(), "x".into())),
            ["write orders 0"]
        );
        assert_eq!(
            changed(|t| (t.class, t.name) = ("new".into(), "renamed".into())),
            ["write orders 0"]
        );
        // A change that the counters missed.
        assert_eq!(changed(|t| t.content = "x".into()), ["write orders 0"]);
        assert_eq!(
            changed(|t| (t.count, t.content) = (1, "x".into())),
            ["delete orders 2"]
        );
    }

    #[test]
    fn a_table_that_comes_or_goes() {
        let one = snapshot(&[(1, table(1, "orders"))]);
        let two = snapshot(&[(1, table(1, "orders")), (2, table(2, "extra"))]);
        assert_eq!(shown(Tables::changed(&one, &two)), ["write extra 3"]);
        assert_eq!(shown(Tables::changed(&two, &one)), ["delete extra 3"]);
        // DROP and CREATE again: another table with the same name.
        let again = snapshot(&[(9, table(9, "orders"))]);
        assert_eq!(
            shown(Tables::changed(&one, &again)),
            ["write orders 3", "delete orders 3"]
        );
    }

    /// A partition is a part of its root, and a sequence of the table with its column.
    #[test]
    fn a_part_has_the_name_of_its_table() {
        let part = |oid, name: &str, kind| Relation {
            whole: Some(1),
            kind,
            count: 0,
            ..table(oid, name)
        };
        let stock = Relation {
            schema: "shop".into(),
            ..table(5, "Stock")
        };
        let free = Relation {
            kind: 'S',
            ..table(4, "tickets")
        };
        let before = snapshot(&[
            (1, table(1, "days")),
            (2, part(2, "days_low", 'r')),
            (3, part(3, "days_id_seq", 'S')),
            (4, free),
            (5, stock),
        ]);
        let mut after = before.clone();
        after.0.get_mut(&2).expect("low").written = 2;
        for oid in [3, 4] {
            after.0.get_mut(&oid).expect("a sequence").content = "2 t".into();
        }
        after.0.get_mut(&5).expect("stock").deleted = 1;
        assert_eq!(
            shown(Tables::changed(&before, &after)),
            ["write days 2", "write tickets 0", "delete shop.Stock 1"]
        );
        // TRUNCATE ... RESTART IDENTITY, and the same with a new value after it.
        for (value, expected) in [
            ("1 f", &["delete days 0"][..]),
            ("1 t", &["write days 0", "delete days 0"]),
        ] {
            let mut after = before.clone();
            for (oid, value) in [(2, ""), (3, value)] {
                let relation = after.0.get_mut(&oid).expect("a relation");
                relation.file = "new".into();
                relation.content = value.into();
            }
            assert_eq!(shown(Tables::changed(&before, &after)), expected);
        }
        // DROP COLUMN takes the sequence: the table stays.
        after = before.clone();
        after.0.remove(&3);
        assert_eq!(shown(Tables::changed(&before, &after)), ["write days 0"]);
    }

    #[test]
    fn the_statement_that_reads_the_rows() {
        let quoted = Relation {
            schema: "a\"b".into(),
            ..table(1, "or.ders")
        };
        let view = Relation {
            kind: 'v',
            ..table(2, "view")
        };
        let mut all = snapshot(&[(1, quoted), (2, view.clone())]);
        // No statement with a plan: the planner runs the index expressions of the table.
        let copy = r#"COPY "a""b"."or.ders" TO STDOUT"#;
        assert_eq!(all.tables(), [(1, copy.to_string())]);
        assert_eq!(all.sequences(), None);
        let rows = Copied {
            count: 12,
            hash: 255,
        };
        all.copied(1, &rows);
        assert_eq!((all.0[&1].count, all.0[&1].content.as_str()), (12, "ff"));

        let mut tickets = table(3, "tickets");
        tickets.kind = 'S';
        let mut all = snapshot(&[(3, tickets)]);
        assert_eq!(all.tables(), []);
        assert_eq!(
            all.sequences().as_deref(),
            Some(r#"SELECT 3, last_value, is_called FROM "public"."tickets""#)
        );
        all.values(&[vec![Some("3".into()), Some("7".into()), Some("t".into())]]);
        assert_eq!(all.0[&3].content, "7 t");
    }

    #[test]
    fn a_name_with_a_dot_is_no_schema() {
        let mut x = table(1, "pg_toast.x");
        assert_eq!(x.shown(), r#""pg_toast.x""#);
        x.name = "orders".into();
        assert_eq!(x.shown(), "orders");
        x.schema = "shop".into();
        assert_eq!(x.shown(), "shop.orders");
    }

    /// A record of `auto_explain`.
    fn line(id: Option<i64>, context: &str, query: &str, plan: Value) -> String {
        let mut text = json!({ "Query Text": query, "Plan": plan });
        if let Some(id) = id {
            text["Query Identifier"] = id.into();
        }
        json!({
            "dbname": "shop",
            "message": format!("duration: 0.010 ms  plan:\n{text}"),
            "context": context,
            "func_name": "explain_ExecutorEnd",
        })
        .to_string()
    }

    /// The plan of a statement of the top level.
    fn top(plan: Value) -> Plans {
        plans(&[line(Some(7), "", "...", plan)])
    }

    fn scan(name: &str, alias: &str, rows: u64, loops: u64) -> Value {
        json!({
            "Node Type": "Seq Scan", "Schema": "public", "Relation Name": name, "Alias": alias,
            "Actual Rows": rows, "Actual Loops": loops,
        })
    }

    fn modify(operation: &str, name: &str, plans: Vec<Value>) -> Value {
        json!({
            "Node Type": "ModifyTable", "Operation": operation, "Schema": "public",
            "Relation Name": name, "Alias": name, "Actual Rows": 0, "Actual Loops": 1, "Plans": plans,
        })
    }

    fn plans(lines: &[String]) -> Plans {
        let mark = json!({ "dbname": "shop", "message": "iii-fx 1" }).to_string();
        let head = format!("{}\n{mark}\n", lines.join("\n"));
        let log = format!("{head}after the mark");
        let watched = BTreeSet::from(["pg_notify".to_string()]);
        assert_eq!(
            Plans::of(log.as_bytes(), "iii-fx 2", "shop", &watched),
            None
        );
        let (plans, read) =
            Plans::of(log.as_bytes(), "iii-fx 1", "shop", &watched).expect("the mark");
        assert_eq!(read, head.len(), "the next step reads on after the mark");
        plans
    }

    fn reads(plans: &Plans) -> Vec<(&str, u64)> {
        plans
            .reads
            .iter()
            .map(|((_, name), rows)| (name.as_str(), *rows))
            .collect()
    }

    #[test]
    fn a_plan_says_what_a_statement_read() {
        // The last scan did not run: with other rows it does.
        let join = json!({
            "Node Type": "Nested Loop", "Actual Rows": 4, "Actual Loops": 1,
            "Plans": [scan("orders", "o", 2, 1), scan("items", "i", 2, 2), scan("never", "n", 0, 0)],
        });
        let result = || json!({ "Node Type": "Result", "Actual Loops": 1 });
        let in_function = "SQL function \"atom\" statement 1";
        let seen = plans(&[
            line(Some(-7), "", "SELECT ...", join),
            line(Some(8), "", "SELECT 1", result()),
            line(Some(8), "", "SELECT 1", result()),
            // The query of a cursor has no id, as the body of a function in standard SQL.
            line(None, "", "DECLARE ...", result()),
            line(None, in_function, "", result()),
            // The server gives no context for one that a `LIMIT` ends.
            line(None, "", "", result()),
        ]);
        assert_eq!(reads(&seen), [("items", 4), ("never", 0), ("orders", 2)]);
        assert_eq!(seen.by_id, BTreeMap::from([(-7, 1), (8, 2)]));
        assert_eq!(
            (seen.without_id, seen.nested, seen.broken),
            (1, true, false)
        );
        // EXPLAIN with no ANALYZE ran nothing.
        let explained = json!({ "Node Type": "Seq Scan", "Schema": "public", "Relation Name": "orders", "Alias": "orders" });
        assert_eq!(top(explained), Plans::default());
        // Another database, a message of the worker, and a line that cannot be read.
        let plan = line(Some(7), "", "SELECT", scan("orders", "orders", 1, 1));
        let other = plan.replace("\"shop\"", "\"other\"");
        let raised = plan.replace("explain_ExecutorEnd", "exec_stmt_raise");
        assert_eq!(plans(&[other, raised]), Plans::default());
        let seen = plans(&["{\"pid\":".into()]);
        assert_eq!((reads(&seen), seen.broken), (vec![], true));
    }

    #[test]
    fn the_scan_of_a_target_is_no_read() {
        let cases = [
            (
                modify("Delete", "orders", vec![scan("orders", "orders", 1, 1)]),
                vec![],
            ),
            // The same table under another alias is a read.
            (
                modify(
                    "Update",
                    "orders",
                    vec![scan("orders", "orders", 1, 1), scan("orders", "old", 5, 1)],
                ),
                vec![("orders", 5)],
            ),
            (
                modify(
                    "Delete",
                    "orders",
                    vec![scan("orders", "orders", 1, 1), scan("items", "items", 3, 1)],
                ),
                vec![("items", 3)],
            ),
            (
                modify("Insert", "orders", vec![scan("orders", "orders", 5, 1)]),
                vec![("orders", 5)],
            ),
            // A CTE beside the change.
            (
                json!({ "Node Type": "CTE Scan", "Alias": "new", "Actual Rows": 1, "Actual Loops": 1, "Plans": [
                    modify("Delete", "orders", vec![scan("orders", "orders", 1, 1)]), scan("orders", "orders", 4, 1),
                ] }),
                vec![("orders", 4)],
            ),
        ];
        for (plan, expected) in cases {
            assert_eq!(reads(&top(plan.clone())), expected, "{plan}");
        }
        // The partitions of a target.
        let mut plan = modify("Delete", "days", vec![scan("days_low", "days_1", 2, 1)]);
        plan["Target Tables"] =
            json!([{ "Schema": "public", "Relation Name": "days_low", "Alias": "days_1" }]);
        assert_eq!(reads(&top(plan)), []);
    }

    /// The step made it and dropped it, and its plans name it.
    #[test]
    fn a_table_that_no_snapshot_has_is_missing() {
        let read = |schema: &str| {
            let mut plan = scan("gone", "gone", 2, 1);
            plan["Schema"] = json!(schema);
            let (none, mut tables) = (snapshot(&[]), Tables::default());
            let missing = tables.planned(&none, &none, &top(plan), |_| [false, false]);
            assert_eq!(shown(tables), [""; 0]);
            missing
        };
        for schema in ["public", "shop"] {
            let table = (schema.to_string(), "gone".to_string());
            assert_eq!(read(schema), [(Access::Read, table, Some(2))]);
        }
        for own in ["pg_temp", "pg_catalog", "information_schema"] {
            assert!(read(own).is_empty(), "{own}");
        }
    }

    /// Also when it finds no row: the counters say nothing then.
    #[test]
    fn a_plan_says_what_a_statement_can_change() {
        let before = snapshot(&[(1, table(1, "orders")), (2, table(2, "items"))]);
        let of = |plans: &Plans, merges| {
            let mut tables = Tables::default();
            tables.planned(&before, &before, plans, |_| merges);
            shown(tables)
        };
        let none = [false, false];
        for (operation, expected) in [
            ("Insert", "write orders none"),
            ("Update", "write orders none"),
            ("Delete", "delete orders none"),
        ] {
            let plan = top(modify(operation, "orders", vec![]));
            assert_eq!(of(&plan, none), [expected]);
        }
        let merge = top(modify("Merge", "orders", vec![scan("items", "i", 1, 1)]));
        assert_eq!(of(&merge, none), ["read items 1"]);
        assert_eq!(
            of(&merge, [true, true]),
            ["read items 1", "write orders none", "delete orders none"]
        );
        assert!(top(modify("Another", "orders", vec![])).broken);
        // A table of the server, or a temporary one, is not in the list.
        assert_eq!(of(&top(scan("pg_class", "c", 1, 1)), none), [""; 0]);
    }

    #[test]
    fn the_statistics_have_values_of_the_rows() {
        let read = |schema: &str, name: &str| {
            let mut plan = scan(name, "s", 1, 1);
            plan["Schema"] = schema.into();
            top(plan).reads_statistics()
        };
        assert!(read("pg_catalog", "pg_statistic"));
        assert!(!read("pg_catalog", "pg_class"));
        assert!(!read("public", "pg_statistic"));
    }

    #[test]
    fn a_plan_says_which_functions_it_calls() {
        let mut plan = scan("pg_notify(x", "orders", 1, 1);
        assert_eq!(top(plan.clone()).functions, BTreeSet::new());
        plan["Output"] = json!(["id", "pg_notify('c'::text, lower(name))"]);
        let nested = json!({ "Node Type": "Limit", "Actual Loops": 1, "Plans": [plan] });
        assert_eq!(top(nested).functions, BTreeSet::from(["pg_notify".into()]));
    }

    #[test]
    fn the_check_of_a_foreign_key_is_no_read() {
        let key = r#"SELECT 1 FROM ONLY "public"."orders" x WHERE "id" OPERATOR(pg_catalog.=) $1 FOR KEY SHARE OF x"#;
        let read = |context: &str, query: &str| {
            let seen = plans(&[line(Some(7), context, query, scan("orders", "x", 1, 1))]);
            assert_eq!(seen.named.len(), 1);
            !reads(&seen).is_empty()
        };
        let own = format!("SQL statement \"{key}\"");
        assert!(!read(&own, key));
        assert!(!read(&key_of_partitions(&own), &key_of_partitions(key)));
        // The INSERT is in a function.
        let insert =
            "\nSQL statement \"INSERT ...\"\nPL/pgSQL function add() line 1 at SQL statement";
        assert!(!read(&format!("{own}{insert}"), key));
        assert!(!read(
            &format!("{own}\nSQL function \"add\" statement 1"),
            key
        ));
        // The worker sends the same text: from the top level, or from a function.
        assert!(read("", key));
        let execute = "\nPL/pgSQL function inline_code_block line 1 at EXECUTE";
        assert!(read(&format!("{own}{execute}"), key));
        // `query_to_xml` has no caller line, and gives no parameter.
        for condition in [
            "name = 'a'",
            r#""name" OPERATOR(pg_catalog.=) $$a$$"#,
            r#""name" OPERATOR(pg_catalog.=) "$1""#,
            r#""name" OPERATOR(pg_catalog.~) current_setting($$a.b$$) AND "id" OPERATOR(pg_catalog.=) $1"#,
            r#""name" OPERATOR(pg_catalog.=) $1 OR true"#,
            r#""a" IS NULL OR "b" OPERATOR(pg_catalog.=) $1"#,
        ] {
            let other = format!("SELECT 1 FROM ONLY orders x WHERE {condition} FOR KEY SHARE OF x");
            assert!(
                read(&format!("SQL statement \"{other}\""), &other),
                "{other}"
            );
        }
        for condition in [
            r#"$1 OPERATOR(pg_catalog.=) "order_id""#,
            r#""An ""a""" OPERATOR(pg_catalog.=) $1 AND "b"::pg_catalog.int8 OPERATOR(pg_catalog.=) $2::pg_catalog.int8"#,
        ] {
            let own = format!("SELECT 1 FROM ONLY orders x WHERE {condition} FOR KEY SHARE OF x");
            assert!(!read(&format!("SQL statement \"{own}\""), &own), "{own}");
        }
        // The statement of a trigger reads as the others.
        let trigger =
            "SQL statement \"SELECT ...\"\nPL/pgSQL function log() line 2 at SQL statement";
        assert!(read(trigger, "SELECT ..."));
    }

    /// The key of a table with partitions.
    fn key_of_partitions(text: &str) -> String {
        text.replace("FROM ONLY", "FROM")
    }

    #[test]
    fn a_scan_that_nothing_explains() {
        let before = snapshot(&[(1, table(1, "orders")), (2, table(2, "items"))]);
        let mut after = before.clone();
        after.0.get_mut(&2).expect("items").scans = 1;
        after.0.get_mut(&2).expect("items").scanned = 3;
        assert_eq!(Tables::scanned(&before, &after, "items"), 3);
        let none = Plans::default();
        let no_table = Tables::default();
        assert!(scanned_unseen(&before, &after, &none, &no_table));
        assert!(!scanned_unseen(&before, &before, &none, &no_table));
        // A plan has the table, a rule gave it (`COPY`), or CREATE INDEX changed it.
        let read = top(scan("items", "items", 3, 1));
        assert!(!scanned_unseen(&before, &after, &read, &no_table));
        let mut copied = Tables::default();
        copied.add(Access::Read, "items".into(), 3);
        assert!(!scanned_unseen(&before, &after, &none, &copied));
        let mut indexed = after.clone();
        indexed.0.get_mut(&2).expect("items").parts = "more".into();
        assert!(!scanned_unseen(&before, &indexed, &none, &no_table));
    }

    #[test]
    fn a_name_in_a_text_is_each_table_that_it_can_be() {
        let shop = Relation {
            schema: "shop".into(),
            ..table(2, "orders")
        };
        let all = snapshot(&[(1, table(1, "orders")), (2, shop), (3, table(3, "items"))]);
        let of = |schema: Option<&str>, name: &str| {
            let name = Name {
                schema: schema.map(str::to_string),
                name: name.into(),
            };
            all.candidates(&name).into_iter().collect::<Vec<_>>()
        };
        assert_eq!(of(None, "orders"), ["orders", "shop.orders"]);
        assert_eq!(of(Some("shop"), "orders"), ["shop.orders"]);
        assert_eq!(of(None, "items"), ["items"]);
        assert_eq!(of(None, "Items"), [""; 0]);
    }
}
