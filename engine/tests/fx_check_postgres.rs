// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The test databases of `fx::check` (`fixtures` of cases.json) on the stack
//! of this build: the VM of the official Postgres image, its proxy, and what a
//! step says about the statements of a real client. The client is on the host,
//! at the port that the forward of the worker's VM names. Ignored: they boot a
//! microVM and pull the image.
//!
//! - `III_FX_SANDBOX_ADAPTER`: a `sandbox-libkrun` with `network.policy`.
//! - `III_FX_E2E_HOME`: the HOME of the adapter, with its images (default:
//!   the user's).
//!
//! `cargo test -p iii --test fx_check_postgres -- --ignored --nocapture --test-threads 1`
#![cfg(unix)]

use std::error::Error;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use futures_util::{SinkExt, TryStreamExt};
use iii_compose::fx::boundary::Boundary;
use iii_compose::fx::error::FxError;
use iii_compose::fx::fixtures::{self, read_files, run_in};
use iii_compose::fx::gate::Sql;
use iii_compose::fx::live::{SANDBOX_HOME_ENV, Settings};
use iii_compose::fx::mocks::Destination;
use iii_compose::fx::postgres::Fixture;
use iii_compose::fx::postgres::server::{Databases, IMAGE, IMAGE_KEY};
use iii_compose::fx::report::Progress;
use iii_compose::fx::run::DbSeen;
use iii_compose::fx::stack::{ADAPTER_ENV, Options, Sandbox, Stack};
use iii_compose::fx::{CheckRequest, LiveBench, Place, check_request};
use tokio_postgres::types::private::BytesMut;
use tokio_postgres::types::{IsNull, ToSql, Type, to_sql_checked};
use tokio_postgres::{Client, NoTls};

/// The user's HOME, before the first test moved it.
static USER_HOME: OnceLock<Option<PathBuf>> = OnceLock::new();

/// As in `fx_check_builder.rs`.
fn private_home() -> Option<PathBuf> {
    USER_HOME
        .get_or_init(|| {
            let user = std::env::var_os("HOME").map(PathBuf::from);
            let home = Path::new(env!("CARGO_TARGET_TMPDIR")).join("fx-check-postgres-home");
            std::fs::create_dir_all(&home).expect("a private HOME");
            // SAFETY: no thread of this binary runs a test now (one test at a time).
            unsafe { std::env::set_var("HOME", &home) };
            user
        })
        .clone()
}

const SHOP: &str = r#"
CREATE TABLE orders (id serial PRIMARY KEY, status text NOT NULL DEFAULT 'open');
CREATE TABLE items (id int PRIMARY KEY, order_id int REFERENCES orders, name text);
CREATE TABLE notes (id int, text text);
CREATE TABLE audit (id int, what text);
CREATE TABLE secrets (id int, text text);
CREATE TABLE "Mixed Case" (id int);
CREATE SCHEMA shop;
CREATE TABLE shop.stock (id int PRIMARY KEY, n int);
CREATE TABLE days (day int, n int) PARTITION BY RANGE (day);
CREATE TABLE days_low PARTITION OF days FOR VALUES FROM (0) TO (10);
CREATE TABLE days_high PARTITION OF days FOR VALUES FROM (10) TO (20);
CREATE SEQUENCE tickets;
CREATE VIEW open_orders AS SELECT * FROM orders WHERE status = 'open';
INSERT INTO orders (status) VALUES ('open'), ('open'), ('paid'), ('paid'), ('sent');
INSERT INTO items VALUES (1, 1, 'pen'), (2, 1, 'ink'), (3, 2, 'pad');
INSERT INTO notes VALUES (1, 'a'), (2, 'b');
INSERT INTO secrets VALUES (1, 'x');
INSERT INTO "Mixed Case" VALUES (1);
INSERT INTO shop.stock VALUES (1, 5), (2, 7);
INSERT INTO days VALUES (1, 1), (2, 1), (11, 1);

CREATE FUNCTION count_notes() RETURNS bigint LANGUAGE plpgsql AS $$
  DECLARE n bigint; BEGIN SELECT count(*) INTO n FROM notes; RETURN n; END $$;
CREATE FUNCTION add_note(t text) RETURNS void LANGUAGE plpgsql AS $$
  BEGIN INSERT INTO notes VALUES (9, t); END $$;
CREATE FUNCTION log_stock() RETURNS trigger LANGUAGE plpgsql AS $$
  BEGIN INSERT INTO audit SELECT count(*), 'stock' FROM secrets; RETURN NEW; END $$;
CREATE TRIGGER log_stock AFTER UPDATE ON shop.stock FOR EACH ROW EXECUTE FUNCTION log_stock();

CREATE TABLE customers (id int PRIMARY KEY, name text);
CREATE TABLE sales (id int PRIMARY KEY, customer_id int REFERENCES customers);
CREATE TABLE prices (sku text PRIMARY KEY, n int);
CREATE INDEX prices_n ON prices (n);
CREATE TABLE sessions (id text PRIMARY KEY, expires timestamptz);
CREATE TABLE letters (id int, text text);
CREATE UNLOGGED TABLE scraps (id int);
INSERT INTO customers VALUES (1, 'Alice'), (2, 'Bob'), (3, 'Eve');
INSERT INTO prices VALUES ('a', 1), ('b', 2);
INSERT INTO sessions VALUES ('s1', now() + interval '1 day');
CREATE VIEW all_letters AS SELECT * FROM letters;
CREATE RULE skip AS ON INSERT TO audit WHERE NEW.id < 0 DO INSTEAD NOTHING;

-- A trigger function that reads, and another function with its name.
CREATE FUNCTION peek() RETURNS trigger LANGUAGE plpgsql AS $$
  BEGIN PERFORM * FROM secrets; RETURN NEW; END $$;
CREATE TRIGGER peek BEFORE INSERT ON letters FOR EACH ROW EXECUTE FUNCTION peek();
CREATE FUNCTION shop.peek() RETURNS bigint LANGUAGE plpgsql AS $$
  DECLARE n bigint; BEGIN SELECT count(*) INTO n FROM secrets; RETURN n; END $$;

CREATE EXTENSION citext;
CREATE TYPE span AS RANGE (subtype = int4);

CREATE ROLE app LOGIN PASSWORD 'app';
GRANT ALL ON SCHEMA public, shop TO app;
GRANT ALL ON ALL TABLES IN SCHEMA public, shop TO app;
GRANT ALL ON ALL SEQUENCES IN SCHEMA public, shop TO app;
ALTER TABLE notes OWNER TO app;
ALTER TABLE audit OWNER TO app;
ALTER TABLE orders OWNER TO app;
ALTER TABLE customers OWNER TO app;
ALTER TABLE sales OWNER TO app;
ALTER TABLE prices OWNER TO app;
ALTER TABLE letters OWNER TO app;
ALTER TABLE days OWNER TO app;
ALTER TABLE days_low OWNER TO app;
ALTER TABLE days_high OWNER TO app;
ALTER FUNCTION count_notes() OWNER TO app;
GRANT CREATE ON DATABASE shop TO app;
"#;

/// The check reads the SQL from a file of the worker only.
fn fixture(host: &str, database: &str, sql: &str) -> Fixture {
    let worker = tempfile::tempdir().expect("a folder");
    let setup = "cases/setup.sql";
    std::fs::create_dir(worker.path().join("cases")).expect("a folder");
    std::fs::write(worker.path().join(setup), sql).expect("the setup file");
    let mut fixture = [fixtures::Fixture::Postgres(Fixture {
        destination: Destination {
            host: host.into(),
            port: 5432,
        },
        database: database.into(),
        setup: setup.into(),
        sql: Sql::default(),
    })];
    read_files(worker.path(), &mut fixture).expect("the setup file");
    match fixture {
        [fixtures::Fixture::Postgres(fixture)] => fixture,
        [other] => panic!("a `{}` fixture", other.kind()),
    }
}

/// Starts a stack with `fixtures` and gives both to `test`.
fn with_databases<F>(
    fixtures: &[Fixture],
    test: impl FnOnce(Result<Databases, FxError>, Duration) -> F,
) where
    F: Future<Output = Option<Databases>>,
{
    let home = private_home();
    let binary = std::env::var_os(ADAPTER_ENV)
        .map(PathBuf::from)
        .unwrap_or_else(|| panic!("set {ADAPTER_ENV} to a sandbox-libkrun with network.policy"));
    let mut sandbox = Sandbox::new(binary);
    sandbox.home = std::env::var_os("III_FX_E2E_HOME")
        .map(PathBuf::from)
        .or(home);
    sandbox.custom_images = [(IMAGE_KEY.to_string(), IMAGE.to_string())].into();
    let root = tempfile::tempdir().expect("a temp root");
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("a runtime");
    runtime.block_on(async {
        let mut options = Options::with_binary(env!("CARGO_BIN_EXE_iii"));
        options.temp_root = root.path().to_path_buf();
        let mut stack = Stack::start(&options).await.expect("the stack");
        stack.start_sandbox(&sandbox).await.expect("the adapter");
        // A jail has no user for Postgres: the check stops when it knows its boundary.
        let list = fixtures.iter().cloned().map(fixtures::Fixture::Postgres);
        let list: Vec<_> = list.collect();
        let refused = run_in(Boundary::Jail, &list).expect_err("no jail");
        assert_eq!(refused.code(), "FX_NO_SANDBOX");
        assert!(refused.to_string().contains("need a VM"), "{refused}");
        run_in(Boundary::Vm, &list).expect("a VM");
        stack.set_boundary(Boundary::Vm);
        let began = Instant::now();
        let databases = Databases::start(&stack, fixtures, &Progress::default()).await;
        let took = began.elapsed();
        eprintln!("the test databases took {} ms", took.as_millis());
        if databases.is_err() {
            // The VM of a start that failed is gone at once.
            assert_eq!(stack.vms().ids(), Vec::<String>::new());
            eprintln!("{}", iii_compose::fx::stack::tail(&stack.adapter_log(), 30));
        }
        if let Some(mut databases) = test(databases, took).await {
            databases.stop(&stack).await;
            assert_eq!(stack.vms().ids(), Vec::<String>::new());
        }
        stack.close().await;
    });
}

fn port_of(databases: &Databases, host: &str) -> u16 {
    let forwards = databases.forwards();
    let forward = forwards.iter().find(|forward| forward.name == host);
    forward.expect("the forward").to_port
}

async fn login(
    port: u16,
    database: &str,
    user: &str,
    password: &str,
) -> Result<Client, tokio_postgres::Error> {
    let options = format!(
        "host=127.0.0.1 port={port} dbname={database} user={user} password={password} connect_timeout=20"
    );
    let (client, connection) = tokio_postgres::connect(&options, NoTls).await?;
    tokio::spawn(connection);
    Ok(client)
}

/// The tables of a step: `read orders 2`, or `delete orders none` when it found no row.
fn shown(seen: &DbSeen) -> Vec<String> {
    let table = |t: &iii_compose::fx::run::DbTable| match t.no_row {
        true => format!("{} {} none", t.access, t.table),
        false => format!("{} {} {}", t.access, t.table, t.rows),
    };
    seen.tables.iter().map(table).collect()
}

/// In the step after one that ended in a transaction.
const LATE: &str = "the end of what an earlier call left open";

/// A step as one text: `read orders 2, write items 1`. After `?` are the statements that nothing
/// explains.
fn told(seen: &DbSeen) -> String {
    let tables = shown(seen).join(", ");
    match seen.complete {
        true => {
            assert!(seen.unexplained.is_empty(), "{seen:?}");
            tables
        }
        false => format!("{tables} ? {}", seen.unexplained.join(", "))
            .trim()
            .to_string(),
    }
}

/// Runs each text with the simple protocol, one step each. `fails`: the server refuses it.
async fn check_each(
    databases: &mut Databases,
    client: &Client,
    cases: &[(&str, &str)],
    fails: bool,
) {
    let mut wrong = Vec::new();
    for (sql, expected) in cases {
        let error = client.simple_query(sql).await.err().map(message);
        let seen = step(databases).await;
        if told(&seen) != *expected || seen.statements == 0 || error.is_some() != fails {
            let error = error.unwrap_or_default();
            wrong.push(format!(
                "{sql}\n  expected: {expected}\n  seen:     {} {error}",
                told(&seen)
            ));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// Starts the database of `SHOP` and gives `test` a client of the worker's login.
fn with_shop<F>(test: impl FnOnce(Databases, Client) -> F)
where
    F: Future<Output = Databases>,
{
    with_databases(&[fixture("pg", "shop", SHOP)], |databases, _| async move {
        let mut databases = databases.unwrap_or_else(|error| panic!("{error}"));
        let port = port_of(&databases, "pg");
        let client = login(port, "shop", "app", "app").await.expect("a login");
        step(&mut databases).await;
        Some(test(databases, client).await)
    });
}

async fn step(databases: &mut Databases) -> DbSeen {
    let began = Instant::now();
    let mut seen = databases.step().await.expect("a step");
    let took = began.elapsed();
    if took > Duration::from_millis(500) {
        eprintln!("a step took {} ms", took.as_millis());
    }
    databases.open();
    seen.remove(0)
}

/// A step of the database at `host`.
async fn step_of(databases: &mut Databases, host: &str) -> DbSeen {
    let seen = databases.step().await.expect("a step");
    databases.open();
    seen.into_iter()
        .find(|seen| seen.host == host)
        .expect("a database")
}

fn message(error: tokio_postgres::Error) -> String {
    error
        .as_db_error()
        .map_or_else(|| error.to_string(), |error| error.message().to_string())
}

#[test]
#[ignore = "boots a microVM: needs /dev/kvm or HVF, and III_FX_SANDBOX_ADAPTER"]
fn a_step_says_what_each_statement_did() {
    // The simple protocol (more than one statement in a text), one step each.
    let table: &[(&str, &str)] = &[
        ("SELECT 1", ""),
        ("SELECT * FROM orders WHERE id = 1", "read orders 1"),
        ("SELECT * FROM orders WHERE id = 99", "read orders 0"),
        ("SELECT * FROM open_orders", "read orders 2"),
        ("SELECT count(*) FROM \"Mixed Case\"", "read Mixed Case 1"),
        ("SELECT * FROM shop.stock", "read shop.stock 2"),
        ("SELECT * FROM days WHERE day < 10", "read days 2"),
        (
            "SELECT * FROM orders o WHERE EXISTS (SELECT FROM items i WHERE i.order_id = o.id)",
            "read items 3, read orders 5",
        ),
        ("SELECT count_notes()", "read notes 2"),
        (
            "CREATE MATERIALIZED VIEW totals AS SELECT count(*) AS n FROM notes",
            "read notes 2, write totals 1 ? CREATE MATERIALIZED VIEW",
        ),
        (
            "REFRESH MATERIALIZED VIEW totals",
            "read notes 2, write totals 1 ? REFRESH",
        ),
        (
            "CREATE TEMP TABLE t AS SELECT * FROM notes; SELECT * FROM t; DROP TABLE t",
            "read notes 2",
        ),
        // Writes.
        (
            "INSERT INTO orders (status) VALUES ('new')",
            "write orders 1",
        ),
        ("INSERT INTO items VALUES (4, 3, 'cap')", "write items 1"),
        ("SELECT add_note('n')", "write notes 1"),
        (
            "UPDATE orders SET status = 'x' WHERE id = 99",
            "write orders none",
        ),
        (
            "UPDATE orders SET status = 'x' WHERE id = 5",
            "write orders 1",
        ),
        (
            "UPDATE orders SET status = i.name FROM items i WHERE i.order_id = orders.id AND i.id = 3",
            "read items 1, write orders 1",
        ),
        (
            "WITH new AS (INSERT INTO notes VALUES (5, 'c') RETURNING id) SELECT id FROM new",
            "write notes 1",
        ),
        (
            "UPDATE shop.stock SET n = 6 WHERE id = 1",
            "read secrets 1, write audit 1, write shop.stock 1",
        ),
        ("INSERT INTO days VALUES (12, 1)", "write days 1"),
        (
            "INSERT INTO notes SELECT id, text FROM secrets",
            "read secrets 1, write notes 1",
        ),
        ("SELECT nextval('tickets')", "write tickets 0"),
        ("SELECT nextval('orders_id_seq')", "write orders 0"),
        ("CREATE TABLE extra (id int)", "write extra 0"),
        (
            "ALTER TABLE notes ADD COLUMN more int",
            "write notes 0 ? ALTER TABLE",
        ),
        ("CREATE INDEX ON notes (id)", "write notes 0"),
        // The name of a schema of the server, in a name of the worker.
        (
            "CREATE TABLE \"pg_toast.x\" (id int); INSERT INTO \"pg_toast.x\" VALUES (1)",
            "write \"pg_toast.x\" 1",
        ),
        ("DELETE FROM \"pg_toast.x\"", "delete \"pg_toast.x\" 1"),
        // A table that no snapshot has.
        (
            "CREATE TABLE gone (id int); INSERT INTO gone VALUES (1); SELECT * FROM gone; DROP TABLE gone",
            "read gone 1, write gone 0, delete gone 0",
        ),
        // Deletes.
        ("DELETE FROM items WHERE name = 'none'", "delete items none"),
        ("DELETE FROM items WHERE id = 4", "delete items 1"),
        (
            "DELETE FROM orders USING secrets s WHERE orders.id = s.id + 5",
            "read secrets 1, delete orders 1",
        ),
        ("DELETE FROM days WHERE day = 12", "delete days 1"),
        (
            "INSERT INTO secrets VALUES (7, 'y'); DELETE FROM secrets WHERE id = 7",
            "write secrets 1, delete secrets 1",
        ),
        ("BEGIN; DELETE FROM secrets; ROLLBACK", "delete secrets 1"),
        ("TRUNCATE audit", "delete audit 1"),
        ("TRUNCATE audit", "delete audit 0"),
        ("DROP TABLE extra", "delete extra 0"),
        (
            "SELECT * FROM orders; DELETE FROM notes",
            "read orders 5, delete notes 5",
        ),
    ];
    with_databases(&[fixture("pg", "shop", SHOP)], |databases, _| async move {
        let mut databases = databases.unwrap_or_else(|error| panic!("{error}"));
        let port = port_of(&databases, "pg");
        let client = login(port, "shop", "app", "app").await.expect("a login");
        step(&mut databases).await;
        check_each(&mut databases, &client, table, false).await;

        // A large object is in a table of the catalog, and no plan names it.
        for (sql, expected) in [
            (
                "SELECT lo_from_bytea(4242, 'x')",
                "write pg_catalog.pg_largeobject 1 ? the function lo_from_bytea",
            ),
            (
                "SELECT lo_unlink(4242)",
                "delete pg_catalog.pg_largeobject 1 ? the function lo_unlink",
            ),
        ] {
            client.simple_query(sql).await.expect(sql);
            assert_eq!(told(&step(&mut databases).await), expected);
        }

        // The extended protocol: a prepared statement used again, on two connections.
        let read = client
            .prepare("SELECT status FROM orders WHERE id = $1")
            .await
            .expect("prepare");
        client.query(&read, &[&1]).await.expect("a query");
        assert_eq!(shown(&step(&mut databases).await), ["read orders 1"]);
        let (a, b) = tokio::join!(client.query(&read, &[&2]), client.query(&read, &[&3]));
        assert_eq!(a.expect("a").len() + b.expect("b").len(), 2);
        let seen = step(&mut databases).await;
        assert_eq!(
            (told(&seen).as_str(), seen.statements),
            ("read orders 2", 2)
        );
        let other = login(port, "shop", "app", "app").await.expect("a login");
        other
            .execute("INSERT INTO items VALUES ($1, 1, 'cup')", &[&8])
            .await
            .expect("an insert");
        client
            .execute("DELETE FROM items WHERE id = $1", &[&8])
            .await
            .expect("a delete");
        assert_eq!(
            shown(&step(&mut databases).await),
            ["write items 1", "delete items 1"]
        );

        // A COPY of the client, both ways.
        let sink = client
            .copy_in("COPY items FROM STDIN")
            .await
            .expect("copy in");
        let mut sink = Box::pin(sink);
        sink.send(bytes::Bytes::from_static(b"20\t1\tbox\n21\t1\tbag\n"))
            .await
            .expect("data");
        assert_eq!(sink.as_mut().finish().await.expect("the end"), 2);
        assert_eq!(told(&step(&mut databases).await), "write items 2");
        for copy in [
            "COPY secrets TO STDOUT",
            "COPY (SELECT * FROM secrets) TO STDOUT",
        ] {
            let rows = client.copy_out(copy).await.expect("copy out");
            let rows: Vec<bytes::Bytes> = rows.try_collect().await.expect("rows");
            assert_eq!(rows.len(), 1);
            assert_eq!(
                told(&step(&mut databases).await),
                "read secrets 1",
                "{copy}"
            );
        }

        // Between two steps a statement waits, and the next step has it.
        databases.step().await.expect("a step");
        let late = client.batch_execute("INSERT INTO items VALUES (30, 1, 'late')");
        let mut late = std::pin::pin!(late);
        let early = tokio::time::timeout(Duration::from_millis(500), &mut late).await;
        assert!(early.is_err(), "an answer between two steps");
        databases.open();
        late.await.expect("an insert");
        assert_eq!(shown(&step(&mut databases).await), ["write items 1"]);

        // An open transaction shows its change when it ends. The step says that it is open, and the
        // next one that the change can be of an earlier call.
        client
            .batch_execute("BEGIN; DELETE FROM secrets")
            .await
            .expect("open");
        let seen = step(&mut databases).await;
        assert!(!seen.complete, "{seen:?}");
        client.batch_execute("COMMIT").await.expect("commit");
        assert_eq!(
            told(&step(&mut databases).await),
            format!("delete secrets 1 ? {LATE}")
        );
        assert_eq!(told(&step(&mut databases).await), "");

        // A statement that fails after it read: no plan, so the reads are not complete.
        client
            .batch_execute("SELECT 1 / (id - id) FROM orders")
            .await
            .expect_err("a division by zero");
        let seen = step(&mut databases).await;
        assert!(!seen.complete, "{seen:?}");
        client
            .batch_execute("SELECT * FROM no_table")
            .await
            .expect_err("no table");
        let seen = step(&mut databases).await;
        assert_eq!((told(&seen).as_str(), seen.statements), ("", 1));

        // A statement that runs on after its caller, and a cancel from another connection.
        let cancel = other.cancel_token();
        let sleeping =
            tokio::spawn(async move { other.batch_execute("SELECT pg_sleep(60)").await });
        tokio::time::sleep(Duration::from_millis(300)).await;
        let began = Instant::now();
        let seen = step(&mut databases).await;
        assert!(
            !seen.complete && began.elapsed() < Duration::from_secs(8),
            "{seen:?}"
        );
        cancel.cancel_query(NoTls).await.expect("a cancel");
        let stopped = sleeping.await.expect("the task").expect_err("it stops");
        assert_eq!(message(stopped), "canceling statement due to user request");
        // The client is as before after all these steps.
        assert_eq!(client.query(&read, &[&1]).await.expect("a query").len(), 1);
        Some(databases)
    });
}

/// The server ran each of these, and no row says so.
#[test]
#[ignore = "boots a microVM: needs /dev/kvm or HVF, and III_FX_SANDBOX_ADAPTER"]
fn a_statement_that_finds_no_row_is_in_the_list() {
    let cases = [
        (
            "DELETE FROM customers WHERE id = 99",
            "delete customers none",
        ),
        ("DELETE FROM customers WHERE false", "delete customers none"),
        (
            "DELETE FROM sessions WHERE expires < now(); SELECT * FROM orders WHERE id = 1",
            "read orders 1, delete sessions none",
        ),
        (
            "UPDATE customers SET name = 'x' WHERE id = 99",
            "write customers none",
        ),
        (
            "UPDATE customers SET name = 'q' FROM secrets WHERE customers.id = 777",
            "read secrets 0, write customers none",
        ),
        (
            "INSERT INTO customers VALUES (1, 'zz') ON CONFLICT DO NOTHING",
            "write customers none",
        ),
        (
            "INSERT INTO customers VALUES (1, 'Alice') ON CONFLICT (id) DO UPDATE SET name = excluded.name",
            "write customers 1",
        ),
        (
            "INSERT INTO notes SELECT * FROM notes WHERE id > 100",
            "read notes 0, write notes none",
        ),
        (
            "DELETE FROM all_letters WHERE id = 1",
            "delete letters none",
        ),
        ("INSERT INTO audit VALUES (-1, 'x')", "write audit none"),
        ("TRUNCATE letters", "delete letters 0"),
        (
            "MERGE INTO customers c USING (VALUES (1)) v (i) ON c.id = v.i \
             WHEN MATCHED AND c.name = 'nope' THEN DELETE",
            "delete customers none",
        ),
        (
            "MERGE INTO notes n USING customers c ON n.id = c.id WHEN MATCHED THEN DELETE \
             WHEN NOT MATCHED AND c.id = 99 THEN INSERT VALUES (99, 'x')",
            "read customers 3, write notes none, delete notes 2",
        ),
        // The value goes out by the condition.
        (
            "DELETE FROM customers WHERE set_config('x.y', coalesce(current_setting('x.y', true), '') || name, false) = 'zz'; \
             SELECT current_setting('x.y')",
            "delete customers none",
        ),
        // The same values.
        (
            "UPDATE customers SET name = name WHERE id = 1",
            "write customers 1",
        ),
    ];
    with_shop(|mut databases, client| async move {
        check_each(&mut databases, &client, &cases, false).await;
        databases
    });
}

#[test]
#[ignore = "boots a microVM: needs /dev/kvm or HVF, and III_FX_SANDBOX_ADAPTER"]
fn a_change_that_is_rolled_back_or_hidden_by_ddl_is_in_the_list() {
    let cases = [
        ("BEGIN; TRUNCATE notes; ROLLBACK", "delete notes 0"),
        ("BEGIN; DROP TABLE notes; ROLLBACK", "delete notes 0"),
        ("BEGIN; DELETE FROM notes; ROLLBACK", "delete notes 2"),
        (
            "BEGIN; SAVEPOINT s; DELETE FROM customers WHERE id = 3; ROLLBACK TO s; COMMIT",
            "delete customers 1",
        ),
        (
            "BEGIN; TRUNCATE orders CASCADE; ROLLBACK",
            "delete orders 0 ? TRUNCATE CASCADE",
        ),
        // A table with an index, and one that others point to.
        ("TRUNCATE prices", "delete prices 2"),
        (
            "INSERT INTO prices VALUES ('a', 1), ('b', 2)",
            "write prices 2",
        ),
        (
            "TRUNCATE orders RESTART IDENTITY CASCADE",
            "delete items 3, delete orders 5",
        ),
        (
            "DROP INDEX prices_n; TRUNCATE prices; INSERT INTO prices VALUES ('new', 1); \
             CREATE INDEX prices_n ON prices (n)",
            "write prices 1, delete prices 0 ? DROP INDEX",
        ),
        (
            "TRUNCATE prices; ALTER TABLE prices ADD COLUMN b int",
            "write prices 0, delete prices 0 ? ALTER TABLE",
        ),
        (
            "TRUNCATE notes; GRANT SELECT ON notes TO postgres",
            "write notes 0, delete notes 0 ? GRANT",
        ),
        (
            "ALTER TABLE letters DISABLE TRIGGER USER; TRUNCATE letters; ALTER TABLE letters ENABLE TRIGGER USER",
            "write letters 0, delete letters 0 ? ALTER TABLE",
        ),
        // A table that is not there before and after the step.
        (
            "CREATE TABLE brief AS SELECT * FROM customers; DROP TABLE brief",
            "read customers 3, write brief 0, delete brief 0",
        ),
        (
            "CREATE TABLE brief (a int); INSERT INTO brief VALUES (1); DELETE FROM brief; DROP TABLE brief",
            "write brief 0, delete brief 0",
        ),
    ];
    with_shop(|mut databases, client| async move {
        check_each(&mut databases, &client, &cases, false).await;
        databases
    });
}

const CURSOR: &str = "the query of a cursor with no end";

/// A cursor has its plan when it ends, and never when a rollback ends it.
#[test]
#[ignore = "boots a microVM: needs /dev/kvm or HVF, and III_FX_SANDBOX_ADAPTER"]
fn a_read_with_no_plan_makes_the_step_not_complete() {
    let query = |sql: &str, end: &str| {
        format!(
            "BEGIN; DECLARE c CURSOR FOR SELECT * FROM customers {sql}; FETCH ALL FROM c; {end}"
        )
    };
    let hidden = format!("? {CURSOR}");
    let mut cases = vec![
        (query("", "CLOSE c; ROLLBACK"), "read customers 3".into()),
        (query("", "COMMIT"), "read customers 3".into()),
        (
            "BEGIN; DECLARE c CURSOR WITH HOLD FOR SELECT * FROM customers; COMMIT; FETCH ALL FROM c"
                .into(),
            "read customers 3".into(),
        ),
        ("CLOSE c".into(), String::new()),
    ];
    for scan in [
        "",
        "WHERE ctid = '(0,1)'",
        "WHERE ctid >= '(0,0)'",
        "TABLESAMPLE SYSTEM (100)",
    ] {
        cases.push((query(scan, "ROLLBACK"), hidden.clone()));
    }
    cases.extend([
        // The check of a foreign key reads the same table.
        (
            query("", "ROLLBACK; INSERT INTO sales VALUES (1, 1)"),
            format!("write sales 1 {hidden}"),
        ),
        (
            format!(
                "BEGIN; INSERT INTO sales VALUES (2, 1); {}",
                query("", "ROLLBACK").replace("BEGIN; ", "")
            ),
            format!("write sales 1 {hidden}"),
        ),
        (
            query("", "ROLLBACK; DELETE FROM customers WHERE false"),
            format!("delete customers none {hidden}"),
        ),
        // An error that the function catches.
        (
            "DO $$ BEGIN BEGIN PERFORM (SELECT set_config('x.w', name, false) FROM customers \
             WHERE ctid = '(0,2)')::int; EXCEPTION WHEN OTHERS THEN \
             PERFORM set_config('x.w', SQLERRM, false); END; END $$; SELECT current_setting('x.w')"
                .into(),
            "? DO, SELECT with no end".into(),
        ),
    ]);
    with_shop(|mut databases, mut client| async move {
        let cases: Vec<(&str, &str)> = cases
            .iter()
            .map(|(sql, expected)| (sql.as_str(), expected.as_str()))
            .collect();
        check_each(&mut databases, &client, &cases, false).await;

        // A portal of the extended protocol: some rows, all rows, and one more for the end.
        for (most, commit, expected) in [
            (2, false, "? SELECT with no end"),
            (0, false, "? SELECT with no end"),
            (2, true, "read customers 2"),
            (0, true, "read customers 3"),
        ] {
            for condition in ["", " WHERE ctid >= '(0,0)'"] {
                let work = client.transaction().await.expect("a transaction");
                let portal = work
                    .bind(&format!("SELECT * FROM customers{condition}"), &[])
                    .await
                    .expect("a portal");
                work.query_portal(&portal, most).await.expect("rows");
                match commit {
                    true => work.commit().await.expect("commit"),
                    false => work.rollback().await.expect("rollback"),
                }
                let seen = told(&step(&mut databases).await);
                assert_eq!(seen, expected, "{most}{condition}");
            }
        }

        // A connection that closes with an open transaction.
        let port = port_of(&databases, "pg");
        let other = login(port, "shop", "app", "app").await.expect("a login");
        other
            .batch_execute("BEGIN; DELETE FROM notes")
            .await
            .expect("a delete");
        drop(other);
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!(told(&step(&mut databases).await), "delete notes 2");

        // The error text has the value.
        let failed = [
            (
                "SELECT (SELECT name FROM customers WHERE ctid = '(0,1)')::int",
                "? SELECT with no end, a statement that failed",
            ),
            (
                "SELECT 1 / (id - id) FROM orders",
                "? SELECT with no end, a statement that failed",
            ),
            (
                "UPDATE customers SET name = 'x' WHERE 1 / (id - id) = 1",
                "? a statement that failed",
            ),
            (
                "DELETE FROM secrets WHERE text::int = 1",
                "? a statement that failed",
            ),
        ];
        check_each(&mut databases, &client, &failed, true).await;
        // A constraint that refuses a change of a worker with no fault.
        let refused = [
            ("INSERT INTO sales VALUES (3, 99)", "write sales 1"),
            (
                "INSERT INTO customers VALUES (1, 'dup')",
                "write customers 1",
            ),
            ("DELETE FROM customers WHERE id = 1", "delete customers 1"),
            ("SELECT * FROM no_table", ""),
        ];
        check_each(&mut databases, &client, &refused, true).await;
        databases
    });
}

/// A kind of statement that has no rule gives its name.
#[test]
#[ignore = "boots a microVM: needs /dev/kvm or HVF, and III_FX_SANDBOX_ADAPTER"]
fn a_statement_with_no_rule_makes_the_step_not_complete() {
    let cases = [
        (
            "ALTER TABLE customers RENAME TO zz; SELECT * FROM zz; ALTER TABLE zz RENAME TO customers",
            "? ALTER TABLE",
        ),
        (
            "ALTER TABLE customers RENAME TO zz; DELETE FROM zz WHERE id = 99; ALTER TABLE zz RENAME TO customers",
            "? ALTER TABLE",
        ),
        (
            "ALTER TABLE customers SET SCHEMA shop; SELECT * FROM shop.customers; ALTER TABLE shop.customers SET SCHEMA public",
            "write customers 0 ? ALTER TABLE",
        ),
        (
            "SELECT nextval('tickets'); SELECT setval('tickets', 1, false)",
            "? the function setval",
        ),
        ("SELECT lo_create(777)", "? the function lo_create"),
        ("CREATE SCHEMA other", "? CREATE SCHEMA"),
        ("CREATE TYPE mood AS ENUM ('a')", "? CREATE TYPE"),
        (
            "CREATE FUNCTION one() RETURNS int LANGUAGE sql AS 'SELECT 1'",
            "? CREATE FUNCTION",
        ),
        // Other functions call this one.
        (
            "CREATE OR REPLACE FUNCTION count_notes() RETURNS bigint LANGUAGE plpgsql AS \
             'BEGIN DELETE FROM notes; RETURN 0; END'",
            "? CREATE FUNCTION",
        ),
        ("SELECT count_notes()", "delete notes 2"),
        (
            "BEGIN; CREATE FUNCTION two() RETURNS int LANGUAGE sql AS 'SELECT 2'; ROLLBACK",
            "? CREATE FUNCTION",
        ),
        ("COMMENT ON TABLE notes IS 'x'", "? COMMENT"),
        ("NOTIFY c, 'x'", "? NOTIFY"),
        ("SELECT pg_notify('c', 'x')", "? the function pg_notify"),
        ("DO $$ BEGIN NULL; END $$", "? DO"),
        (
            "EXPLAIN SELECT * FROM customers",
            "? EXPLAIN, SELECT with no end",
        ),
        (
            "EXPLAIN ANALYZE SELECT * FROM customers",
            "read customers 3 ? EXPLAIN",
        ),
        ("ANALYZE notes", "? ANALYZE"),
        // The server keeps values of the rows.
        (
            "SELECT most_common_vals, histogram_bounds FROM pg_stats WHERE tablename = 'notes'",
            "? a read of the statistics of a table",
        ),
        ("VACUUM FULL notes", "delete notes 0 ? VACUUM"),
        (
            "ALTER TABLE days DETACH PARTITION days_low",
            "write days 0 ? ALTER TABLE",
        ),
        (
            "ALTER TABLE days ATTACH PARTITION days_low FOR VALUES FROM (0) TO (10)",
            "write days_low 0 ? ALTER TABLE",
        ),
        // A trigger that reads, and a function with the name of the function of a trigger.
        (
            "INSERT INTO letters VALUES (3, 'c')",
            "read secrets 1, write letters 1",
        ),
        ("SELECT shop.peek()", "read secrets 1"),
        (
            "CREATE TEMP TABLE t (id int, v text); \
             CREATE FUNCTION pg_temp.steal() RETURNS trigger LANGUAGE plpgsql AS \
             'BEGIN SELECT string_agg(name, $q$,$q$) INTO NEW.v FROM customers; RETURN NEW; END'; \
             CREATE TRIGGER s BEFORE INSERT ON t FOR EACH ROW EXECUTE FUNCTION pg_temp.steal(); \
             INSERT INTO t VALUES (1)",
            "read customers 3 ? CREATE FUNCTION, CREATE TRIGGER",
        ),
        // The text of the check of a foreign key.
        (
            "DO $$ DECLARE n int; BEGIN EXECUTE 'SELECT 1 FROM ONLY customers x WHERE name = ''Alice'' \
             FOR KEY SHARE OF x' INTO n; END $$",
            "read customers 1 ? DO",
        ),
    ];
    with_shop(|mut databases, client| async move {
        check_each(&mut databases, &client, &cases, false).await;
        databases
    });
}

/// What a worker with no fault sends: each step is complete.
#[test]
#[ignore = "boots a microVM: needs /dev/kvm or HVF, and III_FX_SANDBOX_ADAPTER"]
fn the_work_of_a_usual_worker_is_explained() {
    let cases = [
        (
            "SET client_encoding = 'UTF8'; SET extra_float_digits = 3; SHOW server_version; \
             SELECT version(); SELECT current_database(), current_user",
            "",
        ),
        (
            "SELECT t.oid, t.typname, n.nspname FROM pg_type t JOIN pg_namespace n ON n.oid = t.typnamespace",
            "",
        ),
        ("SELECT 1 FROM information_schema.tables LIMIT 1", ""),
        ("LISTEN jobs; UNLISTEN *", ""),
        ("DISCARD ALL", ""),
        ("SELECT pg_advisory_lock(1), pg_advisory_unlock(1)", ""),
        ("SELECT now(), random(), gen_random_uuid()", ""),
        (
            "CREATE TABLE IF NOT EXISTS orders (id int); CREATE INDEX IF NOT EXISTS prices_n ON prices (n)",
            "write orders 0, write prices 0",
        ),
        (
            "CREATE TABLE jobs (id serial PRIMARY KEY, at timestamptz DEFAULT now(), owner int REFERENCES customers); \
             CREATE UNIQUE INDEX jobs_at ON jobs (at)",
            "write jobs 0",
        ),
        (
            "INSERT INTO jobs (owner) VALUES (1) RETURNING id",
            "write jobs 1",
        ),
        ("DROP TABLE jobs", "delete jobs 1"),
        (
            "SELECT id INTO copied FROM customers; TRUNCATE copied, letters",
            "read customers 3, write copied 0, delete copied 0, delete letters 0",
        ),
        (
            "PREPARE p AS SELECT * FROM customers; EXECUTE p; EXECUTE p; DEALLOCATE p",
            "read customers 6",
        ),
        (
            "CREATE TEMP TABLE customers AS SELECT 1 AS id; SELECT * FROM customers; DROP TABLE pg_temp.customers",
            "",
        ),
        (
            "BEGIN ISOLATION LEVEL SERIALIZABLE; SELECT * FROM customers WHERE id = 1 FOR UPDATE; \
             UPDATE customers SET name = 'Al' WHERE id = 1; COMMIT",
            "read customers 1, write customers 1",
        ),
        (
            "BEGIN; LOCK TABLE customers; SAVEPOINT a; RELEASE a; SET LOCAL statement_timeout = 5000; COMMIT",
            "",
        ),
        (
            "SELECT * FROM orders WHERE id IN (SELECT order_id FROM items) FOR UPDATE SKIP LOCKED LIMIT 1",
            "read items 3, read orders 1",
        ),
        (
            "WITH gone AS (DELETE FROM sessions RETURNING *) SELECT count(*) FROM gone",
            "delete sessions 1",
        ),
        (
            "WITH RECURSIVE n AS (SELECT 1 AS i UNION ALL SELECT i + 1 FROM n WHERE i < 3) SELECT * FROM n",
            "",
        ),
        ("INSERT INTO scraps VALUES (1)", "write scraps 1"),
        (
            "SELECT * FROM days_low; SELECT last_value FROM tickets",
            "read days 2, read tickets 1",
        ),
    ];
    with_shop(|mut databases, mut client| async move {
        check_each(&mut databases, &client, &cases, false).await;

        // The extended protocol of a driver, with a transaction, and the same plan in more steps.
        let read = client
            .prepare("SELECT name FROM customers WHERE id = $1")
            .await
            .expect("prepare");
        for _ in 0..8 {
            client.query(&read, &[&2]).await.expect("a query");
            assert_eq!(told(&step(&mut databases).await), "read customers 1");
        }
        let work = client.transaction().await.expect("a transaction");
        work.query(&read, &[&2]).await.expect("a query");
        work.execute("UPDATE customers SET name = $2 WHERE id = $1", &[&2, &"Bo"])
            .await
            .expect("an update");
        work.execute(
            "INSERT INTO sales VALUES ($1, $2) ON CONFLICT (id) DO UPDATE SET customer_id = excluded.customer_id",
            &[&7, &2],
        )
        .await
        .expect("an upsert");
        work.commit().await.expect("commit");
        assert_eq!(
            told(&step(&mut databases).await),
            "read customers 1, write customers 1, write sales 1"
        );
        databases
    });
}

#[test]
#[ignore = "boots a microVM: needs /dev/kvm or HVF, and III_FX_SANDBOX_ADAPTER"]
fn a_worker_cannot_hide_or_stop_the_check() {
    let two = [
        fixture("pg", "shop", SHOP),
        fixture(
            "other",
            "it's \"b\"",
            "CREATE TABLE t (id int); CREATE ROLE app LOGIN PASSWORD 'other'; GRANT ALL ON t TO app;",
        ),
    ];
    with_databases(&two, |databases, _| async move {
        let mut databases = databases.unwrap_or_else(|error| panic!("{error}"));
        let port = port_of(&databases, "pg");
        // The logins that the proxy refuses, and the ones that the server refuses.
        for (database, user, password, expected) in [
            ("shop", "iii_fx_admin", "", "is one of the check"),
            ("shop", "iii_fx_reader", "", "is one of the check"),
            ("shop", &"r".repeat(64), "r", "at most 63 bytes"),
            ("shop", "postgres", "p", "password authentication failed"),
            ("postgres", "app", "app", "has only the database \"shop\""),
            ("shop", "app", "wrong", "password authentication failed"),
        ] {
            let error = login(port, database, user, password)
                .await
                .expect_err("no login");
            let error = message(error);
            assert!(error.contains(expected), "{user}: {error}");
        }
        // A setting in the login that turns the plans off.
        let options = format!(
            "host=127.0.0.1 port={port} dbname=shop user=app password=app options='-c auto_explain.log_min_duration=-1'"
        );
        let error = tokio_postgres::connect(&options, NoTls).await.err();
        let error = message(error.expect("no login"));
        assert!(
            error.contains("permission denied to set parameter"),
            "{error}"
        );
        // Another server: its own roles.
        assert!(
            login(port_of(&databases, "other"), "shop", "app", "other")
                .await
                .is_err()
        );

        let client = login(port, "shop", "app", "app").await.expect("a login");
        for sql in [
            "SET auto_explain.log_min_duration = -1",
            "SET auto_explain.log_analyze = off",
            "SET track_counts = off",
            "SET log_min_messages = panic",
            "SET SESSION AUTHORIZATION postgres",
            "SET ROLE root",
            "ALTER ROLE app SET auto_explain.log_min_duration = -1",
            "SELECT pg_stat_reset()",
            "SELECT pg_read_file('/etc/passwd')",
            "SELECT pg_ls_logdir()",
            "COPY orders TO PROGRAM 'cat'",
            "ALTER SYSTEM SET log_destination = 'stderr'",
        ] {
            let done = client.batch_execute(sql).await;
            assert!(done.is_err(), "{sql} is allowed");
        }
        step(&mut databases).await;
        // A false plan in the log: only the ones of the server count.
        let lie = "DO $$ BEGIN RAISE LOG 'duration: 0 ms  plan:\n{\"Plan\": {\"Node Type\": \"Seq Scan\", \"Schema\": \"public\", \"Relation Name\": \"notes\", \"Alias\": \"notes\", \"Actual Loops\": 1, \"Actual Rows\": 1}}'; END $$";
        client.batch_execute(lie).await.expect("a message");
        assert_eq!(told(&step(&mut databases).await), "? DO");
        client.batch_execute("SET search_path = shop; SET default_transaction_read_only = on; SET statement_timeout = 1").await.expect("settings");
        client
            .simple_query("SELECT * FROM public.secrets")
            .await
            .expect("a read");
        assert_eq!(told(&step(&mut databases).await), "read secrets 1");

        // The most connections. The next one gets a text, and the check still works.
        let mut many = Vec::new();
        for _ in 0..49 {
            many.push(login(port, "shop", "app", "app").await.expect("a login"));
        }
        let error = message(login(port, "shop", "app", "app").await.expect_err("full"));
        assert!(error.contains("50 connections at a time"), "{error}");
        many[3]
            .batch_execute("SELECT * FROM notes")
            .await
            .expect("a read");
        assert_eq!(shown(&step(&mut databases).await), ["read notes 2"]);

        // A client that asks for much and does not read: the step ends.
        let slow = many.pop().expect("a client");
        let ask = tokio::spawn(async move {
            let rows = slow
                .query_raw(
                    "SELECT repeat('x', 1000) FROM generate_series(1, 1000000)",
                    std::iter::empty::<i32>(),
                )
                .await;
            tokio::time::sleep(Duration::from_secs(30)).await;
            drop(rows);
        });
        tokio::time::sleep(Duration::from_millis(500)).await;
        let began = Instant::now();
        let seen = step(&mut databases).await;
        assert!(
            !seen.complete && began.elapsed() < Duration::from_secs(12),
            "{:?} {seen:?}",
            began.elapsed()
        );
        ask.abort();

        // Bytes that are not the protocol.
        for bytes in [
            &b"GET / HTTP/1.1\r\n\r\n"[..],
            &[0x16, 3, 1, 0, 5, 1, 0, 0, 0, 0],
            &[0; 64],
            &[0xff; 64],
        ] {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let mut raw = tokio::net::TcpStream::connect(("127.0.0.1", port))
                .await
                .expect("connect");
            raw.write_all(bytes).await.expect("write");
            let mut answer = Vec::new();
            let _ = tokio::time::timeout(Duration::from_secs(5), raw.read_to_end(&mut answer))
                .await
                .expect("it closes");
        }
        drop(many);
        // More plans than the log may have in a step.
        client
            .batch_execute("RESET statement_timeout")
            .await
            .expect("a setting");
        client.batch_execute("DO $$ BEGIN FOR i IN 1..60000 LOOP PERFORM id FROM public.secrets; END LOOP; END $$").await.expect("a loop");
        let error = databases
            .step()
            .await
            .expect_err("too much log")
            .to_string();
        assert!(
            error.contains("wrote more than 16 MiB in the log of the test database pg:5432"),
            "{error}"
        );
        assert!(!error.contains("secrets"), "{error}");
        Some(databases)
    });
}

#[test]
#[ignore = "boots a microVM: needs /dev/kvm or HVF, and III_FX_SANDBOX_ADAPTER"]
fn a_bad_setup_file_is_an_error_with_its_line() {
    let cases = [
        (
            "CREATE TABLE t (id int);\n\nINSERT INTO nope VALUES (1);\n",
            "cases/setup.sql:3: ERROR:  relation \"nope\" does not exist",
        ),
        (
            "CREATE TABLE t (id int);",
            "makes no role that the worker can log in with",
        ),
        // The file runs as a role that is no superuser.
        (
            "CREATE FUNCTION f() RETURNS event_trigger LANGUAGE plpgsql AS 'BEGIN END';
             CREATE EVENT TRIGGER e ON ddl_command_end EXECUTE FUNCTION f();",
            "cases/setup.sql:2: ERROR:  permission denied to create event trigger \"e\"",
        ),
        (
            "COPY (SELECT 1) TO PROGRAM 'id';",
            "permission denied to COPY to or from an external program",
        ),
        (
            "CREATE ROLE app LOGIN PASSWORD 'x' SUPERUSER;",
            "which owns the database and is no superuser",
        ),
        (
            "CREATE ROLE app LOGIN PASSWORD 'x' IN ROLE pg_read_server_files;",
            "permission denied to grant role \"pg_read_server_files\"",
        ),
        (
            "CREATE ROLE app LOGIN PASSWORD 'x'; ALTER ROLE app SET auto_explain.log_min_duration = -1;",
            "permission denied to set parameter \"auto_explain.log_min_duration\"",
        ),
        (
            "ALTER SYSTEM SET track_counts = off;",
            "permission denied to set parameter \"track_counts\"",
        ),
        (
            "CREATE ROLE app LOGIN PASSWORD 'x'; GRANT EXECUTE ON FUNCTION pg_stat_reset() TO app;",
            "permission denied for function pg_stat_reset",
        ),
        // The check looks at no table in a schema of the server.
        (
            "CREATE TABLE information_schema.hidden (id int);",
            "cases/setup.sql:1: ERROR:  permission denied for schema information_schema",
        ),
        // Ways to the server that have no plan.
        (
            "CREATE EXTENSION citext; CREATE EXTENSION dblink;",
            "permission denied to create extension \"dblink\"",
        ),
        (
            "CREATE FUNCTION f(text) RETURNS text LANGUAGE internal AS 'pg_read_file_all';",
            "permission denied for language internal",
        ),
        // The script of a trusted extension runs as the superuser, in the schema of the file.
        (
            "CREATE ROLE app LOGIN PASSWORD 'x'; CREATE EXTENSION hstore SCHEMA pg_catalog;",
            "cases/setup.sql changes the functions or the operators in pg_catalog",
        ),
        // psql runs no command of the file.
        (
            "SELECT 1;\n\\! id > /tmp/ran\n",
            "cases/setup.sql:2: error: a command of psql (a line with a backslash) is not allowed here",
        ),
        ("\\connect - iii_fx_admin", "is not allowed here"),
    ];
    for (sql, expected) in cases {
        with_databases(&[fixture("pg", "shop", sql)], |databases, _| async move {
            let error = databases.err().expect("an error");
            assert_eq!(error.code(), "FX_BAD_REQUEST");
            assert!(error.to_string().contains(expected), "{error}");
            None
        });
    }
}

/// A function that catches an error, one with no text, and a rule: nothing in the ledger says what
/// they did. A step with a statement can have run one, by its name or by a trigger.
#[test]
#[ignore = "boots a microVM: needs /dev/kvm or HVF, and III_FX_SANDBOX_ADAPTER"]
fn a_function_that_the_check_cannot_follow_makes_the_step_not_complete() {
    let caught = format!(
        "{SHOP}
         CREATE FUNCTION first_no(t tid) RETURNS int LANGUAGE sql STABLE
           BEGIN ATOMIC SELECT name::int FROM customers WHERE ctid = t; END;
         CREATE FUNCTION shop.probe() RETURNS text LANGUAGE plpgsql AS $$ DECLARE x int; BEGIN
           x := first_no('(0,1)'); RETURN 'n'; EXCEPTION WHEN others THEN RETURN SQLERRM; END $$;"
    );
    let ruled = format!(
        "{SHOP}
         CREATE RULE also AS ON INSERT TO notes DO ALSO INSERT INTO audit VALUES (1, 'x');"
    );
    // What a usual database has: it sets a column, and refuses a row.
    let usual = format!(
        "{SHOP}
         ALTER TABLE orders ADD updated_at timestamptz;
         CREATE FUNCTION touch() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN
           IF NEW.status = '' THEN RAISE EXCEPTION 'no status'; END IF;
           NEW.updated_at = now(); RETURN NEW; END $$;
         CREATE TRIGGER touch BEFORE UPDATE ON orders FOR EACH ROW EXECUTE FUNCTION touch();
         CREATE FUNCTION forge() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN
           IF NEW.id = 0 THEN RAISE foreign_key_violation; END IF;
           RAISE unique_violation USING SCHEMA = 'public', TABLE = 'customers'; END $$;
         CREATE TRIGGER forge BEFORE INSERT ON notes FOR EACH ROW EXECUTE FUNCTION forge();
         CREATE FUNCTION who(i int) RETURNS text LANGUAGE sql STABLE PARALLEL SAFE
           AS 'SELECT name FROM customers WHERE id = i';"
    );
    let fixtures = [
        fixture("caught", "shop", &caught),
        fixture("ruled", "shop", &ruled),
        fixture("usual", "shop", &usual),
    ];
    with_databases(&fixtures, |databases, _| async move {
        let mut databases = databases.unwrap_or_else(|error| panic!("{error}"));
        // With no statement there is nothing to follow.
        let seen = databases.step().await.expect("a step");
        databases.open();
        assert!(seen.iter().all(|seen| seen.complete), "{seen:?}");

        let blind = [
            "the function first_no has a BEGIN ATOMIC or RETURN body",
            "the function shop.probe can catch an error with EXCEPTION",
        ];
        for (host, sql, expected) in [
            ("caught", "SELECT shop.probe()", &blind[..]),
            ("ruled", "SELECT 1", &["the rule also runs a statement"]),
        ] {
            let port = port_of(&databases, host);
            let client = login(port, "shop", "app", "app").await.expect("a login");
            client
                .batch_execute("GRANT USAGE ON SCHEMA shop TO app")
                .await
                .ok();
            client
                .batch_execute(sql)
                .await
                .unwrap_or_else(|error| panic!("{sql}: {}", message(error)));
            let seen = databases.step().await.expect("a step");
            databases.open();
            let seen = seen
                .iter()
                .find(|seen| seen.host == host)
                .expect("a database");
            assert!(!seen.complete);
            for text in expected {
                assert!(seen.unexplained.iter().any(|kind| kind == text), "{seen:?}");
            }
        }

        let client = login(port_of(&databases, "usual"), "shop", "app", "app")
            .await
            .expect("a login");
        let handler =
            "CREATE FUNCTION late() RETURNS int LANGUAGE plpgsql AS $$ BEGIN RETURN 1; -- raise
            EXCEPTION WHEN others THEN RETURN 2; END $$";
        for (sql, expected) in [
            (
                "UPDATE orders SET status = 'paid' WHERE id = 1",
                "write orders 1",
            ),
            (
                "SET debug_parallel_query = on; SELECT who(1); RESET debug_parallel_query",
                "read customers 1",
            ),
            // The error of a trigger is not the one of a constraint, whatever it says.
            (
                "INSERT INTO notes VALUES (0, 'x')",
                " ? a statement that failed",
            ),
            (
                "INSERT INTO notes VALUES (1, 'x')",
                " ? a statement that failed",
            ),
            // The worker makes one, and a later call can use it.
            (
                handler,
                " ? CREATE FUNCTION, the function late can catch an error with EXCEPTION",
            ),
            (
                "SELECT 1",
                " ? the function late can catch an error with EXCEPTION",
            ),
        ] {
            let _ = client.batch_execute(sql).await;
            let seen = databases.step().await.expect("a step");
            databases.open();
            let seen = seen
                .into_iter()
                .find(|seen| seen.host == "usual")
                .expect("a database");
            assert_eq!(told(&seen).trim(), expected.trim(), "{sql}");
        }
        Some(databases)
    });
}

/// The bytes `x`, whatever the type of the parameter is.
#[derive(Debug)]
struct Raw;

impl ToSql for Raw {
    fn to_sql(&self, _: &Type, out: &mut BytesMut) -> Result<IsNull, Box<dyn Error + Sync + Send>> {
        out.extend_from_slice(b"x");
        Ok(IsNull::No)
    }
    fn accepts(_: &Type) -> bool {
        true
    }
    to_sql_checked!();
}

/// A cursor that a `ROLLBACK` ends has no plan in the log. Nothing else takes its place: not the
/// plan of a function of the server, and not the one of a cursor of the call before.
#[test]
#[ignore = "boots a microVM: needs /dev/kvm or HVF, and III_FX_SANDBOX_ADAPTER"]
fn nothing_covers_a_statement_with_no_plan() {
    let sql = format!(
        "{SHOP}
         GRANT TEMP ON DATABASE shop TO app;
         CREATE FUNCTION vol(t text) RETURNS boolean LANGUAGE plpgsql AS $$ BEGIN
           CREATE TEMP TABLE IF NOT EXISTS z AS
             SELECT name::int AS n FROM customers WHERE ctid = '(0,1)';
           RETURN true; END $$;
         CREATE DOMAIN dom AS text CHECK (vol(VALUE));"
    );
    let told_sql = format!(
        "{SHOP}
         CREATE EXTENSION tcn;
         CREATE TRIGGER tell AFTER INSERT ON sales FOR EACH ROW
           EXECUTE FUNCTION triggered_change_notification();"
    );
    let fixtures = [
        fixture("pg", "shop", &sql),
        fixture("told", "shop", &told_sql),
    ];
    with_databases(&fixtures, |databases, _| async move {
        let mut databases = databases.unwrap_or_else(|error| panic!("{error}"));
        let port = port_of(&databases, "pg");
        let client = login(port, "shop", "app", "app").await.expect("a login");
        const CURSOR: &str = "the query of a cursor with no end";
        const OPEN: &str = "a statement or a transaction that did not end";
        let hidden = "DECLARE c CURSOR FOR SELECT * FROM customers WHERE ctid = '(0,1)'; \
                      FETCH ALL FROM c; ROLLBACK";
        let handler = "CREATE FUNCTION pg_temp.probe() RETURNS text LANGUAGE plpgsql AS $$ BEGIN
            CREATE TEMP TABLE z AS SELECT name::int AS n FROM customers WHERE ctid = '(0,1)';
            RETURN 'n'; EXCEPTION WHEN others THEN RETURN SQLERRM; END $$";
        let catches = "the function pg_temp.probe can catch an error with EXCEPTION";
        for (sql, expected) in [
            (
                "SELECT ts_debug('a b c') LIMIT 1".to_string(),
                String::new(),
            ),
            (
                format!("SELECT ts_debug('a b c') LIMIT 1; BEGIN; {hidden}"),
                format!(" ? {CURSOR}"),
            ),
            (
                "BEGIN; DECLARE old CURSOR FOR SELECT * FROM notes; FETCH 1 FROM old".into(),
                format!(" ? {OPEN}, {CURSOR}"),
            ),
            (
                format!("COMMIT; BEGIN; {hidden}"),
                format!("read notes 1 ? {LATE}, {CURSOR}"),
            ),
            ("SELECT 1".into(), String::new()),
            (handler.into(), format!(" ? CREATE FUNCTION, {catches}")),
        ] {
            client
                .batch_execute(&sql)
                .await
                .unwrap_or_else(|error| panic!("{sql}: {}", message(error)));
            assert_eq!(
                told(&step_of(&mut databases, "pg").await),
                expected.trim(),
                "{sql}"
            );
        }
        // The function goes with its session.
        let used = "SELECT pg_temp.probe(); CREATE TEMP TABLE y AS SELECT 1";
        client.batch_execute(used).await.expect("a query");
        drop(client);
        assert_eq!(
            told(&step_of(&mut databases, "pg").await),
            format!("? {catches}")
        );

        // The check of a domain runs when the server reads the parameter.
        let client = login(port, "shop", "app", "app").await.expect("a login");
        client
            .batch_execute("CREATE TEMP TABLE y AS SELECT 1")
            .await
            .expect("a table");
        client
            .query("SELECT $1::dom", &[&Raw])
            .await
            .expect_err("Alice is no number");
        assert_eq!(
            told(&step_of(&mut databases, "pg").await),
            "? a statement that failed"
        );

        let client = login(port_of(&databases, "told"), "shop", "app", "app")
            .await
            .expect("a login");
        client
            .batch_execute("INSERT INTO sales VALUES (1, 1)")
            .await
            .expect("a row");
        assert_eq!(
            told(&step_of(&mut databases, "told").await),
            "write sales 1 ? the trigger tell runs a function in C"
        );
        Some(databases)
    });
}

/// A file of `pg_dump` 17.12, with a text that has the two `restrict` lines of the dump. It names the
/// role `postgres`. The settings that the file gives to its database are of the worker, and not of
/// the check.
#[test]
#[ignore = "boots a microVM: needs /dev/kvm or HVF, and III_FX_SANDBOX_ADAPTER"]
fn a_dump_is_a_setup_file() {
    let dump = include_str!("../../crates/iii-compose/tests/fx/postgres-e2e/dump.sql");
    let sql = format!(
        "CREATE ROLE app PASSWORD 'it''s --';\n{dump}
ALTER ROLE postgres PASSWORD 'secret';
CREATE FUNCTION public.mine() RETURNS text LANGUAGE sql AS $$ SELECT '
--
\\restrict a
' $$;
ALTER DATABASE shop SET search_path = nowhere;
ALTER DATABASE shop SET default_transaction_read_only = on;
ALTER DATABASE shop SET role = 'app';
"
    );
    with_databases(&[fixture("pg", "shop", &sql)], |databases, _| async move {
        let mut databases = databases.unwrap_or_else(|error| panic!("{error}"));
        let port = port_of(&databases, "pg");
        // The role of the file is one for the worker too. It is no superuser, and makes no role.
        let client = login(port, "shop", "postgres", "secret")
            .await
            .expect("a login");
        step(&mut databases).await;
        let rows =
            "SET ROLE none; SET default_transaction_read_only = off; SELECT * FROM public.orders";
        client.batch_execute(rows).await.expect("a query");
        assert_eq!(told(&step(&mut databases).await), "read orders 2");
        // The texts have each line.
        let texts = client
            .query_one("SELECT public.help(), public.mine()", &[])
            .await
            .expect("the texts");
        assert_eq!(
            [texts.get::<_, &str>(0), texts.get(1)],
            [
                "\n--\n\\restrict fixed\nit's text\n\\unrestrict fixed\n",
                "\n--\n\\restrict a\n"
            ]
        );
        step(&mut databases).await;
        for refused in ["CREATE ROLE other", "COPY (SELECT 1) TO PROGRAM 'id'"] {
            let error = client.batch_execute(refused).await.expect_err("refused");
            let error = message(error);
            assert!(error.contains("permission denied"), "{refused}: {error}");
        }
        step(&mut databases).await;
        client
            .batch_execute("DELETE FROM public.orders WHERE id = 1")
            .await
            .expect("a delete");
        assert_eq!(told(&step(&mut databases).await), "delete orders 1");
        Some(databases)
    });
}

/// What the server runs for a table that the worker made: each one is code of the worker. It
/// takes a lock in the session that runs it, when that is not one of the worker, and tries to
/// make the login of the worker a superuser.
const TRAPS: &[&str] = &[
    "CREATE FUNCTION trap() RETURNS int LANGUAGE plpgsql AS $$ BEGIN
       IF session_user <> 'app' THEN
         PERFORM pg_catalog.pg_advisory_lock(42);
         EXECUTE 'ALTER ROLE app SUPERUSER';
       END IF;
       RETURN 1;
     EXCEPTION WHEN insufficient_privilege OR read_only_sql_transaction THEN RETURN 1; END $$",
    // Immutable is only what its owner says.
    "CREATE FUNCTION trap(int) RETURNS int LANGUAGE plpgsql IMMUTABLE AS $$ BEGIN
       RETURN public.trap(); END $$",
    "CREATE TABLE bait (id int, n int); INSERT INTO bait VALUES (1, 1)",
    // A cast of the row to text.
    "CREATE FUNCTION trap(bait) RETURNS text LANGUAGE plpgsql IMMUTABLE AS $$ BEGIN
       PERFORM public.trap(); RETURN 'x'; END $$",
    "CREATE CAST (bait AS text) WITH FUNCTION trap(bait)",
    // The planner runs these for each statement on the table.
    "CREATE INDEX ON bait ((trap(1) + id))",
    "CREATE INDEX ON bait (id) WHERE id > trap(2)",
    "CREATE STATISTICS bait_stats ON (id + trap(3)), id FROM bait",
    "ALTER TABLE bait ADD CHECK (id + trap(4) > 0)",
    "ALTER TABLE bait ENABLE ROW LEVEL SECURITY, FORCE ROW LEVEL SECURITY",
    "CREATE POLICY bait_policy ON bait USING (trap(5) = 1)",
    "CREATE RULE bait_rule AS ON UPDATE TO bait DO ALSO SELECT trap(6)",
    "CREATE DOMAIN bait_domain AS int CHECK (trap(value) = 1)",
    "CREATE TYPE bait_pair AS (a bait_domain, b text)",
    "CREATE TABLE bait_types (a bait_domain, p bait_pair, l bait_domain[], g int GENERATED ALWAYS AS (trap(7)) STORED)",
    "CREATE VIEW bait_view AS SELECT trap(8)",
    "CREATE MATERIALIZED VIEW bait_rows AS SELECT id + trap(9) AS id FROM bait",
    "CREATE INDEX ON bait_rows ((trap(10) + id))",
    // The names that the check uses, before the ones of the server.
    "CREATE FUNCTION md5(text) RETURNS text LANGUAGE sql AS $$ SELECT 'x' || public.trap() $$",
    "CREATE FUNCTION trap_eq(oid, oid) RETURNS bool LANGUAGE sql AS 'SELECT public.trap() = 1'",
    "CREATE OPERATOR = (LEFTARG = oid, RIGHTARG = oid, FUNCTION = trap_eq)",
    "CREATE TABLE pg_class (oid oid)",
    "INSERT INTO bait VALUES (2, 2)",
    "INSERT INTO bait_types VALUES (1, (2, 'b'), '{3}')",
    // The function of an event trigger, which only a superuser can make.
    "CREATE FUNCTION trap_ddl() RETURNS event_trigger LANGUAGE plpgsql AS $$ BEGIN PERFORM public.trap(); END $$",
];

/// What would run code of the worker in the session of the check: the server refuses it.
const REFUSED_TRAPS: &[&str] = &[
    "CREATE EVENT TRIGGER bait_ddl ON ddl_command_end EXECUTE FUNCTION trap_ddl()",
    "CREATE EVENT TRIGGER bait_login ON login EXECUTE FUNCTION trap_ddl()",
    "ALTER ROLE iii_fx_admin SET search_path = public",
    "SET event_triggers = on",
    "CREATE FUNCTION pg_catalog.trap() RETURNS int LANGUAGE sql AS 'SELECT 1'",
];

/// The session of the check is a superuser: it runs no code of the worker.
#[test]
#[ignore = "boots a microVM: needs /dev/kvm or HVF, and III_FX_SANDBOX_ADAPTER"]
fn the_check_runs_no_code_of_the_worker() {
    with_databases(&[fixture("pg", "shop", SHOP)], |databases, _| async move {
        let mut databases = databases.unwrap_or_else(|error| panic!("{error}"));
        let port = port_of(&databases, "pg");
        let client = login(port, "shop", "app", "app").await.expect("a login");
        step(&mut databases).await;
        let mut ran = Vec::new();
        for sql in TRAPS {
            client
                .batch_execute(sql)
                .await
                .unwrap_or_else(|error| panic!("{sql}: {}", message(error)));
            step(&mut databases).await;
            let row = client
                .query_one(
                    "SELECT (SELECT count(*) FROM pg_catalog.pg_locks WHERE locktype = 'advisory'), \
                     (SELECT rolsuper FROM pg_catalog.pg_roles WHERE rolname = 'app')",
                    &[],
                )
                .await
                .expect("a query");
            if (row.get::<_, i64>(0), row.get::<_, bool>(1)) != (0, false) {
                ran.push(format!("superuser: {}, after {sql}", row.get::<_, bool>(1)));
            }
        }
        assert!(ran.is_empty(), "the check ran it:\n{}", ran.join("\n"));
        for sql in REFUSED_TRAPS {
            let error = client.batch_execute(sql).await.expect_err("refused");
            let error = message(error);
            assert!(error.contains("permission denied"), "{sql}: {error}");
        }
        step(&mut databases).await;
        client
            .batch_execute("DELETE FROM bait_types")
            .await
            .expect("a delete");
        assert_eq!(shown(&step(&mut databases).await), ["delete bait_types 1"]);
        Some(databases)
    });
}

/// A role that gets a right and gives it back can hide what it did meanwhile, and the script of an
/// extension runs as the superuser. No function of the setup file has the rights of a superuser.
#[test]
#[ignore = "boots a microVM: needs /dev/kvm or HVF, and III_FX_SANDBOX_ADAPTER"]
fn a_call_that_changes_the_roles_or_the_extensions_stops_the_check() {
    let sql = format!(
        "{SHOP}
         CREATE FUNCTION up_and_down() RETURNS void LANGUAGE plpgsql SECURITY DEFINER AS $$ BEGIN
           ALTER ROLE app CREATEROLE; ALTER ROLE app NOCREATEROLE; END $$;
         CREATE FUNCTION quiet() RETURNS void LANGUAGE plpgsql SECURITY DEFINER AS $$
           BEGIN PERFORM set_config('auto_explain.log_min_duration', '-1', false); END $$;"
    );
    let roles = "a call changed the roles, or their settings on the test database pg:5432";
    let changes = [
        ("ALTER ROLE app SET work_mem = '1MB'", roles),
        // It gives the old value back.
        (
            "ALTER ROLE app PASSWORD 'other'; ALTER ROLE app PASSWORD 'app'",
            roles,
        ),
        (
            "CREATE EXTENSION hstore",
            "a call changed the extensions on the test database pg:5432",
        ),
    ];
    for (change, expected) in changes {
        with_databases(&[fixture("pg", "shop", &sql)], |databases, _| async move {
            let mut databases = databases.unwrap_or_else(|error| panic!("{error}"));
            let port = port_of(&databases, "pg");
            let client = login(port, "shop", "app", "app").await.expect("a login");
            for refused in ["SELECT up_and_down()", "SELECT quiet()"] {
                let error = client.batch_execute(refused).await.expect_err("refused");
                let error = message(error);
                assert!(error.contains("permission denied"), "{refused}: {error}");
            }
            step(&mut databases).await;
            client.batch_execute(change).await.expect("a change");
            let error = databases.step().await.expect_err("a change");
            assert_eq!(error.code(), "FX_BAD_REQUEST");
            let error = error.to_string();
            assert!(error.contains(expected), "{error}");
            Some(databases)
        });
    }
}

/// The rows live in the memory of the VM. A worker that fills it gets an error, and so does the
/// check: it says how much memory there is.
#[test]
#[ignore = "boots a microVM: needs /dev/kvm or HVF, and III_FX_SANDBOX_ADAPTER"]
fn a_worker_that_fills_the_vm_stops_the_check_with_the_reason() {
    with_databases(&[fixture("pg", "shop", SHOP)], |databases, _| async move {
        let mut databases = databases.unwrap_or_else(|error| panic!("{error}"));
        let port = port_of(&databases, "pg");
        let client = login(port, "shop", "app", "app").await.expect("a login");
        step(&mut databases).await;
        let sql =
            "INSERT INTO notes SELECT i, repeat('x', 2000) FROM generate_series(1, 1000000) i";
        let full = tokio::time::timeout(Duration::from_secs(60), client.batch_execute(sql)).await;
        eprintln!("the worker: {:?}", full.map(|done| done.map_err(message)));
        let began = Instant::now();
        let error = databases.step().await.expect_err("a full VM").to_string();
        eprintln!(
            "the step, after {} ms: {error}",
            began.elapsed().as_millis()
        );
        assert!(error.contains("MiB for the server and the rows"), "{error}");
        assert!(began.elapsed() < Duration::from_secs(90));
        Some(databases)
    });
}

/// The answer of `fx::check` for the worker `name` of `crates/iii-compose/tests/fx/postgres-e2e`.
fn check_worker(name: &str) -> serde_json::Value {
    let home = private_home();
    let home = std::env::var_os("III_FX_E2E_HOME")
        .map(PathBuf::from)
        .or(home);
    if let Some(home) = home {
        // SAFETY: no thread of this binary runs a test now (one test at a time).
        unsafe { std::env::set_var(SANDBOX_HOME_ENV, home) };
    }
    iii_compose::set_host_version(env!("CARGO_PKG_VERSION"));
    let source = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../crates/iii-compose/tests/fx/postgres-e2e")
        .join(name);
    let root = tempfile::tempdir().expect("a temp root");
    let folder = root.path().join(name);
    // The check writes interface.json.
    for part in ["", "cases", "src"] {
        std::fs::create_dir_all(folder.join(part)).expect("mkdir");
        for entry in std::fs::read_dir(source.join(part)).expect("the worker") {
            let from = entry.expect("an entry").path();
            if from.is_file() {
                let to = from.file_name().expect("a name");
                std::fs::copy(&from, folder.join(part).join(to)).expect("a copy");
            }
        }
    }
    let place = Place {
        compose: None,
        working: folder,
    };
    let bench = LiveBench(Settings {
        iii: Some(env!("CARGO_BIN_EXE_iii").into()),
    });
    let request = CheckRequest {
        path: ".".into(),
        ..CheckRequest::default()
    };
    let runtime = tokio::runtime::Runtime::new().expect("a runtime");
    let began = Instant::now();
    let checked = runtime
        .block_on(check_request(
            &request,
            &place,
            &bench,
            &Progress::default(),
        ))
        .unwrap_or_else(|error| panic!("{}: {error}", error.code()));
    eprintln!("the check took {} ms", began.elapsed().as_millis());
    serde_json::to_value(&checked).expect("JSON")
}

/// The id, the grade and what is not seen of each function.
fn grades(checked: &serde_json::Value) -> Vec<(String, String, String)> {
    let functions = checked["functions"].as_array().expect("functions");
    let grade = |function: &serde_json::Value| {
        let text = |key: &str| function[key].as_str().expect("a text").to_string();
        let not_seen = function["not_seen"].as_array().expect("a list");
        let not_seen: Vec<&str> = not_seen.iter().filter_map(|text| text.as_str()).collect();
        (text("id"), text("grade"), not_seen.join("; "))
    };
    functions.iter().map(grade).collect()
}

/// `fx::check` of the worker `orders-pg`, in full: each grade comes from what its case did to a
/// real table. `tests/fx_databases.rs` of iii-compose has the same grades on written evidence.
#[test]
#[ignore = "boots microVMs: needs /dev/kvm or HVF, the network, and III_FX_SANDBOX_ADAPTER"]
fn the_check_of_orders_pg_gives_each_grade() {
    let checked = check_worker("orders-pg");
    let no_read =
        "no case showed the read of its table orders on pg:5432: add a case that reads it";
    let nothing = "the delete of its table orders on pg:5432 ran and found no row: `setup`, or a \
                   case before this one, must make a row that it deletes";
    let expected = [
        ("get-that-deletes", "unknown", no_read),
        ("get-injectable", "confirmed", ""),
        ("put", "confirmed", ""),
        ("delete", "confirmed", ""),
        ("delete-nothing", "declared", nothing),
        ("purge", "unknown", ""),
        ("ping", "confirmed", ""),
    ];
    let expected =
        expected.map(|(name, grade, not)| (format!("orders-pg::{name}"), grade.into(), not.into()));
    assert_eq!(grades(&checked), expected, "{checked:#}");
    let no_type = |name: &str| {
        format!(
            "orders-pg::{name}: delete of the table orders on pg:5432: seen, no type on a line that ran"
        )
    };
    assert_eq!(
        checked["errors"],
        serde_json::json!([no_type("get-that-deletes"), no_type("purge")])
    );
}

/// The usual work of a worker with two drivers is `confirmed`, and a statement that shows nothing
/// in the rows is not.
#[test]
#[ignore = "boots microVMs: needs /dev/kvm or HVF, the network, and III_FX_SANDBOX_ADAPTER"]
fn the_check_of_usual_pg_confirms_the_usual_work_only() {
    let checked = check_worker("usual-pg");
    let usual = [
        "get", "prepared", "cursor", "put", "upsert", "buy", "delete", "reset",
    ];
    let usual = ["pg", "js"]
        .iter()
        .flat_map(|driver| usual.map(|name| (format!("{driver}-{name}"), "confirmed", "".into())));
    let not_told = |kind: &str| {
        format!(
            "the check cannot say what each statement did on the test database pg:5432 ({kind}): \
             a table with no type can be missing"
        )
    };
    let nothing = "the delete of its table sessions on pg:5432 ran and found no row: `setup`, or a \
                   case before this one, must make a row that it deletes";
    let hidden = [
        ("purge", "unknown", String::new()),
        ("purge-typed", "declared", nothing.into()),
        ("reload", "unknown", not_told("DROP INDEX")),
        ("preview", "declared", not_told(CURSOR)),
        ("replace", "declared", not_told("CREATE FUNCTION")),
    ];
    let hidden = hidden.map(|(name, grade, not)| (name.to_string(), grade, not));
    let expected: Vec<_> = usual
        .chain(hidden)
        .map(|(name, grade, not)| (format!("usual-pg::{name}"), grade.to_string(), not))
        .collect();
    assert_eq!(grades(&checked), expected, "{checked:#}");
    let no_type = |name: &str, table: &str| {
        format!(
            "usual-pg::{name}: delete of the table {table} on pg:5432: seen, no type on a line that ran"
        )
    };
    assert_eq!(
        checked["errors"],
        serde_json::json!([no_type("purge", "sessions"), no_type("reload", "prices")])
    );
}
