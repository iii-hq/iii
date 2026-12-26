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
use crate::fx::places::{self, AddressProblem, EntryKey, Keys, PathProblem, WrongShape};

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
    /// that it takes away is a [`DiagnosticCode::StoredValue`], as a value is. A list, or another
    /// value that is not a map, that only the stored value has where a map must be is a
    /// [`DiagnosticCode::StoredShape`], with its key.
    pub fn entries(
        &self,
        key: &KeyRef,
    ) -> Result<Vec<(KeyRef, Option<DiagnosticCode>)>, DiagnosticCode> {
        let KeyRef::Config(dotted) = key else {
            return Ok(vec![(key.clone(), None)]);
        };
        if !places::has_entries(dotted) {
            return Ok(vec![match self.stored_list(dotted) {
                Some(list) => (
                    KeyRef::Config(list.to_string()),
                    Some(DiagnosticCode::StoredShape),
                ),
                None => (key.clone(), None),
            }]);
        }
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
            // The root has no key of its own: `dotted` stands for it.
            let (name, problem, if_stored) = match entry {
                EntryKey::Key(name) => (name.as_str(), None, DiagnosticCode::StoredValue),
                EntryKey::NotMap(name) if name.is_empty() => {
                    let problem = match self.config.value {
                        Json::Array(_) => DiagnosticCode::KeyInList,
                        _ => DiagnosticCode::ValueNotMap,
                    };
                    (dotted.as_str(), Some(problem), DiagnosticCode::StoredValue)
                }
                EntryKey::NotMap(name) => (
                    name.as_str(),
                    Some(DiagnosticCode::ValueNotMap),
                    DiagnosticCode::StoredShape,
                ),
            };
            let (name, problem) = match (read.contains(entry), granted.contains(entry)) {
                (true, true) => match self.stored_list(name) {
                    Some(list) => (list, Some(DiagnosticCode::StoredShape)),
                    None => (name, problem),
                },
                (true, false) => match entry_of(&added, name) {
                    Some(entry) => (entry, Some(DiagnosticCode::StoredEntry)),
                    None => (name, Some(if_stored)),
                },
                _ => (name, Some(DiagnosticCode::StoredValue)),
            };
            (KeyRef::Config(name.to_string()), problem)
        };
        Ok(read.union(&granted).map(entry).collect())
    }

    /// The part of `dotted` that holds a list with the key in it, when only the stored value has
    /// this list. A root that is a list has no key.
    fn stored_list<'k>(&self, dotted: &'k str) -> Option<&'k str> {
        let list = |config: &Config| match config.keys.text_at(dotted) {
            Err(WrongShape::InList(part)) => Some(part),
            _ => None,
        };
        let stored = list(&self.config).filter(|part| !part.is_empty())?;
        (list(&self.grant_config) != Some(stored)).then_some(stored)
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

    /// The path of a file or a folder, and who chose it. A key's value is read as the check reads
    /// it ([`places::path_in`]). None when that value is a URL with no file: it grants nothing.
    pub fn path(
        &self,
        source: &Source<String>,
    ) -> Result<Option<(String, Origin)>, DiagnosticCode> {
        let (value, origin) = self.get(source)?;
        let path = match source {
            Source::Fixed(_) => Some(value),
            Source::Keyed { .. } => places::path_in(&value).map_err(|problem| match problem {
                PathProblem::Empty => DiagnosticCode::ValueEmpty,
                PathProblem::NotAPath => DiagnosticCode::PathInvalid,
            })?,
        };
        Ok(path.map(|path| (path, origin)))
    }

    /// Whether the value of a file or a folder is the URL of a server: it gives data no place there.
    /// A database in memory is a place that the operator can choose.
    pub fn is_server(&self, source: &Source<String>) -> bool {
        let is_server = |value: &str| {
            places::path_in(value) == Ok(None) && places::address_in(value, None) != Ok(None)
        };
        self.get(source).is_ok_and(|(value, _)| is_server(&value))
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
    /// a seal does not read lists, and the worker can. So does an override that is not a map, for
    /// a key with `*`.
    pub fn set_by_operator(&self, key: &KeyRef) -> bool {
        match key {
            KeyRef::Env(name) => self.env.contains_key(name),
            KeyRef::Config(dotted) => {
                let config = &self.operator_config;
                let is_map = matches!(config.value, Json::Object(_) | Json::Null);
                !matches!(config.text_at(dotted), Ok(None))
                    || places::has_entries(dotted) && !is_map
            }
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
    /// fixed host is lowercased; a key's value is read as the check reads it
    /// ([`places::address_in`]). None when that value is the URL of a file: it opens nothing.
    pub fn destination(
        &self,
        source: &Source<(String, u16)>,
    ) -> Result<Option<(SealDestination, bool)>, DiagnosticCode> {
        let (host, port, defaulted) = match source {
            Source::Fixed((host, port)) => (host.to_ascii_lowercase(), *port, false),
            Source::Keyed { key, default } => {
                let (value, _, defaulted) = self.value(key, default.as_deref())?;
                let address = places::address_in(&value, default.as_deref()).map_err(
                    |problem| match problem {
                        AddressProblem::NotAnAddress => DiagnosticCode::NotAnAddress,
                        AddressProblem::NoPort => DiagnosticCode::NoPort,
                    },
                )?;
                let Some((host, port)) = address else {
                    return Ok(None);
                };
                (host, port, defaulted)
            }
        };
        Ok(Some((sealable(host, port)?, defaulted)))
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

/// A configuration, and its values by key as the check reads them ([`places::Keys`]).
struct Config {
    value: Json,
    keys: Keys,
}

impl Config {
    fn new(value: &serde_json::Value) -> Self {
        let value = Json::from(value);
        let keys = Keys::new(&value);
        Self { value, keys }
    }

    /// The text at a dotted key. A key with a value that gives no text is not an absent one.
    fn text_at(&self, dotted: &str) -> Result<Option<String>, DiagnosticCode> {
        match self.keys.text_at(dotted) {
            Ok(text) => Ok(text.map(str::to_string)),
            Err(WrongShape::NotText) => Err(DiagnosticCode::ValueNotText),
            Err(WrongShape::InList(_)) => Err(DiagnosticCode::KeyInList),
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
