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

use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use futures_util::{SinkExt, TryStreamExt};
use iii_compose::fx::boundary::Boundary;
use iii_compose::fx::error::FxError;
use iii_compose::fx::live::{SANDBOX_HOME_ENV, Settings};
use iii_compose::fx::mocks::Destination;
use iii_compose::fx::postgres::Fixture;
use iii_compose::fx::postgres::server::{Databases, IMAGE, IMAGE_KEY};
use iii_compose::fx::report::Progress;
use iii_compose::fx::run::DbSeen;
use iii_compose::fx::stack::{ADAPTER_ENV, Options, Sandbox, Stack};
use iii_compose::fx::{CheckRequest, LiveBench, Place, check_request};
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

CREATE EXTENSION citext;
CREATE TYPE span AS RANGE (subtype = int4);

CREATE ROLE app LOGIN PASSWORD 'app';
CREATE ROLE root LOGIN PASSWORD 'root' SUPERUSER;
CREATE ROLE member LOGIN PASSWORD 'member' IN ROLE root;
GRANT ALL ON SCHEMA public, shop TO app;
GRANT ALL ON ALL TABLES IN SCHEMA public, shop TO app;
GRANT ALL ON ALL SEQUENCES IN SCHEMA public, shop TO app;
ALTER TABLE notes OWNER TO app;
"#;

fn fixture(host: &str, database: &str, sql: &str) -> Fixture {
    Fixture {
        destination: Destination {
            host: host.into(),
            port: 5432,
        },
        database: database.into(),
        setup: "cases/setup.sql".into(),
        sql: sql.into(),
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
        // A jail has no user for Postgres.
        stack.set_boundary(Boundary::Jail);
        let refused = Databases::start(&stack, fixtures, &Progress::default()).await;
        let refused = refused.err().expect("no jail").to_string();
        assert!(refused.contains("need a VM"), "{refused}");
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

/// A step as text: `read orders 2`, one for each table.
fn shown(seen: &DbSeen) -> Vec<String> {
    let table = |t: &iii_compose::fx::run::DbTable| format!("{} {} {}", t.access, t.table, t.rows);
    seen.tables.iter().map(table).collect()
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

fn message(error: tokio_postgres::Error) -> String {
    error
        .as_db_error()
        .map_or_else(|| error.to_string(), |error| error.message().to_string())
}

#[test]
#[ignore = "boots a microVM: needs /dev/kvm or HVF, and III_FX_SANDBOX_ADAPTER"]
fn a_step_says_what_each_statement_did() {
    // The simple protocol (more than one statement in a text), one step each.
    let table: &[(&str, &[&str])] = &[
        ("SELECT 1", &[]),
        ("SELECT * FROM orders WHERE id = 1", &["read orders 1"]),
        ("SELECT * FROM orders WHERE id = 99", &["read orders 0"]),
        ("SELECT * FROM open_orders", &["read orders 2"]),
        (
            "SELECT count(*) FROM \"Mixed Case\"",
            &["read Mixed Case 1"],
        ),
        ("SELECT * FROM shop.stock", &["read shop.stock 2"]),
        ("SELECT * FROM days WHERE day < 10", &["read days 2"]),
        (
            "SELECT * FROM orders o WHERE EXISTS (SELECT FROM items i WHERE i.order_id = o.id)",
            &["read items 3", "read orders 5"],
        ),
        ("SELECT count_notes()", &["read notes 2"]),
        (
            "CREATE MATERIALIZED VIEW totals AS SELECT count(*) AS n FROM notes",
            &["read notes 2", "write totals 1"],
        ),
        (
            "REFRESH MATERIALIZED VIEW totals",
            &["read notes 2", "write totals 1"],
        ),
        (
            "CREATE TEMP TABLE t AS SELECT * FROM notes; SELECT * FROM t; DROP TABLE t",
            &["read notes 2"],
        ),
        // Writes.
        (
            "INSERT INTO orders (status) VALUES ('new')",
            &["write orders 1"],
        ),
        ("INSERT INTO items VALUES (4, 3, 'cap')", &["write items 1"]),
        ("SELECT add_note('n')", &["write notes 1"]),
        ("UPDATE orders SET status = 'x' WHERE id = 99", &[]),
        (
            "UPDATE orders SET status = 'x' WHERE id = 5",
            &["write orders 1"],
        ),
        (
            "UPDATE orders SET status = i.name FROM items i WHERE i.order_id = orders.id AND i.id = 3",
            &["read items 1", "write orders 1"],
        ),
        (
            "WITH new AS (INSERT INTO notes VALUES (5, 'c') RETURNING id) SELECT id FROM new",
            &["write notes 1"],
        ),
        (
            "UPDATE shop.stock SET n = 6 WHERE id = 1",
            &["write audit 1", "write shop.stock 1"],
        ),
        ("INSERT INTO days VALUES (12, 1)", &["write days 1"]),
        (
            "INSERT INTO notes SELECT id, text FROM secrets",
            &["read secrets 1", "write notes 1"],
        ),
        ("SELECT nextval('tickets')", &["write tickets 0"]),
        ("SELECT nextval('orders_id_seq')", &["write orders 0"]),
        ("CREATE TABLE extra (id int)", &["write extra 0"]),
        ("ALTER TABLE notes ADD COLUMN more int", &["write notes 0"]),
        ("CREATE INDEX ON notes (id)", &["write notes 0"]),
        // The name of a schema of the server, in a name of the worker.
        (
            "CREATE TABLE \"pg_toast.x\" (id int); INSERT INTO \"pg_toast.x\" VALUES (1)",
            &["write public.pg_toast.x 1"],
        ),
        (
            "DELETE FROM \"pg_toast.x\"",
            &["delete public.pg_toast.x 1"],
        ),
        // Deletes.
        ("DELETE FROM items WHERE name = 'none'", &[]),
        ("DELETE FROM items WHERE id = 4", &["delete items 1"]),
        (
            "DELETE FROM orders USING secrets s WHERE orders.id = s.id + 5",
            &["read secrets 1", "delete orders 1"],
        ),
        ("DELETE FROM days WHERE day = 12", &["delete days 1"]),
        (
            "INSERT INTO secrets VALUES (7, 'y'); DELETE FROM secrets WHERE id = 7",
            &["write secrets 1", "delete secrets 1"],
        ),
        (
            "BEGIN; DELETE FROM secrets; ROLLBACK",
            &["delete secrets 1"],
        ),
        ("TRUNCATE audit", &["delete audit 1"]),
        ("TRUNCATE audit", &["delete audit 0"]),
        ("DROP TABLE extra", &["delete extra 0"]),
        (
            "SELECT * FROM orders; DELETE FROM notes",
            &["read orders 5", "delete notes 5"],
        ),
    ];
    with_databases(&[fixture("pg", "shop", SHOP)], |databases, _| async move {
        let mut databases = databases.unwrap_or_else(|error| panic!("{error}"));
        let port = port_of(&databases, "pg");
        let client = login(port, "shop", "app", "app").await.expect("a login");
        step(&mut databases).await;
        let mut wrong = Vec::new();
        for (sql, expected) in table {
            client
                .simple_query(sql)
                .await
                .unwrap_or_else(|error| panic!("{sql}: {}", message(error)));
            let seen = step(&mut databases).await;
            if shown(&seen) != *expected || !seen.reads_complete || seen.statements == 0 {
                wrong.push(format!("{sql}\n  {expected:?}\n  {seen:?}"));
            }
        }
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));

        // A large object is in a table of the catalog, and no plan names it.
        for (sql, expected) in [
            (
                "SELECT lo_from_bytea(4242, 'x')",
                "write pg_catalog.pg_largeobject 1",
            ),
            (
                "SELECT lo_unlink(4242)",
                "delete pg_catalog.pg_largeobject 1",
            ),
        ] {
            client.simple_query(sql).await.expect(sql);
            let seen = step(&mut databases).await;
            assert_eq!(
                (shown(&seen), seen.reads_complete),
                (vec![expected.into()], false)
            );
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
            (shown(&seen), seen.statements, seen.reads_complete),
            (vec!["read orders 2".into()], 2, true)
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
        let seen = step(&mut databases).await;
        assert_eq!(
            (shown(&seen), seen.reads_complete),
            (vec!["write items 2".into()], true)
        );
        for copy in [
            "COPY secrets TO STDOUT",
            "COPY (SELECT * FROM secrets) TO STDOUT",
        ] {
            let rows = client.copy_out(copy).await.expect("copy out");
            let rows: Vec<bytes::Bytes> = rows.try_collect().await.expect("rows");
            assert_eq!(rows.len(), 1);
            let seen = step(&mut databases).await;
            assert_eq!(
                (shown(&seen), seen.reads_complete),
                (vec!["read secrets 1".into()], true),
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

        // An open transaction shows its change when it ends; a step says that it is open.
        client
            .batch_execute("BEGIN; DELETE FROM secrets")
            .await
            .expect("open");
        let seen = step(&mut databases).await;
        assert!(!seen.reads_complete, "{seen:?}");
        client.batch_execute("COMMIT").await.expect("commit");
        let seen = step(&mut databases).await;
        assert_eq!(
            (shown(&seen), seen.reads_complete),
            (vec!["delete secrets 1".into()], true)
        );

        // A statement that fails after it read: no plan, so the reads are not complete.
        client
            .batch_execute("SELECT 1 / (id - id) FROM orders")
            .await
            .expect_err("a division by zero");
        let seen = step(&mut databases).await;
        assert!(!seen.reads_complete, "{seen:?}");
        client
            .batch_execute("SELECT * FROM no_table")
            .await
            .expect_err("no table");
        let seen = step(&mut databases).await;
        assert_eq!(
            (seen.tables.len(), seen.statements, seen.reads_complete),
            (0, 1, true)
        );

        // A statement that runs on after its caller, and a cancel from another connection.
        let cancel = other.cancel_token();
        let sleeping =
            tokio::spawn(async move { other.batch_execute("SELECT pg_sleep(60)").await });
        tokio::time::sleep(Duration::from_millis(300)).await;
        let began = Instant::now();
        let seen = step(&mut databases).await;
        assert!(
            !seen.reads_complete && began.elapsed() < Duration::from_secs(8),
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
            ("shop", "root", "root", "can hide what it does"),
            ("shop", "member", "member", "can hide what it does"),
            ("shop", "postgres", "", "can hide what it does"),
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
        // A false plan in the log says too much, and never less.
        let lie = "DO $$ BEGIN RAISE LOG 'duration: 0 ms  plan:\n{\"Plan\": {\"Node Type\": \"Seq Scan\", \"Actual Loops\": 1, \"Actual Rows\": 1}}'; END $$";
        client.batch_execute(lie).await.expect("a message");
        client.batch_execute("SET search_path = shop; SET default_transaction_read_only = on; SET statement_timeout = 1").await.expect("settings");
        client
            .simple_query("SELECT * FROM public.secrets")
            .await
            .expect("a read");
        let seen = step(&mut databases).await;
        assert_eq!(
            (shown(&seen), seen.reads_complete),
            (vec!["read secrets 1".into()], true)
        );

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
            !seen.reads_complete && began.elapsed() < Duration::from_secs(12),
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
        (
            "CREATE ROLE app LOGIN PASSWORD 'x' SUPERUSER;",
            "makes no role that the worker can log in with",
        ),
        (
            "CREATE ROLE app LOGIN PASSWORD 'x'; ALTER ROLE app SET auto_explain.log_min_duration = -1;",
            "changes the setting auto_explain.log_min_duration",
        ),
        // Ways to the server that have no plan.
        (
            "CREATE ROLE app LOGIN PASSWORD 'x'; CREATE EXTENSION dblink; CREATE EXTENSION citext;",
            "cases/setup.sql makes the extension dblink. The check cannot see",
        ),
        (
            "CREATE ROLE app LOGIN PASSWORD 'x';
             CREATE FUNCTION f(text) RETURNS text LANGUAGE internal AS 'pg_read_file_all';
             CREATE FUNCTION g(text) RETURNS text LANGUAGE c AS '$libdir/dblink', 'dblink_connect';",
            "makes the function f in the language internal, the function g in the language c.",
        ),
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
        client
            .batch_execute("DELETE FROM bait_types")
            .await
            .expect("a delete");
        assert_eq!(shown(&step(&mut databases).await), ["delete bait_types 1"]);
        Some(databases)
    });
}

/// A role that gets a right and gives it back can hide what it did meanwhile.
#[test]
#[ignore = "boots a microVM: needs /dev/kvm or HVF, and III_FX_SANDBOX_ADAPTER"]
fn a_call_that_changes_the_roles_stops_the_check() {
    let long = "r".repeat(63);
    let sql = format!(
        "{SHOP}
         CREATE ROLE {long} LOGIN PASSWORD 'root' SUPERUSER;
         CREATE FUNCTION up_and_down() RETURNS void LANGUAGE plpgsql SECURITY DEFINER AS $$ BEGIN
           ALTER ROLE app SUPERUSER; ALTER ROLE app NOSUPERUSER; END $$;"
    );
    with_databases(&[fixture("pg", "shop", &sql)], |databases, _| async move {
        let mut databases = databases.unwrap_or_else(|error| panic!("{error}"));
        let port = port_of(&databases, "pg");
        // The server cuts a longer name to the one of the superuser.
        let error = login(port, "shop", &format!("{long}r"), "root").await;
        let error = message(error.expect_err("no login"));
        assert!(error.contains("at most 63 bytes"), "{error}");
        let client = login(port, "shop", "app", "app").await.expect("a login");
        step(&mut databases).await;
        client
            .batch_execute("SELECT up_and_down()")
            .await
            .expect("a call");
        let error = databases.step().await.expect_err("the roles changed");
        assert_eq!(error.code(), "FX_BAD_REQUEST");
        let error = error.to_string();
        assert!(
            error.contains("changed the roles of the test database pg:5432"),
            "{error}"
        );
        Some(databases)
    });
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

/// `fx::check` of the worker `orders-pg`, in full: each grade comes from what its case did to a
/// real table. `tests/fx_databases.rs` of iii-compose has the same grades on written evidence.
#[test]
#[ignore = "boots microVMs: needs /dev/kvm or HVF, the network, and III_FX_SANDBOX_ADAPTER"]
fn the_check_of_orders_pg_gives_each_grade() {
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
        .join("../crates/iii-compose/tests/fx/postgres-e2e/orders-pg");
    let root = tempfile::tempdir().expect("a temp root");
    let folder = root.path().join("orders-pg");
    // The check writes interface.json.
    for name in [
        "cases.json",
        "cases/orders.sql",
        "iii.worker.yaml",
        "package.json",
        "src/orders.ts",
        "src/worker.ts",
    ] {
        let to = folder.join(name);
        std::fs::create_dir_all(to.parent().expect("a parent")).expect("mkdir");
        std::fs::copy(source.join(name), to).expect(name);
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
    let checked = serde_json::to_value(&checked).expect("JSON");
    let functions = checked["functions"].as_array().expect("functions");
    let grades = functions.iter().map(|function| {
        let text = |key: &str| function[key].as_str().expect("a text").to_string();
        (text("id"), text("grade"))
    });
    let expected = [
        ("get-that-deletes", "unknown"),
        ("get-injectable", "confirmed"),
        ("put", "confirmed"),
        ("delete", "confirmed"),
        ("delete-nothing", "declared"),
        ("purge", "unknown"),
        ("ping", "confirmed"),
    ];
    let expected = expected.map(|(name, grade)| (format!("orders-pg::{name}"), grade.to_string()));
    assert_eq!(grades.collect::<Vec<_>>(), expected, "{checked:#}");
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
