// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! What [`super::compile`] says: codes and names, never a value. An env value, a value of the
//! configuration, a type's default, a resolved host or path, and the text of a JSON error can
//! hold a secret, so none of them is kept here.

use std::fmt;

use schemars::JsonSchema;
use serde::Serialize;

use super::{plain, short, shown};

/// The key that gives a place its value. Its value is never kept.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum KeyRef {
    /// An env name.
    Env(String),
    /// A dotted key of the configuration.
    Config(String),
}

/// By its name: cut when it is long, quoted and escaped when it is not plain.
impl fmt::Display for KeyRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            KeyRef::Env(name) => write!(f, "env {}", shown(name)),
            KeyRef::Config(key) if plain(key) => write!(f, "configuration key `{}`", short(key)),
            KeyRef::Config(key) => write!(f, "configuration key {}", shown(key)),
        }
    }
}

/// Why a worker cannot get a seal.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(tag = "code", rename_all = "snake_case")]
pub enum DiagnosticCode {
    /// `interface.json` is there and cannot be read.
    InterfaceUnreadable,
    /// `interface.json` is not JSON. Only the place of the error is kept.
    InterfaceSyntax { line: usize, column: usize },
    /// A part of `interface.json` that is not `iii.fx/1`.
    InterfaceShape,
    /// The `interface.json` of a package does not match its locked artifact.
    InterfaceUnbound,
    /// `interface.json` is older than its source, under `fx.stale: refuse`.
    InterfaceStale,
    /// An item in the format before `from`: own or inherited is not known.
    LegacyItem,
    /// An own item that names no place a seal can grant.
    NoPlace,
    /// A place that names more than one kind of place.
    PlaceConflict,
    /// The key is not set, and the type has no default.
    KeyUnset,
    /// The env name is one that compose sets itself, so no value of the worker's config gives
    /// it.
    KeyReserved,
    /// The value of the key, or the default, is empty.
    ValueEmpty,
    /// The value of the configuration key is not a text.
    ValueNotText,
    /// The configuration key, or the part of it before a `*`, does not hold a map.
    ValueNotMap,
    /// The configuration key is in a list, and a seal does not read lists.
    KeyInList,
    /// The configuration key has a `*`, and its map has more entries than a seal takes.
    TooManyEntries,
    /// The keys with a `*` of the worker stand for more places than a seal takes.
    TooManyPlaces,
    /// The stored configuration entry changes the value of the key: a value that only the
    /// entry holds (the sealed worker may write it) places no grant.
    StoredValue,
    /// Only the stored configuration entry has this entry of a map: it places no grant.
    StoredEntry,
    /// Only the stored configuration entry has this list, or other value that is not a map, where
    /// a map must be.
    StoredShape,
    /// The value is not a URL or `host:port`.
    NotAnAddress,
    /// The value names no port, and its scheme has no default one.
    NoPort,
    /// The host is not a canonical DNS name or IP address.
    HostNotSealable,
    /// The path has a `..` part.
    PathParent,
    /// The path has a part that is not plain text, such as a NUL.
    PathInvalid,
    /// The path starts with `~`, and the container env has no absolute `HOME`.
    PathRelativeHome,
    /// The author is not trusted, and the path does not come from a value the operator set.
    UntrustedPath,
    /// The guest path is at or under a folder that a sealed guest keeps for itself.
    PathReserved { under: &'static str },
    /// The grant is at, under or above a protected project path.
    PathProtected,
    /// One path is a file and a folder, or a grant is under a file.
    KindConflict,
    /// A writable grant is under a read-only folder grant.
    NestedModeConflict,
    /// A grant overlaps a mount of the library `worker-clients`.
    LibraryOverlap,
    /// The compose folder is not an absolute POSIX path.
    ComposeDirInvalid,
}

/// One reason why a worker cannot get a seal, and where: a function, the index of an item in
/// its `effects`, the effect's name and the key of its place. The order of the fields is the
/// order of a sorted list.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
pub struct SealDiagnostic {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub function: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub item: Option<usize>,
    #[serde(flatten)]
    pub code: DiagnosticCode,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub effect: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key: Option<KeyRef>,
}

impl SealDiagnostic {
    /// A diagnostic of the whole worker.
    pub(super) fn new(code: DiagnosticCode) -> Self {
        Self {
            function: None,
            item: None,
            code,
            effect: None,
            key: None,
        }
    }
}

impl fmt::Display for SealDiagnostic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(function) = &self.function {
            f.write_str(&short(function))?;
            if let Some(item) = self.item {
                write!(f, " item {item}")?;
            }
            if let Some(effect) = &self.effect {
                write!(f, " ({})", short(effect))?;
            }
            f.write_str(": ")?;
        }
        let place = self
            .key
            .as_ref()
            .map_or_else(|| "the place".to_string(), ToString::to_string);
        let (code, place) = (&self.code, place.as_str());
        write!(f, "{}", Worded { code, place })
    }
}

/// The text of a code about `place`: a key, or what the caller may show of a place.
pub(super) struct Worded<'a> {
    pub code: &'a DiagnosticCode,
    pub place: &'a str,
}

impl fmt::Display for Worded<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let key = self.place;
        match self.code {
            DiagnosticCode::InterfaceUnreadable => f.write_str("interface.json cannot be read"),
            DiagnosticCode::InterfaceSyntax { line, column } => write!(
                f,
                "interface.json is not valid JSON at line {line}, column {column}"
            ),
            DiagnosticCode::InterfaceShape => {
                f.write_str("this part of interface.json does not have the iii.fx/1 shape")
            }
            DiagnosticCode::InterfaceUnbound => {
                f.write_str("the interface.json of this package does not match its locked artifact")
            }
            DiagnosticCode::InterfaceStale => {
                f.write_str("interface.json is older than its source, and fx.stale is refuse")
            }
            DiagnosticCode::LegacyItem => f.write_str(
                "the item has the format before `from`; run fx::check to write the file again",
            ),
            DiagnosticCode::NoPlace => f.write_str("the item names no place that a seal can grant"),
            DiagnosticCode::PlaceConflict => {
                f.write_str("the place names more than one kind of place")
            }
            DiagnosticCode::KeyUnset => write!(f, "{key} is not set, and the type has no default"),
            DiagnosticCode::KeyReserved => {
                write!(
                    f,
                    "{key} is set by compose, so a seal cannot read its value"
                )
            }
            DiagnosticCode::ValueEmpty => write!(f, "the value of {key} is empty"),
            DiagnosticCode::ValueNotText => write!(f, "{key} does not hold a text"),
            DiagnosticCode::ValueNotMap => write!(f, "{key} does not hold a map"),
            DiagnosticCode::KeyInList => {
                write!(f, "{key} is in a list, and a seal does not read lists")
            }
            DiagnosticCode::TooManyPlaces => f.write_str(
                "the keys with `*` in interface.json stand for too many places in the \
                 configuration; use maps with fewer entries",
            ),
            DiagnosticCode::TooManyEntries => write!(
                f,
                "{key} stands for more than {} entries",
                crate::fx::places::MAX_ENTRIES
            ),
            DiagnosticCode::StoredValue => write!(
                f,
                "the stored configuration entry changes {key}, and a value that only the entry \
                 holds (written at run time, or left by an earlier start) places no grant; \
                 write {key} in config_override, or set the entry without it"
            ),
            DiagnosticCode::StoredEntry => write!(
                f,
                "only the stored configuration entry has {key} (written at run time, or left by \
                 an earlier start), so it gives no grant; to remove it, set {key} to null in \
                 config_override; to keep it, write it there"
            ),
            DiagnosticCode::StoredShape => write!(
                f,
                "the stored configuration entry gives {key} a value that is not a map (written at \
                 run time, or left by an earlier start), so it gives no grant; to remove it, set \
                 {key} to null in config_override"
            ),
            DiagnosticCode::NotAnAddress => write!(f, "{key} does not hold a URL or host:port"),
            DiagnosticCode::NoPort => write!(
                f,
                "{key} names no port, and a seal knows no default port for it; write the port"
            ),
            DiagnosticCode::HostNotSealable => write!(
                f,
                "the host of {key} is not a canonical DNS name or IP address"
            ),
            DiagnosticCode::PathParent => write!(f, "the path of {key} has a `..` part"),
            DiagnosticCode::PathInvalid => write!(f, "the path of {key} is not a plain path"),
            DiagnosticCode::PathRelativeHome => write!(
                f,
                "the path of {key} starts with `~`, and the container env sets no absolute HOME"
            ),
            DiagnosticCode::UntrustedPath => f.write_str(
                "the operator does not trust the author of this worker, so a file or folder grant \
                 must come from an env or configuration value that the operator sets",
            ),
            DiagnosticCode::PathReserved { under } => write!(
                f,
                "the path of {key} is at or under {under}, which a sealed guest keeps for itself"
            ),
            DiagnosticCode::PathProtected => write!(
                f,
                "the path of {key} is at, under or above a protected project path \
                 (the compose file, its lock, an env file or .iii)"
            ),
            DiagnosticCode::KindConflict => {
                f.write_str("one path is granted as a file and as a folder, or under a file")
            }
            DiagnosticCode::NestedModeConflict => f.write_str(
                "a writable grant is inside a read-only folder grant; declare the folder writable \
                 or move the grant out of it",
            ),
            DiagnosticCode::LibraryOverlap => {
                f.write_str("the grant overlaps the mount of the library worker-clients")
            }
            DiagnosticCode::ComposeDirInvalid => {
                f.write_str("the compose folder is not an absolute POSIX path")
            }
        }
    }
}

/// What a seal was compiled from, for the operator. Names only.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "note", rename_all = "snake_case")]
pub enum SealNote {
    /// The file is older than its source, under `fx.stale: warn`.
    Stale,
    /// The file was not compared with its source (`fx.stale: ignore`).
    NotCompared,
    /// No `interface.json`: the env names whose values gave an address.
    EnvAddresses { names: Vec<String> },
    /// The worker writes these SQLite databases, and the seal has no `-journal` file for them:
    /// each by its effect and key, and the count of the others.
    NoJournal { places: Vec<String>, more: usize },
}

impl SealNote {
    /// The line that the operator reads at the start of a run, when there is one.
    pub fn notice(&self) -> Option<String> {
        let SealNote::NoJournal { places, more } = self else {
            return None;
        };
        let others = match more {
            0 => String::new(),
            more => format!(", and {more} more"),
        };
        Some(format!(
            "the seal lets the worker write an SQLite database, and not its \"-journal\" file: \
             {}{others}. SQLite makes a file beside the database, so a write fails in the sealed run \
             (\"unable to open database file\")",
            places.join(", ")
        ))
    }
}
