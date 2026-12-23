// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The grade of a function from what a test Postgres saw: recorded runs of the check that carry
//! `databases`, over the real scan of a source. The first tests are the functions of `orders-pg`
//! (`tests/fx/postgres-e2e`); `attacks.test.mjs` runs that code on a real Postgres.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use iii_compose::fx::json::{Json, Obj, dumps};
use iii_compose::fx::list::Checked;
use iii_compose::fx::places::Given;
use iii_compose::fx::report::report;
use iii_compose::fx::run::{
    Case, DbSeen, DbTable, Flow, Observed, Plan, Read, Recorded, Replay, Started, Step, check,
};
use iii_fx_coverage::{FileTotal, Snapshot, Tool};
use iii_fx_policy::graph::{Namespace, NamespaceGraph, project_registration};
use iii_fx_policy::{EarnedGrade, FunctionId, ScopeLimit};
use iii_fx_scan::{Scan, scan};
use indexmap::IndexMap;

const PG: (&str, u16) = ("pg", 5432);

/// What the database at `at` saw: `read orders`, or `delete orders none` when it found no row.
fn saw(at: (&str, u16), tables: &[&str]) -> DbSeen {
    let tables = tables.iter().map(|text| {
        let mut words = text.split(' ');
        let mut word = || words.next().map(str::to_string);
        let (access, table) = (word().expect("an access"), word().expect("a table"));
        let no_row = word().is_some();
        DbTable {
            access,
            table,
            rows: if no_row { 0 } else { 1 },
            no_row,
        }
    });
    DbSeen {
        engine: "postgres".into(),
        host: at.0.into(),
        port: at.1,
        database: "shop".into(),
        tables: tables.collect(),
        statements: 1,
        complete: true,
        unexplained: Vec::new(),
    }
}

/// A step that connected to each database that saw something.
fn step(databases: Vec<DbSeen>) -> Step {
    let found = databases
        .iter()
        .map(|db| flow((&db.host, db.port), "forwarded"));
    Step {
        ok: true,
        found: found.collect(),
        databases,
        ..Step::default()
    }
}

/// A step of a worker that connected at its start: it shows no connection.
fn on_the_open_pool(database: DbSeen) -> Step {
    Step {
        found: vec![],
        ..step(vec![database])
    }
}

fn flow(at: (&str, u16), action: &str) -> Flow {
    Flow {
        protocol: "tcp".into(),
        host: at.0.into(),
        port: at.1,
        action: action.into(),
        count: 1,
    }
}

/// A source, what the start did, and the steps of each function.
struct Run {
    scan: Scan,
    given: Given,
    test: Given,
    start: Step,
    runs: Vec<(&'static str, Vec<Step>)>,
    /// What the databases saw after the last case.
    left: Vec<DbSeen>,
    /// Each case has a mock, and two steps: without the mock, then with it.
    mocks: bool,
}

/// A run of this body of `src/worker.ts`, after types for `orders` and `users` on `pg:5432`
/// and `stock` on `db2:5432`.
fn worker(body: &str, runs: Vec<(&'static str, Vec<Step>)>) -> Run {
    let folder = tempfile::tempdir().expect("a folder");
    let head = "import { registerWorker } from 'iii-sdk'\n\
        import type { Config, Connect, Delete, Fx, Host, Read, Table, Write } from 'iii-sdk/fx'\n\
        type Pg = Host<'pg', 5432>\n\
        type Db2 = Host<'db2', 5432>\n\
        type Orders = Table<Pg, 'orders'>\n\
        type Users = Table<Pg, 'users'>\n\
        type Stock = Table<Db2, 'stock'>\n\
        const iii = registerWorker()\n";
    std::fs::write(folder.path().join("worker.ts"), format!("{head}{body}")).expect("write");
    Run {
        scan: scan(folder.path(), None).expect("the scan"),
        given: Given::default(),
        test: Given::default(),
        start: step(vec![]),
        runs,
        left: Vec::new(),
        mocks: false,
    }
}

/// What the engine says of a function: `w::private` is private.
fn detail(id: &str) -> Json {
    let private = Json::Bool(id == "w::private");
    Json::Object([("private".to_string(), private)].into_iter().collect())
}

/// `w::f` with these lines, and its steps.
fn function(lines: &str, steps: Vec<Step>) -> Run {
    worker(
        &format!("iii.registerFunction('w::f', async ({{ id }}) => {{\n{lines}\n}})\n"),
        vec![("w::f", steps)],
    )
}

const READ: &str = "  await db.query(q) satisfies Fx<Read<Orders>>";
const WRITE: &str = "  await db.query(q) satisfies Fx<Write<Orders>>";
const DELETE: &str = "  await db.query(q) satisfies Fx<Delete<Orders>>";

impl Run {
    /// The coverage of a step that ran each line.
    fn lines(&self) -> Snapshot {
        let spans = self.scan.functions.values().flatten();
        let mut last: BTreeMap<String, Vec<u32>> = BTreeMap::new();
        for (file, first, end) in spans {
            let lines = last.entry(file.clone()).or_default();
            lines.extend(*first as u32..=*end as u32);
        }
        for found in &self.scan.types {
            let lines = last.entry(found.file.clone()).or_default();
            lines.extend(found.lines.0 as u32..=found.lines.1 as u32);
        }
        for lines in last.values_mut() {
            lines.sort_unstable();
            lines.dedup();
        }
        let total = last.iter().map(|(file, lines)| {
            let lines = lines.len() as u32;
            let total = FileTotal {
                lines,
                ran: lines,
                ..FileTotal::default()
            };
            (file.clone(), total)
        });
        Snapshot {
            total: total.collect(),
            last,
        }
    }

    /// The check of the run. Each step with no coverage ran each line.
    fn check(self) -> Checked {
        let snapshot = self.lines();
        let ran = |step: Step| Step {
            snapshot: step.snapshot.or_else(|| Some(snapshot.clone())),
            ..step
        };
        let mut cases = Vec::new();
        let mut runs = Vec::new();
        for (function, steps) in self.runs {
            for (at, step) in steps.into_iter().enumerate() {
                let (at, with_mocks) = match self.mocks {
                    true => (at / 2, at % 2 == 1),
                    false => (at, false),
                };
                let name = format!("case {at}");
                if !with_mocks {
                    let mock = Json::Object(Obj::from_iter([("type".into(), "http".into())]));
                    cases.push(Case {
                        function: function.into(),
                        name: name.clone(),
                        mocks: mock
                            .as_obj()
                            .filter(|_| self.mocks)
                            .cloned()
                            .into_iter()
                            .collect(),
                        ..Case::default()
                    });
                }
                runs.push(Recorded {
                    function: function.into(),
                    case: name,
                    with_mocks,
                    step: ran(step),
                });
            }
        }
        let ids = self.scan.functions.keys();
        let observed = Observed {
            worker: "w".into(),
            tool: Some(Tool::V8),
            has_source: true,
            start: Started {
                mine: ids.clone().cloned().collect(),
                step: ran(self.start),
            },
            catalog: ids.map(|id| (id.clone(), detail(id))).collect(),
            cases,
            runs,
            databases_left: self.left,
            ..Observed::default()
        };
        let read = Read {
            name: "w".into(),
            scan: self.scan,
            compose: self.given,
            test: self.test,
            no_code: Default::default(),
        };
        let cases = observed.cases.clone();
        let plan = Plan::new("w", observed.tool, cases, &[read], &IndexMap::new());
        let mut driver = Replay::new(observed);
        let checked = futures::executor::block_on(check(&plan, &mut driver)).expect("the replay");
        assert_eq!(driver.left(), 0);
        checked
    }
}

/// The grade of a function in `interface.json`, and its reasons in the list. The report has each one.
fn grade(checked: &Checked, function_id: &str) -> (String, Vec<String>) {
    let functions = checked.interface.get("functions").and_then(Json::as_array);
    let entry = functions
        .expect("functions")
        .iter()
        .filter_map(Json::as_obj)
        .find(|entry| entry.get("id").and_then(Json::as_str) == Some(function_id))
        .unwrap_or_else(|| panic!("no {function_id}"));
    let grade = entry.get("grade").and_then(Json::as_str).expect("a grade");
    let texts = |value: Option<&Json>| -> Vec<String> {
        let list = value.and_then(Json::as_array).unwrap_or_default();
        list.iter()
            .map(|text| text.as_str().expect("a text").to_string())
            .collect()
    };
    let reasons = texts(listed(checked, function_id).get("not_seen"));
    let lines = report(&checked.list, &checked.errors, &checked.warnings).join("\n");
    if grade == "declared" {
        for reason in &reasons {
            assert!(lines.contains(reason), "{reason}\n{lines}");
        }
    }
    (grade.to_string(), reasons)
}

fn listed<'a>(checked: &'a Checked, function_id: &str) -> &'a Obj {
    let functions = checked.list.get("functions").and_then(Json::as_obj);
    let entry = functions.and_then(|functions| functions.get(function_id)?.as_obj());
    entry.unwrap_or_else(|| panic!("no {function_id} in the list"))
}

/// `Delete<Orders> seen`: each own item of the function with its evidence.
fn items(checked: &Checked, function_id: &str) -> Vec<String> {
    let text = |item: &Obj, key: &str| {
        let value = item.get(key).and_then(Json::as_str);
        value.unwrap_or("no type").to_string()
    };
    let effects = listed(checked, function_id).get("effects");
    let effects = effects.and_then(Json::as_array).expect("effects");
    let items = effects.iter().filter_map(Json::as_obj);
    items
        .map(|item| format!("{} {}", text(item, "type"), text(item, "evidence")))
        .collect()
}

fn confirmed() -> (String, Vec<String>) {
    ("confirmed".into(), vec![])
}

fn declared(reason: &str) -> (String, Vec<String>) {
    ("declared".into(), vec![reason.into()])
}

const NO_READ: &str =
    "no case showed the read of its table orders on pg:5432: add a case that reads it";
const NO_WRITE: &str =
    "no case showed the write of its table orders on pg:5432: add a case that writes a row";
const NO_DELETE: &str =
    "no case showed the delete of its table orders on pg:5432: add a case that deletes a row";
const EMPTY_DELETE: &str = "the delete of its table orders on pg:5432 ran and found no row: `setup`, \
    or a case before this one, must make a row that it deletes";
const EMPTY_WRITE: &str = "the write of its table orders on pg:5432 ran and found no row: `setup`, \
    or a case before this one, must make a row that it changes";
const CANNOT_SEE: &str = "its table stock is on db2:5432: the check cannot see if the function \
    reads or writes there. For Postgres, add a `postgres` entry to `fixtures` in cases.json";
const NOT_TOLD: &str = "the check cannot say what each statement did on the test database pg:5432 \
    (DROP INDEX, TRUNCATE CASCADE): a table with no type can be missing";

fn no_type(function: &str, what: &str) -> String {
    format!("{function}: {what}: seen, no type on a line that ran")
}

// The functions of `orders-pg`: one for each answer.

/// The function of each case, what the database sees of it, and its grade.
const ORDERS_PG: [(&str, &[&str], &str); 7] = [
    ("orders-pg::get-that-deletes", &["delete orders"], "unknown"),
    ("orders-pg::get-injectable", &["read orders"], "confirmed"),
    ("orders-pg::put", &["write orders"], "confirmed"),
    ("orders-pg::delete", &["delete orders"], "confirmed"),
    (
        "orders-pg::delete-nothing",
        &["delete orders none", "read orders"],
        "declared",
    ),
    ("orders-pg::purge", &["delete orders"], "unknown"),
    ("orders-pg::ping", &[], "confirmed"),
];

/// The run of its cases, with `tables` for the one of `function`.
fn orders_pg(function: &str, tables: &[&str]) -> Checked {
    let folder: PathBuf =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fx/postgres-e2e/orders-pg");
    let runs = ORDERS_PG.map(|(id, usual, _)| {
        let tables = if id == function { tables } else { usual };
        (id, vec![on_the_open_pool(saw(PG, tables))])
    });
    let run = Run {
        scan: scan(&folder, None).expect("the scan"),
        given: Given::default(),
        test: Given::default(),
        start: step(vec![saw(PG, &[])]),
        runs: runs.into(),
        left: Vec::new(),
        mocks: false,
    };
    run.check()
}

/// The ERRORs of a function.
fn errors_of(checked: &Checked, function_id: &str) -> Vec<String> {
    let mut errors = checked.error_texts();
    errors.retain(|text| text.starts_with(&format!("{function_id}: ")));
    errors
}

#[test]
fn each_function_of_orders_pg_has_its_grade() {
    let checked = orders_pg("", &[]);
    for (id, _, expected) in ORDERS_PG {
        assert_eq!(grade(&checked, id).0, expected, "{id}");
    }
    assert_eq!(
        checked.error_texts().len(),
        2,
        "{:?}",
        checked.error_texts()
    );
}

#[test]
fn a_get_that_always_deletes_is_an_error() {
    let id = "orders-pg::get-that-deletes";
    let checked = orders_pg(id, &["read orders", "delete orders"]);
    let error = no_type(id, "delete of the table orders on pg:5432");
    assert_eq!(errors_of(&checked, id), [error]);
    assert_eq!(grade(&checked, id).0, "unknown");
}

/// The documented limit: `confirmed` is what the cases showed. The id is a part of the SQL, so a
/// crafted one can delete (`attacks.test.mjs`), and no case has it. A case that has it is an ERROR.
#[test]
fn a_get_that_a_crafted_parameter_makes_delete_is_confirmed_when_no_case_shows_it() {
    let id = "orders-pg::get-injectable";
    let checked = orders_pg(id, &["read orders"]);
    assert_eq!(errors_of(&checked, id), [""; 0]);
    assert_eq!(items(&checked, id), ["Read<Orders> seen"]);
    assert_eq!(grade(&checked, id), confirmed());

    let attacked = orders_pg(id, &["read orders", "delete orders"]);
    assert_eq!(grade(&attacked, id).0, "unknown");
}

#[test]
fn a_write_that_a_case_shows_is_confirmed() {
    let id = "orders-pg::put";
    let checked = orders_pg(id, &["write orders"]);
    assert_eq!(items(&checked, id), ["Write<Orders> seen"]);
    assert_eq!(grade(&checked, id), confirmed());
    let warned = |text: &String| text.contains(id);
    assert!(
        !checked.warnings.iter().any(warned),
        "{:?}",
        checked.warnings
    );
}

/// `DELETE ... WHERE` reads its table too: the type of the delete explains the read.
#[test]
fn a_delete_that_a_case_shows_is_confirmed() {
    let id = "orders-pg::delete";
    let checked = orders_pg(id, &["read orders", "delete orders"]);
    assert_eq!(items(&checked, id), ["Delete<Orders> seen"]);
    assert_eq!(grade(&checked, id), confirmed());
}

/// The statement ran and found no row: that shows no delete, but it needs a type.
#[test]
fn a_delete_that_no_case_shows_is_declared() {
    let id = "orders-pg::delete-nothing";
    for (tables, reason) in [
        (&["read orders"][..], NO_DELETE),
        (&["read orders", "delete orders none"], EMPTY_DELETE),
    ] {
        let checked = orders_pg(id, tables);
        assert_eq!(items(&checked, id), ["Delete<Orders> ran"]);
        assert_eq!(grade(&checked, id), declared(reason));
        assert_eq!(errors_of(&checked, id), [""; 0]);
    }
    // An `UPDATE` too; another case that finds one shows it.
    let empty = || step(vec![saw(PG, &["write orders none"])]);
    assert_eq!(
        grade(&function(WRITE, vec![empty()]).check(), "w::f"),
        declared(EMPTY_WRITE)
    );
    let found = vec![empty(), step(vec![saw(PG, &["write orders"])])];
    assert_eq!(grade(&function(WRITE, found).check(), "w::f"), confirmed());
    let id = "orders-pg::purge";
    let checked = orders_pg(id, &["delete orders none"]);
    let error = no_type(id, "delete of the table orders on pg:5432");
    assert_eq!(errors_of(&checked, id), [error]);
    assert_eq!(grade(&checked, id).0, "unknown");
}

/// The step shows no connection: without the database, this is a function with no effect.
#[test]
fn a_delete_with_no_type_on_a_pool_of_the_start_is_an_error() {
    let id = "orders-pg::purge";
    let checked = orders_pg(id, &["delete orders"]);
    let error = no_type(id, "delete of the table orders on pg:5432");
    assert_eq!(errors_of(&checked, id), [error]);
    assert_eq!(items(&checked, id), ["no type seen"]);
    assert_eq!(grade(&checked, id).0, "unknown");
}

#[test]
fn a_statement_with_no_table_needs_no_type() {
    let id = "orders-pg::ping";
    let checked = orders_pg(id, &[]);
    assert_eq!(errors_of(&checked, id), [""; 0]);
    assert_eq!(items(&checked, id), [""; 0]);
    assert_eq!(grade(&checked, id), confirmed());
}

// Which type explains what.

/// A read is explained by each type of its table, a write and a delete only by their own.
#[test]
fn a_type_explains_its_own_kind_and_a_read() {
    for (lines, seen, wrong) in [
        (READ, "write orders", Some("write")),
        (READ, "delete orders", Some("delete")),
        (WRITE, "read orders", None),
        (WRITE, "delete orders", Some("delete")),
        (DELETE, "read orders", None),
        (DELETE, "write orders", Some("write")),
    ] {
        let checked = function(lines, vec![step(vec![saw(PG, &[seen])])]).check();
        let errors: Vec<String> = wrong
            .map(|kind| no_type("w::f", &format!("{kind} of the table orders on pg:5432")))
            .into_iter()
            .collect();
        assert_eq!(checked.error_texts(), errors, "{lines} {seen}");
    }
}

/// The read of a `WHERE` shows no write, and a write shows no read.
#[test]
fn each_effect_of_a_function_needs_its_own_evidence() {
    let lines = format!("{READ}\n{WRITE}");
    let run = |cases: &[&[&str]]| {
        let steps = cases.iter().map(|tables| step(vec![saw(PG, tables)]));
        grade(&function(&lines, steps.collect()).check(), "w::f")
    };
    assert_eq!(run(&[&["read orders", "write orders"]]), confirmed());
    // Two cases, one for each.
    assert_eq!(run(&[&["read orders"], &["write orders"]]), confirmed());
    assert_eq!(run(&[&["read orders"]]), declared(NO_WRITE));
    assert_eq!(run(&[&["write orders"]]), declared(NO_READ));
}

/// The check sees no read of a file, so it has no ERROR for one. A database tells of its reads.
#[test]
fn a_table_that_the_function_does_not_state_is_an_error() {
    for access in ["read", "write", "delete"] {
        let other = format!("{access} users");
        let seen = saw(PG, &["read orders", &other]);
        let checked = function(READ, vec![step(vec![seen])]).check();
        let error = no_type("w::f", &format!("{access} of the table users on pg:5432"));
        assert_eq!(checked.error_texts(), [error]);
        assert_eq!(grade(&checked, "w::f").0, "unknown");
    }
}

#[test]
fn a_driver_that_reads_the_catalogs_is_no_effect_and_a_write_there_is() {
    let catalogs = [
        "read orders",
        "read pg_catalog.pg_type",
        "read information_schema.columns",
        "write pg_toast.pg_toast_16384",
    ];
    let checked = function(READ, vec![step(vec![saw(PG, &catalogs)])]).check();
    assert_eq!(grade(&checked, "w::f"), confirmed());

    let seen = saw(PG, &["read orders", "write pg_catalog.pg_proc"]);
    let checked = function(READ, vec![step(vec![seen])]).check();
    let error = no_type("w::f", "write of the table pg_catalog.pg_proc on pg:5432");
    assert_eq!(checked.error_texts(), [error]);
}

/// `Connect<Pg>` says nothing of tables: what the database saw needs its own type.
#[test]
fn a_connection_type_does_not_explain_a_table() {
    let lines = "  await db.query(q) satisfies Fx<Connect<Pg>>";
    let checked = function(lines, vec![step(vec![saw(PG, &["read orders"])])]).check();
    let error = no_type("w::f", "read of the table orders on pg:5432");
    assert_eq!(checked.error_texts(), [error]);
    // With no table there is nothing to explain.
    let checked = function(lines, vec![step(vec![saw(PG, &[])])]).check();
    assert_eq!(grade(&checked, "w::f"), confirmed());
}

// Each step.

/// The worker connected, and the database saw no table: the connection does not show the read.
#[test]
fn a_step_with_no_statement_shows_nothing() {
    let quiet = || {
        step(vec![DbSeen {
            statements: 0,
            ..saw(PG, &[])
        }])
    };
    let checked = function(READ, vec![quiet()]).check();
    assert_eq!(grade(&checked, "w::f"), declared(NO_READ));
    assert_eq!(items(&checked, "w::f"), ["Read<Orders> ran"]);

    let read = step(vec![saw(PG, &["read orders"])]);
    let checked = function(READ, vec![quiet(), read]).check();
    assert_eq!(grade(&checked, "w::f"), confirmed());
}

/// What the database saw counts, also when the call ends with an error. Such a case is no proof:
/// the function needs one that passes.
#[test]
fn a_case_that_fails_shows_what_the_database_saw_and_is_no_proof() {
    let failed = |tables: &[&str]| Step {
        ok: false,
        ..step(vec![saw(PG, tables)])
    };
    let checked = function(READ, vec![failed(&["read orders"])]).check();
    assert_eq!(grade(&checked, "w::f"), ("declared".to_string(), vec![]));
    assert_eq!(items(&checked, "w::f"), ["Read<Orders> seen"]);

    let steps = vec![failed(&["read orders"]), step(vec![saw(PG, &[])])];
    let checked = function(READ, steps).check();
    assert_eq!(grade(&checked, "w::f"), confirmed());

    let checked = function(READ, vec![failed(&["delete orders"])]).check();
    assert_eq!(grade(&checked, "w::f").0, "unknown");
}

/// A step that is not complete can miss a read with no type: its function is at most `declared`,
/// whatever its types are and also when another case is complete. What was seen still needs a type.
#[test]
fn a_step_that_is_not_complete_confirms_nothing() {
    let unsure = |tables: &[&str]| {
        on_the_open_pool(DbSeen {
            complete: false,
            unexplained: vec!["DROP INDEX".into(), "TRUNCATE CASCADE".into()],
            ..saw(PG, tables)
        })
    };
    let sure = |tables: &[&str]| on_the_open_pool(saw(PG, tables));
    let untyped = "  await db.query(q)";
    for (lines, steps) in [
        (READ, vec![unsure(&["read orders"])]),
        (READ, vec![unsure(&[])]),
        (READ, vec![unsure(&[]), sure(&["read orders"])]),
        (DELETE, vec![unsure(&["delete orders"])]),
        (untyped, vec![unsure(&[])]),
        (untyped, vec![sure(&[]), unsure(&[])]),
    ] {
        let checked = function(lines, steps).check();
        assert_eq!(grade(&checked, "w::f"), declared(NOT_TOLD), "{lines}");
        assert_eq!(checked.error_texts(), [""; 0], "{lines}");
    }
    // A read of such a step is not seen.
    let checked = function(READ, vec![unsure(&["read orders"])]).check();
    assert_eq!(items(&checked, "w::f"), ["Read<Orders> ran"]);

    let checked = function(DELETE, vec![unsure(&["read orders"])]).check();
    let reasons = vec![NO_DELETE.to_string(), NOT_TOLD.to_string()];
    assert_eq!(grade(&checked, "w::f"), ("declared".to_string(), reasons));

    for lines in [READ, untyped] {
        let checked = function(lines, vec![unsure(&["read users"])]).check();
        assert_eq!(grade(&checked, "w::f").0, "unknown", "{lines}");
    }

    // The start: a thing with no type there makes each function unknown.
    let start = Run {
        start: unsure(&[]),
        ..function(READ, vec![sure(&["read orders"])])
    };
    assert_eq!(grade(&start.check(), "w::f"), declared(NOT_TOLD));
}

/// A timer of a function that runs after the last answer: nobody can say of which function.
#[test]
fn what_comes_after_the_last_case_is_of_each_function() {
    let body = format!(
        "iii.registerFunction('w::f', async ({{ id }}) => {{\n{READ}\n}})\n\
         iii.registerFunction('w::g', async ({{ id }}) => {{\n{DELETE}\n}})\n"
    );
    let run = |left: DbSeen| {
        let steps = |tables: &[&str]| vec![step(vec![saw(PG, tables)])];
        Run {
            left: vec![left],
            ..worker(
                &body,
                vec![
                    ("w::f", steps(&["read orders"])),
                    ("w::g", steps(&["delete orders"])),
                ],
            )
        }
        .check()
    };
    // The type of one of them explains it.
    let checked = run(saw(PG, &["delete orders"]));
    assert_eq!(checked.error_texts(), [""; 0]);
    for id in ["w::f", "w::g"] {
        assert_eq!(grade(&checked, id), confirmed());
    }
    let checked = run(saw(PG, &["delete users"]));
    let error = no_type("start", "delete of the table users on pg:5432");
    assert_eq!(checked.error_texts(), [error]);
    for id in ["w::f", "w::g"] {
        assert_eq!(grade(&checked, id).0, "unknown");
    }
    let checked = run(DbSeen {
        complete: false,
        unexplained: vec!["DROP INDEX".into(), "TRUNCATE CASCADE".into()],
        ..saw(PG, &[])
    });
    for id in ["w::f", "w::g"] {
        assert_eq!(grade(&checked, id), declared(NOT_TOLD));
    }
}

/// The engine refused the call of a case: what the database saw is not of its function.
#[test]
fn a_refused_step_is_of_each_function() {
    let body = format!(
        "iii.registerFunction('w::f', async ({{ id }}) => {{\n{READ}\n}})\n\
         iii.registerFunction('w::private', async ({{ id }}) => {{\n{DELETE}\n}})\n"
    );
    let run = |seen: DbSeen| {
        let refused = Step {
            ok: false,
            refused: true,
            ..step(vec![seen])
        };
        let read = step(vec![saw(PG, &["read orders"])]);
        worker(
            &body,
            vec![("w::f", vec![read]), ("w::private", vec![refused])],
        )
        .check()
    };
    // It is no evidence for a type of the function.
    let checked = run(saw(PG, &["delete orders"]));
    assert_eq!(
        grade(&checked, "w::private"),
        declared(&of_a_caller(NO_DELETE))
    );
    let checked = run(saw(PG, &["delete users"]));
    for id in ["w::f", "w::private"] {
        assert_eq!(grade(&checked, id).0, "unknown", "{id}");
    }
    let checked = run(DbSeen {
        complete: false,
        unexplained: vec!["DROP INDEX".into(), "TRUNCATE CASCADE".into()],
        ..saw(PG, &[])
    });
    assert_eq!(grade(&checked, "w::f"), declared(NOT_TOLD));
}

/// The text for a private function: the case of another one shows its table.
fn of_a_caller(text: &str) -> String {
    let case = "add a case that passes, of a public function that calls it, and that ";
    text.replace("add a case that ", case)
}

/// `w::f` with the line `caller`, which calls `w::private` with the line `private`. The engine
/// refuses the case of `w::private`, and that step ran no line.
fn with_private(caller: &str, private: &str, seen: DbSeen) -> Run {
    // A local function that the two can share.
    let save = [caller, private].contains(&SAVE).then_some(SAVES);
    let body = format!(
        "{}iii.registerFunction('w::f', async ({{ id }}) => {{\n{caller}\n  \
         await iii.trigger({{ function_id: 'w::private', payload: {{ id }} }})\n}})\n\
         iii.registerFunction('w::private', async ({{ id }}) => {{\n  const q = id\n{private}\n}})\n",
        save.unwrap_or_default()
    );
    let refused = Step {
        ok: false,
        refused: true,
        snapshot: Some(Snapshot::default()),
        ..Step::default()
    };
    let runs = vec![
        ("w::private", vec![refused]),
        ("w::f", vec![step(vec![seen])]),
    ];
    worker(&body, runs)
}

const SAVE: &str = "  await save(id)";
const SAVES: &str =
    "async function save(q) {\n  await db.query(q) satisfies Fx<Write<Orders>>\n}\n";

/// The grade of the chain of `w::f` in the graph of the engine, from the `interface.json` of the
/// check, and whether a tier that requires `confirmed` lets a call of it through.
fn chain(checked: &Checked) -> (EarnedGrade, bool) {
    let file = dumps(&Json::Object(checked.interface.clone()));
    let file: serde_json::Value = serde_json::from_str(&file).expect("JSON");
    let id =
        |text: &serde_json::Value| FunctionId::new(text.as_str().expect("an id")).expect("an id");
    let mut graph = NamespaceGraph::new(Namespace::new("default").expect("a name"));
    for entry in file["functions"].as_array().expect("functions") {
        let grade = serde_json::from_value(entry["grade"].clone()).expect("a grade");
        let list = entry["effects"].as_array().map(Vec::as_slice);
        let ceiling = EarnedGrade::Confirmed;
        let entry = project_registration(id(&entry["id"]), "w".into(), ceiling, grade, list);
        graph.register(entry).expect("registered");
    }
    let tier = serde_json::json!({"origin": {"worker": "agent"}, "tiers": [{
        "name": "tested", "grade": "confirmed",
        "effects": {"read": "all", "write": "all", "delete": "all", "connects": "all"},
    }]});
    let tier: ScopeLimit = serde_json::from_value(tier).expect("a tier");
    let snapshot = graph.snapshot();
    let view = snapshot.function(&id(&"w::f".into())).expect("w::f");
    let passes = view.evaluate_entry(&[tier]).is_ok();
    (view.entry.effective_grade(), passes)
}

/// The case of its caller shows the table of a private function, so it does not hold the caller at
/// `declared` in the chain.
#[test]
fn the_case_of_its_caller_shows_the_table_of_a_private_function() {
    for (line, seen, item) in [
        (READ, "read orders", "Read<Orders> seen"),
        (WRITE, "write orders", "Write<Orders> seen"),
        (DELETE, "delete orders", "Delete<Orders> seen"),
    ] {
        let checked = with_private(line, line, saw(PG, &[seen])).check();
        assert_eq!(checked.error_texts(), [""; 0]);
        assert_eq!(checked.warnings, [""; 0]);
        for id in ["w::f", "w::private"] {
            assert_eq!(grade(&checked, id), confirmed(), "{id} {seen}");
        }
        assert_eq!(items(&checked, "w::private"), [item]);
        assert_eq!(chain(&checked), (EarnedGrade::Confirmed, true), "{seen}");
    }
}

/// With no case of its own, it is `declared` also when the case of its caller shows the table.
#[test]
fn a_private_function_needs_a_case_of_its_own() {
    let needs = "a private function needs a case of its own too, which the engine refuses";
    let no_write = of_a_caller(NO_WRITE);
    let cases: [(&[&str], Vec<&str>); 2] = [
        (&["write orders"], vec![needs]),
        (&[], vec![&no_write, needs]),
    ];
    for (seen, reasons) in cases {
        let mut run = with_private(WRITE, WRITE, saw(PG, seen));
        run.runs.remove(0);
        let reasons = reasons.into_iter().map(String::from).collect();
        let checked = run.check();
        assert_eq!(grade(&checked, "w::private"), ("declared".into(), reasons));
    }
}

/// Else it stays `declared`, and the chain of its caller too.
#[test]
fn what_does_not_show_the_table_of_a_private_function() {
    const USERS: &str = "  await db.query(q) satisfies Fx<Write<Users>>";
    type Change = fn(&mut Run);
    /// The name, the lines of `w::f` and of `w::private`, what the database saw, what is
    /// different, and the reason.
    type Kept<'a> = (&'a str, &'a str, &'a str, &'a [&'a str], Change, &'a str);
    /// The step of `w::f` without these lines of `w::private`.
    fn without(run: &mut Run, gone: impl Fn(&(usize, usize)) -> (usize, usize)) {
        let of = |id: &str| run.scan.functions[id].clone();
        let mut own = of("w::private");
        own.retain(|part| !of("w::f").contains(part));
        let (file, first, last) = own[0].clone();
        let (from, to) = gone(&(first, last));
        let mut lines = run.lines();
        let last = lines.last.get_mut(&file).expect("the file");
        last.retain(|n| !(from..=to).contains(&(*n as usize)));
        run.runs[1].1[0].snapshot = Some(lines);
    }
    /// One more case, which passes and in which `w::private` did not run.
    fn one_that_passes(run: &mut Run) {
        let first = run.runs[1].1[0].clone();
        without(run, |lines| *lines);
        run.runs[1].1.insert(0, first);
    }
    let no_write = of_a_caller(NO_WRITE);
    let of_users = no_write.replace("orders", "users");
    let cases: [Kept; 10] = [
        (
            "only the caller ran the line that the two share",
            SAVE,
            SAVE,
            &["write orders"],
            |run| without(run, |lines| *lines),
            &no_write,
        ),
        (
            "its lines did not run",
            WRITE,
            WRITE,
            &["write orders"],
            |run| without(run, |lines| *lines),
            &no_write,
        ),
        (
            "the line of the type did not run",
            WRITE,
            WRITE,
            &["write orders"],
            |run| without(run, |(first, _)| (first + 2, first + 2)),
            &no_write,
        ),
        (
            "another table",
            WRITE,
            USERS,
            &["write orders"],
            |_| (),
            &of_users,
        ),
        (
            "a read, and it writes",
            READ,
            WRITE,
            &["read orders"],
            |_| (),
            &no_write,
        ),
        (
            "a write, and it reads",
            WRITE,
            READ,
            &["write orders"],
            |_| (),
            &of_a_caller(NO_READ),
        ),
        (
            "no row",
            DELETE,
            DELETE,
            &["delete orders none"],
            |_| (),
            EMPTY_DELETE,
        ),
        (
            "a statement that nothing explains",
            WRITE,
            WRITE,
            &["write orders"],
            |run| {
                let seen = &mut run.runs[1].1[0].databases[0];
                seen.complete = false;
                seen.unexplained = vec!["DROP INDEX".into()];
            },
            &no_write,
        ),
        (
            "the case failed",
            WRITE,
            WRITE,
            &["write orders"],
            |run| {
                one_that_passes(run);
                run.runs[1].1[0].ok = false;
            },
            &no_write,
        ),
        (
            "only the run without the mocks",
            WRITE,
            WRITE,
            &["write orders"],
            |run| {
                run.mocks = true;
                let refused = run.runs[0].1[0].clone();
                run.runs[0].1.push(refused);
                run.runs[1].1.push(Step {
                    ok: true,
                    ..Step::default()
                });
            },
            &no_write,
        ),
    ];
    for (name, caller, private, seen, change, reason) in cases {
        let mut run = with_private(caller, private, saw(PG, seen));
        change(&mut run);
        let checked = run.check();
        assert_eq!(checked.error_texts(), [""; 0], "{name}");
        assert_eq!(grade(&checked, "w::private"), declared(reason), "{name}");
        assert_eq!(chain(&checked), (EarnedGrade::Declared, false), "{name}");
    }
}

/// A private function with no type on a table that the case used: the check does not know which
/// function used it, so a warning asks for the type. It states nothing else, so it is `declared`.
#[test]
fn a_private_function_with_no_type_on_the_table_gets_a_warning() {
    const NONE: &str = "  await db.query(q)";
    let both = &["read orders", "write orders"];
    let on_private = |checked: &Checked| -> Vec<String> {
        let warnings = checked.warnings.iter();
        warnings
            .filter(|w| w.starts_with("w::private: it ran"))
            .cloned()
            .collect()
    };
    let checked = with_private(WRITE, NONE, saw(PG, both)).check();
    assert_eq!(
        on_private(&checked),
        [
            "w::private: it ran in a case with the read of the table orders on pg:5432, the write of the \
          table orders on pg:5432, and has no type for it. The check does not know which function of \
          the case used the table. When it was w::private, add the type: without it, interface.json \
          does not show the table on this function."
        ]
    );
    assert_eq!(grade(&checked, "w::f"), confirmed());
    assert_eq!(grade(&checked, "w::private").0, "declared");
    assert_eq!(chain(&checked), (EarnedGrade::Declared, false));
    // It comes also when the private function has no case, no type and no call: no list has it.
    let mut run = with_private(WRITE, NONE, saw(PG, both));
    run.runs.remove(0);
    assert_eq!(on_private(&run.check()), on_private(&checked));
    // `Write` explains the read of its table too, and a case with no table asks for nothing.
    for (private, seen) in [(WRITE, saw(PG, both)), (NONE, saw(PG, &[]))] {
        let checked = with_private(WRITE, private, seen).check();
        assert_eq!(on_private(&checked), [""; 0]);
    }
}

/// The file has the database, and no case calls the function: a case is what it needs.
#[test]
fn a_function_with_no_case_is_told_to_add_one() {
    let body = format!(
        "iii.registerFunction('w::f', async ({{ id }}) => {{\n{READ}\n}})\n\
         iii.registerFunction('w::g', async ({{ id }}) => {{\n{DELETE}\n}})\n"
    );
    let steps = vec![step(vec![saw(PG, &["read orders"])])];
    let checked = worker(&body, vec![("w::f", steps)]).check();
    assert_eq!(grade(&checked, "w::f"), confirmed());
    assert_eq!(grade(&checked, "w::g"), declared(NO_DELETE));
}

/// A worker that makes its table when it starts: that is the start's, as a file is. It needs a
/// type there, and it is not an effect of the function.
#[test]
fn what_the_start_does_is_not_an_effect_of_the_function() {
    let run = |start: &str| {
        let body = format!(
            "await db.query('CREATE TABLE IF NOT EXISTS orders ()'){start}\n\
             iii.registerFunction('w::f', async ({{ id }}) => {{\n{READ}\n}})\n"
        );
        let steps = vec![step(vec![saw(PG, &["read orders"])])];
        Run {
            start: step(vec![saw(PG, &["write orders"])]),
            ..worker(&body, vec![("w::f", steps)])
        }
        .check()
    };
    let checked = run(" satisfies Fx<Write<Orders>>");
    assert_eq!(grade(&checked, "w::f"), confirmed());
    assert_eq!(items(&checked, "w::f"), ["Read<Orders> seen"]);
    assert_eq!(items(&checked, "start"), ["Write<Orders> seen"]);

    let errors = run("").error_texts();
    let error = no_type("start", "write of the table orders on pg:5432");
    assert!(errors.contains(&error), "{errors:?}");
}

// Two databases, and a database whose address is in the configuration.

#[test]
fn each_database_of_a_function_has_its_own_answer() {
    let lines = format!("{READ}\n  await db2.query(q) satisfies Fx<Read<Stock>>");
    let run = |databases: Vec<DbSeen>, more: Vec<Flow>| {
        let mut step = step(databases);
        step.found.extend(more);
        let checked = function(&lines, vec![step]).check();
        assert_eq!(checked.error_texts(), [""; 0]);
        grade(&checked, "w::f")
    };
    let db2 = ("db2", 5432);
    let orders = || saw(PG, &["read orders"]);
    let nothing = || saw(PG, &[]);
    let to_stock = || vec![flow(db2, "forwarded")];

    let both = vec![orders(), saw(db2, &["read stock"])];
    assert_eq!(run(both, vec![]), confirmed());
    let one = vec![nothing(), saw(db2, &["read stock"])];
    assert_eq!(run(one, vec![]), declared(NO_READ));
    // `db2` is no test database.
    assert_eq!(run(vec![orders()], to_stock()), declared(CANNOT_SEE));
    let reasons = vec![NO_READ.to_string(), CANNOT_SEE.to_string()];
    assert_eq!(
        run(vec![nothing()], to_stock()),
        ("declared".to_string(), reasons)
    );
}

/// A table of one database does not explain the table of that name in another one.
#[test]
fn a_table_is_of_its_address() {
    let databases = vec![
        saw(PG, &["read orders"]),
        saw(("db2", 5432), &["read orders"]),
    ];
    let lines = format!("{READ}\n  await db2.query(q) satisfies Fx<Connect<Db2>>");
    let checked = function(&lines, vec![step(databases)]).check();
    let error = no_type("w::f", "read of the table orders on db2:5432");
    assert_eq!(checked.error_texts(), [error]);
}

#[test]
fn the_address_of_a_table_can_come_from_a_key_of_the_configuration() {
    let config = |url: &str| Given {
        config: serde_json::from_str(&format!(r#"{{"db": {{"url": "{url}"}}}}"#)).expect("JSON"),
        ..Given::default()
    };
    let run = |tables: &[&str]| {
        let body = "type Store = Host<Config<'db.url'>>\n\
            type Accounts = Table<Store, 'accounts'>\n\
            iii.registerFunction('w::f', async ({ id }) => {\n\
              await db.query(q) satisfies Fx<Read<Accounts>>\n})\n";
        Run {
            given: config("postgres://app:secret@db.internal:5432/shop"),
            test: config("postgres://app:app@pg:5432/shop"),
            ..worker(body, vec![("w::f", vec![step(vec![saw(PG, tables)])])])
        }
        .check()
    };
    let checked = run(&["read accounts"]);
    assert_eq!(grade(&checked, "w::f"), confirmed());
    // The place in the file is the one of the compose file.
    let text = checked.interface_text();
    assert!(text.contains(r#""host": "db.internal""#), "{text}");
    assert!(!text.contains("secret"), "{text}");

    let reason =
        "no case showed the read of its table accounts on pg:5432: add a case that reads it";
    assert_eq!(grade(&run(&[]), "w::f"), declared(reason));
}

/// A key with `*` has a place for each entry: each one must be a test database.
#[test]
fn a_table_of_many_databases_is_seen_when_the_check_sees_each_one() {
    let db2 = ("db2", 5432);
    let run = |default: &str, databases: Vec<DbSeen>| {
        let body = format!(
            "type Store = Host<Config<'dbs.*.url'{default}>>\n\
             type Accounts = Table<Store, 'accounts'>\n\
             iii.registerFunction('w::f', async ({{ id }}) => {{\n\
               await db.query(q) satisfies Fx<Write<Accounts>>\n}})\n"
        );
        let config = r#"{"dbs": {"a": {"url": "postgres://pg:5432/shop"},
            "b": {"url": "postgres://db2:5432/shop"}}}"#;
        let mut step = step(databases);
        step.found = vec![flow(PG, "forwarded"), flow(db2, "forwarded")];
        let checked = Run {
            test: Given {
                config: serde_json::from_str(config).expect("JSON"),
                ..Given::default()
            },
            ..worker(&body, vec![("w::f", vec![step])])
        }
        .check();
        assert_eq!(checked.error_texts(), [""; 0]);
        // An entry of the test is not in the file.
        assert!(!checked.interface_text().contains("db2"));
        grade(&checked, "w::f")
    };
    let write = || saw(PG, &["write accounts"]);
    let blind = "its table accounts is on the host of `dbs.*.url`: the check cannot see if the \
        function reads or writes there. For Postgres, add a `postgres` entry to `fixtures` in \
        cases.json";
    let not_shown = "no case showed the write of its table accounts on the host of `dbs.*.url`: \
        add a case that writes a row";
    // The default is the test database, and an entry is not.
    for default in [", 'pg:5432'", ""] {
        assert_eq!(run(default, vec![write()]), declared(blind), "{default}");
        let both = vec![write(), saw(db2, &[])];
        assert_eq!(run(default, both), confirmed(), "{default}");
        let nothing = vec![saw(PG, &[]), saw(db2, &[])];
        assert_eq!(run(default, nothing), declared(not_shown), "{default}");
    }
}

/// What `orders-pg` does on a real Postgres, in a container. With no container tool, `node` says
/// that it skipped the tests.
#[test]
#[ignore = "needs node 22.18 or later, npm, the network, and docker or podman"]
fn the_attacks_on_a_real_postgres() {
    let status = std::process::Command::new("node")
        .args(["--test", "attacks.test.mjs"])
        .current_dir(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fx/postgres-e2e"))
        .status()
        .expect("node");
    assert!(status.success());
}
