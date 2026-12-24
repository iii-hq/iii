// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The seal of a worker (spec section 18): the network destinations and the files and folders
//! that a sealed worker may reach, compiled from its `interface.json` and the values it runs
//! with. [`compile`] is a pure function: no file, process, clock or network. The caller reads
//! the file, the container env and the execution configuration; the same input gives the same
//! seal, in any order of functions and items.
//!
//! ```text
//! interface.json ─┬─ absent ──────────────► engine + each address in the container env
//!                 ├─ unreadable ──────────► InterfaceUnreadable
//!                 └─ bytes ─ provenance ──► InterfaceUnbound / InterfaceStale (refuse)
//!                             │ current, or a note (stale under warn, not compared)
//!                             ▼
//!                  own items (no `from`)
//!                   ├─ get/post/connect, table ─► key now, else default ─► host:port
//!                   │   (a place the operator did not choose, with no grant ─► [`left_out`])
//!                   ├─ read/write/delete file ──► key now, else default ─► path ─► mount
//!                   └─ call, unknown, memory ───► nothing
//!                             ▼
//!     network: engine + destinations, sorted    mounts: merged, sorted + library (read-only)
//!                             ▼
//!          Ok(CompiledSeal + digest)  or  Err(every diagnostic, sorted)
//! ```
//!
//! An author that the operator does not trust gets a file or folder only from a value the
//! operator set: see [`author_may_place`]. A value that the stored configuration entry sets,
//! which a sealed worker may write itself, places no grant for any author: the key must read
//! the same without it ([`SealInput::grant_config`]).
//!
//! A place that the operator did not choose and that gives no grant is left out
//! ([`left_out`]). So is an address of the operator plane (the engine, or the host's loopback)
//! that only defaults give; the same address from the operator, or written in the type, stays,
//! and [`checks::operator_plane`] refuses the start. A file that does not exist and that only
//! defaults give is left out too ([`compile_without`]), when no data of the worker needs it.

mod address;
pub mod checks;
pub mod config_refs;
mod diagnostic;
pub mod guest_env;
mod interface;
mod journal;
pub mod left_out;
mod merge;
pub mod package;
mod path;
pub mod proof;
pub mod protect;
pub mod run;
pub mod start;
#[cfg(test)]
mod tests;

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use iii_sandbox_contract::{SealDestination, SealId, SealMount, WorkerMount, WorkerSeal};
use serde::Serialize;

pub use diagnostic::{DiagnosticCode, KeyRef, SealDiagnostic, SealNote};
pub use left_out::LeftOut;

/// The exit code of a managed engine whose sealed listener port another process took after
/// Compose picked it: Compose starts the engine again on another port.
pub const ENGINE_EXIT_SEALED_PORT_IN_USE: i32 = 75;
/// The start of the stderr line a managed engine writes when its sealed listener step ends
/// without a port race: `accepting`, or `unavailable` when the engine seals no worker.
pub const ENGINE_SEALED_LISTENER_LINE: &str = "iii-fx-sealed-listener:";

use self::address::{Origin, Values};
use self::interface::{Claim, Want};
use self::left_out::{Absent, Asks, GivenBy, Places, Problem, leaves_out};
use self::merge::MountWant;
use self::path::Base;
use crate::fx::places;
use crate::fx::trust::Ceiling;

/// The `interface.json` of the worker, as the caller found it.
#[derive(Clone, Copy)]
pub enum InterfaceSource<'a> {
    /// No file: the worker gets the seal of a worker with no interface.
    Absent,
    /// The bytes of the file.
    Bytes(&'a [u8]),
    /// A file that is there and cannot be read: never the seal of a worker with no interface.
    Unreadable,
}

/// How the file relates to what the worker runs (spec section 13).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Provenance {
    /// A path worker whose file is as new as its source.
    PathCurrent,
    /// A path worker whose file is older than its source; `refuse` is `fx.stale: refuse`.
    PathStale { refuse: bool },
    /// A path worker under `fx.stale: ignore`.
    PathNotCompared,
    /// A package whose file matches its locked artifact.
    PackageBound,
    /// A package whose file does not match its locked artifact.
    PackageUnbound,
}

/// The folders a relative path starts at: the compose folder, and `HOME` of the container env.
#[derive(Clone, Copy)]
pub struct PathBase<'a> {
    pub compose_dir: &'a str,
    pub home: Option<&'a str>,
}

/// What a seal is compiled from. No `Debug`: the env and the configuration can hold secrets.
pub struct SealInput<'a> {
    pub interface: InterfaceSource<'a>,
    pub provenance: Provenance,
    /// Whether the operator trusts the author of the worker (`trust`).
    pub ceiling: Ceiling,
    /// The env of the worker's container: compose's own names are never read.
    pub env: &'a BTreeMap<String, String>,
    /// The execution configuration of the worker: package defaults, the stored value, and the
    /// override of the compose file, as compose gives it.
    pub config: &'a serde_json::Value,
    /// The same configuration without the stored value: the package defaults with the override
    /// of the compose file on top. A key that places a grant must have the same value here as
    /// in `config`: a value stored at run time (by the worker itself, which may write its own
    /// entry, or by any `configuration::set`) never places a grant.
    pub grant_config: &'a serde_json::Value,
    /// The override of the compose file (`config:`) alone: the values the operator set. Only
    /// these, and the container env, place a file or folder of an author the operator does
    /// not trust.
    pub operator_config: &'a serde_json::Value,
    pub paths: PathBase<'a>,
    /// The engine as the sealed guest reaches it: always granted.
    pub engine: &'a SealDestination,
    /// Every other listener port of the engine: part of the operator plane.
    pub listener_ports: &'a [u16],
    /// The mounts of the library `worker-clients`: always in the seal, read-only.
    pub library: &'a [WorkerMount],
    /// Host paths no grant may be at, under or above: the compose file, its lock, env files,
    /// `.iii`.
    pub protected: &'a [String],
}

/// What the seal came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SealSource {
    Interface,
    NoInterface,
}

/// Where a destination of the seal comes from: names only, never a value.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum AddressFrom {
    /// The value of an env name or of a configuration key, which the operator set.
    Key(KeyRef),
    /// The value of a configuration key that the operator did not set: the package's, or a
    /// stored one that repeats the type's default.
    PackageDefault(KeyRef),
    /// The default that `interface.json` gives a key that is not set.
    Default {
        key: KeyRef,
        function: String,
        item: usize,
    },
    /// An address written in `interface.json`.
    Fixed { function: String, item: usize },
}

impl AddressFrom {
    /// The key whose default this is, when the operator did not set it.
    fn unset_key(&self) -> Option<&KeyRef> {
        match self {
            AddressFrom::PackageDefault(key) | AddressFrom::Default { key, .. } => Some(key),
            AddressFrom::Key(_) | AddressFrom::Fixed { .. } => None,
        }
    }
}

impl fmt::Display for AddressFrom {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            AddressFrom::Key(name) => write!(f, "{name}"),
            AddressFrom::PackageDefault(name) => {
                write!(f, "the default of {name} (not set in config_override)")
            }
            AddressFrom::Default {
                key: name,
                function,
                item,
            } => write!(
                f,
                "the default of {name} (not set) in interface.json, {} item {item}",
                shown(function)
            ),
            AddressFrom::Fixed { function, item } => {
                write!(f, "interface.json, {} item {item}", shown(function))
            }
        }
    }
}

/// A name of letters, digits, `_`, `-`, `.`, `:` and `*` only.
fn plain(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | ':' | '*'))
}

/// Most characters of one name in a text.
const MAX_NAME: usize = 200;

/// `name`, cut after [`MAX_NAME`] characters.
fn short(name: &str) -> Cow<'_, str> {
    match name.char_indices().nth(MAX_NAME) {
        Some((end, _)) => format!("{}…", &name[..end]).into(),
        None => name.into(),
    }
}

/// A name of the env, the configuration or `interface.json` in a refusal: cut when it is long,
/// quoted and escaped when it is not plain, so that it cannot read as more of the refusal.
fn shown(name: &str) -> String {
    if plain(name) {
        short(name).into_owned()
    } else {
        format!("{:?}", short(name))
    }
}

/// Where each destination of a seal comes from, by host and port. The engine's own grant has
/// no source.
pub type AddressSources = BTreeMap<(String, u16), BTreeSet<AddressFrom>>;

/// Who chose the path of a grant, for a refusal that names it.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct PathFrom {
    /// The name of the effect.
    pub effect: String,
    /// The key of the place, if any.
    pub key: Option<KeyRef>,
    /// The path of the author, with no scheme and decoded when it was the URL of a file. `None`
    /// when the operator chose it: never shown.
    pub written: Option<String>,
}

/// The effect with its key, else the path of the author: never the path of the operator.
impl fmt::Display for PathFrom {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", shown(&self.effect))?;
        match (&self.key, &self.written) {
            (Some(key), _) => write!(f, " ({key})"),
            (None, Some(path)) => write!(f, " ({:?})", short(path)),
            (None, None) => Ok(()),
        }
    }
}

impl PathFrom {
    /// The key and its default path, when only the default gives the path.
    fn default(&self) -> Option<(&KeyRef, &str)> {
        Some((self.key.as_ref()?, self.written.as_deref()?))
    }
}

/// Where each file or folder of a seal comes from, by host path. A library mount has no source.
pub type PathSources = BTreeMap<String, BTreeSet<PathFrom>>;

pub(crate) fn is_zero(count: &usize) -> bool {
    *count == 0
}

/// A seal with no `seal_id`: one is made for each start. Its JSON holds hosts and paths that can
/// come from secret values: do not log it.
#[derive(Clone, Serialize)]
pub struct CompiledSeal {
    /// By host, then port; the engine is one of them.
    pub network: Vec<SealDestination>,
    /// Where each destination but the engine comes from, for a refusal that names it. Not
    /// part of the seal or its digest.
    #[serde(skip)]
    pub sources: AddressSources,
    /// The same for the files and folders.
    #[serde(skip)]
    pub paths: PathSources,
    /// The places left out of the seal, by effect. Not part of the seal or its digest.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub left_out: Vec<LeftOut>,
    /// How many more places are left out: `left_out` names the first ones only.
    #[serde(skip_serializing_if = "is_zero")]
    pub left_out_more: usize,
    /// By guest path.
    pub mounts: Vec<SealMount>,
    /// `sha256:<hex>` of the network and the mounts: one configuration, one digest.
    pub digest: String,
    pub source: SealSource,
    pub notes: Vec<SealNote>,
}

/// Counts and names only: a destination or a path can come from a secret value.
impl fmt::Debug for CompiledSeal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CompiledSeal")
            .field("network", &self.network.len())
            .field("left_out", &self.left_out.len())
            .field("mounts", &self.mounts.len())
            .field("digest", &self.digest)
            .field("source", &self.source)
            .field("notes", &self.notes)
            .finish()
    }
}

impl CompiledSeal {
    /// The seal of one start.
    pub fn into_seal(self, seal_id: SealId) -> WorkerSeal {
        WorkerSeal {
            seal_id,
            network: self.network,
            mounts: self.mounts,
        }
    }
}

/// The seal of a worker, or every reason why it cannot have one, sorted.
pub fn compile(input: &SealInput<'_>) -> Result<CompiledSeal, Vec<SealDiagnostic>> {
    compile_without(input, &BTreeSet::new())
}

/// [`compile`], where the files `absent` (host paths of its mounts) do not exist: one that only a
/// default gives, and that the worker does not need for its data, is left out ([`left_out`]).
/// The others stay in the seal.
pub fn compile_without(
    input: &SealInput<'_>,
    absent: &BTreeSet<String>,
) -> Result<CompiledSeal, Vec<SealDiagnostic>> {
    let Some(base) = Base::new(input.paths.compose_dir, input.paths.home) else {
        return Err(vec![SealDiagnostic::new(DiagnosticCode::ComposeDirInvalid)]);
    };
    // An unbound or refused stale file says the worker may not be what its file describes: no
    // seal, not even the one of a worker with no interface.
    match input.provenance {
        Provenance::PackageUnbound => {
            return Err(vec![SealDiagnostic::new(DiagnosticCode::InterfaceUnbound)]);
        }
        Provenance::PathStale { refuse: true } => {
            return Err(vec![SealDiagnostic::new(DiagnosticCode::InterfaceStale)]);
        }
        _ => {}
    }
    let bytes = match input.interface {
        InterfaceSource::Absent => return Ok(no_interface(input, &base)),
        InterfaceSource::Unreadable => {
            return Err(vec![SealDiagnostic::new(
                DiagnosticCode::InterfaceUnreadable,
            )]);
        }
        InterfaceSource::Bytes(bytes) => bytes,
    };
    let notes = match input.provenance {
        Provenance::PathStale { .. } => vec![SealNote::Stale],
        Provenance::PathNotCompared => vec![SealNote::NotCompared],
        _ => Vec::new(),
    };
    let mut problems = Vec::new();
    let claims = interface::parse(bytes, &mut problems).map_err(|problem| vec![problem])?;
    let values = Values::new(
        input.env,
        input.config,
        input.grant_config,
        input.operator_config,
    );
    let protected: Vec<String> = input
        .protected
        .iter()
        .map(|path| path::fold(&base.compose_dir, path))
        .collect();
    let mut network = engine_only(input.engine);
    let mut sources = AddressSources::new();
    let mut wants = Vec::new();
    // The addresses that a default gives, and the places the seal leaves out.
    let mut defaults = Vec::new();
    let mut left_out = Places::default();
    let by_operator = |key: Option<&KeyRef>| key.is_some_and(|key| values.set_by_operator(key));
    let trusted = input.ceiling == Ceiling::Confirmed;
    let claims = at_each_entry(claims, &values, &mut left_out, &mut problems)
        .map_err(|problem| vec![problem])?;
    let absent = Absent {
        files: absent,
        chosen: claims
            .iter()
            .filter(|_| !absent.is_empty())
            .filter(|claim| claim.takes_data && by_operator(claim.want.key()))
            .filter(|claim| match &claim.want {
                Want::Address(source) => matches!(values.destination(source), Ok(Some(_))),
                Want::Mount { path, .. } => !values.is_server(path),
            })
            .filter_map(|claim| Some((claim.at.function.clone(), claim.entry.clone()?)))
            .collect(),
    };
    for claim in claims {
        let Claim {
            at, want, entry, ..
        } = claim;
        match want {
            Want::Address(source) => match values.destination(&source) {
                Ok(None) => {}
                Ok(Some((destination, defaulted))) => {
                    let from = match source.key() {
                        None => AddressFrom::Fixed {
                            function: at.function.clone(),
                            item: at.item,
                        },
                        Some(key) if defaulted && !by_operator(Some(key)) => AddressFrom::Default {
                            key: key.clone(),
                            function: at.function.clone(),
                            item: at.item,
                        },
                        Some(key) if by_operator(Some(key)) => AddressFrom::Key(key.clone()),
                        Some(key) => AddressFrom::PackageDefault(key.clone()),
                    };
                    let key = key_of(&destination);
                    if let Some(unset) = from.unset_key() {
                        defaults.push((at, unset.clone(), key.clone()));
                    }
                    sources.entry(key.clone()).or_default().insert(from);
                    network.insert(key, destination);
                }
                Err(code) if leaves_out(&code) && !by_operator(source.key()) => {
                    let wildcard =
                        code == DiagnosticCode::HostNotSealable && values.wildcard_host(&source);
                    left_out.problem(
                        &at,
                        Problem {
                            from: GivenBy::address(&source),
                            asks: Asks::Address,
                            code: &code,
                            wildcard,
                            trusted,
                        },
                    );
                }
                Err(code) => problems.push(at.diagnostic(code, source.key())),
            },
            Want::Mount {
                kind,
                writable,
                path,
            } => {
                let mut in_operator_folder = false;
                let resolved = values.path(&path).and_then(|found| {
                    let Some((value, origin)) = found else {
                        return Ok(None);
                    };
                    // A relative path is reserved only because the compose folder is.
                    in_operator_folder = !(value.starts_with('/') || path::in_home(&value));
                    let host_path = grant_path(&base, &value, origin, input.ceiling, &protected)?;
                    let written = (!by_operator(path.key())).then_some(value);
                    Ok(Some((host_path, written)))
                });
                match resolved {
                    Ok(None) => {}
                    Ok(Some((host_path, written))) => wants.push(MountWant {
                        path: host_path,
                        kind,
                        writable,
                        from: PathFrom {
                            effect: at.effect.clone().unwrap_or_default(),
                            key: path.key().cloned(),
                            written,
                        },
                        at,
                        entry,
                    }),
                    Err(code)
                        if leaves_out(&code)
                            && !by_operator(path.key())
                            && !(in_operator_folder
                                && matches!(code, DiagnosticCode::PathReserved { .. })) =>
                    {
                        left_out.problem(
                            &at,
                            Problem {
                                from: GivenBy::path(&path),
                                asks: Asks::Mount(kind),
                                code: &code,
                                wildcard: false,
                                trusted,
                            },
                        );
                    }
                    Err(code) => problems.push(at.diagnostic(code, path.key())),
                }
            }
        }
    }
    let (wants, paths) = absent.leave_out(wants, &mut left_out);
    let mounts = merge::mounts(wants, input.library, &base.compose_dir, &mut problems);
    if !problems.is_empty() {
        problems.sort();
        problems.dedup();
        return Err(problems);
    }
    let closed = checks::close_defaults(
        &mut network,
        &mut sources,
        input.engine,
        input.listener_ports,
    );
    for (at, key, address) in defaults {
        if let Some(plane) = closed.get(&address) {
            left_out.plane(&at, &key, address, plane);
        }
    }
    Ok(sealed(
        network,
        sources,
        paths,
        left_out.into_list(),
        mounts,
        SealSource::Interface,
        notes,
    ))
}

/// Most bytes that the places of the keys with `*` of one worker take: the names and the default
/// of each one, and [`ENTRY_BYTES`].
const MAX_ENTRY_BYTES: usize = 32 * 1024 * 1024;
const ENTRY_BYTES: usize = 64;

/// `claims` with one claim for each entry of the map that a key with `*` names
/// ([`Values::entries`]): each has the key of its entry, so every rule holds for one entry alone.
/// Over [`MAX_ENTRY_BYTES`] the worker gets no seal: a small package can ask for any number.
fn at_each_entry(
    claims: Vec<Claim>,
    values: &Values<'_>,
    left_out: &mut Places,
    problems: &mut Vec<SealDiagnostic>,
) -> Result<Vec<Claim>, SealDiagnostic> {
    let too_many = || SealDiagnostic::new(DiagnosticCode::TooManyPlaces);
    let mut left = MAX_ENTRY_BYTES;
    let mut out = Vec::with_capacity(claims.len());
    for claim in claims {
        let Some(key) = claim.want.key() else {
            out.push(claim);
            continue;
        };
        let effect = claim.at.effect.as_deref().unwrap_or_default();
        let names = claim.at.function.len() + effect.len() + claim.want.default_len() + ENTRY_BYTES;
        if let KeyRef::Config(dotted) = key
            && places::has_entries(dotted)
            && dotted.len() > MAX_ENTRY_BYTES / places::MAX_ENTRIES
        {
            return Err(too_many());
        }
        let entries = match values.entries(key) {
            Ok(entries) => entries,
            Err(code) => {
                problems.push(claim.at.diagnostic(code, Some(key)));
                continue;
            }
        };
        for (entry, problem) in entries {
            if let (KeyRef::Config(name), true) = (&entry, entry != *key) {
                let size = names + name.len();
                left = left.checked_sub(size).ok_or_else(too_many)?;
            }
            match problem {
                None => out.push(Claim {
                    at: claim.at.clone(),
                    want: claim.want.at_key(&entry),
                    takes_data: claim.takes_data,
                    entry: match (key, &entry) {
                        (KeyRef::Config(key), KeyRef::Config(name)) => places::entry_of(key, name)
                            .map(|(each, entry)| (each.into(), entry.into())),
                        _ => None,
                    },
                }),
                Some(code) if leaves_out(&code) && !values.set_by_operator(&entry) => {
                    left_out.problem(
                        &claim.at,
                        Problem {
                            from: GivenBy::Key(entry),
                            asks: Asks::of(&claim.want),
                            code: &code,
                            wildcard: false,
                            trusted: true,
                        },
                    );
                }
                Some(code) => problems.push(claim.at.diagnostic(code, Some(&entry))),
            }
        }
    }
    Ok(out)
}

/// Whether the author of a worker may place a file or folder grant, by the trust of the
/// operator and who chose the path (spec section 18, narrowed by owner decision): a trusted
/// author may; an author that is not trusted only through a value the operator set in the
/// container env or the configuration, never through a fixed path or a default of its own.
fn author_may_place(ceiling: Ceiling, origin: Origin) -> bool {
    ceiling == Ceiling::Confirmed || origin == Origin::Operator
}

/// The host path of a grant: resolved, allowed for the author, not reserved or protected.
fn grant_path(
    base: &Base,
    value: &str,
    origin: Origin,
    ceiling: Ceiling,
    protected: &[String],
) -> Result<String, DiagnosticCode> {
    let host_path = base.resolve(value)?;
    if !author_may_place(ceiling, origin) {
        return Err(DiagnosticCode::UntrustedPath);
    }
    if let Some(under) = path::reserved(&host_path) {
        return Err(DiagnosticCode::PathReserved { under });
    }
    if protected
        .iter()
        .any(|protected| path::overlap(&host_path, protected))
    {
        return Err(DiagnosticCode::PathProtected);
    }
    Ok(host_path)
}

/// A worker with no `interface.json` (spec section 18): the engine, each value of the
/// container env that is an address, and the library. Compose's own names are not read.
fn no_interface(input: &SealInput<'_>, base: &Base) -> CompiledSeal {
    let mut network = engine_only(input.engine);
    let mut sources = AddressSources::new();
    let mut names = Vec::new();
    for (name, value) in input.env {
        if address::reserved(name) {
            continue;
        }
        let Ok(Some((host, port))) = places::address_in(value, None) else {
            continue;
        };
        if let Ok(destination) = address::sealable(host, port) {
            let key = key_of(&destination);
            let from = AddressFrom::Key(KeyRef::Env(name.clone()));
            sources.entry(key.clone()).or_default().insert(from);
            network.insert(key, destination);
            names.push(name.clone());
        }
    }
    let mut problems = Vec::new();
    // Library mounts only: no grant to merge, so no conflict.
    let mounts = merge::mounts(Vec::new(), input.library, &base.compose_dir, &mut problems);
    let notes = vec![SealNote::EnvAddresses { names }];
    // Each address is a value of the container env: the operator set it, so none is left out.
    sealed(
        network,
        sources,
        PathSources::new(),
        (Vec::new(), 0),
        mounts,
        SealSource::NoInterface,
        notes,
    )
}

type Network = BTreeMap<(String, u16), SealDestination>;

fn engine_only(engine: &SealDestination) -> Network {
    BTreeMap::from([(key_of(engine), engine.clone())])
}

fn key_of(destination: &SealDestination) -> (String, u16) {
    (
        destination.host.as_str().to_string(),
        destination.port.get(),
    )
}

fn sealed(
    network: Network,
    sources: AddressSources,
    paths: PathSources,
    (left_out, left_out_more): (Vec<LeftOut>, usize),
    mounts: Vec<SealMount>,
    source: SealSource,
    notes: Vec<SealNote>,
) -> CompiledSeal {
    let network = merge::network(network);
    CompiledSeal {
        digest: merge::digest(&network, &mounts),
        network,
        sources,
        paths,
        left_out,
        left_out_more,
        mounts,
        source,
        notes,
    }
}
