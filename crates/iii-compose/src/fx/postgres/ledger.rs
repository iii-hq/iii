// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! Each statement that the server ran in a step, and what explains it.
//!
//! The server writes the ledger (`pg_stat_statements`): the statements of the worker, the ones in
//! its functions too, with how many times it planned and ended each one. The login of the
//! worker cannot turn it off.
//!
//! ```text
//! it has its plans in the log          the plans give the tables (`evidence`)
//! it has no plan                       a rule for its kind gives them (`sql`)
//! an INSERT that breaks a constraint   the error names the table
//! all others                           not explained: the step is not complete, and the author
//!                                      gets the kind of the statement
//! ```
//!
//! The rule is this way around so that a statement that nobody thought of is never silent.

use std::collections::{BTreeMap, BTreeSet};

use super::admin::Row;
use super::evidence::{Access, Plans, Rows, Snapshot, Table, Tables, scanned_unseen};
use super::sql::{Name, Rule, Statement};
use super::wire::Counts;
use crate::fx::databases::shown_table;

/// How many times the server planned and ended a statement.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Times {
    /// Ended on the top level, and in a function.
    top: u64,
    nested: u64,
    planned: u64,
    /// Planned in a function.
    planned_nested: u64,
}

/// The ledger of a database, as the check read it at the end of the last step.
#[derive(Debug, Default)]
pub struct Ledger {
    seen: BTreeMap<i64, Times>,
    statements: BTreeMap<i64, Statement>,
    /// How many times the server threw statements away, for want of room.
    thrown: u64,
}

/// What the ledger says of a step.
#[derive(Debug, Default)]
pub struct Page {
    times: BTreeMap<i64, Times>,
    thrown: bool,
}

impl Page {
    /// The statements that the check does not know yet.
    pub fn unknown(&self, ledger: &Ledger) -> Vec<i64> {
        let new = |id: &&i64| !ledger.statements.contains_key(id);
        self.times.keys().filter(new).copied().collect()
    }
}

/// The statements of a step. The columns are the ones that [`Ledger::turn`] reads. The last
/// row has no id: it says how many times the server threw statements away.
pub fn times_sql(database: &str) -> String {
    format!(
        "SELECT queryid, toplevel, pg_catalog.sum(calls), pg_catalog.sum(plans) \
         FROM public.pg_stat_statements(false) WHERE dbid = {database} GROUP BY queryid, toplevel \
         UNION ALL SELECT NULL, NULL, dealloc, NULL FROM public.pg_stat_statements_info()"
    )
}

/// The texts of `ids`, for [`Ledger::learn`]. The server put parameters in the place of values.
pub fn texts_sql(database: &str, ids: &[i64], most: usize) -> String {
    let ids: Vec<String> = ids.iter().map(i64::to_string).collect();
    format!(
        "SELECT DISTINCT ON (queryid) queryid, \
         CASE WHEN pg_catalog.octet_length(query) <= {most} THEN query END \
         FROM public.pg_stat_statements(true) WHERE dbid = {database} AND queryid IN ({}) \
         ORDER BY queryid",
        ids.join(", ")
    )
}

impl Ledger {
    /// Reads the rows of [`times_sql`]: what the server did since the last time.
    pub fn turn(&mut self, rows: &[Row]) -> Option<Page> {
        let mut now: BTreeMap<i64, Times> = BTreeMap::new();
        let mut thrown = self.thrown;
        for row in rows {
            let number = |at: usize| row.get(at)?.as_ref()?.parse::<u64>().ok();
            let Some(id) = row.first()? else {
                thrown = number(2)?;
                continue;
            };
            let times = now.entry(id.parse().ok()?).or_default();
            let (calls, plans) = (number(2)?, number(3)?);
            times.planned += plans;
            if row.get(1)?.as_deref() == Some("t") {
                times.top += calls;
            } else {
                times.nested += calls;
                times.planned_nested += plans;
            }
        }
        let since = |id: &i64, now: &Times| {
            let old = self.seen.get(id).copied().unwrap_or_default();
            Times {
                top: now.top.saturating_sub(old.top),
                nested: now.nested.saturating_sub(old.nested),
                planned: now.planned.saturating_sub(old.planned),
                planned_nested: now.planned_nested.saturating_sub(old.planned_nested),
            }
        };
        let page = Page {
            times: now
                .iter()
                .map(|(id, times)| (*id, since(id, times)))
                .filter(|(_, times)| *times != Times::default())
                .collect(),
            thrown: std::mem::replace(&mut self.thrown, thrown) != thrown,
        };
        self.seen = now;
        Some(page)
    }

    /// Reads the rows of [`texts_sql`].
    pub fn learn(&mut self, rows: &[Row]) {
        for row in rows {
            if let [Some(id), text] = row.as_slice()
                && let Ok(id) = id.parse()
            {
                self.statements.insert(id, Statement::of(text.as_deref()));
            }
        }
    }

    /// If the `MERGE` with this id can write, and if it can delete.
    fn merges(&self, id: i64) -> [bool; 2] {
        self.statements.get(&id).map_or([true; 2], |s| s.merges)
    }
}

/// What the check has of a step, for [`explain`].
pub struct Step<'a> {
    pub before: &'a Snapshot,
    pub after: &'a Snapshot,
    pub plans: &'a Plans,
    /// What the proxy saw of all sessions.
    pub counts: &'a Counts,
    /// A row of the catalog changed, also in a transaction that was rolled back.
    pub catalog: bool,
    /// The functions of the server that can do more than give a value.
    pub watched: &'a BTreeSet<String>,
    /// What the database has that the check cannot follow (see `server::BLIND`).
    pub blind: &'a BTreeSet<String>,
}

/// Adds to `tables` what the statements of a step did, and gives the ones that nothing explains.
pub fn explain(
    ledger: &Ledger,
    page: &Page,
    step: &Step<'_>,
    tables: &mut Tables,
) -> BTreeSet<String> {
    let unreadable = Statement::of(None);
    let mut out = Explained {
        step,
        tables,
        made: BTreeSet::new(),
        temporary: BTreeSet::new(),
        not: BTreeSet::new(),
    };
    let missing = out
        .tables
        .planned(step.before, step.after, step.plans, |id| ledger.merges(id));

    let mut ruled = Vec::new();
    let (mut without_id, mut broken_off, mut changes_catalog) = (0, 0, false);
    for (id, times) in &page.times {
        let statement = ledger.statements.get(id).unwrap_or(&unreadable);
        for name in &statement.functions {
            if step.watched.contains(name) {
                out.not.insert(format!("the function {name}"));
            }
        }
        let ended = times.top + times.nested;
        let plans = step.plans.by_id.get(id).copied().unwrap_or_default();
        let missing = times.planned.max(ended).saturating_sub(plans);
        if missing == 0 {
            continue;
        }
        if times.planned == 0 && plans == 0 {
            without_id += match statement.rule {
                Rule::Cursor | Rule::Create { query: true, .. } => ended,
                _ => 0,
            };
            changes_catalog |= matches!(
                statement.rule,
                Rule::Create { .. } | Rule::Drop(_) | Rule::Truncate { .. } | Rule::Write(_)
            );
            ruled.push(statement);
        } else if statement.expression && ended <= plans {
            // PL/pgSQL gives the value of an expression by itself. Its id can be the one of a
            // `SELECT`: only the ones that ended must have a plan.
        } else if statement.change && times.planned_nested == 0 && times.nested == 0 {
            broken_off += missing;
        } else {
            out.not.insert(format!("{} with no end", statement.kind));
        }
    }
    // The tables that a step makes first: another statement of it can name them.
    ruled.sort_by_key(|statement| !matches!(statement.rule, Rule::Create { .. }));
    for statement in ruled {
        out.rule(statement);
    }
    let missing = out.dropped(missing);
    if without_id > step.plans.without_id {
        out.not.insert("the query of a cursor with no end".into());
    }
    out.refused(broken_off, changes_catalog);

    let recorded: u64 = page.times.values().map(|times| times.top).sum();
    for (is, text) in [
        (
            step.counts.function_calls,
            "a function call of the protocol",
        ),
        (step.plans.broken, "a plan that the check cannot read"),
        (
            step.plans.reads_statistics(),
            "a read of the statistics of a table",
        ),
    ] {
        if is {
            out.not.insert(text.into());
        }
    }
    let functions = step.plans.functions.iter();
    out.not
        .extend(functions.map(|name| format!("the function {name}")));
    // Each statement can run one of these: by its name, a trigger, an operator, a default.
    if step.counts.statements > 0 || !page.times.is_empty() {
        out.not.extend(step.blind.iter().cloned());
    }
    // For what has no name above.
    let scanned = scanned_unseen(step.before, step.after, step.plans, out.tables);
    for (is, text) in [
        (
            step.counts.recorded > recorded || page.thrown,
            "a statement that the server did not record",
        ),
        (step.catalog && !changes_catalog, "a change of the catalog"),
        (scanned, "a read with no plan"),
        (missing, "a statement on a table that is gone"),
    ] {
        if is && out.not.is_empty() {
            out.not.insert(text.into());
        }
    }
    out.not
}

struct Explained<'a> {
    step: &'a Step<'a>,
    tables: &'a mut Tables,
    /// The tables that a statement of the step made.
    made: BTreeSet<Name>,
    /// The names of its temporary ones.
    temporary: BTreeSet<String>,
    not: BTreeSet<String>,
}

impl Explained<'_> {
    /// The name in the list of a table in a text. `Some(None)`: a temporary table. None: the
    /// check cannot tell which one it is.
    fn table(&self, name: &Name) -> Option<Option<String>> {
        let mut found = self.step.before.candidates(name);
        found.extend(self.step.after.candidates(name));
        let own = name
            .schema
            .as_ref()
            .is_none_or(|schema| schema == "pg_temp");
        let temporary = own && self.temporary.contains(&name.name);
        match found.len() {
            0 if self.made.contains(name) => {
                let schema = name.schema.as_deref().unwrap_or("public");
                Some(Some(shown_table(schema, &name.name)))
            }
            0 if temporary => Some(None),
            1 if !temporary => Some(found.pop_first()),
            _ => None,
        }
    }

    /// Adds the tables of the plans that the step made and dropped. True: one has another reason
    /// to be in no snapshot.
    fn dropped(&mut self, missing: Vec<(Access, Table, Rows)>) -> bool {
        let mut others = false;
        for (access, (schema, name), rows) in missing {
            let made = self.made.iter().any(|made| {
                made.name == name && made.schema.as_ref().is_none_or(|made| *made == schema)
            });
            if made {
                self.tables
                    .planned_one(access, shown_table(&schema, &name), rows);
            } else {
                others = true;
            }
        }
        others
    }

    /// Adds the tables that the rule of a statement gives.
    fn rule(&mut self, statement: &Statement) {
        let (access, names): (_, &[Name]) = match &statement.rule {
            Rule::Nothing | Rule::Cursor => return,
            Rule::Call if self.step.plans.nested => return,
            Rule::Call | Rule::None => {
                self.not.insert(statement.kind.clone());
                return;
            }
            Rule::Create {
                table,
                temporary: true,
                ..
            } => {
                self.temporary.insert(table.name.clone());
                return;
            }
            Rule::Create { table, .. } => {
                let new = self.step.after.candidates(table);
                if !new.is_subset(&self.step.before.candidates(table)) {
                    return; // the snapshots have it
                }
                self.made.insert(table.clone());
                (Access::Write, std::slice::from_ref(table))
            }
            Rule::Read(name) => (Access::Read, std::slice::from_ref(name)),
            Rule::Write(name) => (Access::Write, std::slice::from_ref(name)),
            Rule::Truncate { tables, .. } => (Access::Delete, tables),
            Rule::Drop(tables) => (Access::Delete, tables),
        };
        for name in names {
            let table = match self.table(name) {
                Some(Some(table)) => table,
                Some(None) => continue,
                None => {
                    self.not.insert(statement.kind.clone());
                    continue;
                }
            };
            let rows = match access {
                Access::Read => Tables::scanned(self.step.before, self.step.after, &table),
                _ => 0,
            };
            self.tables.add(access, table, rows);
        }
        if let Rule::Truncate { cascade: true, .. } = statement.rule {
            // The tables that it took with it have a new file, unless it was rolled back.
            if !self.tables.truncated(self.step.before, self.step.after) {
                self.not.insert(format!("{} CASCADE", statement.kind));
            }
        }
    }

    /// The statements that ended with an error: `broken_off` of them are an `INSERT`, `UPDATE` or
    /// `DELETE` that has a plan of the server and none in the log.
    fn refused(&mut self, broken_off: u64, changes_catalog: bool) {
        let (constraint, others): (Vec<_>, Vec<_>) = self
            .step
            .counts
            .refused
            .iter()
            .partition(|refused| refused.code.starts_with("23"));
        let known = constraint.len() as u64 == broken_off
            && constraint.iter().all(|refused| refused.table.is_some());
        if known {
            for refused in constraint {
                let Some((schema, name)) = &refused.table else {
                    continue;
                };
                let name = Name {
                    schema: Some(schema.clone()),
                    name: name.clone(),
                };
                // The counters have the rows of one that a foreign key refused: its check comes
                // after them, and the table of the error can be the other one of the key.
                if refused.code != "23503"
                    && let Some(Some(table)) = self.table(&name)
                {
                    self.tables.tried(Access::Write, table);
                }
            }
        }
        // A name that is not there: the server ran nothing of it, unless the catalog changed.
        let ran_nothing = |code: &str| {
            code == "25P02"
                || (code.starts_with("42")
                    && code != "42501"
                    && !self.step.catalog
                    && !changes_catalog)
        };
        if !known || !others.iter().all(|refused| ran_nothing(&refused.code)) {
            self.not.insert("a statement that failed".into());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fx::postgres::wire::Refused;

    /// The rows of `RELATIONS`: the tables `public.<name>`, with a file.
    fn snapshot(tables: &[(&str, u32)]) -> Snapshot {
        let rows: Vec<Row> = tables
            .iter()
            .enumerate()
            .map(|(at, (name, file))| {
                let (schema, name) = name.split_once('.').unwrap_or(("public", name));
                let oid = (at + 1).to_string();
                let file = file.to_string();
                [
                    &oid, schema, name, "r", &file, "", "c", "p", "0", "0", "0", "0", "0",
                ]
                .iter()
                .map(|text| Some(text.to_string()).filter(|text| !text.is_empty()))
                .collect()
            })
            .collect();
        Snapshot::of(&rows).expect("rows")
    }

    /// A statement of a step: its text, if it is on the top level, how many times it ended and
    /// was planned, and its plans in the log.
    type Ran<'a> = (&'a str, bool, u64, u64, u64);

    struct Case<'a> {
        ran: Vec<Ran<'a>>,
        after: Snapshot,
        /// The tables of `public` that the plans read.
        reads: &'a [&'a str],
        /// Plans with no id.
        without_id: u64,
        refused: Vec<(&'a str, Option<&'a str>)>,
        catalog: bool,
    }

    fn before() -> Snapshot {
        snapshot(&[("orders", 1), ("sales", 1), ("a.twice", 1), ("b.twice", 1)])
    }

    fn ran<'a>(ran: &[Ran<'a>]) -> Case<'a> {
        Case {
            ran: ran.to_vec(),
            after: before(),
            reads: &[],
            without_id: 0,
            refused: Vec::new(),
            catalog: false,
        }
    }

    impl Case<'_> {
        /// The tables, and what nothing explains.
        fn check(&self) -> (Vec<String>, Vec<String>) {
            let mut ledger = Ledger::default();
            let (mut times, mut texts, mut plans) = (Vec::new(), Vec::new(), Plans::default());
            let mut recorded = 0;
            for (at, (text, top, ended, planned, logged)) in self.ran.iter().enumerate() {
                let id = Some((at as i64 - 1).to_string());
                let number = |n: &u64| Some(n.to_string());
                let level = Some(if *top { "t" } else { "f" }.to_string());
                times.push(vec![id.clone(), level, number(ended), number(planned)]);
                texts.push(vec![id, Some(text.to_string())]);
                plans.by_id.insert(at as i64 - 1, *logged);
                plans.nested |= !top;
                recorded += if *top { *ended } else { 0 };
            }
            plans.without_id = self.without_id;
            let reads = self.reads.iter();
            let reads = reads.map(|name| (("public".to_string(), name.to_string()), 1));
            plans.reads = reads.collect();
            times.push(vec![None, None, Some("0".into()), None]);
            let page = ledger.turn(&times).expect("rows");
            assert_eq!(page.unknown(&ledger).len(), self.ran.len());
            ledger.learn(&texts);
            assert!(page.unknown(&ledger).is_empty());
            let refused = self.refused.iter().map(|(code, table)| Refused {
                code: code.to_string(),
                table: table.map(|table| ("public".into(), table.into())),
            });
            let counts = Counts {
                recorded,
                refused: refused.collect(),
                ..Counts::default()
            };
            let step = Step {
                before: &before(),
                after: &self.after,
                plans: &plans,
                counts: &counts,
                catalog: self.catalog,
                watched: &BTreeSet::from(["setval".to_string()]),
                blind: &BTreeSet::new(),
            };
            let mut tables = Tables::changed(&before(), &self.after);
            let not = explain(&ledger, &page, &step, &mut tables);
            let list = tables.into_list().into_iter();
            (
                list.map(|table| format!("{} {}", table.access, table.table))
                    .collect(),
                not.into_iter().collect(),
            )
        }
    }

    const NONE: [&str; 0] = [];

    #[test]
    fn a_statement_with_its_plans_or_a_rule_is_explained() {
        for (one, tables) in [
            (("SELECT * FROM orders", true, 3, 3, 3), &[][..]),
            // The server used the plan again.
            (("SELECT * FROM orders", false, 9, 1, 9), &[]),
            (("BEGIN", true, 1, 0, 0), &[]),
            (("x := $1 + 1", false, 0, 1, 0), &[]),
            (("SELECT $1", false, 1, 3, 1), &[]),
            (("TRUNCATE orders", true, 1, 0, 0), &["delete orders"]),
            (("TRUNCATE a.twice", false, 1, 0, 0), &["delete a.twice"]),
            (
                ("DROP TABLE orders, sales", true, 1, 0, 0),
                &["delete orders", "delete sales"],
            ),
            (("COPY orders TO STDOUT", true, 1, 0, 0), &["read orders"]),
            (("COPY orders FROM STDIN", true, 1, 0, 0), &["write orders"]),
            (
                ("CREATE INDEX ON orders (id)", true, 1, 0, 0),
                &["write orders"],
            ),
            (
                ("CREATE TABLE IF NOT EXISTS orders (id int)", true, 1, 0, 0),
                &["write orders"],
            ),
        ] {
            let (seen, not) = ran(&[one]).check();
            assert_eq!(
                (seen, not.as_slice()),
                (tables.iter().map(|t| t.to_string()).collect(), &[][..]),
                "{one:?}"
            );
        }
    }

    #[test]
    fn a_statement_that_nothing_explains_gives_its_kind() {
        for (one, not) in [
            (
                ("SELECT * FROM orders", true, 0, 1, 0),
                "SELECT with no end",
            ),
            (
                ("SELECT * FROM orders", true, 3, 3, 2),
                "SELECT with no end",
            ),
            // Its plan is not in the log.
            (("SELECT * FROM orders", true, 1, 0, 0), "SELECT"),
            (
                ("UPDATE orders SET a = $1", false, 0, 1, 0),
                "UPDATE with no end",
            ),
            (
                ("INSERT INTO orders SELECT * FROM sales", true, 0, 1, 0),
                "INSERT with no end",
            ),
            (("DROP INDEX i", true, 1, 0, 0), "DROP INDEX"),
            (
                ("CREATE OR REPLACE FUNCTION f() ...", true, 1, 0, 0),
                "CREATE FUNCTION",
            ),
            (("DO $$ $$", true, 1, 0, 0), "DO"),
            (("CALL p()", true, 1, 0, 0), "CALL"),
            // Which one: the text does not say it.
            (("TRUNCATE twice", true, 1, 0, 0), "TRUNCATE"),
            (("COPY gone TO STDOUT", true, 1, 0, 0), "COPY"),
            (
                ("TRUNCATE orders CASCADE", true, 1, 0, 0),
                "TRUNCATE CASCADE",
            ),
            (
                ("SELECT setval($1, $2)", true, 1, 1, 1),
                "the function setval",
            ),
            (
                ("DECLARE c CURSOR FOR SELECT $1", true, 1, 0, 0),
                "the query of a cursor with no end",
            ),
        ] {
            assert_eq!(ran(&[one]).check().1, [not], "{one:?}");
        }
        let call = ("CALL p()", true, 1, 0, 0);
        let nested = ("DELETE FROM orders", false, 1, 1, 1);
        assert_eq!(ran(&[call, nested]).check().1, NONE);
    }

    #[test]
    fn a_change_of_the_catalog_needs_a_statement() {
        let quiet = ("SELECT 1", true, 1, 1, 1);
        let catalog = |one| Case {
            catalog: true,
            ..ran(&[one])
        };
        assert_eq!(catalog(quiet).check().1, ["a change of the catalog"]);
        assert_eq!(catalog(("TRUNCATE orders", true, 1, 0, 0)).check().1, NONE);
    }

    #[test]
    fn a_table_that_the_step_makes() {
        let new = snapshot(&[
            ("orders", 1),
            ("sales", 1),
            ("a.twice", 1),
            ("b.twice", 1),
            ("extra", 1),
        ]);
        let create = ("CREATE TABLE extra AS SELECT * FROM sales", true, 1, 0, 0);
        let made = Case {
            after: new,
            without_id: 1,
            catalog: true,
            ..ran(&[create])
        };
        assert_eq!(made.check(), (vec!["write extra".into()], vec![]));
        // It is gone at the end of the step.
        let drop = ("DROP TABLE extra", true, 1, 0, 0);
        let gone = Case {
            without_id: 1,
            catalog: true,
            ..ran(&[drop, create])
        };
        let both = vec!["write extra".into(), "delete extra".into()];
        assert_eq!(gone.check(), (both.clone(), vec![]));
        // With a read of it.
        let read = Case {
            reads: &["extra"],
            ..gone
        };
        let all = [vec!["read extra".to_string()], both].concat();
        assert_eq!(read.check(), (all, vec![]));
        // The plan has a name that no statement made: the table had it for a moment.
        let read = |one| Case {
            reads: &["moment"],
            ..ran(&[one])
        };
        let nobody = "a statement on a table that is gone".to_string();
        let quiet = ("SELECT 1", true, 1, 1, 1);
        assert_eq!(read(quiet).check(), (vec![], vec![nobody]));
        let rename = ("ALTER TABLE sales RENAME TO moment", true, 1, 0, 0);
        assert_eq!(read(rename).check(), (vec![], vec!["ALTER TABLE".into()]));
        // A temporary one is not in the list, and its name can hide another table.
        let temporary = ("CREATE TEMP TABLE extra (id int)", true, 1, 0, 0);
        assert_eq!(ran(&[drop, temporary]).check(), (vec![], vec![]));
        let hides = ("CREATE TEMP TABLE orders (id int)", true, 1, 0, 0);
        let truncate = ("TRUNCATE orders", true, 1, 0, 0);
        assert_eq!(
            ran(&[truncate, hides]).check(),
            (vec![], vec!["TRUNCATE".into()])
        );
    }

    /// The table has a new file, and a DDL of the step hides it from the snapshots.
    #[test]
    fn a_truncate_with_cascade_takes_other_tables() {
        let truncate = ("TRUNCATE orders CASCADE", true, 1, 0, 0);
        let case = Case {
            after: snapshot(&[("orders", 2), ("sales", 2), ("a.twice", 1), ("b.twice", 1)]),
            catalog: true,
            ..ran(&[truncate])
        };
        let both = vec!["delete orders".into(), "delete sales".into()];
        assert_eq!(case.check(), (both, vec![]));
    }

    #[test]
    fn an_insert_that_a_constraint_refuses_names_its_table() {
        let insert = ("INSERT INTO orders VALUES ($1)", true, 0, 1, 0);
        let refused = |one, refused: &[(&'static str, Option<&'static str>)]| {
            let case = Case {
                refused: refused.to_vec(),
                ..ran(&[one])
            };
            case.check()
        };
        let known = (vec!["write orders".to_string()], vec![]);
        assert_eq!(refused(insert, &[("23505", Some("orders"))]), known);
        // The counters have the row: the check of the key came after it.
        assert_eq!(
            refused(insert, &[("23503", Some("sales"))]),
            (vec![], vec![])
        );
        let failed = "a statement that failed".to_string();
        for errors in [
            &[][..],
            &[("23505", None)],
            // What a trigger raises: the server gives the table of a key.
            &[("23503", None)],
            &[("P0001", None)],
            &[("40001", None)],
            &[("23505", Some("orders")), ("23505", Some("orders"))],
        ] {
            let (_, not) = refused(insert, errors);
            assert!(not.contains(&failed), "{errors:?}: {not:?}");
        }
        // A name that is not there: nothing ran.
        let quiet = ("SELECT 1", true, 1, 1, 1);
        for (code, not) in [
            ("42P01", vec![]),
            ("25P02", vec![]),
            ("42501", vec![failed.clone()]),
            ("22012", vec![failed.clone()]),
        ] {
            assert_eq!(refused(quiet, &[(code, None)]).1, not, "{code}");
        }
        let changed = Case {
            refused: vec![("42P01", None)],
            catalog: true,
            ..ran(&[quiet])
        };
        assert!(changed.check().1.contains(&failed));
    }

    #[test]
    fn a_step_has_what_the_ledger_did_not_have_before() {
        let row = |id: &str, top: &str, calls: u64, plans: u64| -> Row {
            let cells = [id.into(), top.into(), calls.to_string(), plans.to_string()];
            cells.into_iter().map(Some).collect()
        };
        let thrown = |times: u64| -> Row { vec![None, None, Some(times.to_string()), None] };
        let mut ledger = Ledger::default();
        ledger
            .turn(&[row("-5", "t", 2, 2), row("6", "f", 1, 1), thrown(0)])
            .expect("rows");
        let page = ledger
            .turn(&[
                row("-5", "t", 2, 3),
                row("-5", "f", 4, 1),
                row("6", "f", 1, 1),
                thrown(0),
            ])
            .expect("rows");
        let expected = Times {
            top: 0,
            nested: 4,
            planned: 2,
            planned_nested: 1,
        };
        assert_eq!(
            (page.times, page.thrown),
            (BTreeMap::from([(-5, expected)]), false)
        );
        assert!(ledger.turn(&[thrown(1)]).expect("rows").thrown);
        assert!(ledger.turn(&[row("x", "t", 1, 1)]).is_none());

        // The proxy saw more statements than the server recorded.
        let counts = Counts {
            recorded: 1,
            ..Counts::default()
        };
        let step = Step {
            before: &before(),
            after: &before(),
            plans: &Plans::default(),
            counts: &counts,
            catalog: false,
            watched: &BTreeSet::new(),
            blind: &BTreeSet::new(),
        };
        let not = |step: &Step<'_>| -> Vec<String> {
            let not = explain(&ledger, &Page::default(), step, &mut Tables::default());
            not.into_iter().collect()
        };
        assert_eq!(not(&step), ["a statement that the server did not record"]);

        // A function that the check cannot follow: each step with a statement can have run it.
        let blind =
            BTreeSet::from(["the function f can catch an error with EXCEPTION".to_string()]);
        let counts = |statements| Counts {
            statements,
            ..Counts::default()
        };
        for (statements, expected) in [
            (1, vec!["the function f can catch an error with EXCEPTION"]),
            (0, vec![]),
        ] {
            let step = Step {
                counts: &counts(statements),
                blind: &blind,
                ..step
            };
            assert_eq!(not(&step), expected);
        }
    }
}
