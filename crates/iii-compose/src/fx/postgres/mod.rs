// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! A real test Postgres for the cases of a worker: the list `fixtures` of its
//! `cases.json`.
//!
//! ```json
//! { "fixtures": [ { "type": "postgres", "host": "pg", "port": 5432,
//!                   "database": "shop", "setup": "cases/orders.sql" } ],
//!   "cases": [ ... ] }
//! ```
//!
//! The check makes `database` empty and runs `setup` in it, one time, before
//! the workers start. The SQL file makes the tables, the rows and the login
//! roles: the check invents none.
//!
//! ```text
//! server    the VM, one server for each fixture, the end of a step
//! relay     connections from the host to the VM, which dials out
//! proxy     what the worker dials: it passes the bytes, and counts the statements
//! wire      the protocol of Postgres
//! admin     the session of the check
//! evidence  what a step read, wrote and deleted
//! ledger    each statement of a step, and what explains it
//! sql       what a statement with no plan does
//! ```

mod admin;
mod evidence;
mod ledger;
mod proxy;
mod relay;
pub mod server;
mod sql;
mod wire;

pub(super) use admin::identifier;

use std::io::Read as _;
use std::path::{Component, Path};

use super::error::FxError;
use super::json::{Json, Obj, py_str};
use super::mocks::{Destination, Kind, port_of};

/// The type of the fixture.
pub const TYPE: &str = "postgres";

/// The most fixtures of a file: they run in one VM.
pub const FIXTURES_MAX: usize = 4;

/// The most bytes of a `setup` file.
pub const SETUP_MAX: u64 = 4 << 20;

/// The most bytes of the name of a database: Postgres cuts a longer one.
const NAME_MAX: usize = 63;

/// A test database of the run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Fixture {
    /// What the worker dials.
    pub destination: Destination,
    /// The database that the check makes, and `setup` runs in.
    pub database: String,
    /// The SQL file, as `cases.json` names it: a path from the worker folder.
    pub setup: String,
    /// The text of `setup` (see [`read_setups`]).
    pub sql: String,
}

/// The `fixtures` of a `cases.json`, in the order of the file; `sql` is empty. A
/// destination has one fixture, and no mock (`mocks`: the destinations of the cases).
pub fn fixtures(
    list: Option<&Json>,
    mocks: &[(Destination, Kind)],
) -> Result<Vec<Fixture>, FxError> {
    let list = match list {
        None => return Ok(Vec::new()),
        Some(Json::Array(list)) => list,
        Some(_) => return Err(FxError::bad("`fixtures` must be a list.")),
    };
    if list.len() > FIXTURES_MAX {
        return Err(FxError::bad(format!(
            "`fixtures` has {} objects, and the most is {FIXTURES_MAX}.",
            list.len()
        )));
    }
    let mut out: Vec<Fixture> = Vec::new();
    for (number, fixture) in (1..).zip(list) {
        let fixture =
            fixture_of(fixture).map_err(|why| FxError::bad(format!("fixture {number}: {why}")))?;
        let Destination { host, port } = &fixture.destination;
        if let Some((_, kind)) = mocks.iter().find(|(at, _)| *at == fixture.destination) {
            let article = if *kind == Kind::Http { "an" } else { "a" };
            return Err(FxError::bad(format!(
                "{host}:{port} has {article} {} mock and a {TYPE} fixture. A destination has one type.",
                kind.as_str()
            )));
        }
        if out
            .iter()
            .any(|known| known.destination == fixture.destination)
        {
            return Err(FxError::bad(format!(
                "{host}:{port} has two fixtures. A destination has one."
            )));
        }
        out.push(fixture);
    }
    Ok(out)
}

fn fixture_of(fixture: &Json) -> Result<Fixture, String> {
    let Some(fixture) = fixture.as_obj() else {
        return Err("a fixture must be an object.".into());
    };
    let kind = fixture.get("type");
    if kind.and_then(Json::as_str) != Some(TYPE) {
        return Err(format!(
            "a fixture has the type `{}`. The types are: {TYPE}.",
            kind.map_or_else(|| "None".into(), py_str)
        ));
    }
    if let Some(key) = ["host", "port", "database", "setup"]
        .iter()
        .find(|key| !fixture.contains_key(**key))
    {
        return Err(format!("a `{TYPE}` fixture has no `{key}`."));
    }
    let text = |key: &str| text_of(fixture, key);
    let host = text("host")?.to_lowercase();
    let port = fixture
        .get("port")
        .and_then(port_of)
        .ok_or_else(|| format!("the `port` of a `{TYPE}` fixture must be a port number."))?;
    let database = text("database")?;
    if database.is_empty() || database.len() > NAME_MAX || database.contains('\0') {
        return Err(format!(
            "the `database` of a `{TYPE}` fixture must have 1 to {NAME_MAX} bytes."
        ));
    }
    if ["postgres", "template0", "template1"].contains(&database.as_str()) {
        return Err(format!(
            "each server has a database `{database}` already. Give the `database` another name."
        ));
    }
    let setup = text("setup")?;
    let inside = !setup.is_empty()
        && Path::new(&setup)
            .components()
            .all(|part| matches!(part, Component::Normal(_) | Component::CurDir));
    if !inside {
        return Err(format!(
            "the `setup` must be the path of a file in the worker folder, and it is `{setup}`."
        ));
    }
    Ok(Fixture {
        destination: Destination { host, port },
        database,
        setup,
        sql: String::new(),
    })
}

fn text_of(fixture: &Obj, key: &str) -> Result<String, String> {
    fixture
        .get(key)
        .and_then(Json::as_str)
        .map(str::to_string)
        .ok_or_else(|| format!("the `{key}` of a `{TYPE}` fixture must be a text."))
}

/// Reads the `setup` file of each fixture in the worker folder: a regular file,
/// UTF-8, at most [`SETUP_MAX`] bytes. A link out of the folder is refused.
pub fn read_setups(folder: &Path, fixtures: &mut [Fixture]) -> Result<(), FxError> {
    for fixture in fixtures {
        fixture.sql = read_setup(folder, &fixture.setup)
            .map_err(|why| FxError::bad(format!("the setup file {}: {why}", fixture.setup)))?;
    }
    Ok(())
}

fn read_setup(folder: &Path, setup: &str) -> Result<String, String> {
    let root = std::fs::canonicalize(folder).map_err(|error| error.to_string())?;
    let path = std::fs::canonicalize(root.join(setup)).map_err(|error| match error.kind() {
        std::io::ErrorKind::NotFound => "the worker folder has no such file.".to_string(),
        _ => error.to_string(),
    })?;
    if !path.starts_with(&root) {
        return Err("it is not in the worker folder.".into());
    }
    let kind = std::fs::symlink_metadata(&path).map_err(|error| error.to_string())?;
    if !kind.is_file() {
        return Err("it is not a regular file.".into());
    }
    let mut bytes = Vec::new();
    std::fs::File::open(&path)
        .and_then(|file| file.take(SETUP_MAX + 1).read_to_end(&mut bytes))
        .map_err(|error| error.to_string())?;
    if bytes.len() as u64 > SETUP_MAX {
        return Err(format!("it has more than {} MiB.", SETUP_MAX >> 20));
    }
    let sql = String::from_utf8(bytes).map_err(|_| "it is not UTF-8.".to_string())?;
    if sql.contains('\0') {
        return Err("it has a NUL byte.".into());
    }
    Ok(sql)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(text: &str) -> Result<Vec<Fixture>, FxError> {
        let list: Json = serde_json::from_str(text).expect("JSON");
        fixtures(Some(&list), &[])
    }

    fn why<T: std::fmt::Debug>(result: Result<T, FxError>) -> String {
        match result {
            Err(FxError::BadRequest(message)) => message,
            other => panic!("{other:?}"),
        }
    }

    const SHOP: &str = r#"{"type": "postgres", "host": "PG", "port": 5432, "database": "shop", "setup": "cases/orders.sql"}"#;

    fn shop() -> Fixture {
        Fixture {
            destination: Destination {
                host: "pg".into(),
                port: 5432,
            },
            database: "shop".into(),
            setup: "cases/orders.sql".into(),
            sql: String::new(),
        }
    }

    #[test]
    fn the_fixtures_of_a_file() {
        assert_eq!(fixtures(None, &[]).expect("none"), []);
        assert_eq!(read("[]").expect("none"), []);
        assert_eq!(read(&format!("[{SHOP}]")).expect("one"), [shop()]);
        let two = format!("[{SHOP}, {}]", SHOP.replace("5432", "\"5433\""));
        assert_eq!(read(&two).expect("two")[1].destination.port, 5433);
    }

    #[test]
    fn a_bad_fixture_is_refused() {
        let with = |from: &str, to: &str| format!("[{}]", SHOP.replace(from, to));
        for (list, text) in [
            (
                r#"{"type": "postgres"}"#.to_string(),
                "`fixtures` must be a list.",
            ),
            ("[1]".into(), "fixture 1: a fixture must be an object."),
            (
                "[{}]".into(),
                "fixture 1: a fixture has the type `None`. The types are: postgres.",
            ),
            (
                with("\"postgres\"", "\"mysql\""),
                "fixture 1: a fixture has the type `mysql`. The types are: postgres.",
            ),
            (
                with("\"host\"", "\"h\""),
                "fixture 1: a `postgres` fixture has no `host`.",
            ),
            (
                with("\"port\"", "\"p\""),
                "fixture 1: a `postgres` fixture has no `port`.",
            ),
            (
                with("\"database\"", "\"d\""),
                "fixture 1: a `postgres` fixture has no `database`.",
            ),
            (
                with("\"setup\"", "\"s\""),
                "fixture 1: a `postgres` fixture has no `setup`.",
            ),
            (
                with("\"PG\"", "1"),
                "fixture 1: the `host` of a `postgres` fixture must be a text.",
            ),
            (
                with("5432", "0"),
                "fixture 1: the `port` of a `postgres` fixture must be a port number.",
            ),
            (
                with("\"shop\"", "null"),
                "fixture 1: the `database` of a `postgres` fixture must be a text.",
            ),
            (
                with("shop", ""),
                "fixture 1: the `database` of a `postgres` fixture must have 1 to 63 bytes.",
            ),
            (
                with("shop", "template1"),
                "fixture 1: each server has a database `template1` already. Give the `database` another name.",
            ),
            (
                with("\"cases/orders.sql\"", "[]"),
                "fixture 1: the `setup` of a `postgres` fixture must be a text.",
            ),
            (
                with("cases/orders.sql", "../orders.sql"),
                "fixture 1: the `setup` must be the path of a file in the worker folder, and it is `../orders.sql`.",
            ),
            (
                with("cases/orders.sql", "/etc/passwd"),
                "fixture 1: the `setup` must be the path of a file in the worker folder, and it is `/etc/passwd`.",
            ),
            (
                format!("[{SHOP}, {}]", SHOP.replace("orders.sql", "other.sql")),
                "pg:5432 has two fixtures. A destination has one.",
            ),
            (
                format!("[{}]", [SHOP; 5].join(",")),
                "`fixtures` has 5 objects, and the most is 4.",
            ),
        ] {
            assert_eq!(why(read(&list)), text, "{list}");
        }
    }

    #[test]
    fn a_setup_file_is_read_in_the_worker_folder_only() {
        let dir = tempfile::tempdir().expect("dir");
        let worker = dir.path().join("w");
        std::fs::create_dir_all(worker.join("cases/dir.sql")).expect("dirs");
        std::fs::write(worker.join("cases/orders.sql"), "select 1;").expect("write");
        std::fs::write(worker.join("latin.sql"), b"-- \xe9").expect("write");
        std::fs::write(dir.path().join("out.sql"), "select 2;").expect("write");
        let big = std::fs::File::create(worker.join("big.sql")).expect("create");
        big.set_len(SETUP_MAX + 1).expect("len");
        let read = |setup: &str| {
            let mut one = [Fixture {
                setup: setup.into(),
                ..shop()
            }];
            read_setups(&worker, &mut one).map(|()| one[0].sql.clone())
        };
        assert_eq!(read("cases/orders.sql").expect("read"), "select 1;");
        assert_eq!(read("./cases/orders.sql").expect("read"), "select 1;");
        for (setup, text) in [
            ("no.sql", "the worker folder has no such file."),
            ("cases/dir.sql", "it is not a regular file."),
            ("latin.sql", "it is not UTF-8."),
            ("big.sql", "it has more than 4 MiB."),
        ] {
            assert_eq!(why(read(setup)), format!("the setup file {setup}: {text}"));
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink("../out.sql", worker.join("link.sql")).expect("link");
            assert_eq!(
                why(read("link.sql")),
                "the setup file link.sql: it is not in the worker folder."
            );
            std::os::unix::fs::symlink("cases/orders.sql", worker.join("in.sql")).expect("link");
            assert_eq!(read("in.sql").expect("a link in the folder"), "select 1;");
        }
    }
}
