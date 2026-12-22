// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The value of a key, and the destination of an address. A key reads the container env or
//! the execution configuration now; the type's default applies only when the key is absent.

use std::collections::{BTreeMap, BTreeSet};
use std::num::NonZeroU16;

use iii_sandbox_contract::{SealDestination, SealHost};

use super::diagnostic::{DiagnosticCode, KeyRef};
use super::interface::Source;
use crate::fx::json::Json;
use crate::fx::places::{self, AddressProblem, EntryKey};

/// Who chose a value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Origin {
    /// The author: written in the type.
    Fixed,
    /// The author: the type's default, or a package default that the operator did not set.
    /// A value stored at run time never places a grant ([`Values::new`]).
    Default,
    /// The operator: the container env, or the configuration override of the compose file.
    Operator,
}

/// The values a key can read: the container env and the execution configuration, that
/// configuration without its stored value, and the part of it the operator set.
pub(super) struct Values<'a> {
    env: &'a BTreeMap<String, String>,
    config: Config,
    grant_config: Config,
    operator_config: Config,
}

impl<'a> Values<'a> {
    /// `config` is what the worker reads; `grant_config` is the same without the stored value
    /// of the entry. A configuration key gives a value only when both give the same one, after
    /// the type's default: else [`DiagnosticCode::StoredValue`].
    pub fn new(
        env: &'a BTreeMap<String, String>,
        config: &serde_json::Value,
        grant_config: &serde_json::Value,
        operator_config: &serde_json::Value,
    ) -> Self {
        Self {
            env,
            config: Config::new(config),
            grant_config: Config::new(grant_config),
            operator_config: Config::new(operator_config),
        }
    }

    /// The keys that `key` stands for: one for each entry of the map at a `*` of a configuration
    /// key ([`places::entry_keys`]), else `key` itself; with the problem of an entry, if any.
    /// Each is read as it is written: a `*` in it is the name of an entry. An entry that only
    /// the stored value adds is a [`DiagnosticCode::StoredEntry`], with the key of the entry; one
    /// that it takes away is a [`DiagnosticCode::StoredValue`], as a value is.
    pub fn entries(
        &self,
        key: &KeyRef,
    ) -> Result<Vec<(KeyRef, Option<DiagnosticCode>)>, DiagnosticCode> {
        let dotted = match key {
            KeyRef::Config(dotted) if places::has_entries(dotted) => dotted,
            _ => return Ok(vec![(key.clone(), None)]),
        };
        let keys = |config: &Config| {
            places::entry_keys(&config.value, dotted)
                .map_err(|places::TooManyEntries| DiagnosticCode::TooManyEntries)
        };
        let (read, granted) = (keys(&self.config)?, keys(&self.grant_config)?);
        let added = if read.is_subset(&granted) {
            Vec::new()
        } else {
            self.added_entries(dotted)
        };
        let entry = |entry: &EntryKey| {
            let (name, problem) = match entry {
                EntryKey::Key(name) => (name, None),
                EntryKey::NotMap(name) => (name, Some(DiagnosticCode::ValueNotMap)),
            };
            let (name, problem) = match (read.contains(entry), granted.contains(entry)) {
                (true, true) => (name.as_str(), problem),
                (true, false) => match entry_of(&added, name) {
                    Some(entry) => (entry, Some(DiagnosticCode::StoredEntry)),
                    None => (name.as_str(), Some(DiagnosticCode::StoredValue)),
                },
                _ => (name.as_str(), Some(DiagnosticCode::StoredValue)),
            };
            (KeyRef::Config(name.to_string()), problem)
        };
        Ok(read.union(&granted).map(entry).collect())
    }

    /// At each `*` of `dotted`, the first one first: the entries that only the stored value has.
    fn added_entries(&self, dotted: &str) -> Vec<BTreeSet<EntryKey>> {
        places::up_to_each(dotted)
            .map(|each| {
                let keys =
                    |config: &Config| places::entry_keys(&config.value, each).unwrap_or_default();
                &keys(&self.config) - &keys(&self.grant_config)
            })
            .collect()
    }

    /// The value of `source`, and who chose it.
    pub fn get(&self, source: &Source<String>) -> Result<(String, Origin), DiagnosticCode> {
        match source {
            Source::Fixed(value) => Ok((value.clone(), Origin::Fixed)),
            Source::Keyed { key, default } => self
                .value(key, default.as_deref())
                .map(|(value, origin, _)| (value, origin)),
        }
    }

    /// The value of `key`, else `default`, and whether it is the default. An env name that
    /// compose reserves is refused: compose sets it, so neither the user env nor the default
    /// gives its value.
    fn value(
        &self,
        key: &KeyRef,
        default: Option<&str>,
    ) -> Result<(String, Origin, bool), DiagnosticCode> {
        let found = match key {
            KeyRef::Env(name) if reserved(name) => return Err(DiagnosticCode::KeyReserved),
            KeyRef::Env(name) => self
                .env
                .get(name)
                .map(|value| (value.clone(), Origin::Operator)),
            KeyRef::Config(dotted) => match self.config.text_at(dotted) {
                // The stored value changes what the key reads: the worker would use a value
                // that no operator or author source gives.
                read if effective(&read, default)
                    != effective(&self.grant_config.text_at(dotted), default) =>
                {
                    return Err(DiagnosticCode::StoredValue);
                }
                Err(code) => return Err(code),
                Ok(None) => None,
                Ok(Some(value)) => {
                    let set = self.operator_config.text_at(dotted).ok().flatten();
                    let origin = if set.as_ref() == Some(&value) {
                        Origin::Operator
                    } else {
                        Origin::Default
                    };
                    Some((value, origin))
                }
            },
        };
        // An empty value exists: the worker reads it, so the default does not apply.
        match (found, default) {
            (Some((value, _)), _) if value.is_empty() => Err(DiagnosticCode::ValueEmpty),
            (Some((value, origin)), _) => Ok((value, origin, false)),
            (None, Some("")) => Err(DiagnosticCode::ValueEmpty),
            (None, Some(default)) => Ok((default.to_string(), Origin::Default, true)),
            (None, None) => Err(DiagnosticCode::KeyUnset),
        }
    }

    /// Whether the operator gives `key` a value of any type, in the container env or in the
    /// override of the compose file. A null is no value. A key in a list of the override counts:
    /// a seal does not read lists, and the worker can.
    pub fn set_by_operator(&self, key: &KeyRef) -> bool {
        match key {
            KeyRef::Env(name) => self.env.contains_key(name),
            KeyRef::Config(dotted) => !matches!(self.operator_config.text_at(dotted), Ok(None)),
        }
    }

    /// Whether the host of an address that is not sealable is a wildcard, such as
    /// `*.example.com`.
    pub fn wildcard_host(&self, source: &Source<(String, u16)>) -> bool {
        match source {
            Source::Fixed((host, _)) => host.contains('*'),
            Source::Keyed { key, default } => self
                .value(key, default.as_deref())
                .ok()
                .and_then(|(value, ..)| places::address_parts(&value).ok())
                .is_some_and(|(host, _)| host.contains('*')),
        }
    }

    /// The destination of an address, and whether the type's default of its key gave it. A
    /// fixed host is lowercased; a key's value is a URL or `host:port`, read as the check reads
    /// it ([`places::address_parts`]).
    pub fn destination(
        &self,
        source: &Source<(String, u16)>,
    ) -> Result<(SealDestination, bool), DiagnosticCode> {
        let (host, port, defaulted) = match source {
            Source::Fixed((host, port)) => (host.to_ascii_lowercase(), *port, false),
            Source::Keyed { key, default } => {
                let (value, _, defaulted) = self.value(key, default.as_deref())?;
                let (host, port) =
                    places::address_parts(&value).map_err(|problem| match problem {
                        AddressProblem::NotAnAddress => DiagnosticCode::NotAnAddress,
                        AddressProblem::NoPort => DiagnosticCode::NoPort,
                    })?;
                (host, port, defaulted)
            }
        };
        Ok((sealable(host, port)?, defaulted))
    }
}

/// The entry of `added` that has the key `name`, or is it.
fn entry_of<'a>(added: &[BTreeSet<EntryKey>], name: &'a str) -> Option<&'a str> {
    let dots = name.match_indices('.').map(|(dot, _)| dot);
    let heads: Vec<&str> = dots.chain([name.len()]).map(|end| &name[..end]).collect();
    added.iter().find_map(|entries| {
        let is_entry = |head: &&&str| entries.contains(&EntryKey::Key((**head).to_string()));
        heads.iter().rev().find(is_entry).copied()
    })
}

/// What a configuration key reads, the type's default applied: an absent key reads the default.
fn effective(
    read: &Result<Option<String>, DiagnosticCode>,
    default: Option<&str>,
) -> Result<Option<String>, DiagnosticCode> {
    read.clone()
        .map(|value| value.or_else(|| default.map(str::to_string)))
}

/// A configuration: its leaves, as the check reads them ([`places::leaves`]), and the dotted
/// key of each object in it, so a key that holds an object, even an empty one, is not absent.
struct Config {
    value: Json,
    leaves: BTreeMap<String, Json>,
    objects: BTreeSet<String>,
}

impl Config {
    fn new(value: &serde_json::Value) -> Self {
        let value = Json::from(value);
        let mut objects = BTreeSet::new();
        collect_objects(&value, "", &mut objects);
        // Of two leaves with one key the last one counts, as in [`places::value_at`].
        let mut leaves = BTreeMap::new();
        for (key, leaf) in places::leaves(&value) {
            leaves.insert(key, leaf);
        }
        Self {
            value,
            leaves,
            objects,
        }
    }

    /// Whether a part of `dotted` before its last one holds a list.
    fn is_in_list(&self, dotted: &str) -> bool {
        dotted
            .match_indices('.')
            .any(|(dot, _)| matches!(self.leaves.get(&dotted[..dot]), Some(Json::Array(_))))
    }

    /// The text at a dotted key (its last leaf; a null is no value). A key that holds an
    /// object, a number or a list is not a text, and one in a list is not read.
    fn text_at(&self, dotted: &str) -> Result<Option<String>, DiagnosticCode> {
        match self.leaves.get(dotted) {
            Some(Json::String(value)) => Ok(Some(value.clone())),
            Some(Json::Null) | None if self.objects.contains(dotted) => {
                Err(DiagnosticCode::ValueNotText)
            }
            Some(Json::Null) | None if self.is_in_list(dotted) => Err(DiagnosticCode::KeyInList),
            Some(Json::Null) | None => Ok(None),
            Some(_) => Err(DiagnosticCode::ValueNotText),
        }
    }
}

fn collect_objects(value: &Json, path: &str, out: &mut BTreeSet<String>) {
    let Some(map) = value.as_obj() else {
        return;
    };
    for (key, value) in map {
        if let Json::Object(_) = value {
            let dotted = format!("{path}{key}");
            collect_objects(value, &format!("{dotted}."), out);
            out.insert(dotted);
        }
    }
}

/// An env name that compose sets itself, which a key never reads.
pub(super) fn reserved(name: &str) -> bool {
    crate::spawn::is_reserved_env(name) || crate::spawn::is_host_user_id(name)
}

/// A destination of the contract: a canonical host and a port that is not zero.
pub(super) fn sealable(host: String, port: u16) -> Result<SealDestination, DiagnosticCode> {
    Ok(SealDestination {
        host: SealHost::try_from(host).map_err(|_| DiagnosticCode::HostNotSealable)?,
        port: NonZeroU16::new(port).ok_or(DiagnosticCode::NotAnAddress)?,
    })
}
