// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! What a step did to the tables of a test database.
//!
//! ```text
//! write, delete  two snapshots: the counters of each table (they miss TRUNCATE and
//!                DDL), its catalog rows, and a hash of its rows (it misses an insert
//!                and a delete in one step). No statement of a snapshot runs code of
//!                the worker as a superuser
//! read           the plan of each statement, from the log (auto_explain): the
//!                counters do not tell a read from the scan of a DELETE, or from
//!                the check of a foreign key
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

/// The functions that the server runs by itself, for a change of a table. They have
/// no arguments.
pub const TRIGGERS: &str = r"
SELECT DISTINCT pg_catalog.format('%I()', p.proname) FROM pg_catalog.pg_proc p
WHERE p.prorettype IN ('pg_catalog.trigger'::pg_catalog.regtype, 'pg_catalog.event_trigger'::pg_catalog.regtype)
  AND p.pronamespace <> 'pg_catalog'::pg_catalog.regnamespace";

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

    /// `orders`, or `schema.table` outside `public`, and in it when the name has a dot.
    fn shown(&self) -> String {
        if self.schema == "public" && !self.name.contains('.') {
            self.name.clone()
        } else {
            format!("{}.{}", self.schema, self.name)
        }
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

    fn named(&self, schema: &str, name: &str) -> Option<String> {
        let (oid, _) = self
            .0
            .iter()
            .find(|(_, relation)| relation.schema == schema && relation.name == name)?;
        self.name(*oid)
    }
}

/// `read`, `write` or `delete` of a table, and its rows.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Tables(BTreeMap<(Access, String), u64>);

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Access {
    Read,
    Write,
    Delete,
}

impl Tables {
    fn add(&mut self, access: Access, table: String, rows: u64) {
        *self.0.entry((access, table)).or_default() += rows;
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
                rows,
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
                if !same_rows && !altered {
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

    /// Adds the reads of `plans`, and with `copied_out` the tables that a `COPY ... TO`
    /// scanned: it has no plan.
    pub fn read(&mut self, before: &Snapshot, after: &Snapshot, plans: &Plans, copied_out: bool) {
        let shown = |schema: &str, name: &str| {
            before
                .named(schema, name)
                .or_else(|| after.named(schema, name))
        };
        let mut with_plan = BTreeSet::new();
        for ((schema, name), rows) in &plans.reads {
            // None: a table of the server, or a temporary one.
            if let Some(shown) = shown(schema, name) {
                with_plan.insert((schema.as_str(), name.as_str()));
                self.add(Access::Read, shown, *rows);
            }
        }
        if !copied_out {
            return;
        }
        for (oid, now) in &after.0 {
            let old = before.0.get(oid);
            let scans = now.scans.saturating_sub(old.map_or(0, |old| old.scans));
            if scans > 0 && !with_plan.contains(&(now.schema.as_str(), now.name.as_str())) {
                let rows = now.scanned.saturating_sub(old.map_or(0, |old| old.scanned));
                let name = after.name(*oid).unwrap_or_else(|| now.shown());
                self.add(Access::Read, name, rows);
            }
        }
    }
}

/// True when a table was scanned and no plan says why: a function of the server
/// that reads by itself, or a statement that `failed`, which has no plan. A
/// change of the table itself can scan it, as `CREATE INDEX` does.
pub fn scanned_unseen(
    before: &Snapshot,
    after: &Snapshot,
    plans: &Plans,
    copied_out: bool,
    failed: bool,
) -> bool {
    // With `copied_out`, `Tables::read` lists the scans of the table.
    let scans = |table: &Relation| table.index_scans + if copied_out { 0 } else { table.scans };
    after.0.iter().any(|(oid, now)| {
        let old = before.0.get(oid);
        let table = (now.schema.clone(), now.name.clone());
        let altered = old.is_none_or(|old| (&old.class, &old.parts) != (&now.class, &now.parts));
        scans(now) > old.map_or(0, scans)
            && !plans.reads.contains_key(&table)
            && (failed || !(altered || plans.named.contains(&table)))
    })
}

/// The plans of the statements of a step.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Plans {
    /// The rows that the statements read of each table: `(schema, table)`.
    reads: BTreeMap<(String, String), u64>,
    /// Each table in a plan, also one that is not read.
    pub named: BTreeSet<(String, String)>,
    /// The statements that ran on the top level, by the process of the server.
    pub by_process: BTreeMap<u32, u64>,
    /// A record of the log that cannot be read.
    pub broken: bool,
}

/// A line of the log (`jsonlog`).
#[derive(Deserialize)]
struct Record {
    #[serde(default)]
    pid: u32,
    #[serde(default)]
    dbname: String,
    #[serde(default)]
    message: String,
    #[serde(default)]
    context: String,
}

impl Plans {
    /// Reads the lines of the log from the last step to `mark`, the message of the
    /// check that ends this one, and says how many bytes that is. None: `mark` is
    /// not there yet. `triggers` has the rows of [`TRIGGERS`].
    pub fn of(
        log: &[u8],
        mark: &str,
        database: &str,
        triggers: &BTreeSet<String>,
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
            if record.dbname != database {
                continue;
            }
            let Some((_, plan)) = record
                .message
                .split_once(" plan:\n")
                .filter(|(head, _)| head.starts_with("duration: "))
            else {
                continue;
            };
            let Ok(plan) = serde_json::from_str::<Value>(plan) else {
                out.broken = true;
                continue;
            };
            out.add(&plan, &record, triggers);
        }
        None
    }

    fn add(&mut self, plan: &Value, record: &Record, triggers: &BTreeSet<String>) {
        let top = &plan["Plan"];
        // EXPLAIN with no ANALYZE ran nothing.
        if top.get("Actual Loops").is_none() {
            return;
        }
        let nested = record.context.lines().any(|line| {
            ["SQL statement ", "PL/pgSQL ", "SQL function "]
                .iter()
                .any(|start| line.starts_with(start))
        });
        if !nested {
            *self.by_process.entry(record.pid).or_default() += 1;
        }
        let text = plan["Query Text"].as_str().unwrap_or_default();
        let of_server = nested && (is_key_check(text) || in_trigger(&record.context, triggers));
        self.walk(top, of_server, &mut Vec::new());
    }

    /// `of_server`: the server runs the statement by itself, for a change of a table.
    /// `targets`: the tables that a node above changes, each with its alias.
    fn walk<'a>(&mut self, node: &'a Value, of_server: bool, targets: &mut Vec<[&'a str; 3]>) {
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
        let above = targets.len();
        let changes = node["Node Type"] == "ModifyTable";
        // An INSERT scans its target for no row: a scan of that table is a read.
        if changes && node["Operation"] != "Insert" {
            targets.extend(table(node));
            targets.extend(list("Target Tables").filter_map(table));
        }
        if let Some(at) = table(node) {
            let name = (at[0].to_string(), at[1].to_string());
            let number = |key: &str| node[key].as_f64().unwrap_or_default();
            let loops = number("Actual Loops");
            if loops > 0.0 && !of_server && !changes && !targets.contains(&at) {
                *self.reads.entry(name.clone()).or_default() +=
                    (number("Actual Rows") * loops).round() as u64;
            }
            self.named.insert(name);
        }
        for child in list("Plans") {
            self.walk(child, of_server, targets);
        }
        targets.truncate(above);
    }
}

/// The statement of the server for a foreign key. The caller knows that it is
/// nested: a worker cannot send it as its own.
fn is_key_check(text: &str) -> bool {
    text.starts_with("SELECT 1 FROM ONLY ") && text.ends_with(" FOR KEY SHARE OF x")
}

/// A function of a trigger ran the statement, or called the function that did.
fn in_trigger(context: &str, triggers: &BTreeSet<String>) -> bool {
    context
        .lines()
        .filter_map(|line| line.strip_prefix("PL/pgSQL function "))
        .any(|call| {
            triggers
                .iter()
                .any(|name| call.starts_with(name.as_str()) || call.contains(&format!(".{name}")))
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
            .map(|t| format!("{} {} {}", t.access, t.table, t.rows))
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
        assert_eq!(x.shown(), "public.pg_toast.x");
        x.name = "orders".into();
        assert_eq!(x.shown(), "orders");
        x.schema = "shop".into();
        assert_eq!(x.shown(), "shop.orders");
    }

    fn line(pid: u32, context: &str, query: &str, plan: Value) -> String {
        let plan = json!({ "Query Text": query, "Plan": plan });
        json!({
            "pid": pid,
            "dbname": "shop",
            "message": format!("duration: 0.010 ms  plan:\n{plan}"),
            "context": context,
        })
        .to_string()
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
        let mark = json!({ "pid": 1, "dbname": "shop", "message": "iii-fx 1" }).to_string();
        let head = format!("{}\n{mark}\n", lines.join("\n"));
        let log = format!("{head}after the mark");
        let triggers = BTreeSet::from(["log_stock()".to_string()]);
        assert_eq!(
            Plans::of(log.as_bytes(), "iii-fx 2", "shop", &triggers),
            None
        );
        let (plans, read) =
            Plans::of(log.as_bytes(), "iii-fx 1", "shop", &triggers).expect("the mark");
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
        let join = json!({
            "Node Type": "Nested Loop", "Actual Rows": 4, "Actual Loops": 1,
            "Plans": [scan("orders", "o", 2, 1), scan("items", "i", 2, 2), scan("never", "n", 0, 0)],
        });
        let seen = plans(&[
            line(7, "", "SELECT ...", join),
            line(
                8,
                "",
                "SELECT 1",
                json!({ "Node Type": "Result", "Actual Loops": 1 }),
            ),
        ]);
        assert_eq!(reads(&seen), [("items", 4), ("orders", 2)]);
        assert_eq!(seen.by_process, BTreeMap::from([(7, 1), (8, 1)]));
        assert!(!seen.broken);
        // EXPLAIN with no ANALYZE ran nothing.
        let explained = json!({ "Node Type": "Seq Scan", "Schema": "public", "Relation Name": "orders", "Alias": "orders" });
        assert_eq!(
            plans(&[line(7, "", "SELECT ...", explained)]),
            Plans::default()
        );
        // Another database, and a line that cannot be read.
        let other =
            line(7, "", "SELECT", scan("orders", "orders", 1, 1)).replace("\"shop\"", "\"other\"");
        let seen = plans(&[other, "{\"pid\":".into()]);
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
            assert_eq!(
                reads(&plans(&[line(7, "", "...", plan.clone())])),
                expected,
                "{plan}"
            );
        }
        // The partitions of a target.
        let mut plan = modify("Delete", "days", vec![scan("days_low", "days_1", 2, 1)]);
        plan["Target Tables"] =
            json!([{ "Schema": "public", "Relation Name": "days_low", "Alias": "days_1" }]);
        assert_eq!(reads(&plans(&[line(7, "", "...", plan)])), []);
    }

    #[test]
    fn what_the_server_runs_by_itself_is_no_read() {
        let key = r#"SELECT 1 FROM ONLY "public"."orders" x WHERE "id" OPERATOR(pg_catalog.=) $1 FOR KEY SHARE OF x"#;
        let nested = |context: &str, query: &str| {
            plans(&[line(7, context, query, scan("orders", "x", 1, 1))])
        };
        let check = nested(&format!("SQL statement \"{key}\""), key);
        assert_eq!((reads(&check), check.by_process.len()), (vec![], 0));
        assert_eq!(check.named.len(), 1);
        // The worker sends the same text: it is on the top level.
        assert_eq!(reads(&nested("", key)), [("orders", 1)]);
        let by_function = |name: &str| {
            nested(
                &format!(
                    "SQL statement \"SELECT ...\"\nPL/pgSQL function {name} line 2 at SQL statement"
                ),
                "SELECT ...",
            )
        };
        assert_eq!(reads(&by_function("log_stock()")), []);
        assert_eq!(reads(&by_function("shop.log_stock()")), []);
        assert_eq!(
            reads(&by_function("count_orders(integer)")),
            [("orders", 1)]
        );
        assert_eq!(by_function("count_orders(integer)").by_process.len(), 0);
    }

    #[test]
    fn the_reads_of_a_step() {
        let view = Relation {
            kind: 'v',
            ..table(3, "view")
        };
        let before = snapshot(&[(1, table(1, "orders")), (2, table(2, "items")), (3, view)]);
        let mut after = before.clone();
        after.0.get_mut(&2).expect("items").scans = 1;
        after.0.get_mut(&2).expect("items").scanned = 3;
        let none = Plans::default();
        let read = |plans: &Plans, copied_out| {
            let mut tables = Tables::default();
            tables.read(&before, &after, plans, copied_out);
            shown(tables)
        };
        let seen = plans(&[
            line(7, "", "...", scan("orders", "orders", 1, 1)),
            line(7, "", "...", scan("pg_class", "c", 1, 1)),
        ]);
        assert_eq!(read(&seen, false), ["read orders 1"]);
        // COPY has no plan.
        assert_eq!(read(&seen, true), ["read items 3", "read orders 1"]);
        assert_eq!(read(&none, false), Vec::<String>::new());

        // A scan with no plan: the reads are not complete.
        assert!(scanned_unseen(&before, &after, &none, false, false));
        assert!(!scanned_unseen(&before, &after, &none, true, false));
        assert!(!scanned_unseen(&before, &before, &none, false, true));
        let read_items = plans(&[line(7, "", "...", scan("items", "items", 3, 1))]);
        assert!(!scanned_unseen(&before, &after, &read_items, false, true));
        // The target of a DELETE says why it was scanned, unless another statement failed.
        let deleted = plans(&[line(7, "", "...", modify("Delete", "items", vec![]))]);
        assert!(!scanned_unseen(&before, &after, &deleted, false, false));
        assert!(scanned_unseen(&before, &after, &deleted, false, true));
        // CREATE INDEX scans the table that it changes.
        let mut indexed = after.clone();
        indexed.0.get_mut(&2).expect("items").parts = "more".into();
        assert!(!scanned_unseen(&before, &indexed, &none, false, false));
    }
}
