// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The own items of `interface.json` that ask for a grant. An item with `from` is a copy of
//! another worker's item, and a `call`, an `unknown` or a `memory` place is not a host place,
//! so none of them asks for one. The parse is strict: an item it cannot read is a diagnostic,
//! never a grant and never the seal of a worker with no interface.

use std::collections::HashSet;

use iii_sandbox_contract::SealMountKind;
use serde_json::{Map, Value};

use super::diagnostic::{DiagnosticCode, KeyRef, SealDiagnostic};

const KINDS: [&str; 9] = [
    "read", "write", "delete", "get", "post", "connect", "call", "unknown", "observe",
];
const TEXT_KEYS: [&str; 14] = [
    "table", "folder", "file", "memory", "env", "config", "default", "host", "listen", "variable",
    "output", "engine", "socket", "protocol",
];
/// Places that ask for no grant: an address where others connect to the worker, a variable that it
/// was given, its log, and what the engine holds. A `listen` and a `socket` of the machine open
/// nothing in a VM, which has no way in or out to them; a process gets them from `places`
/// ([`super::native`]).
const OPEN_KEYS: [&str; 5] = ["listen", "socket", "variable", "output", "engine"];

/// The keys of a place whose value the check writes when another key gives the place.
const VALUE_KEYS: [&str; 5] = ["folder", "file", "host", "port", "listen"];

/// Where a claim is: its function, its index in the function's `effects`, its effect name.
#[derive(Clone, Debug)]
pub(super) struct At {
    pub function: String,
    pub item: usize,
    pub effect: Option<String>,
}

impl At {
    pub fn diagnostic(&self, code: DiagnosticCode, key: Option<&KeyRef>) -> SealDiagnostic {
        SealDiagnostic {
            function: Some(self.function.clone()),
            item: Some(self.item),
            code,
            effect: self.effect.clone(),
            key: key.cloned(),
        }
    }
}

/// Where a value comes from: written in the type, or a key with the type's default. No `Debug`:
/// a default or a fixed path can be a secret.
#[derive(Clone)]
pub(super) enum Source<T> {
    Fixed(T),
    Keyed {
        key: KeyRef,
        default: Option<String>,
    },
}

impl<T> Source<T> {
    pub fn key(&self) -> Option<&KeyRef> {
        match self {
            Source::Fixed(_) => None,
            Source::Keyed { key, .. } => Some(key),
        }
    }
}

#[derive(Clone)]
pub(super) enum Want {
    /// A host and a port: of a `get`, `post` or `connect`, or of the store of a table.
    Address(Source<(String, u16)>),
    /// A file or a folder.
    Mount {
        kind: SealMountKind,
        writable: bool,
        path: Source<String>,
    },
}

impl Want {
    /// The key that gives the place, if any.
    pub fn key(&self) -> Option<&KeyRef> {
        match self {
            Want::Address(source) => source.key(),
            Want::Mount { path, .. } => path.key(),
        }
    }

    /// The bytes of the type's default of a key.
    pub fn default_len(&self) -> usize {
        match self {
            Want::Address(Source::Keyed { default, .. })
            | Want::Mount {
                path: Source::Keyed { default, .. },
                ..
            } => default.as_ref().map_or(0, String::len),
            _ => 0,
        }
    }

    /// The same place at another key.
    pub fn at_key(&self, entry: &KeyRef) -> Self {
        let mut want = self.clone();
        match &mut want {
            Want::Address(Source::Keyed { key, .. })
            | Want::Mount {
                path: Source::Keyed { key, .. },
                ..
            } => key.clone_from(entry),
            _ => {}
        }
        want
    }
}

/// An entry of a map, after the part of the key with `*` that gives it
/// ([`crate::fx::places::entry_of`]).
pub(super) type Entry = (String, String);

#[derive(Clone)]
pub(super) struct Claim {
    pub at: At,
    pub want: Want,
    /// Whether the worker can put data there: the kind is `write`, `post` or `connect`.
    pub takes_data: bool,
    /// The entry of the map that its key is in, for a key with `*`.
    pub entry: Option<Entry>,
}

/// The claims of the own items of `bytes`. A file that is not JSON, or has no `functions`
/// array, is one diagnostic (`Err`). An entry or an item that cannot be read adds a diagnostic
/// to `problems` and gives no claim.
pub(super) fn parse(
    bytes: &[u8],
    problems: &mut Vec<SealDiagnostic>,
) -> Result<Vec<Claim>, SealDiagnostic> {
    let document: Value = serde_json::from_slice(bytes).map_err(|error| {
        SealDiagnostic::new(DiagnosticCode::InterfaceSyntax {
            line: error.line(),
            column: error.column(),
        })
    })?;
    let functions = document
        .as_object()
        .and_then(|interface| interface.get("functions"))
        .and_then(Value::as_array)
        .ok_or_else(|| SealDiagnostic::new(DiagnosticCode::InterfaceShape))?;
    let mut claims = Vec::new();
    let mut ids = HashSet::new();
    // What runs when the worker starts and stops is no function, and touches places as they do.
    let life: Vec<Value> = ["start", "stop"]
        .into_iter()
        .filter_map(|when| {
            let mut entry = document["life"][when].as_object()?.clone();
            entry.insert("id".into(), when.into());
            Some(Value::Object(entry))
        })
        .collect();
    for entry in functions.iter().chain(&life) {
        let Some(function) = entry.as_object().and_then(|entry| text(entry.get("id"))) else {
            problems.push(SealDiagnostic::new(DiagnosticCode::InterfaceShape));
            continue;
        };
        if !ids.insert(function) {
            problems.push(SealDiagnostic {
                function: Some(function.to_string()),
                ..SealDiagnostic::new(DiagnosticCode::InterfaceShape)
            });
        }
        let items = match entry.get("effects") {
            // A function with no source: nothing is known, nothing is granted.
            Some(Value::Null) => continue,
            Some(Value::Array(items)) => items,
            _ => {
                problems.push(SealDiagnostic {
                    function: Some(function.to_string()),
                    ..SealDiagnostic::new(DiagnosticCode::InterfaceShape)
                });
                continue;
            }
        };
        for (index, item) in items.iter().enumerate() {
            let mut at = At {
                function: function.to_string(),
                item: index,
                effect: None,
            };
            match claim(item, &mut at) {
                Ok(Some(want)) => claims.push(Claim {
                    at,
                    want,
                    takes_data: matches!(
                        item.get("kind").and_then(Value::as_str),
                        Some("write" | "post" | "connect")
                    ),
                    entry: None,
                }),
                Ok(None) => {}
                Err(code) => problems.push(at.diagnostic(code, None)),
            }
        }
    }
    Ok(claims)
}

/// The claim of one item; `None` when it asks for nothing. Sets the effect name of `at` as soon
/// as the item has one, so every diagnostic about its place names it.
fn claim(item: &Value, at: &mut At) -> Result<Option<Want>, DiagnosticCode> {
    let item = item.as_object().ok_or(DiagnosticCode::InterfaceShape)?;
    if item.contains_key("by") {
        return Err(DiagnosticCode::LegacyItem);
    }
    let kind = text(item.get("kind"))
        .filter(|kind| KINDS.contains(kind))
        .ok_or(DiagnosticCode::InterfaceShape)?;
    if let Some(from) = item.get("from") {
        from.as_object()
            .and_then(|from| text(from.get("function")))
            .ok_or(DiagnosticCode::InterfaceShape)?;
        return Ok(None);
    }
    if matches!(kind, "call" | "unknown" | "observe") {
        text(item.get("function")).ok_or(DiagnosticCode::InterfaceShape)?;
        return Ok(None);
    }
    let name = text(item.get("name")).ok_or(DiagnosticCode::InterfaceShape)?;
    at.effect = Some(name.to_string());
    let place = match item.get("place") {
        None | Some(Value::Null) => None,
        Some(Value::Object(place)) => Some(place),
        Some(_) => return Err(DiagnosticCode::InterfaceShape),
    };
    if let Some(place) = place {
        check_place(place)?;
    }
    let place = place.ok_or(DiagnosticCode::NoPlace)?;
    want(kind, place)
}

/// Each key of a place is one of `iii.fx/1`, with a value of its type.
fn check_place(place: &Map<String, Value>) -> Result<(), DiagnosticCode> {
    for (key, value) in place {
        let valid = if value.is_null() && VALUE_KEYS.contains(&key.as_str()) {
            // The key gives the place, and the check has no one value of it.
            ["env", "config"].iter().any(|key| place.contains_key(*key))
        } else if key == "port" {
            value
                .as_u64()
                .is_some_and(|port| (1..=65535).contains(&port))
        } else if TEXT_KEYS.contains(&key.as_str()) {
            value.is_string()
        } else {
            false
        };
        if !valid {
            return Err(DiagnosticCode::InterfaceShape);
        }
    }
    let empty_key = ["env", "config"]
        .into_iter()
        .any(|key| place.get(key).and_then(Value::as_str) == Some(""));
    if empty_key {
        return Err(DiagnosticCode::InterfaceShape);
    }
    Ok(())
}

fn want(kind: &str, place: &Map<String, Value>) -> Result<Option<Want>, DiagnosticCode> {
    let has = |key: &str| place.contains_key(key);
    if OPEN_KEYS.into_iter().any(has) {
        return Ok(None);
    }
    let resources = ["table", "folder", "file", "memory"]
        .into_iter()
        .filter(|key| has(key))
        .count();
    if resources > 1 || (has("env") && has("config")) {
        return Err(DiagnosticCode::PlaceConflict);
    }
    let network = matches!(kind, "get" | "post" | "connect");
    let keyed = has("env") || has("config");
    let addressed = has("host") || has("port");
    if has("memory") {
        // Data the worker keeps in its own memory: private scratch, not a host place.
        return if network || keyed || addressed || has("default") {
            Err(DiagnosticCode::PlaceConflict)
        } else {
            Ok(None)
        };
    }
    let key = text(place.get("env"))
        .map(|name| KeyRef::Env(name.to_string()))
        .or_else(|| text(place.get("config")).map(|key| KeyRef::Config(key.to_string())));
    let default = place
        .get("default")
        .and_then(Value::as_str)
        .map(str::to_string);
    if has("folder") || has("file") {
        if network || addressed {
            return Err(DiagnosticCode::PlaceConflict);
        }
        let (field, kind_of) = if has("file") {
            ("file", SealMountKind::File)
        } else {
            ("folder", SealMountKind::Directory)
        };
        let path = match key {
            // The path the file records for a key is the value of the check run, which can be
            // a test path: the key is read again here.
            Some(key) => Source::Keyed { key, default },
            None => Source::Fixed(
                text(place.get(field))
                    .ok_or(DiagnosticCode::NoPlace)?
                    .to_string(),
            ),
        };
        return Ok(Some(Want::Mount {
            kind: kind_of,
            writable: kind != "read",
            path,
        }));
    }
    if let Some(key) = key {
        // The host and port the file records for a key are the check run's: ignored.
        return Ok(Some(Want::Address(Source::Keyed { key, default })));
    }
    if !network && !has("table") && !addressed {
        return Err(DiagnosticCode::NoPlace);
    }
    let host = text(place.get("host"));
    let port = place
        .get("port")
        .and_then(Value::as_u64)
        .and_then(|port| u16::try_from(port).ok());
    match (host, port) {
        (Some(host), Some(port)) => {
            Ok(Some(Want::Address(Source::Fixed((host.to_string(), port)))))
        }
        (Some(_), None) => Err(DiagnosticCode::NoPort),
        (None, _) => Err(DiagnosticCode::NoPlace),
    }
}

/// A text that is not empty.
fn text(value: Option<&Value>) -> Option<&str> {
    value
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
}

#[cfg(test)]
mod protocol_tests {
    use serde_json::json;

    use super::*;

    fn of(place: Value) -> Result<Option<Want>, DiagnosticCode> {
        let place = place.as_object().unwrap().clone();
        check_place(&place)?;
        want("connect", &place)
    }

    #[test]
    fn a_protocol_says_how_and_the_address_says_where() {
        let to = of(json!({"protocol": "tls", "host": "a.example.com", "port": 443}));
        assert!(matches!(
            to,
            Ok(Some(Want::Address(Source::Fixed((host, 443))))) if host == "a.example.com"
        ));
        let keyed = of(
            json!({"protocol": "tcp", "config": "url", "default": "a:1", "host": null, "port": null}),
        );
        assert!(matches!(
            keyed,
            Ok(Some(Want::Address(Source::Keyed { .. })))
        ));
        for open in [
            json!({"protocol": "unix", "socket": "/run/a.sock"}),
            json!({"protocol": "tcp", "listen": "127.0.0.1:0"}),
        ] {
            assert!(matches!(of(open), Ok(None)));
        }
        assert!(matches!(
            of(json!({"protocol": 1})),
            Err(DiagnosticCode::InterfaceShape)
        ));
        assert!(matches!(
            of(json!({"protocol": "tls"})),
            Err(DiagnosticCode::NoPlace)
        ));
    }
}
