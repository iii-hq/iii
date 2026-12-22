// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The test servers of a check: one VM of the official Postgres image, with one
//! server for each fixture.
//!
//! ```text
//! worker VM ──pg:5432──► forward ──► Proxy (host) ──► Relay ◄── nc ── Postgres VM
//!                                    Admin (host) ──► Relay: a superuser, and a reader
//! ```
//!
//! The setup file is of the worker, and the check does not trust it: it runs as a role that owns
//! the database and is no superuser (`setup.sh`). The check opens its sessions before that, so
//! that no setting of the database is in them, and compares [`GUARD`] after it and in each step.
//!
//! [`Databases::step`] ends a step: it waits for the statements that still run,
//! takes a snapshot, reads the plans in the log and the ledger of the statements,
//! and says what changed since the last step (see `evidence`), and which statement
//! nothing explains (see `ledger`).

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

use iii_sandbox_contract::{NetworkForward, NetworkMode};

use super::admin::{ADMIN, ADMIN_DATABASE, Admin, Failure, READER, Row, identifier};
use super::evidence::{Plans, RELATIONS, Snapshot, Tables};
use super::ledger::{self, Ledger, Page};
use super::proxy::Proxy;
use super::relay::{self, Relay};
use super::wire::Counts;
use super::{Fixture, TYPE, sql};
use crate::fx::boundary::Boundary;
use crate::fx::error::FxError;
use crate::fx::gate::Payload;
use crate::fx::report::Progress;
use crate::fx::run::DbSeen;
use crate::fx::stack::Stack;
use crate::fx::vm::{STATE, Size, Vm, quote};

/// The key of the image in the adapter's `custom_images`.
pub const IMAGE_KEY: &str = "postgres-17";
/// The official image, by tag and by digest. The alpine one is the smallest.
pub const IMAGE: &str = "docker.io/library/postgres:17.12-alpine3.23@sha256:57a828ad76b719bbed499fc30f71754bbe37d78c8c4c990a1a2096380b8d7ca5";

/// `postgres` and `initdb` refuse uid 0. A jail has that one uid, no capability to
/// change it, and (under the signed door) no user namespace of its own. Its loopback
/// is down too.
const NO_JAIL: &str = "the `fixtures` of cases.json need a VM: this check runs in a jail, where \
root is the only user, and Postgres does not run as root. Run the check on a host with KVM or HVF.";

/// The VM: the servers use little, and the setup files are small.
const SIZE: Size = Size {
    cpus: Some(2),
    memory_mb: 1024,
};
const START: &str = include_str!("server.sh");
const SETUP: &str = include_str!("setup.sh");
/// The start of a server, and its setup file.
const START_LIMIT: Duration = Duration::from_secs(180);
const RELAY_UP: Duration = Duration::from_secs(20);
/// The port of the first server in the VM.
const PORT: u16 = 5432;

/// The most tables, views and sequences of a database.
const RELATIONS_MAX: usize = 500;
/// The most bytes that the statements of one step write in the log.
const LOG_MAX: usize = 16 << 20;
/// The bytes of the log that one statement of the check reads.
const LOG_PART: usize = 4 << 20;
/// The log has a line soon after its statement.
const LOG_WAIT: Duration = Duration::from_secs(5);
const LOG_POLL: Duration = Duration::from_millis(10);
/// A table that goes between two statements of a snapshot: again.
const SNAPSHOT_TRIES: u32 = 3;

/// The most bytes of the text of a statement that the check reads.
const TEXT_MAX: usize = 1 << 20;

/// The settings of the superuser's session. Its scans do not count, and its statements are
/// neither in the log nor in the ledger. No name of the worker comes before one of the server,
/// and no view or event trigger of the worker runs. The reader has its settings from `server.sh`.
const SESSION: &str = "SET search_path = pg_catalog, pg_temp; SET event_triggers = off; \
SET track_counts = off; \
SET auto_explain.log_min_duration = -1; SET pg_stat_statements.track = 'none'; \
SET lock_timeout = '3s'; SET statement_timeout = '30s'; \
SET restrict_nonsystem_relation_kind = 'view, foreign-table'";

/// What the setup file made that the check cannot watch: it can open a connection, or
/// read a file of the server. The server refuses these to a role that is no superuser: this
/// looks again. A trusted extension is one that Postgres lets each owner of a database make. The
/// functions of a range type are internal, and a part of the type. An aggregate runs other functions.
const UNSAFE: &str = r"
SELECT 'the extension ' || e.extname FROM pg_catalog.pg_extension e
WHERE NOT EXISTS (SELECT FROM pg_catalog.pg_available_extension_versions v
  WHERE v.name = e.extname AND v.version = e.extversion AND v.trusted)
UNION ALL
SELECT 'the function ' || p.proname || ' in the language ' || l.lanname
FROM pg_catalog.pg_proc p JOIN pg_catalog.pg_language l ON l.oid = p.prolang
WHERE p.oid >= 16384 AND NOT l.lanpltrusted
  AND NOT EXISTS (SELECT FROM pg_catalog.pg_depend d
    WHERE d.classid = 'pg_catalog.pg_proc'::pg_catalog.regclass AND d.objid = p.oid AND d.deptype IN ('e', 'i'))
  AND p.prokind <> 'a'";

/// The functions and the rules of the setup file or the worker whose statements the check cannot
/// follow. The body of a function in standard SQL and the statement of a rule are not texts: the
/// server gives them no id in the ledger. An `EXCEPTION` block catches an error, and the ledger has
/// nothing of a statement that ended with one. A function of the superuser is one of the server or
/// of a trusted extension; the ones for a trigger do more than give a value: `tcn` sends a `NOTIFY`,
/// and `lo` drops a large object. An aggregate runs other functions.
///
/// The text of a function has the word `EXCEPTION` in a block, in `RAISE EXCEPTION`, or in a text or
/// a comment. The ones after `RAISE` in the same line are no block; each other one can be.
const BLIND: &str = r"
SELECT pg_catalog.concat('the function ', nullif(pg_catalog.regexp_replace(n.nspname, '^pg_temp_.*', 'pg_temp'), 'public') || '.', p.proname, CASE
    WHEN p.prosqlbody IS NOT NULL THEN ' has a BEGIN ATOMIC or RETURN body'
    WHEN l.lanname = 'plpgsql' THEN ' can catch an error with EXCEPTION'
    ELSE ' is in the language ' || l.lanname END)
FROM pg_catalog.pg_proc p JOIN pg_catalog.pg_language l ON l.oid = p.prolang
  JOIN pg_catalog.pg_namespace n ON n.oid = p.pronamespace
WHERE p.proowner <> 10 AND p.prokind <> 'a' AND (p.prosqlbody IS NOT NULL OR CASE l.lanname
    WHEN 'sql' THEN false
    WHEN 'plpgsql' THEN pg_catalog.regexp_replace(p.prosrc, '\mraise[ \t]+exception\M', ' ', 'gi') ~* '\mexception\M'
    ELSE true END)
UNION SELECT pg_catalog.concat('the trigger ', t.tgname, ' runs a function in C')
FROM pg_catalog.pg_trigger t JOIN pg_catalog.pg_proc p ON p.oid = t.tgfoid
  JOIN pg_catalog.pg_language l ON l.oid = p.prolang
WHERE l.lanname = 'c'
UNION SELECT pg_catalog.concat('the rule ', r.rulename, ' runs a statement')
FROM pg_catalog.pg_rewrite r JOIN pg_catalog.pg_class c ON c.oid = r.ev_class
WHERE c.relowner <> 10 AND r.ev_type <> '1' AND pg_catalog.pg_get_ruledef(r.oid) !~ 'INSTEAD NOTHING;$'
LIMIT 100";

/// The login roles with a password.
const LOGINS: &str =
    "SELECT rolname FROM pg_catalog.pg_authid WHERE rolcanlogin AND rolpassword IS NOT NULL";

/// What can make a session of the check run code of the worker or miss what it does: a hash of
/// each. The setup file can change the ones of [`FREE`] only, and a call none of them. A role
/// that gets a right and gives it back is a change too. The settings of `plpgsql` come with its
/// first use in a session.
const GUARD: &str = r"
WITH roles AS (SELECT oid, xmin, rolsuper OR rolname = 'iii_fx_reader' AS own FROM pg_catalog.pg_authid)
SELECT 'the event triggers', pg_catalog.string_agg(pg_catalog.concat_ws(' ', oid, xmin), ',' ORDER BY oid)
FROM pg_catalog.pg_event_trigger
UNION ALL SELECT 'the functions or the operators in pg_catalog', pg_catalog.md5(pg_catalog.concat_ws('/',
  (SELECT pg_catalog.string_agg(pg_catalog.concat_ws(' ', oid, xmin), ',' ORDER BY oid) FROM pg_catalog.pg_proc
    WHERE pronamespace = 'pg_catalog'::pg_catalog.regnamespace),
  (SELECT pg_catalog.string_agg(pg_catalog.concat_ws(' ', oid, xmin), ',' ORDER BY oid) FROM pg_catalog.pg_operator
    WHERE oprnamespace = 'pg_catalog'::pg_catalog.regnamespace)))
UNION ALL SELECT 'the settings of the server', pg_catalog.md5(pg_catalog.concat_ws('/',
  (SELECT pg_catalog.string_agg(pg_catalog.concat_ws('=', name, setting), ',' ORDER BY name) FROM pg_catalog.pg_settings
    WHERE name !~ '^plpgsql\.'),
  (SELECT pg_catalog.string_agg(pg_catalog.concat_ws('=', name, setting), ',' ORDER BY seqno) FROM pg_catalog.pg_file_settings)))
UNION ALL SELECT 'the roles of the server', pg_catalog.md5(pg_catalog.concat_ws('/',
  (SELECT pg_catalog.string_agg(pg_catalog.concat_ws(' ', oid, xmin), ',' ORDER BY oid) FROM roles WHERE own),
  (SELECT pg_catalog.string_agg(pg_catalog.concat_ws(' ', m.oid, m.xmin), ',' ORDER BY m.oid) FROM pg_catalog.pg_auth_members m
    WHERE m.roleid < 16384 OR m.roleid IN (SELECT oid FROM roles WHERE own)),
  (SELECT pg_catalog.string_agg(pg_catalog.concat_ws(' ', setdatabase, setrole, s.xmin), ',' ORDER BY setdatabase, setrole)
    FROM pg_catalog.pg_db_role_setting s WHERE setrole IN (SELECT oid FROM roles WHERE own)),
  (SELECT pg_catalog.string_agg(pg_catalog.concat_ws(' ', oid, xmin), ',' ORDER BY oid) FROM pg_catalog.pg_parameter_acl)))
UNION ALL SELECT 'the roles, or their settings', pg_catalog.md5(pg_catalog.concat_ws('/',
  (SELECT pg_catalog.string_agg(pg_catalog.concat_ws(' ', oid, xmin), ',' ORDER BY oid) FROM roles),
  (SELECT pg_catalog.string_agg(pg_catalog.concat_ws(' ', oid, xmin), ',' ORDER BY oid) FROM pg_catalog.pg_auth_members),
  (SELECT pg_catalog.string_agg(pg_catalog.concat_ws(' ', setdatabase, setrole, xmin), ',' ORDER BY setdatabase, setrole)
    FROM pg_catalog.pg_db_role_setting)))
UNION ALL SELECT 'the extensions', pg_catalog.string_agg(pg_catalog.concat_ws(' ', oid, xmin), ',' ORDER BY oid)
FROM pg_catalog.pg_extension";

/// The names of [`GUARD`] that the setup file can change.
const FREE: &[&str] = &["the roles, or their settings", "the extensions"];

/// The functions of the server that can do more than give a value, by the server itself.
const VOLATILE: &str = "SELECT DISTINCT proname FROM pg_catalog.pg_proc \
WHERE provolatile = 'v' AND oid < 16384 AND pronamespace = 'pg_catalog'::pg_catalog.regnamespace";

/// The ones of [`VOLATILE`] that change nothing out of their session, or whose work the check
/// sees: `nextval` gives a sequence a new value, and `query_to_xml` runs a statement.
const HARMLESS: &[&str] = &[
    "array_sample",
    "array_shuffle",
    "bernoulli",
    "clock_timestamp",
    "current_query",
    "currval",
    "cursor_to_xml",
    "cursor_to_xmlschema",
    "gen_random_uuid",
    "lastval",
    "nextval",
    "pg_advisory_lock",
    "pg_advisory_lock_shared",
    "pg_advisory_unlock",
    "pg_advisory_unlock_all",
    "pg_advisory_unlock_shared",
    "pg_advisory_xact_lock",
    "pg_advisory_xact_lock_shared",
    "pg_blocking_pids",
    "pg_database_size",
    "pg_indexes_size",
    "pg_is_in_recovery",
    "pg_partition_ancestors",
    "pg_partition_tree",
    "pg_relation_size",
    "pg_sleep",
    "pg_sleep_for",
    "pg_sleep_until",
    "pg_stat_force_next_flush",
    "pg_table_size",
    "pg_total_relation_size",
    "pg_try_advisory_lock",
    "pg_try_advisory_lock_shared",
    "pg_try_advisory_xact_lock",
    "pg_try_advisory_xact_lock_shared",
    "query_to_xml",
    "query_to_xml_and_xmlschema",
    "query_to_xmlschema",
    "random",
    "random_normal",
    // A login cannot change a setting that hides a statement.
    "set_config",
    "setseed",
    "system",
    "timeofday",
    "ts_rewrite",
    "ts_stat",
];

/// The rows of the catalog that changed since the start of the server, also in a transaction
/// that was rolled back.
const CATALOG: &str = "SELECT coalesce(pg_catalog.sum(pg_catalog.pg_stat_get_tuples_inserted(oid) \
+ pg_catalog.pg_stat_get_tuples_updated(oid) + pg_catalog.pg_stat_get_tuples_deleted(oid)), 0) \
FROM pg_catalog.pg_class WHERE relkind = 'r' AND relnamespace = 'pg_catalog'::pg_catalog.regnamespace";

/// It changes nothing. The server then makes each plan that a session keeps again, as for each
/// change of a schema: so the ledger has each statement that starts in a step. The reader has the
/// right to do this one: the superuser changes no schema after the setup file.
const NEW_PLANS: &str = "BEGIN READ WRITE; GRANT USAGE ON SCHEMA pg_toast TO iii_fx_reader; COMMIT";

/// The test databases of a check. With no fixture it has no VM and does nothing.
#[derive(Default)]
pub struct Databases {
    vm: Option<Vm>,
    list: Vec<Database>,
}

struct Database {
    fixture: Fixture,
    proxy: Proxy,
    /// The superuser: the catalog and the log.
    admin: Admin,
    /// The rows of the tables.
    reader: Admin,
    /// The superuser in the database `postgres`, which has the functions of the ledger: the one
    /// of the worker has no part of the check.
    clerk: Admin,
    /// The id of the database in the ledger.
    id: String,
    ledger: Ledger,
    /// The functions of [`VOLATILE`], without the [`HARMLESS`] ones.
    watched: BTreeSet<String>,
    /// The number of [`CATALOG`] at the end of the last step.
    catalog: BTreeSet<String>,
    /// [`GUARD`] after the setup file.
    guard: Guard,
    /// At the end of the last step.
    last: Snapshot,
    /// The file of the log in the VM, and the bytes of it that were read.
    log: String,
    log_at: usize,
    /// The tables in the plans of the steps with an open transaction: their
    /// counters come later.
    named: BTreeSet<(String, String)>,
    /// What nothing explained in the last step, when it ended in a transaction: this one can have
    /// the rest of it, as the plan of a cursor or the rows that it deleted. None: it ended in none.
    open: Option<BTreeSet<String>>,
    /// [`BLIND`] at the end of the last step.
    blind: BTreeSet<String>,
}

impl Databases {
    /// Starts the VM and the servers, and runs each setup file.
    pub async fn start(
        stack: &Stack,
        fixtures: &[Fixture],
        progress: &Progress,
    ) -> Result<Databases, FxError> {
        if fixtures.is_empty() {
            return Ok(Databases::default());
        }
        if stack.boundary() == Some(Boundary::Jail) {
            return Err(failed(NO_JAIL.into()));
        }
        progress.working(TYPE, "starting its VM").await;
        let vm = Vm::create(stack, TYPE, IMAGE_KEY, SIZE)
            .await
            .map_err(|error| failed(format!("the test databases run in {IMAGE}: {error}")))?;
        match start_in(&vm, stack, fixtures, progress).await {
            Ok(list) => {
                progress.done(TYPE, "ready").await;
                Ok(Databases { vm: Some(vm), list })
            }
            Err(error) => {
                progress.failed(TYPE, "not ready").await;
                // When this stop fails, the cleanup of the stack stops it.
                let _ = vm.stop(stack).await;
                Err(error)
            }
        }
    }

    /// The forwards of the network of the worker, for all of its run.
    pub fn forwards(&self) -> Vec<NetworkForward> {
        self.list
            .iter()
            .map(|database| NetworkForward {
                name: database.fixture.destination.host.clone(),
                port: database.fixture.destination.port,
                to_port: database.proxy.port,
            })
            .collect()
    }

    /// Starts a step: what the worker sent since the last one goes on.
    pub fn open(&self) {
        for database in &self.list {
            database.proxy.open();
        }
    }

    /// Ends a step: what each database saw since the last one, in the order of the file.
    /// Then each database answers nothing until [`Databases::open`].
    pub async fn step(&mut self) -> Result<Vec<DbSeen>, FxError> {
        let steps = self.list.iter_mut().map(Database::step);
        futures::future::try_join_all(steps).await
    }

    /// Closes the connections of the worker and stops the VM.
    pub async fn stop(&mut self, stack: &Stack) {
        self.list.clear();
        if let Some(vm) = self.vm.take() {
            let _ = vm.stop(stack).await;
        }
    }
}

// ---------------------------------------------------------------------------
// The start
// ---------------------------------------------------------------------------

fn failed(message: String) -> FxError {
    FxError::NoSandbox(message)
}

fn shown(fixture: &Fixture) -> String {
    let at = &fixture.destination;
    format!("{}:{}", at.host, at.port)
}

fn folder(number: usize) -> String {
    format!("/var/lib/iii-fx/{number}")
}

fn port(number: usize) -> u16 {
    PORT + number as u16
}

async fn start_in(
    vm: &Vm,
    stack: &Stack,
    fixtures: &[Fixture],
    progress: &Progress,
) -> Result<Vec<Database>, FxError> {
    let relay = Relay::start()
        .await
        .map_err(|error| failed(format!("the listener of the test databases: {error}")))?;
    let relay = Arc::new(relay);
    // The VM reaches the relay, and nothing else.
    vm.policy(stack, NetworkMode::Observe, vec![relay.port], Vec::new())
        .await?;
    progress.working(TYPE, "starting its servers").await;
    for (number, fixture) in fixtures.iter().enumerate() {
        start_server(vm, stack, number, fixture).await?;
    }
    start_relay(vm, stack, &relay).await?;
    progress.working(TYPE, "running the setup files").await;
    let mut list = Vec::new();
    for (number, fixture) in fixtures.iter().enumerate() {
        list.push(Database::open(vm, stack, relay.clone(), number, fixture).await?);
    }
    Ok(list)
}

/// Makes the server of a fixture, with its empty database.
async fn start_server(
    vm: &Vm,
    stack: &Stack,
    number: usize,
    fixture: &Fixture,
) -> Result<(), FxError> {
    let head = head(&folder(number), port(number), fixture);
    let script = format!("{head}{START}");
    let done = vm.exec(stack, &script, START_LIMIT).await?;
    if done.ok() {
        return Ok(());
    }
    Err(not_started(fixture, &done.stderr))
}

/// Runs the setup file of a fixture, as a role that is no superuser.
async fn run_setup(
    vm: &Vm,
    stack: &Stack,
    number: usize,
    fixture: &Fixture,
) -> Result<(), FxError> {
    let dir = folder(number);
    let sql = Payload::setup(&fixture.sql);
    vm.write(stack, &format!("{dir}/setup.sql"), sql).await?;
    let head = head(&dir, port(number), fixture);
    let key = uuid::Uuid::new_v4().simple();
    let script = format!("{head}key={key}\n{SETUP}");
    let done = vm.exec(stack, &script, START_LIMIT).await?;
    if done.ok() {
        return Ok(());
    }
    if done.code == Some(4) {
        return Err(FxError::bad(format!(
            "the setup file of {} failed.\n{}",
            shown(fixture),
            setup_error(done.stderr.trim(), &fixture.setup)
        )));
    }
    Err(not_started(fixture, &done.stderr))
}

fn not_started(fixture: &Fixture, why: &str) -> FxError {
    let why = why.trim();
    let why = if why.is_empty() {
        format!("no answer in {} s", START_LIMIT.as_secs())
    } else {
        why.to_string()
    };
    failed(format!(
        "the test database {} did not start: {why}",
        shown(fixture)
    ))
}

/// The values that both scripts have before them.
fn head(dir: &str, port: u16, fixture: &Fixture) -> String {
    format!(
        "dir={}\nport={port}\ndatabase={}\nhba_database={}\nadmin={ADMIN}\nreader={READER}\n",
        quote(dir),
        quote(&fixture.database),
        quote(&identifier(&fixture.database)),
    )
}

/// The setup file with no `\\restrict` of a dump. `pg_dump` writes these two lines so that psql
/// takes no command from the text between them, and the check does the same for each file.
///
/// ```text
/// \restrict <key>      goes when no text, name or comment is open before it, as psql reads it
/// \unrestrict <key>    goes when it is the first one after the comment at the end of a dump
/// ```
///
/// One without the other stays, and psql refuses it. So does the real line of a dump when a text
/// in the file took its place.
pub(in crate::fx) fn plain_sql(sql: &str) -> String {
    let mut lines: Vec<&str> = sql.split('\n').collect();
    let ends: BTreeSet<(&str, usize)> = (4..lines.len())
        .filter(|&at| {
            let above = [lines[at - 3], lines[at - 2], lines[at - 1]].map(str::trim_end);
            above == ["-- PostgreSQL database dump complete", "--", ""]
        })
        .filter_map(|at| Some((key_of(lines[at], "\\unrestrict ")?, at)))
        .collect();
    let mut start = 0;
    // A dump goes on to its end: the text of the next one starts there.
    while let Some((first, last)) = (start..lines.len()).find_map(|first| {
        let key = key_of(lines[first], "\\restrict ")?;
        let (_, last) = ends
            .range((key, first)..)
            .next()
            .filter(|end| end.0 == key)?;
        Some((first, *last))
    }) {
        if !sql::is_closed(&lines[start..first].join("\n")) {
            break;
        }
        (lines[first], lines[last]) = ("", "");
        start = last + 1;
    }
    lines.join("\n")
}

/// The key of a line `\\restrict <key>`.
fn key_of<'a>(line: &'a str, command: &str) -> Option<&'a str> {
    let key = line.trim_end().strip_prefix(command)?.trim_start();
    let is_key = !key.is_empty() && key.bytes().all(|byte| byte.is_ascii_alphanumeric());
    is_key.then_some(key)
}

/// psql names its own copy of the file: `psql:setup.sql:12: ERROR: ...`.
fn setup_error(text: &str, setup: &str) -> String {
    let lines = text.lines().map(|line| {
        line.strip_prefix("psql:setup.sql:")
            .map_or_else(|| line.to_string(), |rest| format!("{setup}:{rest}"))
    });
    let mut text = lines.collect::<Vec<_>>().join("\n").replace(
        "backslash commands are restricted; only \\unrestrict is allowed",
        "a command of psql (a line with a backslash) is not allowed here: the file is SQL",
    );
    let denied = ["permission denied", "must be owner", "ust be superuser"];
    if denied.iter().any(|part| text.contains(part)) {
        text.push_str(
            "\nThe file runs as the role \"postgres\", which owns the database and is no superuser.",
        );
    }
    text
}

/// Starts the guest side of the relay, and waits for its control connection.
async fn start_relay(vm: &Vm, stack: &Stack, relay: &Relay) -> Result<(), FxError> {
    let script = format!("{STATE}/relay.sh");
    let log = format!("{STATE}/relay.log");
    vm.write(stack, &script, Payload::made(relay::SCRIPT))
        .await?;
    let start = format!(
        "export {}={}\nnohup sh {script} \"$(awk '/^nameserver/ {{print $2; exit}}' /etc/resolv.conf)\" {} \
         > {log} 2>&1 < /dev/null &",
        relay::TOKEN_ENV,
        relay.token,
        relay.port
    );
    vm.exec(stack, &start, RELAY_UP).await?;
    if relay.up(RELAY_UP).await {
        return Ok(());
    }
    let tail = vm
        .exec(stack, &format!("tail -c 1000 {log}"), RELAY_UP)
        .await
        .map(|done| done.output())
        .unwrap_or_default();
    Err(failed(format!(
        "the VM of the test databases does not reach the check. {}",
        tail.trim()
    )))
}

impl Database {
    /// Connects the check to the server of a fixture, runs its setup file, looks at what
    /// that made, and opens the proxy.
    async fn open(
        vm: &Vm,
        stack: &Stack,
        relay: Arc<Relay>,
        number: usize,
        fixture: &Fixture,
    ) -> Result<Database, FxError> {
        let port = port(number);
        let setup = &fixture.setup;
        let lost = |error| lost(fixture, error);
        let mut admin = Admin::connect(&relay, port, ADMIN, &fixture.database)
            .await
            .map_err(lost)?;
        admin.query(SESSION).await.map_err(lost)?;
        let reader = Admin::connect(&relay, port, READER, &fixture.database)
            .await
            .map_err(lost)?;
        let mut clerk = Admin::connect(&relay, port, ADMIN, ADMIN_DATABASE)
            .await
            .map_err(lost)?;
        clerk.query(SESSION).await.map_err(lost)?;
        let before = guard_of(admin.query(GUARD).await.map_err(lost)?);

        run_setup(vm, stack, number, fixture).await?;

        let guard = guard_of(admin.query(GUARD).await.map_err(lost)?);
        let changed: Vec<&str> = changed(&before, &guard)
            .filter(|name| !FREE.contains(name))
            .collect();
        if !changed.is_empty() {
            return Err(FxError::bad(format!(
                "{setup} changes {}. The check needs them as they are, to see what the worker does.",
                changed.join(", and ")
            )));
        }
        let unwatched = names(admin.query(UNSAFE).await.map_err(lost)?);
        if !unwatched.is_empty() {
            return Err(FxError::bad(format!(
                "{setup} makes {}. The check cannot see what the worker does with it. It allows the \
                 extensions that Postgres marks as trusted, and no function in C or in another \
                 language that is not trusted.",
                unwatched.into_iter().collect::<Vec<_>>().join(", ")
            )));
        }
        if names(admin.query(LOGINS).await.map_err(lost)?).is_empty() {
            return Err(FxError::bad(format!(
                "{setup} makes no role that the worker can log in with. Add one, for example: \
                 CREATE ROLE app LOGIN PASSWORD 'app';"
            )));
        }
        let id =
            "SELECT oid FROM pg_catalog.pg_database WHERE datname = pg_catalog.current_database()";
        let id = names(admin.query(id).await.map_err(lost)?).pop_first();
        let mut watched = names(admin.query(VOLATILE).await.map_err(lost)?);
        watched.retain(|name| !HARMLESS.contains(&name.as_str()));
        let proxy = Proxy::start(relay, port, fixture.database.clone())
            .await
            .map_err(|error| failed(format!("the listener of {}: {error}", shown(fixture))))?;
        let mut database = Database {
            fixture: fixture.clone(),
            proxy,
            admin,
            reader,
            clerk,
            id: id.unwrap_or_default(),
            ledger: Ledger::default(),
            watched,
            catalog: BTreeSet::new(),
            guard,
            last: Snapshot::default(),
            log: format!("{}/log/server.json", folder(number)),
            log_at: 0,
            named: BTreeSet::new(),
            open: None,
            blind: BTreeSet::new(),
        };
        database.last = database.snapshot().await.map_err(|none| match none {
            NoSnapshot::Locked => failed(format!("a table of {} is locked", shown(fixture))),
            NoSnapshot::Again(error) => lost(error),
            NoSnapshot::Failed(error) => error,
        })?;
        // What the setup did is not of a step.
        database.log_at = database.log_size().await?;
        database.catalog = names(database.ask(CATALOG).await?);
        database.page().await?;
        Ok(database)
    }
}

/// An error of a statement of the check.
fn lost(fixture: &Fixture, error: Failure) -> FxError {
    let at = shown(fixture);
    match error {
        Failure::Refused { code, .. } if code == "57014" => FxError::bad(format!(
            "the test database {at} is too large: the check reads all of its rows after each call. \
             Make fewer rows in {}.",
            fixture.setup
        )),
        Failure::Refused { text, .. } => failed(format!("the test database {at}: {text}")),
        Failure::Gone(why) => failed(format!(
            "the test database {at}: {why}. Its VM has {} MiB for the server and the rows: a case that \
             needs more stops it.",
            SIZE.memory_mb
        )),
    }
}

// ---------------------------------------------------------------------------
// A step
// ---------------------------------------------------------------------------

/// Why there is no snapshot.
enum NoSnapshot {
    /// A transaction of the worker is open and holds a table.
    Locked,
    /// A table went between two statements.
    Again(Failure),
    Failed(FxError),
}

impl Database {
    async fn step(&mut self) -> Result<DbSeen, FxError> {
        let sessions = self.proxy.settle().await;
        let guard = guard_of(self.ask(GUARD).await?);
        if let Some(name) = changed(&self.guard, &guard).next() {
            return Err(FxError::bad(format!(
                "a call changed {name} on the test database {}: the check cannot say what the worker does \
                 with them. Make this change in {}.",
                shown(&self.fixture),
                self.fixture.setup
            )));
        }
        let after = match self.snapshot().await {
            Ok(after) => Some(after),
            // What the open transaction did is not there yet: a later step has it.
            Err(NoSnapshot::Locked) => None,
            Err(NoSnapshot::Again(error)) => return Err(lost(&self.fixture, error)),
            Err(NoSnapshot::Failed(error)) => return Err(error),
        };
        let catalog = names(self.ask(CATALOG).await?);
        // A temporary function goes with its session: then only the last list has it.
        let blind = names(self.ask(BLIND).await?);
        let all_blind = &blind | &self.blind;
        // The log first: a statement that still runs can end between the two, and then the
        // ledger has the one that has no plan yet.
        let mut plans = self.plans().await?;
        let page = self.page().await?;
        let new_plans = self.reader.query(NEW_PLANS).await;
        new_plans.map_err(|error| lost(&self.fixture, error))?;
        plans.named.append(&mut self.named);

        let settled = sessions.iter().all(|seen| seen.settled);
        let mut counts = Counts::default();
        for seen in sessions {
            counts.add(seen.counts);
        }
        let now = after.as_ref().unwrap_or(&self.last);
        let mut tables = Tables::changed(&self.last, now);
        let step = ledger::Step {
            before: &self.last,
            after: now,
            plans: &plans,
            counts: &counts,
            catalog: catalog != self.catalog,
            watched: &self.watched,
            blind: &all_blind,
        };
        let mut unexplained = ledger::explain(&self.ledger, &page, &step, &mut tables);
        if let Some(mut open) = self.open.take() {
            unexplained.append(&mut open);
            unexplained.insert("the end of what an earlier call left open".into());
        }
        if !settled || after.is_none() {
            self.open = Some(unexplained.clone());
            unexplained.insert("a statement or a transaction that did not end".into());
        }
        let seen = DbSeen {
            engine: TYPE.into(),
            host: self.fixture.destination.host.clone(),
            port: self.fixture.destination.port,
            database: self.fixture.database.clone(),
            tables: tables.into_list(),
            statements: counts.statements,
            complete: unexplained.is_empty(),
            unexplained: unexplained.into_iter().collect(),
        };
        self.catalog = catalog;
        self.blind = blind;
        if !settled {
            self.named = plans.named;
        }
        if let Some(after) = after {
            self.last = after;
        }
        Ok(seen)
    }

    /// What the ledger has since the last step.
    async fn page(&mut self) -> Result<Page, FxError> {
        let rows = self.clerk.query(&ledger::times_sql(&self.id)).await;
        let rows = rows.map_err(|error| lost(&self.fixture, error))?;
        let page = self.ledger.turn(&rows).ok_or_else(|| {
            let why = "the list of its statements cannot be read".to_string();
            lost(&self.fixture, Failure::Gone(why))
        })?;
        let new = page.unknown(&self.ledger);
        if !new.is_empty() {
            let sql = ledger::texts_sql(&self.id, &new, TEXT_MAX);
            let rows = self.clerk.query(&sql).await;
            self.ledger
                .learn(&rows.map_err(|error| lost(&self.fixture, error))?);
        }
        Ok(page)
    }

    async fn snapshot(&mut self) -> Result<Snapshot, NoSnapshot> {
        let mut tries = 1;
        loop {
            match self.snapshot_once().await {
                Err(NoSnapshot::Again(_)) if tries < SNAPSHOT_TRIES => tries += 1,
                done => return done,
            }
        }
    }

    async fn snapshot_once(&mut self) -> Result<Snapshot, NoSnapshot> {
        let fixture = &self.fixture;
        let none = |error| match &error {
            Failure::Refused { code, .. } if code == "55P03" => NoSnapshot::Locked,
            Failure::Refused { code, .. } if code != "57014" => NoSnapshot::Again(error),
            _ => NoSnapshot::Failed(lost(fixture, error)),
        };
        // One more than the most: the worker can make very many.
        let sql = format!("{RELATIONS} LIMIT {}", RELATIONS_MAX + 1);
        let rows = self.admin.query(&sql).await.map_err(none)?;
        let mut snapshot = Snapshot::of(&rows).ok_or_else(|| {
            let why = "the list of its tables cannot be read".to_string();
            none(Failure::Gone(why))
        })?;
        if snapshot.len() > RELATIONS_MAX {
            return Err(NoSnapshot::Failed(FxError::bad(format!(
                "the test database {} has more than {RELATIONS_MAX} tables, views and sequences.",
                shown(fixture)
            ))));
        }
        // Code of the worker can have changed a setting of the reader at the last one.
        self.reader.query("RESET ALL").await.map_err(none)?;
        let tables = snapshot.tables();
        if !tables.is_empty() {
            let copies: Vec<&str> = tables.iter().map(|(_, copy)| copy.as_str()).collect();
            let rows = self.reader.copy(&copies.join("; ")).await.map_err(none)?;
            for ((oid, _), rows) in tables.iter().zip(&rows) {
                snapshot.copied(*oid, rows);
            }
        }
        if let Some(sql) = snapshot.sequences() {
            snapshot.values(&self.reader.query(&sql).await.map_err(none)?);
        }
        Ok(snapshot)
    }

    async fn ask(&mut self, sql: &str) -> Result<Vec<Row>, FxError> {
        self.admin
            .query(sql)
            .await
            .map_err(|error| lost(&self.fixture, error))
    }

    async fn log_size(&mut self) -> Result<usize, FxError> {
        let sql = format!("SELECT size FROM pg_catalog.pg_stat_file('{}')", self.log);
        let size = names(self.ask(&sql).await?).pop_first();
        Ok(size.and_then(|size| size.parse().ok()).unwrap_or_default())
    }

    /// The plans in the log since the last step. A message of the check marks the end.
    async fn plans(&mut self) -> Result<Plans, FxError> {
        let mark = format!("iii-fx {}", uuid::Uuid::new_v4());
        self.ask(&format!("DO $$ BEGIN RAISE LOG '{mark}'; END $$"))
            .await?;
        let mut text = Vec::new();
        let until = tokio::time::Instant::now() + LOG_WAIT;
        loop {
            let sql = format!(
                "SELECT pg_catalog.encode(pg_catalog.pg_read_binary_file('{}', {}, {LOG_PART}), 'hex')",
                self.log,
                self.log_at + text.len()
            );
            let part = names(self.ask(&sql).await?)
                .pop_first()
                .and_then(|part| hex::decode(part).ok())
                .unwrap_or_default();
            text.extend(&part);
            if text.len() > LOG_MAX {
                return Err(FxError::bad(format!(
                    "the statements of one call wrote more than {} MiB in the log of the test database {}. \
                     The check reads the plan of each statement there: give the case less to do.",
                    LOG_MAX >> 20,
                    shown(&self.fixture)
                )));
            }
            let database = &self.fixture.database;
            if let Some((plans, read)) = Plans::of(&text, &mark, database, &self.watched) {
                self.log_at += read;
                return Ok(plans);
            }
            if tokio::time::Instant::now() >= until {
                return Err(failed(format!(
                    "the log of the test database {} stopped: its disk can be full.",
                    shown(&self.fixture)
                )));
            }
            if part.is_empty() {
                tokio::time::sleep(LOG_POLL).await;
            }
        }
    }
}

/// The names of [`GUARD`], with the hash of each.
type Guard = BTreeMap<String, Option<String>>;

fn guard_of(rows: Vec<Row>) -> Guard {
    rows.into_iter()
        .filter_map(|row| {
            let mut row = row.into_iter();
            Some((row.next()??, row.next().flatten()))
        })
        .collect()
}

/// The names with another hash.
fn changed<'a>(before: &'a Guard, after: &'a Guard) -> impl Iterator<Item = &'a str> {
    let names = before
        .iter()
        .filter(|(name, hash)| after.get(*name) != Some(*hash));
    names.map(|(name, _)| name.as_str())
}

/// The first column of the rows.
fn names(rows: Vec<Row>) -> BTreeSet<String> {
    rows.into_iter()
        .filter_map(|row| row.into_iter().next().flatten())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fx::mocks::Destination;

    #[test]
    fn the_start_quotes_what_the_file_gives() {
        let fixture = Fixture {
            destination: Destination {
                host: "pg".into(),
                port: 5432,
            },
            database: "it's \"b\" $(x)".into(),
            setup: "cases/orders.sql".into(),
            sql: Default::default(),
        };
        let script = head("/var/lib/iii-fx/0", 5432, &fixture);
        let head: Vec<&str> = script.lines().collect();
        assert_eq!(
            head,
            [
                "dir='/var/lib/iii-fx/0'",
                "port=5432",
                r#"database='it'\''s "b" $(x)'"#,
                r#"hba_database='"it'\''s ""b"" $(x)"'"#,
                "admin=iii_fx_admin",
                "reader=iii_fx_reader",
            ]
        );
    }

    #[test]
    fn an_error_of_the_setup_names_the_file_of_the_worker() {
        let psql = "psql:setup.sql:12: ERROR:  syntax error at or near \"TABEL\"\n\
                    LINE 1: CREATE TABEL orders\n               ^";
        assert_eq!(
            setup_error(psql, "cases/orders.sql"),
            "cases/orders.sql:12: ERROR:  syntax error at or near \"TABEL\"\n\
             LINE 1: CREATE TABEL orders\n               ^"
        );
    }

    #[test]
    fn an_error_of_the_setup_says_who_runs_the_file() {
        let denied = "psql:setup.sql:3: ERROR:  permission denied to create event trigger \"e\"\n\
                      HINT:  Must be superuser to create an event trigger.";
        let text = setup_error(denied, "cases/a.sql");
        assert!(
            text.starts_with("cases/a.sql:3: ERROR:  permission denied"),
            "{text}"
        );
        assert!(
            text.ends_with("owns the database and is no superuser."),
            "{text}"
        );

        let command = "psql:setup.sql:1: error: backslash commands are restricted; only \\unrestrict is allowed";
        assert_eq!(
            setup_error(command, "cases/a.sql"),
            "cases/a.sql:1: error: a command of psql (a line with a backslash) is not allowed here: \
             the file is SQL"
        );
    }

    /// The two lines of a dump go, each error keeps its line, and no other command does.
    #[test]
    fn a_dump_is_plain_sql() {
        // The lines that went, by their number. Each other line stays at its place.
        let gone = |sql: &str| -> Vec<usize> {
            let plain = plain_sql(sql);
            let (old, new): (Vec<_>, Vec<_>) =
                (sql.split('\n').collect(), plain.split('\n').collect());
            assert_eq!(old.len(), new.len(), "{sql}");
            let changed = old
                .iter()
                .zip(&new)
                .enumerate()
                .filter(|(_, (old, new))| old != new);
            let changed = changed.map(|(at, (old, new))| {
                assert!(old.contains("restrict ") && new.is_empty(), "{sql}");
                at + 1
            });
            changed.collect()
        };
        let end = "--\n-- PostgreSQL database dump complete\n--\n\n\\unrestrict";
        // A file of `pg_dump` 17.12 with `--restrict-key=fixed`. A text in it has the key too.
        let real = include_str!("../../../tests/fx/postgres-e2e/dump.sql");
        let last = real.trim_end().lines().count();
        assert_eq!(gone(real), [5, last]);
        assert_eq!(gone(&real.replace('\n', "\r\n")), [5, last]);
        // After the roles, with no comment at the top, and two dumps in one file.
        let two = format!(
            "CREATE ROLE a PASSWORD '--';\n\\restrict a\nA;\n{end} a\n-- it's b\n\n\\restrict b\nB;\n{end} b\nC;"
        );
        assert_eq!(gone(&two), [2, 8, 11, 17]);
        let same = format!("{real}{real}");
        assert_eq!(gone(&same).len(), 4);
        // A text before the dump has the line.
        let before = format!("SELECT $$\n--\n\\restrict x\n$$;\n{real}");
        assert_eq!(gone(&before), [9, last + 4]);

        // A line that is not in the place of a dump stays: psql refuses it when it is no text.
        for (open, close) in [
            ("'", "'"),
            ("E'\\'", "'"),
            ("$$", "$$"),
            ("$a$", "$a$"),
            ("\"", "\""),
            ("/*", "*/"),
        ] {
            for text in [
                "\n\\restrict a\nb\n\\unrestrict a\n".to_string(),
                "\n--\n\n\\restrict a\nb\n\\unrestrict a\n".into(),
                format!("\n--\n\n\\restrict a\nb\n{end} a\n"),
            ] {
                let sql = format!("SELECT {open}{text}{close};");
                assert_eq!(gone(&sql), [0; 0], "{sql}");
            }
        }
        for kept in [
            "\\restrict a\nSELECT 1;\n\\unrestrict a",
            "--\n\\restrict a\nSELECT 1;",
            &format!("\\restrict a\nSELECT 1;\n{end} b"),
            &format!("{end} a\n\\restrict a"),
            "\\unrestrict a\n\\! id",
            "\\restrict `id`",
            "\\restrict",
            "SELECT 1;\r\n",
        ] {
            assert_eq!(plain_sql(kept), kept);
        }
    }

    #[test]
    fn the_guard_names_what_changed() {
        let guard = |a: Option<&str>, b: &str| {
            let row = |name: &str, hash: Option<&str>| {
                vec![Some(name.to_string()), hash.map(str::to_string)]
            };
            guard_of(vec![row("a", a), row("b", Some(b))])
        };
        let before = guard(None, "1");
        assert_eq!(changed(&before, &before).count(), 0);
        let after = guard(Some("5 7"), "1");
        assert_eq!(changed(&before, &after).collect::<Vec<_>>(), ["a"]);
        // An answer with a part missing is a change.
        assert_eq!(changed(&before, &guard_of(vec![])).count(), 2);
        // The names that the setup file can change are names of the statement.
        assert!(
            FREE.iter()
                .all(|name| GUARD.contains(&format!("SELECT '{name}', ")))
        );
    }

    #[test]
    fn the_image_has_a_tag_and_a_digest() {
        let (tag, digest) = IMAGE.split_once("@sha256:").expect("a digest");
        assert!(tag.starts_with("docker.io/library/postgres:17."), "{tag}");
        assert_eq!(digest.len(), 64);
    }
}
