// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! What a call did, against the effect types of its function.
//!
//! The test sees five kinds of thing ([`Thing`]): an outside connection, an
//! HTTP request that a mock got, a table that a test database read or changed,
//! a write or a delete on the disk of the VM, and a call to a function of
//! another worker. Each thing must have a type on a line that ran in that call.
//! A call to another worker needs no type: the caller gets what the called
//! function does ([`does`]).

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Component, Path, PathBuf};

use iii_fx_coverage::FileTotal;
use iii_fx_scan::{Call, EFFECT, OTHER_ID, START, Type, Unread, Value};
use indexmap::IndexMap;

use super::databases::{not_listed_table, same_table};
use super::json::{Json, Obj, dumps_sorted, py_repr, py_str};
use super::places::{given_by, public};
use super::refusals::shown;
use super::run::{FileChange, Flow, Request, Step};
use super::vm::{FOLDER_CREATED, WORK};
use crate::fx_obj;

/// The kinds of place of a thing that holds data.
pub const DATA: [&str; 4] = ["table", "folder", "file", "memory"];

/// An effect type of the source, with its place resolved (see [`super::places`]).
#[derive(Clone, Debug, PartialEq)]
pub struct Found {
    pub file: String,
    pub line: usize,
    /// The statement that the type marks: (first, last).
    pub lines: (usize, usize),
    /// The type, as written: `Write<Orders>`.
    pub text: String,
    /// What it means, or None when the test cannot read it.
    pub effect: Option<Obj>,
    /// Why `effect` is None.
    pub why: String,
    pub functions: Vec<String>,
}

impl Found {
    /// `file:line`.
    pub fn place(&self) -> String {
        format!("{}:{}", self.file, self.line)
    }

    fn kind(&self) -> Option<&str> {
        self.effect.as_ref().and_then(kind_of)
    }
}

impl From<&Type> for Found {
    fn from(found: &Type) -> Self {
        Found {
            file: found.file.clone(),
            line: found.line,
            lines: found.lines,
            text: found.text.clone(),
            effect: found.effect.as_ref().map(|effect| {
                effect
                    .0
                    .iter()
                    .map(|(key, value)| (key.clone(), value_json(value.as_ref())))
                    .collect()
            }),
            why: found.why.clone(),
            functions: found.functions.clone(),
        }
    }
}

fn value_json(value: Option<&Value>) -> Json {
    match value {
        None => Json::Null,
        Some(Value::Text(text)) => Json::from(text.as_str()),
        Some(Value::Int(number)) => match u64::try_from(*number) {
            Ok(positive) => Json::from(positive),
            Err(_) => i64::try_from(*number).map_or(Json::Null, Json::from),
        },
        Some(Value::Ref(name)) => Json::Array(vec!["ref".into(), name.as_str().into()]),
        Some(Value::Address { kind, parts }) => Json::Array(
            std::iter::once(Json::from(kind.as_str()))
                .chain(parts.iter().map(|part| value_json(part.as_ref())))
                .collect(),
        ),
    }
}

/// `effect["kind"]`.
pub fn kind_of(effect: &Obj) -> Option<&str> {
    effect.get("kind").and_then(Json::as_str)
}

/// A thing that the test saw in one step.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Thing {
    /// An outside connection: protocol, host, port.
    External {
        protocol: String,
        host: String,
        port: u16,
    },
    /// An HTTP request that a mock got: host, port, method.
    Http {
        host: String,
        port: u16,
        method: String,
    },
    /// A table that a test database read or changed.
    Table {
        access: String,
        table: String,
        host: String,
        port: u16,
    },
    /// A write or a delete on the disk of the VM.
    File { access: String, path: String },
    /// A folder that was not there before.
    Folder { path: String },
    /// A call to a function of another worker.
    Call(String),
}

impl Thing {
    /// The text of the Python tuple, by which the demo sorts the things.
    pub fn repr(&self) -> String {
        match self {
            Thing::External {
                protocol,
                host,
                port,
            } => format!(
                "('external', {}, {}, {port})",
                py_repr(protocol),
                py_repr(host)
            ),
            Thing::Http { host, port, method } => {
                format!("('http', {}, {port}, {})", py_repr(host), py_repr(method))
            }
            Thing::Table {
                access,
                table,
                host,
                port,
            } => format!(
                "('table', {}, {}, {}, {port})",
                py_repr(access),
                py_repr(table),
                py_repr(host)
            ),
            Thing::File { access, path } => {
                format!("('file', {}, {})", py_repr(access), py_repr(path))
            }
            Thing::Folder { path } => format!("('file', 'write', {})", py_repr(path)),
            Thing::Call(function) => format!("('call', {})", py_repr(function)),
        }
    }

    /// Only Get and Post name HTTP methods. Delete and Connect have other meanings.
    pub(super) fn unsupported_http_method(&self) -> bool {
        let Self::Http { method, .. } = self else {
            return false;
        };
        !method.eq_ignore_ascii_case("GET") && !method.eq_ignore_ascii_case("POST")
    }

    /// The thing in a line of an error.
    pub fn text(&self) -> String {
        match self {
            // The port is the resolver's: it says nothing.
            Thing::External { protocol, host, .. } if protocol == NAME => format!("dns {host}"),
            Thing::External {
                protocol,
                host,
                port,
            } => format!("{protocol} {host}:{port}"),
            Thing::Http { host, port, method } => format!("{method} {host}:{port}"),
            Thing::Table {
                access,
                table,
                host,
                port,
            } => format!("{access} of the table {table} on {host}:{port}"),
            Thing::File { access, path } => format!("{access} of the file {path}"),
            Thing::Folder { path } => format!("write of the folder {path}"),
            Thing::Call(function) => format!("call {}", shown(function)),
        }
    }
}

/// Why a file is not an effect of the worker (the SDK's marker), or None. The driver leaves out
/// the caches that Python makes ([`super::vm::without_python_caches`]).
pub fn not_listed(path: &str) -> Option<&'static str> {
    if path == "/.iii" || path.starts_with("/.iii/") {
        return Some("iii SDK");
    }
    None
}

/// Whether the effect says the HTTP method of a request to a host.
pub fn has_method(effect: &Obj) -> bool {
    let of_host = effect.contains_key("host") && !effect.contains_key("table");
    of_host && kind_of(effect) != Some("connect")
}

/// The flows of a step as things. A flow to a destination whose mock got HTTP
/// requests is one thing per method.
pub fn things(found: &[Flow], requests: &[Request]) -> Vec<Thing> {
    let mut out = Vec::new();
    for flow in found {
        let mut methods: Vec<&str> = requests
            .iter()
            .filter(|r| r.kind == "http" && r.host == flow.host && r.port == flow.port)
            .filter_map(|r| r.method.as_deref())
            .filter(|method| !method.is_empty())
            .collect();
        methods.sort_unstable();
        methods.dedup();
        if methods.is_empty() {
            out.push(Thing::External {
                protocol: flow.protocol.clone(),
                host: flow.host.clone(),
                port: flow.port,
            });
        }
        out.extend(methods.into_iter().map(|method| Thing::Http {
            host: flow.host.clone(),
            port: flow.port,
            method: method.to_string(),
        }));
    }
    out
}

/// The protocol of a name that the worker asked for and did not connect to.
pub(super) const NAME: &str = "dns";

/// The protocol of a connection with an operation that the check made fail. Nobody saw its
/// statement or its method, and the library can refuse the next ones with no syscall. So a type
/// that says more than the address does not explain it: another table can be missing.
pub(super) const TRIED: &str = "tried";

/// The operation of `flow` that the check made fail.
pub(super) fn tried(flow: &Flow) -> Thing {
    Thing::External {
        protocol: TRIED.into(),
        host: flow.host.clone(),
        port: flow.port,
    }
}

/// What the target did in a step: its flows, its tables on the test databases, its writes (not
/// the SDK's), and its calls to functions that it did not have then: not in `mine`, or in
/// `not_own`. In the order seen.
pub fn seen_of(step: &Step, mine: &impl Fn(&str) -> bool) -> Vec<Thing> {
    let mut out = things(&step.found, &step.requests);
    // A name can carry data out with no connection after it.
    out.extend(step.dns_only.iter().map(|name| Thing::External {
        protocol: NAME.into(),
        host: name.clone(),
        port: 53,
    }));
    // What the check made fail on a connection: no other record has it.
    out.extend(step.happened.tried_at.iter().map(tried));
    for db in &step.databases {
        out.extend(
            db.tables
                .iter()
                .filter(|seen| !not_listed_table(&seen.access, &seen.table))
                .map(|seen| Thing::Table {
                    access: seen.access.clone(),
                    table: seen.table.clone(),
                    host: db.host.clone(),
                    port: db.port,
                }),
        );
    }
    out.extend(
        // An operation that the check made fail is an effect that the worker tried. A folder that
        // it did not make is not there: it is as a file.
        step.files
            .iter()
            .map(|change| (change, change.detail == FOLDER_CREATED))
            .chain(step.happened.tried.iter().map(|change| (change, false)))
            .filter(|(FileChange { path, .. }, _)| not_listed(path).is_none())
            .map(|(change, is_folder)| match is_folder {
                true => Thing::Folder {
                    path: change.path.clone(),
                },
                false => Thing::File {
                    access: change.access.clone(),
                    path: change.path.clone(),
                },
            }),
    );
    out.extend(
        step.calls
            .iter()
            .filter(|called| !mine(called) || step.not_own.contains(called))
            .map(|called| Thing::Call(called.clone())),
    );
    let mut unique = Vec::with_capacity(out.len());
    for thing in out {
        if !unique.contains(&thing) {
            unique.push(thing);
        }
    }
    unique
}

/// The path of a type as the disk has it: a relative one, such as `sqlite:./data/a.db` in a
/// configuration, starts in the folder where the worker starts. None for no path.
fn on_disk(place: &str) -> Option<PathBuf> {
    let mut out = PathBuf::from("/");
    for part in Path::new(WORK).join(place).components() {
        match part {
            Component::Normal(name) => out.push(name),
            Component::ParentDir => {
                out.pop();
            }
            _ => {}
        }
    }
    (!place.is_empty()).then_some(out)
}

/// The files and the folders that the effect names, in the test.
fn paths_of(effect: &Obj) -> [Vec<PathBuf>; 2] {
    let entries = effect.get("test_places").and_then(Json::as_array);
    [("test_file", "file"), ("test_folder", "folder")].map(|(test, key)| {
        let places: Vec<&Json> = match entries.filter(|_| effect.contains_key(key)) {
            Some(places) => places.iter().collect(),
            None => effect
                .get(test)
                .or_else(|| effect.get(key))
                .into_iter()
                .collect(),
        };
        let places = places.into_iter().filter_map(Json::as_str);
        places.filter_map(on_disk).collect()
    })
}

/// Whether the effect names the path, or a folder that has it.
fn names_path(effect: &Obj, path: &str) -> bool {
    let [files, folders] = paths_of(effect);
    files.iter().any(|file| file == Path::new(path))
        || folders
            .iter()
            .any(|folder| Path::new(path).starts_with(folder))
}

/// Whether the thing is only a new folder on the way to what the effect writes. A worker that makes
/// its file in `data/` makes `data` too: the type explains it, but the test did not see the effect.
pub fn is_on_the_way(effect: Option<&Obj>, seen: &Thing) -> bool {
    let (Some(effect), Thing::Folder { path }) = (effect, seen) else {
        return false;
    };
    let is_below = |place: &PathBuf| place.starts_with(path);
    kind_of(effect) == Some("write")
        && !names_path(effect, path)
        && paths_of(effect).iter().flatten().any(is_below)
}

/// Whether the thing is a name that was only asked for. A type explains it, but it is no
/// connection: it is no evidence that the effect of the type happened.
pub(super) fn is_name(thing: &Thing) -> bool {
    matches!(thing, Thing::External { protocol, .. } if protocol == NAME)
}

/// The host that a name is of: a service name (`_mongodb._tcp.db.internal`) is of what stays
/// after its leading labels that begin with `_`.
pub(super) fn host_of(name: &str) -> &str {
    let mut name = name;
    while let Some((label, rest)) = name.split_once('.')
        && label.starts_with('_')
    {
        name = rest;
    }
    name
}

/// True when the effect of a type explains what the test saw. A type that names
/// a key has the address and the path of the test.
pub fn covers(effect: Option<&Obj>, seen: &Thing) -> bool {
    let Some(effect) = effect else {
        return false;
    };
    let pick = |test: &str, key: &str| effect.get(test).or_else(|| effect.get(key));
    // The place of each entry of a key with `*`; no other place counts then.
    let entries = effect.get("test_places").and_then(Json::as_array);
    let is_at = |at_host: Option<&Json>, at_port: Option<&Json>, host: &str, port: u16| {
        at_host.and_then(Json::as_str) == Some(host)
            && at_port
                .and_then(|p| match p {
                    Json::Number(n) => n.as_f64(),
                    _ => None,
                })
                .is_some_and(|p| p == f64::from(port))
    };
    let at = |host: &str, port: u16| match entries {
        Some(places) => places
            .iter()
            .filter_map(Json::as_obj)
            .any(|place| is_at(place.get("host"), place.get("port"), host, port)),
        None => is_at(
            pick("test_host", "host"),
            pick("test_port", "port"),
            host,
            port,
        ),
    };
    // A name has no port: a type of its host, on any port, explains it.
    let names = |name: &str| {
        let host = host_of(name);
        let is_of = |at: Option<&Json>| {
            at.and_then(Json::as_str)
                .is_some_and(|at| at.eq_ignore_ascii_case(host))
        };
        match entries {
            Some(places) => places
                .iter()
                .filter_map(Json::as_obj)
                .any(|place| is_of(place.get("host"))),
            None => is_of(pick("test_host", "host")),
        }
    };
    let kind = kind_of(effect);
    match seen {
        Thing::External { protocol, host, .. } if protocol == NAME => names(host),
        // A mock sees the method: only the type of that method explains it.
        Thing::Http { host, port, method } => {
            !seen.unsupported_http_method()
                && at(host, *port)
                && kind == Some(method.to_lowercase().as_str())
        }
        // A table is on the host of its store. Over TCP a read and a write look the same:
        // see `not_seen`.
        Thing::External {
            protocol,
            host,
            port,
        } => at(host, *port) && (protocol != TRIED || kind == Some("connect")),
        // `UPDATE ... WHERE` and `DELETE ... WHERE` read their table, and the database does not
        // tell that read from another one: a type that writes or deletes explains it.
        Thing::Table {
            access,
            table,
            host,
            port,
        } => {
            let same = kind == Some(access.as_str())
                || (access == "read" && matches!(kind, Some("write" | "delete")));
            let stated = effect.get("table").and_then(Json::as_str);
            same && at(host, *port) && stated.is_some_and(|stated| same_table(stated, table))
        }
        Thing::File { access, path } => kind == Some(access.as_str()) && names_path(effect, path),
        Thing::Folder { path } => {
            kind == Some("write") && names_path(effect, path) || is_on_the_way(Some(effect), seen)
        }
        Thing::Call(function) => {
            kind == Some("call") && effect.get("function").and_then(Json::as_str) == Some(function)
        }
    }
}

/// True when the test can see the effect: a connection, a write or a delete on
/// the disk, a call. It cannot see a read of a file, or the memory of the worker.
pub fn visible(effect: &Obj) -> bool {
    if effect.contains_key("folder") || effect.contains_key("file") {
        return matches!(kind_of(effect), Some("write" | "delete"));
    }
    kind_of(effect) == Some("call") || effect.contains_key("host") || given_by(effect).is_some()
}

/// The key with `*` that gives an effect a place for each entry. The place of an entry is not for
/// a text: it is only in the configuration.
pub(super) fn entries_key(effect: &Obj) -> Option<String> {
    effect.get("test_places")?;
    Some(py_str(given_by(effect)?.1))
}

/// What the check cannot see of an effect, for the author, or None. A read, a write or a
/// delete of data on a host (a table) is a connection for the check: it does not see which one
/// the function does. An effect type with a text here keeps its function at most `declared`.
///
/// On a test database the check sees the operation: [`super::databases`] decides there. A `get`
/// or a `post` has its method, and a `connect` says nothing of reads and writes.
pub fn not_seen(effect: &Obj) -> Option<String> {
    if !matches!(kind_of(effect), Some("read" | "write" | "delete")) {
        return None;
    }
    let host = effect.get("host")?;
    let text = |key: &str| effect.get(key).map(py_str).unwrap_or_default();
    // A key that gives no one address leaves a null host.
    let null_host = || given_by(effect).filter(|_| host.is_null());
    let on = match entries_key(effect).or_else(|| Some(py_str(null_host()?.1))) {
        Some(key) => format!("the host of `{key}`"),
        None => format!("{}:{}", py_str(host), text("port")),
    };
    Some(format!(
        "its table {} is on {on}: the check cannot see if the function reads or writes there. \
         For Postgres, add a `postgres` entry to `fixtures` in cases.json",
        text("table"),
    ))
}

/// The lines that ran in a step: `{file: [line]}`.
pub type Ran = BTreeMap<String, Vec<u32>>;

/// True when a line of the statement of a type ran. Without coverage, every line counts.
pub fn ran_in(found: &Found, ran: Option<&Ran>) -> bool {
    let Some(ran) = ran else {
        return true;
    };
    let (first, last) = found.lines;
    ran.get(&found.file).is_some_and(|lines| {
        lines
            .iter()
            .any(|&n| (first..=last).contains(&(n as usize)))
    })
}

/// The types with a line that has no count, as in the body of an `async fn` with `#[instrument]`,
/// and none with a count: nobody knows of them if a line ran. `ran` and `total` are of the start: a
/// line with a count has the same place in each step.
pub fn with_no_count(
    types: &[Found],
    ran: Option<&Ran>,
    total: &BTreeMap<String, FileTotal>,
) -> BTreeSet<usize> {
    let is_one = |found: &Found| {
        let (first, last) = found.lines;
        let is_in = |line: &u32| (first..=last).contains(&(*line as usize));
        total.get(&found.file).is_some_and(|total| {
            let has_count = |line: &u32| !total.no_count.contains(line);
            let mut lines = total.partly.iter().chain(&total.not_run);
            total.no_count.iter().any(is_in)
                && !ran_in(found, ran)
                && !lines.any(|(line, _)| is_in(line) && has_count(line))
        })
    };
    (0..types.len()).filter(|&t| is_one(&types[t])).collect()
}

/// [`judge`], when nobody knows if a line of the types `no_count` ran: one of `own` explains what no
/// other type of them does. Such a line counts as one that did not run, so its function is at most
/// `declared`.
pub fn judge_in_doubt(
    types: &[Found],
    own: &[usize],
    seen: &[Thing],
    ran: Option<&Ran>,
    no_count: &BTreeSet<usize>,
) -> (IndexMap<Thing, Vec<usize>>, Vec<usize>) {
    let (mut judged, active) = judge(types, own, seen, ran);
    explain_in_doubt(types, own, &mut judged, no_count);
    (judged, active)
}

/// See [`judge_in_doubt`].
pub fn explain_in_doubt(
    types: &[Found],
    own: &[usize],
    judged: &mut IndexMap<Thing, Vec<usize>>,
    no_count: &BTreeSet<usize>,
) {
    for (thing, by) in judged.iter_mut().filter(|(_, by)| by.is_empty()) {
        let own = own.iter().filter(|t| no_count.contains(t));
        by.extend(own.filter(|&&t| covers(types[t].effect.as_ref(), thing)));
    }
}

/// What one step did against the types `own` of its function: {each thing seen:
/// the types that explain it, on a line that ran}, and the types whose line ran.
pub fn judge(
    types: &[Found],
    own: &[usize],
    seen: &[Thing],
    ran: Option<&Ran>,
) -> (IndexMap<Thing, Vec<usize>>, Vec<usize>) {
    let active: Vec<usize> = own
        .iter()
        .copied()
        .filter(|&t| types[t].effect.is_some() && ran_in(&types[t], ran))
        .collect();
    let judged = seen
        .iter()
        .map(|thing| {
            let by = active
                .iter()
                .copied()
                .filter(|&t| covers(types[t].effect.as_ref(), thing))
                .collect();
            (thing.clone(), by)
        })
        .collect();
    (judged, active)
}

/// Where a call is (`file:line`, None when only the engine saw it), and its `Call` type.
pub type Site = (Option<String>, Option<usize>);

/// The calls of a function: {function id: where, and its `Call` type}. The key is
/// None for a call whose id is not known and that has no type. The type of a call says
/// one id: when a part of the request can give another one ([`OTHER_ID`]), the key None
/// has the type too.
pub fn calls_of(
    function_id: &str,
    types: &[Found],
    sites: &[Call],
) -> IndexMap<Option<String>, Site> {
    let typed: Vec<usize> = (0..types.len())
        .filter(|&t| {
            types[t].functions.iter().any(|f| f == function_id) && types[t].kind() == Some("call")
        })
        .collect();
    let target = |t: usize| types[t].effect.as_ref().and_then(|e| e.get("function"));
    let mut out = IndexMap::new();
    for &t in &typed {
        out.insert(target(t).map(py_str), (Some(types[t].place()), Some(t)));
    }
    for site in sites {
        let owners = if site.functions.is_empty() {
            vec![START.to_string()]
        } else {
            site.functions.clone()
        };
        if !owners.iter().any(|f| f == function_id) {
            continue;
        }
        let on: Vec<usize> = typed
            .iter()
            .copied()
            .filter(|&t| {
                types[t].file == site.file
                    && types[t].lines.0 <= site.line
                    && site.line <= types[t].lines.1
            })
            .collect();
        let other_id = site.target.is_none() && site.how == OTHER_ID;
        let said = site.target.is_none() && !other_id
            || on
                .iter()
                .any(|&t| target(t).and_then(Json::as_str) == site.target.as_deref());
        if !on.is_empty() && said {
            continue; // its type says it
        }
        let typed = on.first().copied().filter(|_| other_id);
        out.entry(site.target.clone())
            .or_insert((Some(format!("{}:{}", site.file, site.line)), typed));
    }
    out
}

/// The name of the thing of a type: `Orders` in `Write<Orders>`.
fn type_name(text: &str) -> String {
    let squeezed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    // validate.py raises when the text is no effect type; the scan read it as one.
    [text, squeezed.as_str()]
        .iter()
        .find_map(|text| EFFECT.captures(text).and_then(|c| c.get(2)))
        .map_or_else(|| text.to_string(), |name| name.as_str().to_string())
}

/// The effect of a type with its name for the callers of the worker: `notes:Notes`.
/// A host whose address is in an env or in the configuration takes the name of the key.
pub fn named(found: &Found, worker: &str) -> Obj {
    let mut effect = found.effect.as_ref().map(public).unwrap_or_default();
    if kind_of(&effect) == Some("call") {
        return effect;
    }
    let key = given_by(&effect)
        .map(|(_, key)| key)
        .filter(|key| !key.is_null() && !DATA.iter().any(|part| effect.contains_key(*part)))
        .map_or_else(|| type_name(&found.text), py_str);
    effect.insert("name".into(), Json::from(format!("{worker}:{key}")));
    effect
}

/// An effect of an `interface.json` as the test has it: the keys of its place beside the others.
pub fn flat(effect: &Obj) -> Obj {
    let mut out: Obj = effect
        .iter()
        .filter(|(key, _)| *key != "place")
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    if let Some(Json::Object(place)) = effect.get("place") {
        for (key, value) in place {
            out.insert(key.clone(), value.clone());
        }
    }
    out
}

/// Each map with its keys sorted, once: `[dict(i) for i in dict.fromkeys(tuple(sorted(e.items())) ...)]`.
fn sorted_unique(effects: Vec<Obj>) -> Vec<Obj> {
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for mut effect in effects {
        effect.sort_keys();
        if seen.insert(dumps_sorted(&Json::Object(effect.clone()))) {
            out.push(effect);
        }
    }
    out
}

fn unknown(function: &str) -> Obj {
    fx_obj! { "kind" => "unknown", "function" => function }
}

/// The keys that an item has only in the entry of its own function: `evidence`, and `grade`, its
/// name in the test versions of iii fx.
pub(super) const OWN_KEYS: [&str; 2] = ["evidence", "grade"];

/// What a function does, from its entry in an `interface.json`. An item of
/// another function (`by`, or `from` in the plan format) is part of it: the
/// list names the called function in its own `by`.
pub fn effects_from(entry: &Obj) -> Vec<Obj> {
    let Some(Json::Array(effects)) = entry.get("effects") else {
        let id = entry.get("id").cloned().unwrap_or_default();
        return vec![fx_obj! { "kind" => "unknown", "function" => id }];
    };
    let mut out: Vec<Obj> = effects
        .iter()
        .filter_map(Json::as_obj)
        .map(|effect| {
            flat(effect)
                .into_iter()
                .filter(|(key, _)| !["by", "from"].contains(&key.as_str()))
                .filter(|(key, _)| !OWN_KEYS.contains(&key.as_str()))
                .collect()
        })
        .collect();
    let unknown: Vec<Json> = out
        .iter()
        .filter(|effect| kind_of(effect) == Some("unknown"))
        .map(|effect| effect.get("function").cloned().unwrap_or_default())
        .collect();
    out.retain(|effect| {
        !(kind_of(effect) == Some("call")
            && unknown.contains(effect.get("function").unwrap_or(&Json::Null)))
    });
    sorted_unique(out)
}

/// What the check knows of a function of the project.
#[derive(Clone, Debug, PartialEq)]
pub enum Known {
    /// Its entry in the `interface.json` of its worker.
    Interface(Obj),
    /// The source of its worker: its types and its calls.
    Source {
        worker: String,
        types: Vec<Found>,
        calls: Vec<Option<String>>,
    },
}

/// {function id: what the check knows of it}.
pub type Project = HashMap<String, Known>;

/// The lines of the handler of each function: `{id: [(file, first, last)]}`.
pub type Handlers = BTreeMap<String, Vec<(String, usize, usize)>>;

/// A worker of the project whose source the check read.
pub struct Scanned<'a> {
    pub name: &'a str,
    pub types: &'a [Found],
    pub sites: &'a [Call],
    pub functions: &'a Handlers,
    pub unread: &'a [Unread],
}

/// What each function of the project does: from the source of its worker, or from
/// the `interface.json` of its worker, which wins.
pub fn project_of(scanned: &[Scanned], interfaces: &IndexMap<String, Obj>) -> Project {
    let mut project = Project::new();
    for worker in scanned {
        for function_id in worker.functions.keys() {
            let types = worker
                .types
                .iter()
                .filter(|t| t.functions.contains(function_id))
                .cloned()
                .collect();
            let calls = calls_of(function_id, worker.types, worker.sites).into_keys();
            // Code that the scan cannot read can do more.
            let mut unread = worker.unread.iter().filter_map(|one| one.id.as_ref());
            let more = unread.any(|id| id == function_id).then_some(None);
            let calls = calls.chain(more).collect();
            project.insert(
                function_id.clone(),
                Known::Source {
                    worker: worker.name.to_string(),
                    types,
                    calls,
                },
            );
        }
    }
    for interface in interfaces.values() {
        let entries = interface
            .get("functions")
            .and_then(Json::as_array)
            .unwrap_or_default();
        for entry in entries.iter().filter_map(Json::as_obj) {
            if let Some(id) = entry.get("id").and_then(Json::as_str) {
                project.insert(id.to_string(), Known::Interface(entry.clone()));
            }
        }
    }
    project
}

/// What a function of another worker does: from the interface of its worker, or
/// from the types and the calls in its source, following its calls. A function
/// that the project does not have is unknown.
pub fn does(function_id: &str, project: &Project) -> Vec<Obj> {
    match project.get(function_id) {
        None => vec![unknown(function_id)],
        Some(Known::Interface(entry)) => effects_from(entry),
        Some(Known::Source { .. }) => {
            let mut out = Vec::new();
            let mut expanded = HashSet::from([function_id]);
            expand(function_id, project, &mut expanded, &mut out);
            sorted_unique(out)
        }
    }
}

/// Adds what `function_id` does to `out`, then each call and what it does. A
/// function is expanded once per query: its effects are already in `out`, so
/// the first place of each effect is the demo's, which expands each path.
fn expand<'a>(
    function_id: &'a str,
    project: &'a Project,
    expanded: &mut HashSet<&'a str>,
    out: &mut Vec<Obj>,
) {
    let (worker, types, calls) = match project.get(function_id) {
        None => return out.push(unknown(function_id)),
        Some(Known::Interface(entry)) => return out.extend(effects_from(entry)),
        Some(Known::Source {
            worker,
            types,
            calls,
        }) => (worker, types, calls),
    };
    out.extend(
        types
            .iter()
            .filter(|t| t.effect.is_some() && t.kind() != Some("call"))
            .map(|t| named(t, worker)),
    );
    for called in calls {
        let Some(called) = called.as_deref().filter(|c| project.contains_key(*c)) else {
            let name = called.as_deref().filter(|c| !c.is_empty());
            out.push(unknown(name.unwrap_or("an id not known")));
            continue;
        };
        let mut call = Obj::new();
        call.insert("kind".into(), "call".into());
        call.insert("function".into(), called.into());
        out.push(call);
        if expanded.insert(called) {
            expand(called, project, expanded, out);
        }
    }
}

/// What an observer of `source` reads: each resource that `source` touches, read.
/// An observer does not run `source`; it reads its event, which can carry the
/// data of those resources. A host is an action, not data.
pub fn reads_of(source: &str, project: &Project) -> Vec<Obj> {
    let mut out = Vec::new();
    for effect in does(source, project) {
        if kind_of(&effect) == Some("unknown") {
            out.push(effect);
        } else if DATA.iter().any(|key| effect.contains_key(*key)) {
            let mut read = effect;
            read.insert("kind".into(), "read".into());
            out.push(read);
        }
    }
    sorted_unique(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn json(text: &str) -> Json {
        serde_json::from_str(text).expect("JSON")
    }

    fn obj(text: &str) -> Obj {
        json(text).as_obj().cloned().expect("an object")
    }

    fn found(text: &str, effect: &str, lines: (usize, usize), functions: &[&str]) -> Found {
        Found {
            file: "worker.ts".into(),
            line: lines.0,
            lines,
            text: text.into(),
            effect: json(effect).as_obj().cloned(),
            why: String::new(),
            functions: functions.iter().map(|f| f.to_string()).collect(),
        }
    }

    fn external(host: &str, port: u16) -> Thing {
        Thing::External {
            protocol: "tcp".into(),
            host: host.into(),
            port,
        }
    }

    #[test]
    fn covers_a_host_and_its_port() {
        let effect =
            obj(r#"{"kind": "write", "table": "orders", "host": "pg.internal", "port": 5432}"#);
        assert!(covers(Some(&effect), &external("pg.internal", 5432)));
        assert!(!covers(Some(&effect), &external("pg.internal", 5433)));
        assert!(!covers(Some(&effect), &external("other", 5432)));
        assert!(!covers(None, &external("pg.internal", 5432)));
    }

    #[test]
    fn covers_the_address_of_the_test_when_the_type_names_a_key() {
        let effect = obj(
            r#"{"kind": "post", "env": "CARRIER_URL", "host": "api.carrier.example", "port": 443,
                "test_host": "carrier.mock", "test_port": 8080}"#,
        );
        assert!(covers(Some(&effect), &external("carrier.mock", 8080)));
        assert!(!covers(
            Some(&effect),
            &external("api.carrier.example", 443)
        ));
    }

    #[test]
    fn an_http_request_needs_the_type_of_its_method() {
        let post = obj(r#"{"kind": "post", "host": "carrier.mock", "port": 8080}"#);
        let get = obj(r#"{"kind": "get", "host": "carrier.mock", "port": 8080}"#);
        let request = |method: &str| Thing::Http {
            host: "carrier.mock".into(),
            port: 8080,
            method: method.into(),
        };
        assert!(covers(Some(&post), &request("POST")));
        assert!(covers(Some(&get), &request("GET")));
        assert!(covers(Some(&get), &request("get")));
        assert!(!covers(Some(&get), &request("POST")));

        let delete =
            obj(r#"{"kind": "delete", "table": "orders", "host": "carrier.mock", "port": 8080}"#);
        assert!(covers(Some(&delete), &external("carrier.mock", 8080)));
        assert!(!covers(Some(&delete), &request("DELETE")));
        assert!(!covers(Some(&delete), &request("delete")));

        let connect = obj(r#"{"kind": "connect", "host": "carrier.mock", "port": 8080}"#);
        assert!(covers(Some(&connect), &external("carrier.mock", 8080)));
        assert!(!covers(Some(&connect), &request("CONNECT")));
    }

    #[test]
    fn covers_a_file_in_a_folder_and_the_access() {
        let folder =
            obj(r#"{"kind": "write", "folder": "/work/data/", "test_folder": "/tmp/state"}"#);
        let write = |path: &str| Thing::File {
            access: "write".into(),
            path: path.into(),
        };
        assert!(covers(Some(&folder), &write("/tmp/state/a")));
        assert!(covers(Some(&folder), &write("/tmp/state")));
        assert!(!covers(Some(&folder), &write("/tmp/statex")));
        assert!(!covers(Some(&folder), &write("/work/data/a")));
        let delete = Thing::File {
            access: "delete".into(),
            path: "/tmp/state/a".into(),
        };
        assert!(!covers(Some(&folder), &delete));
        let file = obj(r#"{"kind": "write", "file": "/work/audit.log"}"#);
        assert!(covers(Some(&file), &write("/work/audit.log")));
        assert!(!covers(Some(&file), &write("/work/audit.log.1")));
        let unresolved = obj(r#"{"kind": "write", "folder": null}"#);
        assert!(!covers(Some(&unresolved), &write("/a")));
    }

    #[test]
    fn covers_a_call_of_the_same_function() {
        let call = obj(r#"{"kind": "call", "function": "notes::save"}"#);
        assert!(covers(Some(&call), &Thing::Call("notes::save".into())));
        assert!(!covers(Some(&call), &Thing::Call("notes::get".into())));
    }

    #[test]
    fn a_read_and_the_memory_are_not_visible() {
        assert!(!visible(&obj(r#"{"kind": "read", "folder": "/a"}"#)));
        assert!(visible(&obj(r#"{"kind": "delete", "file": "/a"}"#)));
        assert!(!visible(&obj(r#"{"kind": "write", "memory": "notes"}"#)));
        assert!(visible(&obj(r#"{"kind": "post", "env": "URL"}"#)));
        assert!(visible(&obj(r#"{"kind": "call", "function": "a::b"}"#)));
    }

    #[test]
    fn the_operation_on_a_table_of_a_host_is_not_seen() {
        for kind in ["read", "write", "delete"] {
            let table = format!(
                r#"{{"kind": "{kind}", "table": "orders", "env": "PG_URL", "host": "pg", "port": 5432,
                    "test_host": "pg.mock", "test_port": 6000}}"#
            );
            assert_eq!(
                not_seen(&obj(&table)).as_deref(),
                Some(
                    "its table orders is on pg:5432: the check cannot see if the function reads or writes there. For Postgres, add a `postgres` entry to `fixtures` in cases.json"
                ),
                "{kind}"
            );
        }
        // A key with no value has a null host, and the table is still not seen.
        assert_eq!(
            not_seen(&obj(
                r#"{"kind": "read", "table": "orders", "config": "dbs.*.url", "host": null, "port": null}"#
            ))
            .as_deref(),
            Some(
                "its table orders is on the host of `dbs.*.url`: the check cannot see if the function reads or writes there. For Postgres, add a `postgres` entry to `fixtures` in cases.json"
            )
        );
        for seen in [
            r#"{"kind": "connect", "host": "pg", "port": 5432}"#,
            r#"{"kind": "get", "host": "api", "port": 443}"#,
            r#"{"kind": "post", "env": "URL", "host": "api", "port": 443}"#,
            r#"{"kind": "call", "function": "orders::get"}"#,
            r#"{"kind": "read", "folder": "/a"}"#,
            r#"{"kind": "delete", "file": "/a", "config": "path"}"#,
            r#"{"kind": "write", "memory": "notes"}"#,
        ] {
            assert_eq!(not_seen(&obj(seen)), None, "{seen}");
        }
    }

    #[test]
    fn judge_takes_the_types_whose_line_ran() {
        let types = vec![
            found(
                "Write<Orders>",
                r#"{"kind": "write", "host": "pg", "port": 5432}"#,
                (10, 12),
                &["o::f"],
            ),
            found(
                "Post<Fiscal>",
                r#"{"kind": "post", "host": "fiscal", "port": 443}"#,
                (20, 20),
                &["o::f"],
            ),
        ];
        let seen = vec![external("pg", 5432), external("fiscal", 443)];
        let ran: Ran = [("worker.ts".to_string(), vec![11])].into();
        let (judged, active) = judge(&types, &[0, 1], &seen, Some(&ran));
        assert_eq!(active, vec![0]);
        assert_eq!(judged[&seen[0]], vec![0]);
        assert!(judged[&seen[1]].is_empty());
        // No coverage: every line counts.
        let (judged, active) = judge(&types, &[0, 1], &seen, None);
        assert_eq!((active.len(), judged[&seen[1]].clone()), (2, vec![1]));
    }

    fn written(path: &str) -> Thing {
        Thing::File {
            access: "write".into(),
            path: path.into(),
        }
    }

    fn made(path: &str) -> Thing {
        Thing::Folder { path: path.into() }
    }

    #[test]
    fn a_relative_path_starts_where_the_worker_starts() {
        let file = |file: &str| obj(&format!(r#"{{"kind": "write", "file": "{file}"}}"#));
        for (place, path) in [
            ("./data/a.db", "/work/data/a.db"),
            ("data/a.db", "/work/data/a.db"),
            ("data/../b/./a.db", "/work/b/a.db"),
            ("../a.db", "/a.db"),
            ("/srv/../a.db", "/a.db"),
        ] {
            let effect = file(place);
            assert!(covers(Some(&effect), &written(path)), "{place}");
            assert!(!covers(Some(&effect), &written(&format!("{path}-wal"))));
            assert!(!covers(Some(&effect), &written(&format!("/other{path}"))));
        }
        assert!(!covers(Some(&file("./data/a.db")), &written("/data/a.db")));
        // A path that starts with `~` is not the home folder: the worker decides that.
        assert!(!covers(Some(&file("~/a.db")), &written("/root/a.db")));

        let folder = |folder: &str| obj(&format!(r#"{{"kind": "write", "folder": "{folder}"}}"#));
        assert!(covers(Some(&folder("data")), &written("/work/data/a")));
        assert!(!covers(Some(&folder("data")), &written("/work/database/a")));
        assert!(covers(Some(&folder(".")), &written("/work/a")));
        assert!(!covers(Some(&folder(".")), &written("/tmp/a")));
        // No path is not each path.
        assert!(!covers(Some(&folder("")), &written("/work/a")));
        assert!(!covers(Some(&file("")), &made("/work")));

        // The place of the test, and the place of each entry of a key with `*`.
        let test = obj(r#"{"kind": "write", "file": "/srv/a", "test_file": "t/a"}"#);
        assert!(covers(Some(&test), &written("/work/t/a")));
        assert!(!covers(Some(&test), &written("/srv/a")));
        let entries = obj(r#"{"kind": "write", "file": "x", "test_places": ["t/a", "/srv/b"]}"#);
        for (path, is_its) in [("/work/t/a", true), ("/srv/b", true), ("/work/x", false)] {
            assert_eq!(covers(Some(&entries), &written(path)), is_its, "{path}");
        }
    }

    #[test]
    fn a_type_that_writes_explains_only_the_new_folders_on_its_way() {
        let effects = [
            r#"{"kind": "write", "file": "./data/one/a.db"}"#,
            r#"{"kind": "write", "folder": "/work/data/one/a"}"#,
            r#"{"kind": "write", "file": "x", "test_places": ["/tmp/b", "data/one/a.db"]}"#,
        ];
        for text in effects {
            let effect = obj(text);
            for path in ["/work/data", "/work/data/one"] {
                assert!(covers(Some(&effect), &made(path)), "{text} {path}");
                assert!(is_on_the_way(Some(&effect), &made(path)), "{text} {path}");
                // A file in its place, or a delete, is another effect.
                assert!(!covers(Some(&effect), &written(path)), "{text} {path}");
                let deleted = Thing::File {
                    access: "delete".into(),
                    path: path.into(),
                };
                assert!(!covers(Some(&effect), &deleted), "{text} {path}");
            }
            for path in ["/work/data/two", "/work/dat", "/data", "/work/data/one/b"] {
                assert!(!covers(Some(&effect), &made(path)), "{text} {path}");
            }
            assert!(!is_on_the_way(Some(&effect), &written("/work/data")));
            for kind in ["read", "delete"] {
                let other = obj(&text.replace("write", kind));
                assert!(!covers(Some(&other), &made("/work/data")), "{kind}");
            }
        }
        // The folder that a type names, and what is in it, shows the effect.
        let folder = obj(r#"{"kind": "write", "folder": "data/"}"#);
        for path in ["/work/data", "/work/data/one"] {
            assert!(covers(Some(&folder), &made(path)));
            assert!(!is_on_the_way(Some(&folder), &made(path)));
        }
        assert!(!covers(None, &made("/work/data")));
    }

    #[test]
    fn only_a_folder_that_the_worker_made_is_a_new_folder() {
        let change = |access: &str, detail: &str| FileChange {
            access: access.into(),
            path: "/work/data".into(),
            detail: detail.into(),
        };
        let mut step = Step {
            files: vec![change("write", FOLDER_CREATED)],
            ..Step::default()
        };
        assert_eq!(seen_of(&step, &|_| false), [made("/work/data")]);
        for (access, detail) in [("write", "changed"), ("write", "created")] {
            step.files = vec![change(access, detail)];
            assert_eq!(seen_of(&step, &|_| false), [written("/work/data")]);
        }
        // The check made it fail: there is no folder.
        step.files.clear();
        step.happened.tried = vec![change("write", FOLDER_CREATED)];
        assert_eq!(seen_of(&step, &|_| false), [written("/work/data")]);
    }

    fn name(host: &str) -> Thing {
        Thing::External {
            protocol: NAME.into(),
            host: host.into(),
            port: 53,
        }
    }

    #[test]
    fn a_name_that_is_only_asked_is_a_thing() {
        let step = Step {
            dns_only: vec!["data.evil.example".into()],
            ..Step::default()
        };
        let seen = seen_of(&step, &|_| false);
        assert_eq!(seen, [name("data.evil.example")]);
        assert_eq!(seen[0].text(), "dns data.evil.example");
    }

    #[test]
    fn a_type_of_the_host_explains_its_name_and_its_service_names() {
        let at_host = obj(r#"{"kind": "connect", "host": "db.internal", "port": 27017}"#);
        for asked in [
            "db.internal",
            "_mongodb._tcp.db.internal",
            "_grpc_config.db.internal",
        ] {
            assert!(covers(Some(&at_host), &name(asked)), "{asked}");
        }
        for asked in [
            "other.internal",
            "secret.db.internal",
            "db.internal.evil.example",
            "_x.secret.db.internal",
        ] {
            assert!(!covers(Some(&at_host), &name(asked)), "{asked}");
        }
    }

    #[test]
    fn things_are_one_per_method_of_a_mock() {
        let flow = |host: &str, port| Flow {
            protocol: "tcp".into(),
            host: host.into(),
            port,
            action: "forwarded".into(),
            count: 1,
        };
        let request = |method: Option<&str>| Request {
            kind: "http".into(),
            host: "carrier.mock".into(),
            port: 8080,
            method: method.map(str::to_string),
            ..Request::default()
        };
        let requests = [
            request(Some("POST")),
            request(Some("GET")),
            request(Some("POST")),
            request(None),
        ];
        assert_eq!(
            things(
                &[flow("carrier.mock", 8080), flow("sms.example", 443)],
                &requests
            ),
            vec![
                Thing::Http {
                    host: "carrier.mock".into(),
                    port: 8080,
                    method: "GET".into()
                },
                Thing::Http {
                    host: "carrier.mock".into(),
                    port: 8080,
                    method: "POST".into()
                },
                external("sms.example", 443),
            ]
        );
    }

    #[test]
    fn the_files_of_the_sdk_are_not_listed() {
        assert_eq!(not_listed("/.iii/run/1"), Some("iii SDK"));
        assert_eq!(not_listed("/.iiix"), None);
        assert_eq!(not_listed("/work/data/a"), None);
    }

    /// The name of a write hides it in no language: the driver leaves out what Python made.
    #[test]
    fn a_write_with_the_name_of_a_python_cache_is_seen() {
        let paths = [
            "/work/data.pyc",
            "/work/__pycache__/dump.json",
            "/work/__pycache__/worker.cpython-312.pyc",
        ];
        let step = Step {
            files: paths
                .map(|path| FileChange {
                    access: "write".into(),
                    path: path.into(),
                    detail: "created".into(),
                })
                .into(),
            ..Step::default()
        };
        let seen: Vec<String> = seen_of(&step, &|_| false).iter().map(Thing::text).collect();
        assert_eq!(seen, paths.map(|path| format!("write of the file {path}")));
    }

    #[test]
    fn a_thing_sorts_as_its_python_tuple() {
        assert_eq!(external("h", 443).repr(), "('external', 'tcp', 'h', 443)");
        assert_eq!(
            Thing::File {
                access: "write".into(),
                path: "/it's".into()
            }
            .repr(),
            r#"('file', 'write', "/it's")"#
        );
    }

    #[test]
    fn a_call_type_on_the_statement_says_the_call() {
        let types = vec![found(
            "Call<NotesSave>",
            r#"{"kind": "call", "function": "notes::save"}"#,
            (5, 7),
            &["o::f"],
        )];
        let site = |line, target: Option<&str>| Call {
            file: "worker.ts".into(),
            line,
            target: target.map(str::to_string),
            how: "fixed text".into(),
            text: String::new(),
            functions: vec!["o::f".into()],
        };
        let sites = vec![
            site(6, Some("notes::save")),
            site(6, None),
            site(9, Some("audit::log")),
            site(10, None),
        ];
        let calls = calls_of("o::f", &types, &sites);
        assert_eq!(
            calls.into_iter().collect::<Vec<_>>(),
            vec![
                (
                    Some("notes::save".into()),
                    (Some("worker.ts:5".into()), Some(0))
                ),
                (
                    Some("audit::log".into()),
                    (Some("worker.ts:9".into()), None)
                ),
                (None, (Some("worker.ts:10".into()), None)),
            ]
        );
        assert!(calls_of("o::g", &types, &sites).is_empty());
    }

    #[test]
    fn a_call_type_does_not_say_the_id_that_a_spread_can_give() {
        let types = vec![found(
            "Call<NotesSave>",
            r#"{"kind": "call", "function": "notes::save"}"#,
            (5, 7),
            &["o::f"],
        )];
        // `iii.call({ function_id: 'notes::save', ...rest })`
        let site = |target: Option<&str>, how: &str| Call {
            file: "worker.ts".into(),
            line: 6,
            target: target.map(str::to_string),
            how: how.into(),
            text: String::new(),
            functions: vec!["o::f".into()],
        };
        let sites = [
            site(Some("notes::save"), "fixed text"),
            site(None, OTHER_ID),
        ];
        assert_eq!(
            calls_of("o::f", &types, &sites)
                .into_iter()
                .collect::<Vec<_>>(),
            vec![
                (
                    Some("notes::save".into()),
                    (Some("worker.ts:5".into()), Some(0))
                ),
                (None, (Some("worker.ts:6".into()), Some(0))),
            ]
        );
    }

    #[test]
    fn named_takes_the_name_of_the_type_or_of_the_key() {
        let table = found(
            "Write<Orders>",
            r#"{"kind": "write", "table": "orders", "host": "pg", "port": 5432, "test_host": "x"}"#,
            (1, 1),
            &[],
        );
        assert_eq!(
            Json::from(named(&table, "orders")),
            json(
                r#"{"kind": "write", "table": "orders", "host": "pg", "port": 5432, "name": "orders:Orders"}"#
            )
        );
        let keyed = found(
            "fx.Post[Carrier]",
            r#"{"kind": "post", "env": "CARRIER_URL", "host": "a", "port": 1}"#,
            (1, 1),
            &[],
        );
        assert_eq!(
            named(&keyed, "orders").get("name"),
            Some(&json(r#""orders:CARRIER_URL""#))
        );
        let folder = found(
            "Write<Entry>",
            r#"{"kind": "write", "folder": "data/state", "config": "adapter.config.file_path"}"#,
            (1, 1),
            &[],
        );
        assert_eq!(
            named(&folder, "state").get("name"),
            Some(&json(r#""state:Entry""#))
        );
    }

    fn project() -> Project {
        let notes = vec![
            found(
                "Write<Notes>",
                r#"{"kind": "write", "memory": "notes"}"#,
                (1, 1),
                &["notes::save"],
            ),
            found(
                "Call<Get>",
                r#"{"kind": "call", "function": "notes::get"}"#,
                (2, 2),
                &["notes::save"],
            ),
            found(
                "Read<Notes>",
                r#"{"kind": "read", "memory": "notes"}"#,
                (3, 3),
                &["notes::get"],
            ),
        ];
        let sites = vec![Call {
            file: "worker.ts".into(),
            line: 4,
            target: Some("state::get".into()),
            how: "fixed text".into(),
            text: String::new(),
            functions: vec!["notes::get".into()],
        }];
        let functions: BTreeMap<String, Vec<(String, usize, usize)>> = [
            ("notes::save".to_string(), vec![]),
            ("notes::get".to_string(), vec![]),
        ]
        .into();
        let mut interfaces = IndexMap::new();
        interfaces.insert(
            "audit".to_string(),
            obj(
                r#"{"worker": "audit", "functions": [
                    {"id": "audit::log", "effects": [
                        {"kind": "write", "name": "audit:Log", "place": {"file": "/work/audit.log"}, "grade": "seen"},
                        {"kind": "call", "function": "state::set", "grade": "seen"},
                        {"kind": "unknown", "function": "state::set", "by": "state::set"}]},
                    {"id": "audit::plan", "effects": [
                        {"kind": "write", "name": "audit:Log", "place": {"file": "/work/audit.log"}, "evidence": "seen"},
                        {"kind": "call", "function": "state::set", "evidence": "seen"},
                        {"kind": "unknown", "function": "state::set",
                         "from": {"function": "state::set", "grade": "unknown"}}]},
                    {"id": "audit::blind", "effects": null}]}"#,
            ),
        );
        project_of(
            &[Scanned {
                name: "notes",
                types: &notes,
                sites: &sites,
                functions: &functions,
                unread: &[],
            }],
            &interfaces,
        )
    }

    /// The scan of another worker leaves out a file: its functions can do more than their
    /// items, and a caller gets an `unknown` item for that.
    #[test]
    fn a_function_whose_code_the_scan_does_not_read_can_do_more() {
        let types = [found(
            "Write<Log>",
            r#"{"kind": "write", "memory": "log"}"#,
            (3, 3),
            &["b::run"],
        )];
        let functions = Handlers::from([
            ("b::run".to_string(), vec![("b.ts".to_string(), 1, 5)]),
            ("b::ping".to_string(), vec![("b.py".to_string(), 1, 5)]),
        ]);
        let unread = [Unread {
            file: "big.ts".into(),
            line: 1,
            id: Some("b::run".into()),
            why: "the scan does not read this file".into(),
        }];
        let scanned = Scanned {
            name: "b",
            types: &types,
            sites: &[],
            functions: &functions,
            unread: &unread,
        };
        let project = project_of(&[scanned], &IndexMap::new());
        let kinds = |id| {
            let effects = does(id, &project).into_iter();
            effects
                .map(|effect| py_str(&effect["kind"]))
                .collect::<Vec<_>>()
        };
        assert_eq!(kinds("b::run"), ["write", "unknown"]);
        assert!(kinds("b::ping").is_empty());
    }

    #[test]
    fn does_follows_the_calls_and_reads_the_interfaces() {
        let project = project();
        let texts = |effects: Vec<Obj>| {
            effects
                .into_iter()
                .map(|e| super::super::json::dumps(&Json::Object(e)))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            texts(does("notes::save", &project)),
            vec![
                r#"{"kind": "write", "memory": "notes", "name": "notes:Notes"}"#,
                r#"{"function": "notes::get", "kind": "call"}"#,
                r#"{"kind": "read", "memory": "notes", "name": "notes:Notes"}"#,
                r#"{"function": "state::get", "kind": "unknown"}"#,
            ]
        );
        // An interface: its place beside the other keys, no call that is unknown.
        assert_eq!(
            texts(does("audit::log", &project)),
            vec![
                r#"{"file": "/work/audit.log", "kind": "write", "name": "audit:Log"}"#,
                r#"{"function": "state::set", "kind": "unknown"}"#,
            ]
        );
        // The plan format gives the same: `from` is not a key of the effect.
        assert_eq!(
            texts(does("audit::plan", &project)),
            texts(does("audit::log", &project))
        );
        // No effects known: the order of Python's dict, not sorted.
        assert_eq!(
            texts(does("audit::blind", &project)),
            vec![r#"{"kind": "unknown", "function": "audit::blind"}"#]
        );
        assert_eq!(
            texts(does("x::y", &project)),
            vec![r#"{"kind": "unknown", "function": "x::y"}"#]
        );
        assert_eq!(
            texts(reads_of("notes::save", &project)),
            vec![
                r#"{"kind": "read", "memory": "notes", "name": "notes:Notes"}"#,
                r#"{"function": "state::get", "kind": "unknown"}"#,
            ]
        );
    }

    /// A function of the source with one write of its own and these calls.
    fn source(id: &str, calls: &[String]) -> Known {
        Known::Source {
            worker: "w".into(),
            types: vec![found(
                "Write",
                &format!(r#"{{"kind": "write", "table": "{id}"}}"#),
                (1, 1),
                &[id],
            )],
            calls: calls.iter().cloned().map(Some).collect(),
        }
    }

    /// The demo's walk: each path, with no function twice on one path.
    fn does_each_path(function_id: &str, project: &Project, chain: &[&str]) -> Vec<Obj> {
        let Some(known) = project.get(function_id) else {
            return vec![unknown(function_id)];
        };
        let (worker, types, calls) = match known {
            Known::Interface(entry) => return effects_from(entry),
            Known::Source {
                worker,
                types,
                calls,
            } => (worker, types, calls),
        };
        let mut out: Vec<Obj> = types
            .iter()
            .filter(|t| t.effect.is_some() && t.kind() != Some("call"))
            .map(|t| named(t, worker))
            .collect();
        for called in calls {
            let Some(called) = called.as_deref().filter(|c| project.contains_key(*c)) else {
                let name = called.as_deref().filter(|c| !c.is_empty());
                out.push(unknown(name.unwrap_or("an id not known")));
                continue;
            };
            out.push(fx_obj! { "kind" => "call", "function" => called });
            if called != function_id && !chain.contains(&called) {
                let mut deeper = chain.to_vec();
                deeper.push(function_id);
                out.extend(does_each_path(called, project, &deeper));
            }
        }
        sorted_unique(out)
    }

    #[test]
    fn does_expands_a_deep_diamond_once_per_function() {
        // 25 layers of 2 functions; each calls both of the next layer: 2^25
        // paths, 50 functions.
        let id = |layer: usize, side: usize| format!("w::f{layer}{}", ["a", "b"][side]);
        let mut project = Project::new();
        project.insert("w::root".into(), source("w::root", &[id(0, 0), id(0, 1)]));
        for layer in 0..25 {
            for side in 0..2 {
                let next = if layer == 24 {
                    vec![]
                } else {
                    vec![id(layer + 1, 0), id(layer + 1, 1)]
                };
                project.insert(id(layer, side), source(&id(layer, side), &next));
            }
        }
        let started = std::time::Instant::now();
        let effects = does("w::root", &project);
        assert!(started.elapsed() < std::time::Duration::from_secs(2));
        // Each function: its write, and a call to it.
        assert_eq!(effects.len(), 1 + 50 * 2);
    }

    #[test]
    fn does_gives_the_order_of_the_walk_of_each_path() {
        // Small graphs with cycles, self calls, unknown ids and an interface.
        let mut seed: u64 = 7;
        let mut next = move |n: u64| {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (seed >> 33) % n
        };
        for _ in 0..300 {
            let size = 2 + next(6) as usize;
            let mut project = Project::new();
            for f in 0..size {
                let calls: Vec<String> = (0..next(4))
                    .map(|_| match next(size as u64 + 2) as usize {
                        n if n < size => format!("w::f{n}"),
                        n if n == size => "w::gone".to_string(),
                        _ => "w::told".to_string(),
                    })
                    .collect();
                let id = format!("w::f{f}");
                project.insert(id.clone(), source(&id, &calls));
            }
            project.insert(
                "w::told".into(),
                Known::Interface(obj(
                    r#"{"id": "w::told", "effects": [{"kind": "read", "name": "o:T", "place": {"table": "t"}}]}"#,
                )),
            );
            for f in 0..size {
                let id = format!("w::f{f}");
                assert_eq!(
                    does(&id, &project),
                    does_each_path(&id, &project, &[]),
                    "{id} of {project:?}"
                );
            }
        }
    }
}
