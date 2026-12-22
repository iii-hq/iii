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
//! [`Databases::step`] ends a step: it waits for the statements that still run,
//! takes a snapshot, reads the plans in the log, and says what changed since
//! the last step (see `evidence`).

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

use iii_sandbox_contract::{NetworkForward, NetworkMode};

use super::admin::{ADMIN, Admin, Failure, READER, Row, identifier};
use super::evidence::{Plans, RELATIONS, Snapshot, TRIGGERS, Tables, scanned_unseen};
use super::proxy::Proxy;
use super::relay::{self, Relay};
use super::{Fixture, TYPE};
use crate::fx::boundary::Boundary;
use crate::fx::error::FxError;
use crate::fx::report::Progress;
use crate::fx::run::DbSeen;
use crate::fx::stack::Stack;
use crate::fx::vm::{Content, STATE, Size, Vm, quote};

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
/// The start of a server and its setup file.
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

/// The settings of the superuser's session. Its scans do not count, and its statements
/// have no plan in the log. No name of the worker comes before one of the server, and no
/// view of the worker runs. The reader has its settings from `server.sh`.
const SESSION: &str = "SET search_path = pg_catalog, pg_temp; SET track_counts = off; \
SET auto_explain.log_min_duration = -1; SET lock_timeout = '3s'; SET statement_timeout = '30s'; \
SET restrict_nonsystem_relation_kind = 'view, foreign-table'";

/// What the setup file made that the check cannot watch: it can open a connection, or
/// read a file of the server. A trusted extension is one that Postgres lets each owner of
/// a database make. The functions of a range type are internal, and a part of the type.
const UNSAFE: &str = r"
SELECT 'the extension ' || e.extname FROM pg_catalog.pg_extension e
WHERE NOT EXISTS (SELECT FROM pg_catalog.pg_available_extension_versions v
  WHERE v.name = e.extname AND v.version = e.extversion AND v.trusted)
UNION ALL
SELECT 'the function ' || p.proname || ' in the language ' || l.lanname
FROM pg_catalog.pg_proc p JOIN pg_catalog.pg_language l ON l.oid = p.prolang
WHERE p.oid >= 16384 AND NOT l.lanpltrusted
  AND NOT EXISTS (SELECT FROM pg_catalog.pg_depend d
    WHERE d.classid = 'pg_catalog.pg_proc'::pg_catalog.regclass AND d.objid = p.oid AND d.deptype IN ('e', 'i'))";

/// The login roles that can hide what they do: they can turn the plans off, write in the
/// log, or read the file of a table.
const POWERFUL: &str = r"
SELECT r.rolname FROM pg_catalog.pg_roles r WHERE r.rolcanlogin AND (
  EXISTS (SELECT FROM pg_catalog.pg_roles s
    WHERE (s.rolsuper OR s.rolname IN ('pg_execute_server_program', 'pg_write_server_files',
        'pg_read_server_files', 'pg_create_subscription'))
      AND pg_catalog.pg_has_role(r.oid, s.oid, 'MEMBER'))
  OR EXISTS (SELECT FROM pg_catalog.pg_parameter_acl p
    WHERE p.parname ~* '^(auto_explain|session_preload_libraries|track_counts|log_)'
      AND pg_catalog.has_parameter_privilege(r.oid, p.parname, 'SET')))";

/// The login roles with a password.
const LOGINS: &str =
    "SELECT rolname FROM pg_catalog.pg_authid WHERE rolcanlogin AND rolpassword IS NOT NULL";

/// A hash of the roles, their members, their rights to a setting, and the settings of a
/// role or a database. A role that gets a right and gives it back is a change too.
const ROLES: &str = r"
SELECT pg_catalog.md5(pg_catalog.concat_ws('/',
  (SELECT pg_catalog.string_agg(pg_catalog.concat_ws(' ', xmin, ctid), ',' ORDER BY oid) FROM pg_catalog.pg_authid),
  (SELECT pg_catalog.string_agg(pg_catalog.concat_ws(' ', xmin, ctid), ',' ORDER BY oid) FROM pg_catalog.pg_auth_members),
  (SELECT pg_catalog.string_agg(pg_catalog.concat_ws(' ', xmin, ctid), ',' ORDER BY oid) FROM pg_catalog.pg_parameter_acl),
  (SELECT pg_catalog.string_agg(pg_catalog.concat_ws(' ', xmin, ctid), ',' ORDER BY setdatabase, setrole) FROM pg_catalog.pg_db_role_setting)))";

/// The settings that the setup file gives to a role, a database or a function, and
/// that hide statements.
const HIDING: &str = r"
SELECT DISTINCT pg_catalog.split_part(s, '=', 1)
FROM (SELECT setconfig FROM pg_catalog.pg_db_role_setting
    WHERE setrole NOT IN (SELECT oid FROM pg_catalog.pg_authid WHERE rolname = 'iii_fx_reader')
  UNION ALL SELECT proconfig FROM pg_catalog.pg_proc) c (config),
  pg_catalog.unnest(config) s
WHERE s ~* '^(auto_explain|session_preload_libraries|track_counts|log_)'";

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
    /// The hash of [`ROLES`] at the start.
    roles: BTreeSet<String>,
    /// At the end of the last step.
    last: Snapshot,
    /// The file of the log in the VM, and the bytes of it that were read.
    log: String,
    log_at: usize,
    /// The statements of each process whose plan is not in the log yet.
    owed: BTreeMap<u32, u64>,
    /// The tables in the plans of the steps with an open transaction: their
    /// counters come later.
    named: BTreeSet<(String, String)>,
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
    progress.working(TYPE, "running the setup files").await;
    for (number, fixture) in fixtures.iter().enumerate() {
        start_server(vm, stack, number, fixture).await?;
    }
    start_relay(vm, stack, &relay).await?;
    let mut list = Vec::new();
    for (number, fixture) in fixtures.iter().enumerate() {
        list.push(Database::open(relay.clone(), number, fixture).await?);
    }
    Ok(list)
}

/// Makes the server of a fixture and runs its setup file.
async fn start_server(
    vm: &Vm,
    stack: &Stack,
    number: usize,
    fixture: &Fixture,
) -> Result<(), FxError> {
    let dir = folder(number);
    let sql = Content::Bytes(fixture.sql.clone().into_bytes());
    vm.write(stack, &format!("{dir}/setup.sql"), sql).await?;
    let script = start_script(&dir, port(number), fixture);
    let done = vm.exec(stack, &script, START_LIMIT).await?;
    if done.ok() {
        return Ok(());
    }
    let why = done.stderr.trim();
    if done.code == Some(4) {
        return Err(FxError::bad(format!(
            "the setup file of {} failed.\n{}",
            shown(fixture),
            setup_error(why, &fixture.setup)
        )));
    }
    let why = if why.is_empty() {
        format!("no answer in {} s", START_LIMIT.as_secs())
    } else {
        why.to_string()
    };
    Err(failed(format!(
        "the test database {} did not start: {why}",
        shown(fixture)
    )))
}

fn start_script(dir: &str, port: u16, fixture: &Fixture) -> String {
    format!(
        "dir={}\nport={port}\ndatabase={}\nhba_database={}\nreader={READER}\n{START}",
        quote(dir),
        quote(&fixture.database),
        quote(&identifier(&fixture.database)),
    )
}

/// psql names its own copy of the file: `psql:setup.sql:12: ERROR: ...`.
fn setup_error(text: &str, setup: &str) -> String {
    let lines = text.lines().map(|line| {
        line.strip_prefix("psql:setup.sql:")
            .map_or_else(|| line.to_string(), |rest| format!("{setup}:{rest}"))
    });
    lines.collect::<Vec<_>>().join("\n")
}

/// Starts the guest side of the relay, and waits for its control connection.
async fn start_relay(vm: &Vm, stack: &Stack, relay: &Relay) -> Result<(), FxError> {
    let script = format!("{STATE}/relay.sh");
    let log = format!("{STATE}/relay.log");
    vm.write(stack, &script, Content::Text(relay::SCRIPT.into()))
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
    /// Connects the check to the server of a fixture, looks at what its setup file
    /// made, and opens its proxy.
    async fn open(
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
        let unwatched = names(admin.query(UNSAFE).await.map_err(lost)?);
        if !unwatched.is_empty() {
            return Err(FxError::bad(format!(
                "{setup} makes {}. The check cannot see what the worker does with it. It allows the \
                 extensions that Postgres marks as trusted, and no function in C or in another \
                 language that is not trusted.",
                unwatched.into_iter().collect::<Vec<_>>().join(", ")
            )));
        }
        let hiding = names(admin.query(HIDING).await.map_err(lost)?);
        if !hiding.is_empty() {
            return Err(FxError::bad(format!(
                "{setup} changes the setting {}. The check needs it as it is, to see what the worker reads.",
                hiding.into_iter().collect::<Vec<_>>().join(", ")
            )));
        }
        let mut powerful = names(admin.query(POWERFUL).await.map_err(lost)?);
        powerful.extend([ADMIN.into(), READER.into()]);
        let logins = names(admin.query(LOGINS).await.map_err(lost)?);
        if logins.is_subset(&powerful) {
            return Err(FxError::bad(format!(
                "{setup} makes no role that the worker can log in with. Add one that is no superuser, \
                 for example: CREATE ROLE app LOGIN PASSWORD 'app';"
            )));
        }
        let reader = Admin::connect(&relay, port, READER, &fixture.database)
            .await
            .map_err(lost)?;
        let roles = names(admin.query(ROLES).await.map_err(lost)?);
        let proxy = Proxy::start(relay, port, fixture.database.clone(), powerful)
            .await
            .map_err(|error| failed(format!("the listener of {}: {error}", shown(fixture))))?;
        let mut database = Database {
            fixture: fixture.clone(),
            proxy,
            admin,
            reader,
            roles,
            last: Snapshot::default(),
            log: format!("{}/log/server.json", folder(number)),
            log_at: 0,
            owed: BTreeMap::new(),
            named: BTreeSet::new(),
        };
        database.last = database.snapshot().await.map_err(|none| match none {
            NoSnapshot::Locked => failed(format!("a table of {} is locked", shown(fixture))),
            NoSnapshot::Again(error) => lost(error),
            NoSnapshot::Failed(error) => error,
        })?;
        // The log of the setup is not of a step.
        database.log_at = database.log_size().await?;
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
        if names(self.ask(ROLES).await?) != self.roles {
            return Err(FxError::bad(format!(
                "a call changed the roles of the test database {}, or their settings: the check cannot \
                 say what such a role did. Make the roles in {}.",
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
        let mut plans = self.plans().await?;
        plans.named.append(&mut self.named);

        for seen in &sessions {
            if let Some(pid) = seen.pid {
                *self.owed.entry(pid).or_default() += seen.counts.plans;
            }
        }
        for (pid, got) in &plans.by_process {
            if let Some(owed) = self.owed.get_mut(pid) {
                *owed = owed.saturating_sub(*got);
            }
        }
        self.owed.retain(|_, owed| *owed > 0);
        let now = after.as_ref().unwrap_or(&self.last);
        let copied_out = sessions.iter().any(|seen| seen.counts.copied_out);
        let failed = sessions.iter().any(|seen| seen.counts.failed > 0);
        let settled = sessions.iter().all(|seen| seen.settled);
        let reads_complete = after.is_some()
            && !plans.broken
            && self.owed.is_empty()
            && settled
            && !scanned_unseen(&self.last, now, &plans, copied_out, failed);
        // The plans of a session with no transaction are all there: one that is not
        // does not come later.
        for seen in sessions.iter().filter(|seen| seen.settled) {
            if let Some(pid) = seen.pid {
                self.owed.remove(&pid);
            }
        }

        let mut tables = Tables::changed(&self.last, now);
        tables.read(&self.last, now, &plans, copied_out);
        let seen = DbSeen {
            engine: TYPE.into(),
            host: self.fixture.destination.host.clone(),
            port: self.fixture.destination.port,
            database: self.fixture.database.clone(),
            tables: tables.into_list(),
            statements: sessions.iter().map(|seen| seen.counts.statements).sum(),
            reads_complete,
        };
        if !settled {
            self.named = plans.named;
        }
        if let Some(after) = after {
            self.last = after;
        }
        Ok(seen)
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
        let triggers = names(self.ask(TRIGGERS).await?);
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
            if let Some((plans, read)) = Plans::of(&text, &mark, &self.fixture.database, &triggers)
            {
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
            sql: String::new(),
        };
        let script = start_script("/var/lib/iii-fx/0", 5432, &fixture);
        let head: Vec<&str> = script.lines().take(5).collect();
        assert_eq!(
            head,
            [
                "dir='/var/lib/iii-fx/0'",
                "port=5432",
                r#"database='it'\''s "b" $(x)'"#,
                r#"hba_database='"it'\''s ""b"" $(x)"'"#,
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
    fn the_image_has_a_tag_and_a_digest() {
        let (tag, digest) = IMAGE.split_once("@sha256:").expect("a digest");
        assert!(tag.starts_with("docker.io/library/postgres:17."), "{tag}");
        assert_eq!(digest.len(), 64);
    }
}
