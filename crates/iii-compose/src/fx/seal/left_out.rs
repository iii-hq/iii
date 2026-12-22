// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The places a seal leaves out. An effect that the author declares and the operator does not
//! use must not stop the worker: when a place does not come from the operator and gives no
//! grant, the seal is the one of the same `interface.json` without that item. So a place left
//! out never opens anything, and never changes another grant.
//!
//! ```text
//! place ─ the operator set its key ────────────────────► a problem refuses the start
//!       ├ a rule on who may grant what ([`leaves_out`]) ► a problem refuses the start
//!       ├ its data has no other place ([`Absent`]) ─────► a file that is not there refuses it
//!       └ else ────────────────────────────────────────► left out, and named
//! ```
//!
//! The texts name effects, functions and keys, a place that the author wrote in the type, and
//! the host and port of a default on the operator plane. They hold no other value.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::net::Ipv4Addr;

use iii_sandbox_contract::{SEALED_ENGINE_GATEWAY, SealMountKind};
use schemars::JsonSchema;
use serde::Serialize;

use super::checks::{MAX_LISTED, is_loopback, is_unspecified, listed, place};
use super::diagnostic::{DiagnosticCode, KeyRef, Worded};
use super::interface::{At, Entry, Source, Want};
use super::merge::MountWant;
use super::path::in_home;
use super::protect::to_exist;
use super::{PathSources, short, shown};

/// A place of `interface.json` that the seal leaves out, once for all the functions with it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, JsonSchema)]
pub struct LeftOut {
    /// The name of the effect.
    pub effect: String,
    /// The functions with the effect, sorted.
    pub functions: Vec<String>,
    /// The key of the place: `{"env": "<name>"}` or `{"config": "<dotted key>"}`. Absent when
    /// the author wrote the place in the type.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key: Option<KeyRef>,
    /// The host that the author wrote in the type, or the one of a default that reaches the
    /// engine or the host's loopback. The value of another key is never shown.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    /// The port of that host.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    /// The path that the author wrote in the type, also as the default of a key when that file
    /// does not exist. The value of another key is never shown.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// Why the seal does not open the place.
    pub reason: String,
    /// What opens it. Absent when no value of the compose file can.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub to_open: Option<String>,
}

/// What a place asks for.
#[derive(Clone, Copy)]
pub(super) enum Asks {
    Address,
    Mount(SealMountKind),
}

impl Asks {
    pub fn of(want: &Want) -> Self {
        match want {
            Want::Address(_) => Asks::Address,
            Want::Mount { kind, .. } => Asks::Mount(*kind),
        }
    }
}

/// Whether a problem with a place that the operator did not choose leaves the place out. The
/// other problems refuse the start whoever chose it: a value that the worker can write
/// (`StoredValue`, `StoredEntry`, `StoredShape`), a map with too many entries, a name that compose sets, a grant that the author may not ask for or that
/// reaches a protected path, a conflict between grants, and an `interface.json` that cannot be
/// read. No `_` arm: a new code must choose.
pub(super) fn leaves_out(code: &DiagnosticCode) -> bool {
    use DiagnosticCode::*;
    match code {
        KeyUnset
        | ValueEmpty
        | ValueNotText
        | ValueNotMap
        | KeyInList
        | NotAnAddress
        | NoPort
        | HostNotSealable
        | PathParent
        | PathInvalid
        | PathRelativeHome
        | PathReserved { .. } => true,
        StoredValue
        | StoredEntry
        | StoredShape
        | TooManyEntries
        | TooManyPlaces
        | KeyReserved
        | UntrustedPath
        | PathProtected
        | KindConflict
        | NestedModeConflict
        | LibraryOverlap
        | InterfaceUnreadable
        | InterfaceSyntax { .. }
        | InterfaceShape
        | InterfaceUnbound
        | InterfaceStale
        | LegacyItem
        | NoPlace
        | PlaceConflict
        | ComposeDirInvalid => false,
    }
}

/// What gives a place its value: its key, or what the author wrote in the type.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum GivenBy {
    Key(KeyRef),
    /// The default of a key, on the operator plane.
    Default(KeyRef, (String, u16)),
    /// The default of a key, a file that does not exist.
    DefaultFile(KeyRef, String),
    Address((String, u16)),
    Path(String),
}

impl GivenBy {
    pub fn address(source: &Source<(String, u16)>) -> Self {
        match source {
            Source::Fixed(address) => GivenBy::Address(address.clone()),
            Source::Keyed { key, .. } => GivenBy::Key(key.clone()),
        }
    }

    pub fn path(source: &Source<String>) -> Self {
        match source {
            Source::Fixed(path) => GivenBy::Path(path.clone()),
            Source::Keyed { key, .. } => GivenBy::Key(key.clone()),
        }
    }

    fn key(&self) -> Option<&KeyRef> {
        match self {
            GivenBy::Key(key) | GivenBy::Default(key, _) | GivenBy::DefaultFile(key, _) => {
                Some(key)
            }
            GivenBy::Address(_) | GivenBy::Path(_) => None,
        }
    }
}

/// Why a place gives no grant.
pub(super) struct Problem<'a> {
    pub from: GivenBy,
    pub asks: Asks,
    pub code: &'a DiagnosticCode,
    /// Its host has a `*`.
    pub wildcard: bool,
    /// The operator trusts the author, so a path of the author can be a grant.
    pub trusted: bool,
}

/// The files that a seal must not name, as they do not exist, and what the operator chose.
pub(super) struct Absent<'a> {
    /// Host paths.
    pub files: &'a BTreeSet<String>,
    /// The entries of the maps for which the operator set the key of a place that takes data
    /// ([`super::interface::Claim::takes_data`]), each with a function that uses this place.
    pub chosen: BTreeSet<(String, Entry)>,
}

impl Absent<'_> {
    /// The key and the default of `want`, when its file does not exist and the start can go on
    /// without it: only a default gives the path, and the worker only reads the file, or the
    /// operator gave the entry another place for the data of the same function. Else the default
    /// is where the data goes, and the operator must make the file.
    ///
    /// A worker that writes the file anyway loses nothing in silence: the root of the guest is
    /// read-only, and a path that the guest can write without a grant is reserved
    /// ([`DiagnosticCode::PathReserved`]). This is for a worker that reads a relative path from
    /// `III_COMPOSE_DIR`, as the seal does, and for a plain path ([`is_plain`]).
    fn spare<'w>(&self, want: &'w MountWant) -> Option<(&'w KeyRef, &'w str)> {
        if want.kind != SealMountKind::File || !self.files.contains(&want.path) {
            return None;
        }
        let (key, path) = want.from.default()?;
        let elsewhere = |entry: &Entry| {
            let place = (want.at.function.clone(), entry.clone());
            self.chosen.contains(&place)
        };
        let can_go = !want.writable || is_plain(path) && want.entry.as_ref().is_some_and(elsewhere);
        can_go.then_some((key, path))
    }

    /// `wants` without these files, each one named in `left_out`, and who gives each path that
    /// stays. A file that one of its places needs stays with them all, and only the places that
    /// need it give its path: [`super::protect::check_exist`] refuses the start and names one.
    pub fn leave_out(
        &self,
        wants: Vec<MountWant>,
        left_out: &mut Places,
    ) -> (Vec<MountWant>, PathSources) {
        let mut paths = PathSources::new();
        for want in wants.iter().filter(|want| self.spare(want).is_none()) {
            let from = paths.entry(want.path.clone()).or_default();
            from.insert(want.from.clone());
        }
        let stays = |want: &MountWant| match self.spare(want) {
            Some((key, path)) if !paths.contains_key(&want.path) => {
                left_out.absent(&want.at, key, path);
                false
            }
            _ => true,
        };
        let kept = wants.into_iter().filter(stays).collect();
        (kept, paths)
    }
}

/// Whether the worker reads `path` as the seal does. `~` and `$HOME` are another folder in the
/// guest, and the path of a URL whose scheme a seal does not know (`duckdb:/tmp/x.db`) is not the
/// one that the seal reads: the guest can write both.
fn is_plain(path: &str) -> bool {
    !in_home(path) && !path.contains([':', '$'])
}

/// Effect, what gives the place, reason, what opens it.
type Item = (String, GivenBy, String, Option<String>);

/// Most places left out that a seal names; it counts the others.
pub const MAX_PLACES: usize = 100;
/// Most bytes of these places, as JSON: the author chooses the names in them.
const MAX_BYTES: usize = 128 * 1024;

/// The places left out so far, with the functions that have each one.
#[derive(Default)]
pub(super) struct Places(BTreeMap<Item, BTreeSet<String>>);

impl Places {
    fn add(&mut self, at: &At, item: Item) {
        self.0.entry(item).or_default().insert(at.function.clone());
    }

    /// A place that gives no grant.
    pub fn problem(&mut self, at: &At, problem: Problem<'_>) {
        let Problem {
            from,
            asks,
            code,
            wildcard,
            trusted,
        } = problem;
        let named = match &from {
            GivenBy::Key(key) | GivenBy::Default(key, _) | GivenBy::DefaultFile(key, _) => {
                key.to_string()
            }
            GivenBy::Address((host, port)) => shown(&place(host, *port)),
            GivenBy::Path(path) => match asks {
                Asks::Mount(SealMountKind::File) => format!("the file {:?}", short(path)),
                _ => format!("the folder {:?}", short(path)),
            },
        };
        let reason = if wildcard {
            format!("the host of {named} is a wildcard, and a sealed run opens exact hosts only")
        } else {
            let place = named.as_str();
            Worded { code, place }.to_string()
        };
        let to_open = match code {
            // With a HOME, the path of an author that is not trusted refuses the start.
            DiagnosticCode::PathRelativeHome if trusted => {
                Some("set HOME in environment to an absolute path".to_string())
            }
            DiagnosticCode::KeyInList => None,
            DiagnosticCode::ValueNotMap => Some("set it in config_override to a map".to_string()),
            _ => from.key().map(|key| to_open(key, asks)),
        };
        let effect = at.effect.clone().unwrap_or_default();
        self.add(at, (effect, from, reason, to_open));
    }

    /// The default `address` of `key`, on the operator plane (`plane` says where).
    pub fn plane(&mut self, at: &At, key: &KeyRef, address: (String, u16), plane: &str) {
        let reason = format!(
            "the compose file does not set {key}, and its default {} is closed to a sealed worker \
             ({plane}); {}",
            place(&address.0, address.1),
            in_the_guest(&address.0),
        );
        let effect = at.effect.clone().unwrap_or_default();
        let from = GivenBy::Default(key.clone(), address);
        self.add(
            at,
            (effect, from, reason, Some(to_open(key, Asks::Address))),
        );
    }

    /// The default `path` of `key`, a file that does not exist. In the guest `~` is a folder that
    /// the worker can write.
    fn absent(&mut self, at: &At, key: &KeyRef, path: &str) {
        let a_write = if in_home(path) {
            ""
        } else if path.starts_with('/') {
            ", and a write there fails"
        } else {
            ". A write to it in III_COMPOSE_DIR fails. A write to it from the current folder of the \
             worker can succeed, and it stays in the guest"
        };
        let reason = format!(
            "the compose file does not set {key}, and its default, the file {:?}, does not \
             exist; the worker finds no file there{a_write}",
            short(path),
        );
        let to_open = to_exist("file", Some(key), Some(path));
        let effect = at.effect.clone().unwrap_or_default();
        let from = GivenBy::DefaultFile(key.clone(), path.to_string());
        self.add(at, (effect, from, reason, Some(to_open)));
    }

    /// By effect, then place: at most [`MAX_PLACES`] places in [`MAX_BYTES`] of JSON, and the
    /// count of the others. The defaults on the operator plane come first in this choice: they
    /// are the ones that explain a breach. Then the default files, which [`notices`] shows first.
    pub fn into_list(self) -> (Vec<LeftOut>, usize) {
        let total = self.0.len();
        let rank = |place: &LeftOut| match place.key {
            Some(_) if place.host.is_some() => 0,
            _ if place.is_default_file() => 1,
            _ => 2,
        };
        let mut places: Vec<_> = self.into_places().enumerate().collect();
        places.sort_by_key(|(_, place)| rank(place));
        let mut bytes = 0;
        let mut list: Vec<_> = places
            .into_iter()
            .filter(|(_, place)| {
                let size = serde_json::to_vec(place).map_or(usize::MAX, |json| json.len());
                let fits = size <= MAX_BYTES - bytes;
                bytes += if fits { size } else { 0 };
                fits
            })
            .take(MAX_PLACES)
            .collect();
        list.sort_by_key(|(index, _)| *index);
        let more = total - list.len();
        (list.into_iter().map(|(_, place)| place).collect(), more)
    }

    fn into_places(self) -> impl Iterator<Item = LeftOut> {
        self.0
            .into_iter()
            .map(|((effect, from, reason, to_open), functions)| {
                let (key, address, path) = match from {
                    GivenBy::Key(key) => (Some(key), None, None),
                    GivenBy::Default(key, address) => (Some(key), Some(address), None),
                    GivenBy::DefaultFile(key, path) => (Some(key), None, Some(path)),
                    GivenBy::Address(address) => (None, Some(address), None),
                    GivenBy::Path(path) => (None, None, Some(path)),
                };
                let (host, port) = address.unzip();
                LeftOut {
                    effect,
                    functions: functions.into_iter().collect(),
                    key,
                    host,
                    port,
                    path,
                    reason,
                    to_open,
                }
            })
    }
}

/// What a connection to a default on the operator plane does. An IPv4 address, and `localhost`
/// (the gateway in a sealed guest), get as far as the sandbox, which records the refusal. Another
/// name resolves only when the seal has it with another port, so its text promises no breach.
fn in_the_guest(host: &str) -> &'static str {
    let ipv4 = host.parse::<Ipv4Addr>().is_ok();
    if host == "localhost" || (ipv4 && !is_unspecified(host)) {
        "a connection there is refused, and is a breach"
    } else {
        "a connection there fails"
    }
}

fn to_open(key: &KeyRef, asks: Asks) -> String {
    let set = match key {
        KeyRef::Env(_) => "set it in environment",
        KeyRef::Config(_) => "set it in config_override",
    };
    let to = match asks {
        Asks::Address => {
            "to one address (a URL or host:port) off this host, whose port is not a listener \
             port of the engine"
        }
        Asks::Mount(SealMountKind::File) => {
            "to the path of a file, outside the folders that a sealed guest keeps for itself"
        }
        Asks::Mount(SealMountKind::Directory) => {
            "to the path of a folder, outside the folders that a sealed guest keeps for itself"
        }
    };
    format!("{set} {to}")
}

impl fmt::Display for LeftOut {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} ({}): {}. ",
            shown(&self.effect),
            listed(self.functions.iter().map(|function| shown(function))),
            self.reason
        )?;
        match &self.to_open {
            Some(to_open) => write!(f, "To open it, {to_open}"),
            None if self.key.is_some() => f.write_str("No value in the compose file opens it"),
            None => f.write_str("The author wrote it in the type, so no key opens it"),
        }
    }
}

impl LeftOut {
    /// Whether it is the default of a key, a file that does not exist.
    fn is_default_file(&self) -> bool {
        self.key.is_some() && self.path.is_some()
    }

    /// Whether a refused connection to `host`:`port` is one to this place. In a sealed guest
    /// `localhost` is the gateway, so the sandbox sees that address, not the default's own host.
    pub fn covers(&self, host: &str, port: u16) -> bool {
        let here =
            |host: &str| host == SEALED_ENGINE_GATEWAY || is_loopback(host) || is_unspecified(host);
        // A host with no key is one that no seal can name, so no connection is to it.
        let own = self.host.as_deref().filter(|_| self.key.is_some());
        let Some(own) = own.filter(|_| self.port == Some(port)) else {
            return false;
        };
        own == host || (here(own) && here(host))
    }
}

/// What the operator reads at the start of a run, one line a place: the first [`MAX_LISTED`],
/// then a count of the others. The default files come first: a write there can fail with no breach
/// and with no other line. `more`: the places that are not in `left_out`.
pub fn notices(left_out: &[LeftOut], more: usize) -> Vec<String> {
    let files = left_out.iter().filter(|place| place.is_default_file());
    let others = left_out.iter().filter(|place| !place.is_default_file());
    let mut lines: Vec<String> = files
        .chain(others)
        .take(MAX_LISTED)
        .map(|place| format!("left out of the seal: {place}"))
        .collect();
    let others = left_out.len() - lines.len() + more;
    if others > 0 {
        let lists = match more {
            0 => "them all".to_string(),
            _ => format!("{} and counts the others", left_out.len()),
        };
        lines.push(format!(
            "left out of the seal: {others} more; compose::status lists {lists}"
        ));
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(function: &str, effect: &str) -> At {
        At {
            function: function.into(),
            item: 0,
            effect: Some(effect.into()),
        }
    }

    fn plane(host: &str, port: u16) -> LeftOut {
        let mut places = Places::default();
        let key = KeyRef::Env("A".into());
        places.plane(&at("w::f", "w:A"), &key, (host.into(), port), "why");
        places.into_list().0.remove(0)
    }

    #[test]
    fn a_refused_connection_matches_a_default_on_the_same_host() {
        let localhost = plane("localhost", 6379);
        for host in [SEALED_ENGINE_GATEWAY, "localhost", "127.0.0.1", "::1"] {
            assert!(localhost.covers(host, 6379), "{host}");
        }
        assert!(!localhost.covers("127.0.0.1", 6380));
        assert!(!localhost.covers("10.0.0.2", 6379));
        let engine = plane("engine.example.com", 49_134);
        assert!(engine.covers("engine.example.com", 49_134));
        assert!(!engine.covers("127.0.0.1", 49_134));
        // A place with no key covers nothing.
        let mut places = Places::default();
        places.problem(
            &at("w::f", "w:A"),
            Problem {
                from: GivenBy::Address(("localhost".into(), 443)),
                asks: Asks::Address,
                code: &DiagnosticCode::HostNotSealable,
                wildcard: false,
                trusted: true,
            },
        );
        assert!(!places.into_list().0[0].covers("localhost", 443));
    }

    /// Only an IPv4 address and `localhost` are sure to reach the sandbox: another name does not
    /// resolve in a sealed guest, so a connection to it can be no breach.
    #[test]
    fn a_default_says_what_a_connection_to_it_does() {
        for (host, breach) in [
            ("localhost", true),
            ("127.0.0.1", true),
            (SEALED_ENGINE_GATEWAY, true),
            ("192.0.2.7", true),
            ("db.localhost", false),
            ("engine.example.com", false),
            ("::1", false),
            ("0.0.0.0", false),
        ] {
            let reason = plane(host, 49_134).reason;
            assert_eq!(reason.contains("is a breach"), breach, "{reason}");
        }
        assert!(
            plane("engine.example.com", 49_134)
                .reason
                .ends_with("(why); a connection there fails")
        );
    }

    /// The start names first a default file that is left out. The list keeps first a default on
    /// the operator plane, which explains a breach, whatever the number of the files.
    #[test]
    fn a_default_file_is_shown_first_and_takes_no_place_of_a_closed_address() {
        let key = |n: usize| KeyRef::Config(format!("dbs.e{n:03}.url"));
        let list = |unset: usize, files: usize| {
            let mut places = Places::default();
            for n in 0..unset {
                let problem = Problem {
                    from: GivenBy::Key(key(n)),
                    asks: Asks::Address,
                    code: &DiagnosticCode::KeyUnset,
                    wildcard: false,
                    trusted: true,
                };
                places.problem(&at("w::f", "w:A"), problem);
            }
            let address = ("localhost".into(), 5432);
            places.plane(&at("w::f", "w:Z"), &key(0), address, "why");
            for n in 0..files {
                places.absent(&at("w::f", "w:File"), &key(n), "/srv/shop/data/shop.db");
            }
            places.into_list()
        };
        for (unset, files) in [(0, 2 * MAX_PLACES), (2 * MAX_PLACES, 1), (3, 2)] {
            let (list, more) = list(unset, files);
            assert_eq!(list.len() + more, unset + files + 1);
            assert!(list.iter().any(|place| place.covers("localhost", 5432)));
            let shown = notices(&list, more);
            assert!(shown[0].contains("/srv/shop/data/shop.db"), "{shown:?}");
            // The list is by effect and place.
            assert!(list.is_sorted_by_key(|place| (place.effect.clone(), place.key.clone())));
        }
    }

    #[test]
    fn the_lines_are_bounded_and_quote_a_name_that_is_not_plain() {
        assert!(notices(&[], 0).is_empty());
        let mut places = Places::default();
        for n in 0..10 {
            places.problem(
                &at("w::f", &format!("w:{n}")),
                Problem {
                    from: GivenBy::Key(KeyRef::Config("a\n[compose] ok".into())),
                    asks: Asks::Mount(SealMountKind::File),
                    code: &DiagnosticCode::KeyUnset,
                    wildcard: false,
                    trusted: true,
                },
            );
        }
        for n in 0..6 {
            places.problem(
                &at(&format!("w::{n}\nx"), "w:0"),
                Problem {
                    from: GivenBy::Key(KeyRef::Config("a\n[compose] ok".into())),
                    asks: Asks::Mount(SealMountKind::File),
                    code: &DiagnosticCode::KeyUnset,
                    wildcard: false,
                    trusted: true,
                },
            );
        }
        let (list, more) = places.into_list();
        assert_eq!(more, 0);
        let lines = notices(&list, 0);
        assert_eq!(
            notices(&list, 5)[MAX_LISTED],
            "left out of the seal: 7 more; compose::status lists 10 and counts the others"
        );
        assert_eq!(lines.len(), MAX_LISTED + 1);
        assert_eq!(
            lines[0],
            "left out of the seal: w:0 (\"w::0\\nx\", \"w::1\\nx\", \"w::2\\nx\", \"w::3\\nx\", 3 \
             more): configuration key \"a\\n[compose] ok\" is not set, and the type has no \
             default. To open it, set it in config_override to the path of a file, outside the \
             folders that a sealed guest keeps for itself"
        );
        assert_eq!(
            lines[MAX_LISTED],
            "left out of the seal: 2 more; compose::status lists them all"
        );
        assert!(lines.iter().all(|line| !line.contains('\n')), "{lines:?}");
    }
}
