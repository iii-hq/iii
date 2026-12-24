// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! What the test databases saw in the cases, against the table effects of a function.
//!
//! ```text
//! a table that was read or changed   a type of the function explains it, else an ERROR (judge.rs)
//! a table effect of the function     a case shows it: the database saw the same access, and a
//!                                    write or a delete found a row. Else the function is at most
//!                                    `declared`
//! a step that is not complete        a statement ran, and the check cannot say what it did: the
//!                                    function is at most `declared`, also with no table effect
//! a statement with no table          `SELECT 1` touches no data: nothing to explain
//! a `service` with bytes that are    a function with no type at its address is at most `declared`
//! of no function for sure
//! ```
//!
//! Only what the database saw counts. The check does not say what the function can do with
//! another parameter, and it reads no SQL.

use std::collections::{BTreeMap, BTreeSet};

use indexmap::IndexMap;

use super::json::{Json, Obj, py_str};
use super::judge::{Found, Thing, entries_key, kind_of};
use super::postgres::identifier;
use super::run::DbSeen;
use super::service;

/// The host and the port of a database.
type Address = (String, u16);

/// What the test databases saw at the start, or in the cases of a function.
#[derive(Clone, Debug, Default)]
pub struct Databases {
    /// The databases of the steps: a step has each one of the file.
    at: BTreeSet<Address>,
    /// The ones with a step that is not complete, and the statements that nothing explains.
    unsure: BTreeMap<Address, BTreeSet<String>>,
    /// Each `service`, which has no tables, and what the check cannot say of it.
    services: BTreeMap<Address, BTreeSet<String>>,
    /// The types whose access a database saw.
    shown: BTreeSet<usize>,
    /// The ones with a statement that ran and found no row.
    no_row: BTreeSet<usize>,
}

/// The use of a service in the case of a function with no type for it: that function has an ERROR,
/// and it can be late work of another one.
const UNTYPED: &str = "was in use in a case of a function with no type for it";

/// The most statements in one text for the author.
const SHOWN: usize = 5;

impl Databases {
    /// Adds a step: what each database saw, and its things with the types that explain them.
    pub fn add(&mut self, types: &[Found], seen: &[DbSeen], judged: &IndexMap<Thing, Vec<usize>>) {
        let address = |db: &DbSeen| (db.host.clone(), db.port);
        let (services, seen): (Vec<&DbSeen>, Vec<&DbSeen>) =
            seen.iter().partition(|db| db.engine == service::TYPE);
        for service in services {
            let unclear = self.services.entry(address(service)).or_default();
            unclear.extend(service.unexplained.iter().cloned());
        }
        let unsure: BTreeSet<Address> = seen
            .iter()
            .filter(|db| !db.complete)
            .map(|db| address(db))
            .collect();
        for (thing, by) in judged {
            let Thing::Table {
                access,
                table,
                host,
                port,
            } = thing
            else {
                continue;
            };
            let at = (host.clone(), *port);
            let no_row = seen.iter().filter(|db| address(db) == at).any(|db| {
                let mut tables = db.tables.iter();
                tables.any(|t| t.no_row && (&t.access, &t.table) == (access, table))
            });
            if !no_row && access == "read" && unsure.contains(&at) {
                continue;
            }
            // A write explains the read of its own `WHERE`, and that read is not the write.
            let same =
                |t: &usize| types[*t].effect.as_ref().and_then(kind_of) == Some(access.as_str());
            let into = if no_row {
                &mut self.no_row
            } else {
                &mut self.shown
            };
            into.extend(by.iter().copied().filter(same));
        }
        self.at.extend(seen.iter().map(|db| address(db)));
        for db in seen.iter().filter(|db| !db.complete) {
            let statements = self.unsure.entry(address(db)).or_default();
            statements.extend(db.unexplained.iter().cloned());
        }
    }

    pub fn merge(&mut self, other: &Databases) {
        self.at.extend(other.at.iter().cloned());
        for (at, statements) in &other.unsure {
            let into = self.unsure.entry(at.clone()).or_default();
            into.extend(statements.iter().cloned());
        }
        for (at, unclear) in &other.services {
            let into = self.services.entry(at.clone()).or_default();
            into.extend(unclear.iter().cloned());
        }
        self.shown.extend(&other.shown);
        self.no_row.extend(&other.no_row);
    }

    /// Whether a step showed the effect of the type `t`. None: it is no table, or one of its
    /// addresses is no test database (`all`: what they saw in the whole run).
    pub fn shows(&self, all: &Databases, types: &[Found], t: usize) -> Option<bool> {
        let effect = types[t].effect.as_ref()?;
        let at = addresses(effect)?;
        let tested = effect.contains_key("table") && !at.is_empty() && at.is_subset(&all.at);
        tested.then(|| self.shown.contains(&t))
    }

    /// Each database with a statement that nothing explains, for the author. It keeps the
    /// function `declared`, whatever its types are.
    pub fn not_told(&self) -> impl Iterator<Item = String> {
        self.unsure.iter().map(|((host, port), statements)| {
            let mut list: Vec<&str> = statements.iter().map(String::as_str).collect();
            let more = list.len().saturating_sub(SHOWN);
            list.truncate(SHOWN);
            let list = match (list.join(", "), more) {
                (list, _) if list.is_empty() => String::new(),
                (list, 0) => format!(" ({list})"),
                (list, more) => format!(" ({list}, and {more} more)"),
            };
            format!(
                "the check cannot say what each statement did on the test database {host}:{port}{list}: \
                 a table with no type can be missing"
            )
        })
    }

    /// Whether a `service` at this address was in use.
    pub fn has_service(&self, host: &str, port: u16) -> bool {
        self.services.contains_key(&(host.to_string(), port))
    }

    /// Marks each service that a thing of `untyped` is a use of: no type explains it.
    pub fn mark<'a>(&mut self, untyped: impl Iterator<Item = &'a Thing>) {
        for thing in untyped {
            let Thing::External { host, port, .. } = thing else {
                continue;
            };
            if let Some(unclear) = self.services.get_mut(&(host.clone(), *port)) {
                unclear.insert(UNTYPED.into());
            }
        }
    }

    /// Each service with bytes that are of no function for sure, for the author. It keeps a
    /// function `declared`, unless `has` finds the address in one of its types: the use of a
    /// server that a type names is told.
    pub fn not_clear(&self, has: impl Fn(&str, u16) -> bool) -> impl Iterator<Item = String> {
        let untold = self
            .services
            .iter()
            .filter(move |((host, port), _)| !has(host, *port));
        untold.flat_map(|((host, port), unclear)| {
            unclear.iter().map(move |why| {
                format!(
                    "the service {host}:{port} {why}: the check does not know if it is of this \
                     function, which has no type for {host}:{port}"
                )
            })
        })
    }

    /// Why the table effect of the type `t`, which no case showed, keeps its function `declared`,
    /// for the author. None: [`Databases::not_told`] says it. `private`: the engine refuses each
    /// case of the function, so the case of another one shows it.
    pub fn not_shown(&self, types: &[Found], t: usize, private: bool) -> Option<String> {
        let effect = types[t].effect.as_ref()?;
        let at = addresses(effect).unwrap_or_default();
        let kind = kind_of(effect).unwrap_or_default();
        if kind == "read" && at.iter().any(|at| self.unsure.contains_key(at)) {
            return None;
        }
        let on = match (entries_key(effect), at.first()) {
            (Some(key), _) => format!("the host of `{key}`"),
            (None, Some((host, port))) => format!("{host}:{port}"),
            (None, None) => return None,
        };
        let table = effect.get("table").map(py_str).unwrap_or_default();
        if self.no_row.contains(&t) {
            let row = if kind == "delete" {
                "deletes"
            } else {
                "changes"
            };
            return Some(format!(
                "the {kind} of its table {table} on {on} ran and found no row: `setup`, or a case \
                 before this one, must make a row that it {row}"
            ));
        }
        let add = match kind {
            "read" => "reads it",
            "write" => "writes a row",
            _ => "deletes a row",
        };
        let case = if private {
            "that passes, of a public function that calls it, and that"
        } else {
            "that"
        };
        Some(format!(
            "no case showed the {kind} of its table {table} on {on}: add a case {case} {add}"
        ))
    }
}

/// The addresses of an effect in the test: the one of the test when a key gives it, and the one
/// of each entry when the key has `*`. None: one of them is no address.
fn addresses(effect: &Obj) -> Option<BTreeSet<Address>> {
    let address = |host: Option<&Json>, port: Option<&Json>| {
        let Json::Number(port) = port? else {
            return None;
        };
        let port = u16::try_from(port.as_u64()?).ok()?;
        Some((host?.as_str()?.to_string(), port))
    };
    if let Some(places) = effect.get("test_places").and_then(Json::as_array) {
        let places = places.iter().map(|place| {
            let place = place.as_obj()?;
            address(place.get("host"), place.get("port"))
        });
        return places.collect();
    }
    let pick = |test: &str, key: &str| effect.get(test).or_else(|| effect.get(key));
    let one = address(pick("test_host", "host"), pick("test_port", "port"))?;
    Some(BTreeSet::from([one]))
}

/// The name of a table of the catalog in the list: `orders`, or `shop.orders` outside `public`.
/// A part with a dot or a quote is in quotes, so that two tables never have one name.
pub fn shown_table(schema: &str, name: &str) -> String {
    let part = |part: &str| {
        if part.contains(['.', '"']) {
            identifier(part)
        } else {
            part.to_string()
        }
    };
    if schema == "public" {
        part(name)
    } else {
        format!("{}.{}", part(schema), part(name))
    }
}

/// True when `stated`, the name in a type, is the table `seen`, a name of [`shown_table`]. SQL
/// reads a name with no quotes in lower case, and a type can also have it as the catalog does:
/// `Orders` is `orders` or `Orders`, and `"Orders"` is only `Orders`. A name with no schema is in
/// `public`.
pub fn same_table(stated: &str, seen: &str) -> bool {
    let Some(parts) = name_parts(stated) else {
        return false;
    };
    match parts.as_slice() {
        [names] => names.iter().any(|name| shown_table("public", name) == seen),
        [schemas, names] => schemas
            .iter()
            .any(|schema| names.iter().any(|name| shown_table(schema, name) == seen)),
        _ => false,
    }
}

/// The parts of a table name in SQL, each with the names that it can be. None: not a name.
fn name_parts(stated: &str) -> Option<Vec<Vec<String>>> {
    let mut parts = Vec::new();
    let mut rest = stated.trim();
    loop {
        let after = if let Some(quoted) = rest.strip_prefix('"') {
            let mut name = String::new();
            let mut chars = quoted.char_indices().peekable();
            let end = loop {
                match chars.next()? {
                    (_, '"') if chars.peek().is_some_and(|(_, c)| *c == '"') => {
                        chars.next();
                        name.push('"');
                    }
                    (at, '"') => break at + 1,
                    (_, c) => name.push(c),
                }
            };
            parts.push(vec![name]);
            quoted[end..].trim_start()
        } else {
            let end = rest.find('.').unwrap_or(rest.len());
            let name = rest[..end].trim_end();
            parts.push(vec![name.to_string(), name.to_ascii_lowercase()]);
            &rest[end..]
        };
        if parts.last()?.iter().any(String::is_empty) {
            return None;
        }
        if after.is_empty() {
            return Some(parts);
        }
        rest = after.strip_prefix('.')?.trim_start();
    }
}

/// True when an access to `table` is the database's own work and not an effect: a driver
/// reads the catalogs when it connects, and a long value is in a TOAST table of its table.
/// A write in a catalog is an effect.
pub fn not_listed_table(access: &str, table: &str) -> bool {
    let schema = table.split_once('.').map_or("public", |(schema, _)| schema);
    schema == "pg_toast"
        || (access == "read" && matches!(schema, "pg_catalog" | "information_schema"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_table_name_is_read_as_sql_reads_it_or_as_the_catalog_has_it() {
        for (stated, seen, same) in [
            ("orders", "orders", true),
            ("orders", "users", false),
            ("orders", "orders2", false),
            // The schema: `public` when the name has none.
            ("public.orders", "orders", true),
            (" public . orders ", "orders", true),
            ("orders", "shop.orders", false),
            ("shop.orders", "shop.orders", true),
            ("shop.orders", "orders", false),
            ("shop.orders", "public.orders", false),
            // The case: SQL folds a name with no quotes.
            ("Orders", "orders", true),
            ("ORDERS", "orders", true),
            ("Orders", "Orders", true),
            ("orders", "Orders", false),
            ("Shop.Orders", "shop.Orders", true),
            // Quotes: the name as it is.
            (r#""Orders""#, "Orders", true),
            (r#""Orders""#, "orders", false),
            (r#""orders""#, "orders", true),
            (r#""PUBLIC".orders"#, "orders", false),
            (r#""Shop"."Order Lines""#, "Shop.Order Lines", true),
            (r#""a""b""#, r#""a""b""#, true),
            // Not a name.
            ("", "", false),
            ("orders.", "orders", false),
            (".orders", "orders", false),
            (r#""orders"#, "orders", false),
            (r#""orders"x"#, "orders", false),
            ("shop.public.orders", "orders", false),
            // A dot in the name.
            (r#""pg_toast.x""#, r#""pg_toast.x""#, true),
            (r#"public."pg_toast.x""#, r#""pg_toast.x""#, true),
            ("pg_toast.x", r#""pg_toast.x""#, false),
            (r#""a.b".c"#, r#""a.b".c"#, true),
            (r#""a.b".c"#, r#"a."b.c""#, false),
            (r#"a."b.c""#, r#""a.b".c"#, false),
        ] {
            assert_eq!(same_table(stated, seen), same, "{stated:?} {seen:?}");
        }
    }

    #[test]
    fn two_tables_never_have_one_name() {
        for (schema, name, shown) in [
            ("public", "orders", "orders"),
            ("shop", "Order Lines", "shop.Order Lines"),
            ("public", "shop.orders", r#""shop.orders""#),
            ("a.b", "c", r#""a.b".c"#),
            ("a", "b.c", r#"a."b.c""#),
            (r#""a"#, r#"b".c"#, r#""""a"."b"".c""#),
        ] {
            assert_eq!(shown_table(schema, name), shown);
        }
    }

    #[test]
    fn only_the_own_tables_of_the_server_need_no_type() {
        for (access, table, own) in [
            ("read", "pg_catalog.pg_class", true),
            ("write", "pg_catalog.pg_largeobject", false),
            ("delete", "pg_toast.pg_toast_1", true),
            ("delete", "orders", false),
            // The table "pg_toast.x" of `public`, and a table of the schema "information_schema.x".
            ("delete", r#""pg_toast.x""#, false),
            ("read", r#""information_schema.x".t"#, false),
        ] {
            assert_eq!(not_listed_table(access, table), own, "{access} {table}");
        }
    }
}
