// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The place of an effect that names a key: an env, or a key of the
//! configuration. The list has the value of the compose file, or the default of
//! the type. The check sees the value of the test (`test_host`, `test_folder`).

use std::collections::{BTreeMap, BTreeSet};
use std::net::{Ipv4Addr, Ipv6Addr};

use serde::{Deserialize, Serialize};

use super::json::{Json, Obj, py_str};
use super::judge::Found;
use crate::fx_obj;

/// What a worker gets: `{"env": {...}, "config": {...}}`, from the compose file
/// or from its `cases.json`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Given {
    #[serde(default)]
    pub env: Json,
    #[serde(default)]
    pub config: Json,
}

/// A configuration with another one over it, as compose merges a
/// `config_override` (see [`crate::configuration::merge`]).
pub fn over(base: &Json, top: &Json) -> Json {
    yaml_to_json(&crate::configuration::merge(
        json_to_yaml(base),
        json_to_yaml(top),
    ))
}

fn json_to_yaml(value: &Json) -> serde_yaml::Value {
    match value {
        Json::Null => serde_yaml::Value::Null,
        Json::Bool(value) => serde_yaml::Value::Bool(*value),
        Json::Number(number) => {
            if let Some(n) = number.as_u64() {
                serde_yaml::Value::Number(n.into())
            } else if let Some(n) = number.as_i64() {
                serde_yaml::Value::Number(n.into())
            } else {
                serde_yaml::Value::Number(number.as_f64().unwrap_or(f64::NAN).into())
            }
        }
        Json::String(text) => serde_yaml::Value::String(text.clone()),
        Json::Array(items) => serde_yaml::Value::Sequence(items.iter().map(json_to_yaml).collect()),
        Json::Object(map) => serde_yaml::Value::Mapping(
            map.iter()
                .map(|(key, value)| (serde_yaml::Value::String(key.clone()), json_to_yaml(value)))
                .collect(),
        ),
    }
}

pub(crate) fn yaml_to_json(value: &serde_yaml::Value) -> Json {
    match value {
        serde_yaml::Value::Null => Json::Null,
        serde_yaml::Value::Bool(value) => Json::Bool(*value),
        serde_yaml::Value::Number(number) => {
            if let Some(n) = number.as_u64() {
                Json::from(n)
            } else if let Some(n) = number.as_i64() {
                Json::from(n)
            } else {
                number
                    .as_f64()
                    .and_then(serde_json::Number::from_f64)
                    .map_or(Json::Null, Json::Number)
            }
        }
        serde_yaml::Value::String(text) => Json::String(text.clone()),
        serde_yaml::Value::Sequence(items) => Json::Array(items.iter().map(yaml_to_json).collect()),
        serde_yaml::Value::Mapping(map) => Json::Object(
            map.iter()
                .map(|(key, value)| {
                    let key = match key {
                        serde_yaml::Value::String(text) => text.clone(),
                        other => serde_yaml::to_string(other)
                            .unwrap_or_default()
                            .trim_end()
                            .to_string(),
                    };
                    (key, yaml_to_json(value))
                })
                .collect(),
        ),
        serde_yaml::Value::Tagged(tagged) => yaml_to_json(&tagged.value),
    }
}

/// Each value of a configuration, with its key: `("log_service.url", "https://logs.example")`.
pub fn leaves(config: &Json) -> Vec<(String, Json)> {
    let mut out = Vec::new();
    collect_leaves(config, "", &mut out);
    out
}

fn collect_leaves(config: &Json, path: &str, out: &mut Vec<(String, Json)>) {
    let Some(map) = config.as_obj() else {
        return;
    };
    for (key, value) in map {
        match value {
            Json::Object(_) => collect_leaves(value, &format!("{path}{key}."), out),
            _ => out.push((format!("{path}{key}"), value.clone())),
        }
    }
}

/// Why a key gives no text although a value is there. A reader never takes such a key for one with
/// no value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WrongShape<'k> {
    /// The key holds a map, a list, a number or a boolean.
    NotText,
    /// This part of the key holds a list, and the key is in it. Empty: the root.
    InList(&'k str),
}

/// The values of a configuration by dotted key, as [`leaves`] reads them. The seal and the check
/// read a key here, so both agree on which key has no value.
pub struct Keys {
    is_list: bool,
    leaves: BTreeMap<String, Json>,
    maps: BTreeSet<String>,
}

impl Keys {
    pub fn new(config: &Json) -> Self {
        let mut maps = BTreeSet::new();
        collect_maps(config, "", &mut maps);
        Self {
            is_list: matches!(config, Json::Array(_)),
            // Of two leaves with one key the last one counts.
            leaves: leaves(config).into_iter().collect(),
            maps,
        }
    }

    /// The text at a dotted key. None when the key has no value: it is not there or is null, or
    /// a part before it is a text, a number or a boolean, such as `tls: false` for `tls.ca`.
    pub fn text_at<'k>(&self, dotted: &'k str) -> Result<Option<&str>, WrongShape<'k>> {
        match self.leaves.get(dotted) {
            Some(Json::String(text)) => return Ok(Some(text)),
            Some(Json::Null) | None if !self.maps.contains(dotted) => {}
            _ => return Err(WrongShape::NotText),
        }
        if self.is_list {
            return Err(WrongShape::InList(""));
        }
        let is_list = |part: &&str| matches!(self.leaves.get(*part), Some(Json::Array(_)));
        let mut parts = dotted.match_indices('.').map(|(dot, _)| &dotted[..dot]);
        parts
            .find(is_list)
            .map_or(Ok(None), |part| Err(WrongShape::InList(part)))
    }
}

/// The dotted key of each map in `config`, also of an empty one.
fn collect_maps(config: &Json, path: &str, out: &mut BTreeSet<String>) {
    for (key, value) in config.as_obj().into_iter().flatten() {
        if let Json::Object(_) = value {
            let dotted = format!("{path}{key}");
            collect_maps(value, &format!("{dotted}."), out);
            out.insert(dotted);
        }
    }
}

/// The part of a configuration key that stands for each entry of a map: `buckets.*.url`.
const EACH: &str = "*";

/// The most keys that one key with `*` stands for.
pub const MAX_ENTRIES: usize = 256;

/// What a key with `*` gives at one entry of the map.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum EntryKey {
    /// The key of the entry: `buckets.photos.url`. It is read as it is written: a `*` in it is
    /// the name of an entry.
    Key(String),
    /// This key holds a value that is not a map, where the map of a `*` or an entry of it must be.
    /// Empty: the root.
    NotMap(String),
}

/// A key with `*` stands for more than [`MAX_ENTRIES`] keys.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TooManyEntries;

/// The text before and after the first part of `key` that is `*`. None when no part is.
fn split_each(key: &str) -> Option<(Option<&str>, Option<&str>)> {
    let mut start = 0_usize;
    for part in key.split('.') {
        if part == EACH {
            let before = start.checked_sub(1).map(|dot| &key[..dot]);
            return Some((before, key.get(start + EACH.len() + 1..)));
        }
        start += part.len() + 1;
    }
    None
}

/// Whether a part of `key` is `*`.
pub fn has_entries(key: &str) -> bool {
    split_each(key).is_some()
}

/// `key` up to each of its `*`: `a.*` and `a.*.in.*` for `a.*.in.*.url`.
pub fn up_to_each(key: &str) -> impl Iterator<Item = &str> {
    let mut end = 0_usize;
    key.split('.').filter_map(move |part| {
        end += part.len() + 1;
        (part == EACH).then(|| &key[..end - 1])
    })
}

/// The entry of the last `*` of `key` that `name`, one of its [`entry_keys`], is in, after the
/// part of `key` that gives it: `("buckets.*", "buckets.photos")` for `buckets.photos.url`. A name
/// can have a dot, so `a.b.c` alone can be `b.c` in `a.*` or `c` in `a.b.*`. None when `key` has no
/// `*`.
pub fn entry_of<'a>(key: &'a str, name: &'a str) -> Option<(&'a str, &'a str)> {
    let each = up_to_each(key).last()?;
    Some((each, name.strip_suffix(&key[each.len()..])?))
}

/// The keys that `key` stands for in `config`, sorted: one for each entry of the map at each
/// `*`. A key with no `*` is itself. No map, a null in its place, or a map with no entry gives
/// no key, and an entry that is null is none. A value that is not a map, at a `*` or on the way
/// to it, is an [`EntryKey::NotMap`]. The seal and the check read a key with `*` here,
/// so both find the same places.
pub fn entry_keys(config: &Json, key: &str) -> Result<BTreeSet<EntryKey>, TooManyEntries> {
    let mut out = BTreeSet::new();
    collect_entries(config, "", key, &mut out)?;
    Ok(out)
}

/// `path` is the dotted key of `node`, with a dot at its end when it is not the root; `key`
/// starts at `node`.
fn collect_entries(
    node: &Json,
    path: &str,
    key: &str,
    out: &mut BTreeSet<EntryKey>,
) -> Result<(), TooManyEntries> {
    let Some((before, after)) = split_each(key) else {
        out.insert(match (node, path.strip_suffix('.')) {
            // Below a `*` the node is an entry, and an entry is a map.
            (node, Some(entry)) if !matches!(node, Json::Object(_) | Json::Null) => {
                EntryKey::NotMap(entry.to_string())
            }
            _ => EntryKey::Key(format!("{path}{key}")),
        });
        return Ok(());
    };
    let mut maps = Vec::new();
    let path = match before {
        Some(before) => {
            values_under(node, path, before, &mut maps, out);
            format!("{path}{before}.")
        }
        None => {
            maps.push(node);
            path.to_string()
        }
    };
    for map in maps {
        let entries = match map {
            Json::Object(entries) => entries,
            Json::Null => continue,
            _ => {
                let at = path.strip_suffix('.').unwrap_or(&path);
                out.insert(EntryKey::NotMap(at.to_string()));
                continue;
            }
        };
        for (name, value) in entries.iter().filter(|(_, value)| !value.is_null()) {
            match after {
                Some(after) => collect_entries(value, &format!("{path}{name}."), after, out)?,
                None => {
                    out.insert(EntryKey::Key(format!("{path}{name}")));
                }
            }
            if out.len() > MAX_ENTRIES {
                return Err(TooManyEntries);
            }
        }
    }
    Ok(())
}

/// Each value at a dotted key under `node`. A name can hold a dot, as in [`leaves`]. `path` is as
/// in [`collect_entries`], and a value on the way that is not a map goes to `not_maps`.
fn values_under<'a>(
    node: &'a Json,
    path: &str,
    key: &str,
    out: &mut Vec<&'a Json>,
    not_maps: &mut BTreeSet<EntryKey>,
) {
    let entries = match node {
        Json::Object(entries) => entries,
        Json::Null => return,
        _ => {
            let at = path.strip_suffix('.').unwrap_or(path);
            not_maps.insert(EntryKey::NotMap(at.to_string()));
            return;
        }
    };
    for (name, value) in entries {
        if name == key {
            out.push(value);
        } else if let Some(rest) = key
            .strip_prefix(name.as_str())
            .and_then(|rest| rest.strip_prefix('.'))
        {
            values_under(value, &format!("{path}{name}."), rest, out, not_maps);
        }
    }
}

/// The text of an env, or of a key of the configuration.
fn text_of<'k>(
    given: &Given,
    keys: &Keys,
    what: &str,
    key: &'k str,
) -> Result<Option<String>, WrongShape<'k>> {
    if what != "env" {
        return Ok(keys.text_at(key)?.map(str::to_string));
    }
    match given.env.as_obj().and_then(|env| env.get(key)) {
        Some(Json::String(text)) => Ok(Some(text.clone())),
        Some(Json::Null) | None => Ok(None),
        Some(_) => Err(WrongShape::NotText),
    }
}

/// What gives the place of an effect that is not fixed: `("env", key)` or `("config", key)`.
pub fn given_by(effect: &Obj) -> Option<(&'static str, &Json)> {
    ["env", "config"]
        .into_iter()
        .find_map(|what| effect.get(what).map(|key| (what, key)))
}

/// The port of a URL whose value names none, by scheme. The check and the seal
/// (`fx::seal`) read this one table, so both find the same address. Each is the default port of
/// the protocol: a client with another one makes a connection that the check gives no type and
/// the seal refuses.
pub const SCHEME_PORTS: [(&str, u16); 7] = [
    ("http", 80),
    ("https", 443),
    ("mysql", 3306),
    ("postgres", 5432),
    ("postgresql", 5432),
    ("redis", 6379),
    ("rediss", 6379),
];

/// The schemes of a URL that is a file: what comes after the scheme is a path, never a host.
const FILE_SCHEMES: [&str; 2] = ["file", "sqlite"];

/// Why a value gives no address.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AddressProblem {
    /// No host, or not a URL or `host:port`.
    NotAnAddress,
    /// A host with no port, and a scheme that [`SCHEME_PORTS`] does not have.
    NoPort,
}

/// The address that the value of a key gives to a type with `default`: as [`address_parts`], and
/// - a host alone, such as `ssh.example`, has the port that the default writes;
/// - the URL of a file, such as `sqlite:/tmp/x.db`, opens no address: None.
///
/// A URL with no host in another scheme stays a problem. `postgres:///db` is a local socket: a
/// connection that neither the check nor the seal can name, so it is not "no address".
pub fn address_in(
    value: &str,
    default: Option<&str>,
) -> Result<Option<(String, u16)>, AddressProblem> {
    if is_file_url(value) {
        return Ok(None);
    }
    let problem = match address_parts(value) {
        Ok(address) => return Ok(Some(address)),
        Err(problem) => problem,
    };
    match (host_alone(value), default.and_then(written_port)) {
        (Some(host), Some(port)) => Ok(Some((host, port))),
        _ => Err(problem),
    }
}

/// `sqlite:7000` is a host and a port; `sqlite://data:7000/x.db` is a file.
fn is_file_url(text: &str) -> bool {
    (text.contains("//") || address_parts(text).is_err())
        && split_url(text).is_some_and(|(scheme, ..)| FILE_SCHEMES.contains(&scheme.as_str()))
}

/// Why a value gives no path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PathProblem {
    /// The URL of a file with an empty path.
    Empty,
    /// The URL of a file on another host, or a path that is not a text.
    NotAPath,
}

/// The path that the value of a key gives to a type of a file or a folder:
/// - `sqlite:` as sqlx reads it, and `file:` (also in `sqlite:file:`) as SQLite reads it: the
///   path without its query, its percent escapes decoded;
/// - a database in memory, and the URL of a server (a scheme of [`SCHEME_PORTS`]): None;
/// - any other text is a path as it is, also `amqp://mq.example`, whose scheme is not known.
pub fn path_in(value: &str) -> Result<Option<String>, PathProblem> {
    let Some((scheme, rest)) = value.split_once(':') else {
        return Ok(Some(value.to_string()));
    };
    let is = |name: &str| scheme.eq_ignore_ascii_case(name);
    if rest.starts_with("//") && SCHEME_PORTS.iter().any(|(name, _)| is(name)) {
        return Ok(None);
    }
    let path = if is("file") {
        in_file_uri(rest)?
    } else if is("sqlite") {
        let rest = rest.strip_prefix("//").unwrap_or(rest);
        match rest.split_at_checked("file:".len()) {
            Some((file, uri)) if file.eq_ignore_ascii_case("file:") => in_file_uri(uri)?,
            _ => rest,
        }
    } else {
        return Ok(Some(value.to_string()));
    };
    let (path, query) = path.split_once('?').unwrap_or((path, ""));
    let path = percent_decoded(path).ok_or(PathProblem::NotAPath)?;
    let in_memory = |(key, value): (_, _)| key == "mode" && value == "memory";
    if path == ":memory:" || url::form_urlencoded::parse(query.as_bytes()).any(in_memory) {
        return Ok(None);
    }
    if path.is_empty() {
        return Err(PathProblem::Empty);
    }
    Ok(Some(path))
}

/// The path and the query of a `file:` URI, without its scheme, its host and its fragment.
fn in_file_uri(uri: &str) -> Result<&str, PathProblem> {
    let uri = uri.split_once('#').map_or(uri, |(uri, _)| uri);
    let Some(after) = uri.strip_prefix("//") else {
        return Ok(uri);
    };
    let (host, path) = after.split_at(after.find(['/', '?']).unwrap_or(after.len()));
    match host {
        "" | "localhost" => Ok(path),
        _ => Err(PathProblem::NotAPath),
    }
}

/// `text` with its percent escapes decoded; a `%` with no two hex digits after it stays. None when
/// the bytes are not UTF-8, or have a NUL.
fn percent_decoded(text: &str) -> Option<String> {
    let hex = |byte: u8| char::from(byte).to_digit(16);
    let mut bytes = Vec::with_capacity(text.len());
    let mut rest = text.as_bytes();
    while let [first, after @ ..] = rest {
        rest = after;
        let escape = match after {
            [high, low, ..] if *first == b'%' => hex(*high).zip(hex(*low)),
            _ => None,
        };
        bytes.push(match escape {
            Some((high, low)) => {
                rest = &after[2..];
                (high * 16 + low) as u8
            }
            None => *first,
        });
    }
    let text = String::from_utf8(bytes).ok()?;
    (!text.contains('\0')).then_some(text)
}

/// The host in a text that has nothing else: a name or an IP address.
fn host_alone(text: &str) -> Option<String> {
    let bracketed = text.strip_prefix('[').and_then(|ip| ip.strip_suffix(']'));
    if let Ok(ip) = bracketed.unwrap_or(text).parse::<Ipv6Addr>() {
        return Some(ip.to_string());
    }
    let mut parts = text.split('.');
    let is_name = parts.clone().all(|part| {
        !part.is_empty()
            && part
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    }) && parts
        .next_back()
        // `22` and `10.0.5` are typing errors, and a resolver reads them as an IPv4 address.
        .is_some_and(|last| !last.bytes().all(|b| b.is_ascii_digit()));
    (is_name || text.parse::<Ipv4Addr>().is_ok()).then(|| text.to_lowercase())
}

/// The port that an address writes. The port of its scheme does not count: a key with the default
/// `https://s3.example` holds a URL, and a host alone in it is a typing error. The URL of a file
/// has no port.
fn written_port(address: &str) -> Option<u16> {
    if is_file_url(address) {
        return None;
    }
    let (_, host, port) = split_address(address)?;
    host.and(port).filter(|port| *port != 0)
}

/// [`split_url`] of a URL or of `host:port`.
fn split_address(text: &str) -> Option<(String, Option<String>, Option<u16>)> {
    if text.contains("//") {
        split_url(text)
    } else {
        split_url(&format!("//{text}"))
    }
}

/// The host and the port in the value of an env, or of a key of the configuration: a URL, or
/// `host:port` (`urllib.parse.urlsplit`). Or why it gives no address.
pub fn address_parts(text: &str) -> Result<(String, u16), AddressProblem> {
    let (scheme, host, port) = split_address(text).ok_or(AddressProblem::NotAnAddress)?;
    let host = host
        // `postgres://%2Frun%2Fpostgresql/db` is a local socket. An IPv6 zone has a `%` too.
        .filter(|host| !host.is_empty() && (!host.contains('%') || host.contains(':')))
        .ok_or(AddressProblem::NotAnAddress)?;
    let port = match port {
        Some(0) => return Err(AddressProblem::NotAnAddress),
        Some(port) => port,
        None => SCHEME_PORTS
            .iter()
            .find(|(name, _)| *name == scheme)
            .map(|(_, port)| *port)
            .ok_or(AddressProblem::NoPort)?,
    };
    Ok((host.to_lowercase(), port))
}

/// The scheme, the host name and the port of a URL as `urlsplit` reads them. None
/// where Python raises a ValueError: a bracket alone, a port that is no number
/// or out of range.
fn split_url(url: &str) -> Option<(String, Option<String>, Option<u16>)> {
    let url: String = url
        .trim_start_matches(|c: char| c <= ' ')
        .chars()
        .filter(|c| !matches!(c, '\t' | '\r' | '\n'))
        .collect();
    let mut scheme = String::new();
    let mut rest = url.as_str();
    if let Some(colon) = url.find(':')
        && colon > 0
        && url.as_bytes()[0].is_ascii_alphabetic()
        && url[..colon]
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
    {
        scheme = url[..colon].to_lowercase();
        rest = &url[colon + 1..];
    }
    let Some(after) = rest.strip_prefix("//") else {
        return Some((scheme, None, None));
    };
    let end = after.find(['/', '?', '#']).unwrap_or(after.len());
    let netloc = &after[..end];
    if netloc.contains('[') != netloc.contains(']') {
        return None;
    }
    let info = netloc.rsplit_once('@').map_or(netloc, |(_, info)| info);
    let (host, port) = match info.split_once('[') {
        Some((_, bracketed)) => {
            let (host, after) = bracketed.split_once(']').unwrap_or((bracketed, ""));
            (host, after.split_once(':').map_or("", |(_, port)| port))
        }
        None => info.split_once(':').unwrap_or((info, "")),
    };
    let port = if port.is_empty() {
        None
    } else if port.bytes().all(|b| b.is_ascii_digit()) {
        Some(
            port.trim_start_matches('0')
                .parse::<u16>()
                .ok()
                .or_else(|| {
                    // All zeros is 0; more digits than a port has is out of range.
                    port.bytes().all(|b| b == b'0').then_some(0)
                })?,
        )
    } else {
        return None;
    };
    let host = (!host.is_empty()).then(|| match host.split_once('%') {
        Some((name, zone)) => format!("{}%{zone}", name.to_lowercase()),
        None => host.to_lowercase(),
    });
    Some((scheme, host, port))
}

/// What the entries of a key with `*` give: their places, and the keys of those with no value. An
/// entry whose value opens no place of the type is in neither ([`address_in`], [`path_in`]).
struct Entries {
    places: Vec<Json>,
    unset: Vec<Json>,
}

/// The places of a type whose configuration key has `*`: what the key of each entry gives, else
/// the default of the type. The entries are those of the configuration that the worker under
/// test gets: `test` over `real`. None when it has no entry. An entry with no value, of a type
/// with no default, has no place ([`Entries::unset`]). `read` makes the place of a
/// value (None when the value opens none), or says why the value of a key gives none.
fn entry_places(
    effect: &Obj,
    real: &Given,
    test: &Given,
    read: impl Fn(&str, &Json) -> Result<Option<Json>, String>,
) -> Result<Option<Entries>, String> {
    let Some(key) = effect
        .get("config")
        .and_then(Json::as_str)
        .filter(|key| has_entries(key))
    else {
        return Ok(None);
    };
    let config = if test.config.is_null() {
        real.config.clone()
    } else {
        over(&real.config, &test.config)
    };
    let keys = entry_keys(&config, key).map_err(|TooManyEntries| {
        format!("the configuration has more than {MAX_ENTRIES} entries for `{key}`")
    })?;
    if keys.is_empty() {
        return Ok(None);
    }
    let config = Keys::new(&config);
    let default = effect.get("default").unwrap_or(&Json::Null);
    let (mut places, mut unset) = (Vec::new(), Vec::new());
    for key in keys {
        let key = match key {
            EntryKey::Key(key) => key,
            EntryKey::NotMap(key) => {
                let at = match key.as_str() {
                    "" => "its root".to_string(),
                    key => format!("`{key}`"),
                };
                return Err(format!(
                    "the configuration has no map at {at}, in the compose file or in the test"
                ));
            }
        };
        let value = match config.text_at(&key) {
            Ok(text) => text.map_or_else(|| default.clone(), Json::from),
            // `read` says why a value that is not a text gives no place.
            Err(WrongShape::NotText) => Json::Bool(false),
            Err(WrongShape::InList(_)) => return Err(in_list(&key)),
        };
        if value.is_null() {
            unset.push(Json::from(key));
            continue;
        }
        if let Some(place) = read(&key, &value)?
            && !places.contains(&place)
        {
            places.push(place);
        }
    }
    Ok(Some(Entries { places, unset }))
}

/// Gives an effect the places of the entries of its key, and the keys of the entries with none.
fn insert_entries(effect: &mut Obj, Entries { places, unset }: Entries) {
    effect.insert("test_places".into(), Json::Array(places));
    if !unset.is_empty() {
        effect.insert("test_unset".into(), Json::Array(unset));
    }
}

/// Whether the check knows each place of an effect. It does not when a key gives the place, the
/// key has no value in the compose file or in the test, and the type has no default; for a key
/// with `*`, when this is so for one entry. It does not either when the key gives only values that
/// open no place of the type. No run proves such an effect.
pub fn resolved(effect: &Obj) -> bool {
    unset_key(effect).is_none() && no_place_key(effect).is_none()
}

/// The key of a type when no value of it opens a place of the type, such as the URL of a file for
/// an address ([`address_in`]) or the URL of a server for a file ([`path_in`]): `test_places` is an
/// empty list.
pub fn no_place_key(effect: &Obj) -> Option<(&'static str, String)> {
    let (what, key) = given_by(effect)?;
    let places = effect.get("test_places").and_then(Json::as_array)?;
    (places.is_empty() && !effect.contains_key("test_unset")).then(|| (what, py_str(key)))
}

/// The key with no value that keeps an effect from being [`resolved`]: `("env", "API_URL")`. For a
/// key with `*`, the key of the first entry with no place, and how many more there are.
pub fn unset_key(effect: &Obj) -> Option<(&'static str, String)> {
    let (what, key) = given_by(effect)?;
    if let Some(unset) = effect.get("test_unset").and_then(Json::as_array) {
        let more = match unset.len() {
            0 | 1 => String::new(),
            count => format!(" (and {} more)", count - 1),
        };
        return Some((what, format!("{}{more}", py_str(unset.first()?))));
    }
    let known = effect.contains_key("test_places")
        || ["host", "folder", "file"]
            .iter()
            .any(|place| effect.get(*place).is_some_and(|value| !value.is_null()));
    (!known).then(|| (what, py_str(key)))
}

/// The host and the port of an effect that names a key. Both are null when the key has no one
/// address: a reader still sees an address (the tiers count a table with one as a connection).
fn insert_address(effect: &mut Obj, address: Option<(String, u16)>) {
    let (host, port) = address.map_or((Json::Null, Json::Null), |(host, port)| {
        (Json::from(host), Json::from(port))
    });
    effect.insert("host".into(), host);
    effect.insert("port".into(), port);
}

/// Why a type whose key gives no address is not readable.
fn no_address(what: &str, key: &str) -> String {
    let no_address = if what == "env" {
        format!("the env {key} has no address")
    } else {
        format!("the configuration has no address at `{key}`,")
    };
    format!("{no_address} in the compose file or in the test")
}

/// Why a type whose key is in a list is not readable.
fn in_list(key: &str) -> String {
    format!(
        "the configuration has a list above `{key}`, in the compose file or in the test, and no \
         key reads a list"
    )
}

/// The texts of the key of a type in the compose file and in the test, or why the type is not
/// readable. `not_text`: why, for a value that is not a text.
fn texts_of(
    [real, test]: [(&Given, &Keys); 2],
    what: &str,
    key: &str,
    not_text: impl Fn() -> String,
) -> Result<(Option<String>, Option<String>), String> {
    let text = |(given, keys)| text_of(given, keys, what, key);
    text(real)
        .and_then(|real| Ok((real, text(test)?)))
        .map_err(|shape| match shape {
            WrongShape::NotText => not_text(),
            WrongShape::InList(_) => in_list(key),
        })
}

/// Why a type whose key gives no path is not readable.
fn no_path(what: &str, key: &str, default: &Json) -> String {
    let place_of = if what == "env" {
        format!("the env {key}")
    } else {
        format!("the configuration at `{key}`")
    };
    let no_default = if default.is_null() {
        ", and the type has no default"
    } else {
        ""
    };
    format!("{place_of} has no path in the compose file or in the test{no_default}")
}

/// Gives its host and its port to each type that names a key in their place.
/// The list has the address of `real` (the compose file), or the default of the
/// type; the check uses the address of `test`. See [`address_in`] for a host alone and for the URL
/// of a file, which has no address in the list or in the check. With no value in either and no
/// default, the effect keeps its key and has no place (see [`resolved`]); a
/// value that is no address, or that has the wrong shape, makes the type not readable. A key with
/// `*` has no one address: the list has the default of the type, and the check uses the address of
/// each entry (`test_places`).
pub fn resolve_addresses(types: &mut [Found], real: &Given, test: &Given) {
    let (real_keys, test_keys) = (Keys::new(&real.config), Keys::new(&test.config));
    for found in types {
        let Some(effect) = found.effect.as_mut() else {
            continue;
        };
        let Some((what, key)) = given_by(effect).map(|(what, key)| (what, key.clone())) else {
            continue;
        };
        if effect.contains_key("folder") || effect.contains_key("file") {
            continue;
        }
        let default = effect.get("default").cloned().unwrap_or(Json::Null);
        let address = |value: &Json| {
            let text = value.as_str().ok_or(AddressProblem::NotAnAddress)?;
            address_in(text, default.as_str())
        };
        let place =
            |host: String, port: u16| Json::Object(fx_obj! { "host" => host, "port" => port });
        let entries = entry_places(effect, real, test, |key, value| {
            let address = address(value).map_err(|_| no_address("config", key))?;
            Ok(address.map(|(host, port)| place(host, port)))
        });
        match entries {
            Ok(None) => {}
            Ok(Some(entries)) => {
                insert_address(effect, address(&default).ok().flatten());
                insert_entries(effect, entries);
                continue;
            }
            Err(why) => {
                found.effect = None;
                found.why = why;
                continue;
            }
        }
        let key = py_str(&key);
        let givens = [(real, &real_keys), (test, &test_keys)];
        let (in_real, in_test) = match texts_of(givens, what, &key, || no_address(what, &key)) {
            Ok(texts) => texts,
            Err(why) => {
                found.effect = None;
                found.why = why;
                continue;
            }
        };
        let value = in_real.map_or_else(|| default.clone(), Json::from);
        let in_test = in_test.map_or(Json::Null, Json::from);
        let (at_real, at_test) = (address(&value), address(&in_test));
        // The worker under test reads the value of the test, else the one of the compose file.
        let (used, at_used) = match in_test.is_null() {
            true => (&value, &at_real),
            false => (&in_test, &at_test),
        };
        if !used.is_null() && at_used.is_err() {
            found.effect = None;
            found.why = no_address(what, &key);
            continue;
        }
        // The URL of a file in one of the two: the check has only the place that the test gives.
        let is_file = at_real == Ok(None) || at_test == Ok(None);
        let at_test = at_test.ok().flatten();
        let listed = at_real.unwrap_or_else(|_| at_test.clone());
        insert_address(effect, listed.clone());
        if is_file {
            let places = at_test.map(|(host, port)| place(host, port));
            effect.insert(
                "test_places".into(),
                Json::Array(places.into_iter().collect()),
            );
        } else if at_test != listed
            && let Some((test_host, test_port)) = at_test
        {
            effect.insert("test_host".into(), Json::from(test_host));
            effect.insert("test_port".into(), Json::from(test_port));
        }
    }
}

/// Gives its path to each type of a folder or a file that names a key: the path of
/// `real`, or the default of the type. The check uses the path of `test`. See [`path_in`] for a
/// URL; one with no file gives no path, as the URL of a file gives no address. A key with `*` is
/// as in [`resolve_addresses`].
pub fn resolve_paths(types: &mut [Found], real: &Given, test: &Given) {
    let (real_keys, test_keys) = (Keys::new(&real.config), Keys::new(&test.config));
    for found in types {
        let Some(effect) = found.effect.as_mut() else {
            continue;
        };
        let Some(place) = ["folder", "file"]
            .into_iter()
            .find(|place| effect.contains_key(*place))
        else {
            continue;
        };
        let Some((what, key)) = given_by(effect).map(|(what, key)| (what, key.clone())) else {
            continue;
        };
        let default = effect.get("default").cloned().unwrap_or(Json::Null);
        let path = |value: &Json| {
            let text = value.as_str().ok_or(PathProblem::NotAPath)?;
            Ok::<_, PathProblem>(path_in(text)?.map(Json::from))
        };
        let entries = entry_places(effect, real, test, |key, value| {
            path(value).map_err(|_| no_path("config", key, &default))
        });
        match entries {
            Ok(None) => {}
            Ok(Some(entries)) => {
                let path = path(&default).ok().flatten().unwrap_or(Json::Null);
                effect.insert(place.to_string(), path);
                insert_entries(effect, entries);
                continue;
            }
            Err(why) => {
                found.effect = None;
                found.why = why;
                continue;
            }
        }
        let key = py_str(&key);
        let givens = [(real, &real_keys), (test, &test_keys)];
        let not_text = || no_path(what, &key, &default);
        let (in_real, in_test) = match texts_of(givens, what, &key, not_text) {
            Ok(texts) => texts,
            Err(why) => {
                found.effect = None;
                found.why = why;
                continue;
            }
        };
        let value = in_real.map_or_else(|| default.clone(), Json::from);
        let in_test = in_test.map_or(Json::Null, Json::from);
        // The worker under test reads the value of the test, else the one of the compose file.
        let used = if in_test.is_null() { &value } else { &in_test };
        if used.is_null() {
            continue; // its folder or file stays null: no place
        }
        let (at_real, at_test) = (path(&value), path(&in_test));
        if path(used).is_err() {
            found.effect = None;
            found.why = no_path(what, &key, &default);
            continue;
        }
        // A URL with no file in one of the two: the check has only the place that the test gives.
        let is_no_file = at_real == Ok(None) || at_test == Ok(None);
        let at_test = at_test.ok().flatten();
        let listed = at_real.unwrap_or_else(|_| at_test.clone());
        effect.insert(place.to_string(), listed.clone().unwrap_or(Json::Null));
        if is_no_file {
            let places = at_test.into_iter().collect();
            effect.insert("test_places".into(), Json::Array(places));
        } else if at_test != listed
            && let Some(at_test) = at_test
        {
            effect.insert(format!("test_{place}"), at_test);
        }
    }
}

/// An effect as the list has it: without the place of the test.
pub fn public(effect: &Obj) -> Obj {
    effect
        .iter()
        .filter(|(key, _)| !key.starts_with("test_"))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn json(text: &str) -> Json {
        serde_json::from_str(text).expect("JSON")
    }

    fn found(effect: &str) -> Found {
        Found {
            file: "w.ts".into(),
            line: 1,
            lines: (1, 1),
            text: "Post<Carrier>".into(),
            effect: json(effect).as_obj().cloned(),
            why: String::new(),
            functions: vec!["w::f".into()],
        }
    }

    fn given(env: &str, config: &str) -> Given {
        Given {
            env: json(env),
            config: json(config),
        }
    }

    #[test]
    fn an_address_is_a_url_or_a_host_and_a_port() {
        let cases = [
            (
                r#""https://api.carrier.example""#,
                Some(("api.carrier.example", 443)),
            ),
            (
                r#""http://Api.Example:8080/v1?x=1""#,
                Some(("api.example", 8080)),
            ),
            (r#""redis://localhost:6379""#, Some(("localhost", 6379))),
            (r#""redis://localhost""#, Some(("localhost", 6379))),
            (r#""amqp://localhost""#, None),
            (r#""cache.internal:6379""#, Some(("cache.internal", 6379))),
            (r#""cache.internal""#, None),
            (r#""host:abc""#, None),
            (r#""host:70000""#, None),
            (r#""https://host:0""#, None),
            (r#""postgres://%2Frun%2Fpostgresql:5432/db""#, None),
            (r#""https://user@host:8443""#, Some(("host", 8443))),
            (r#""http://[::1]:8080""#, Some(("::1", 8080))),
            (r#""http://[::1:8080""#, None),
            (r#""https://""#, None),
            ("8080", None),
        ];
        for (value, want) in cases {
            assert_eq!(
                json(value)
                    .as_str()
                    .and_then(|text| address_parts(text).ok()),
                want.map(|(host, port)| (host.to_string(), port)),
                "{value}"
            );
        }
    }

    #[test]
    fn a_value_with_no_address_says_why() {
        for (text, want) in [
            ("amqp://mq", AddressProblem::NoPort),
            ("cache.internal", AddressProblem::NoPort),
            ("https://", AddressProblem::NotAnAddress),
            ("host:abc", AddressProblem::NotAnAddress),
            ("http://[::1:8080", AddressProblem::NotAnAddress),
            ("", AddressProblem::NotAnAddress),
        ] {
            assert_eq!(address_parts(text), Err(want), "{text}");
        }
        assert_eq!(
            address_parts("redis://cache:6379"),
            Ok(("cache".into(), 6379))
        );
    }

    #[test]
    fn leaves_and_values_of_a_configuration() {
        let config = json(
            r#"{"supplier": {"url": "https://s.example", "retry": {"max": 3}}, "flag": true}"#,
        );
        assert_eq!(
            leaves(&config),
            vec![
                ("supplier.url".into(), json(r#""https://s.example""#)),
                ("supplier.retry.max".into(), json("3")),
                ("flag".into(), json("true")),
            ]
        );
        let given = Given {
            env: Json::Null,
            config,
        };
        let keys = Keys::new(&given.config);
        let text = |what: &str, key: &'static str| text_of(&given, &keys, what, key);
        let url = Some("https://s.example".to_string());
        assert_eq!(text("config", "supplier.url"), Ok(url));
        // A value that is there and is no text is not a key with no value.
        for key in ["supplier", "supplier.retry", "supplier.retry.max", "flag"] {
            assert_eq!(text("config", key), Err(WrongShape::NotText), "{key}");
        }
        for key in [
            "none",
            "supplier.none",
            "none.url",
            "flag.url",
            "supplier.retry.max.a",
        ] {
            assert_eq!(text("config", key), Ok(None), "{key}");
        }
        assert_eq!(text("env", "FLAG"), Ok(None));
    }

    #[test]
    fn a_key_with_each_stands_for_one_key_for_each_entry() {
        let config = json(
            r#"{"buckets": {"b": {"url": "x"}, "a.dot": {}, "gone": null, "text": "t", "*": {}},
                "list": [1], "none": null, "empty": {},
                "deep": {"x": {"in": {"p": {}, "q": 1}}, "y": {"in": [1]}, "z": 1}}"#,
        );
        let keys = |key: &str| {
            entry_keys(&config, key)
                .expect("few entries")
                .into_iter()
                .map(|entry| match entry {
                    EntryKey::Key(key) => key,
                    EntryKey::NotMap(key) => format!("no map: {key}"),
                })
                .collect::<Vec<_>>()
        };
        for (key, want) in [
            // An entry has its own name, also `*` or one with a dot; a null is no entry.
            (
                "buckets.*.url",
                vec![
                    "buckets.*.url",
                    "buckets.a.dot.url",
                    "buckets.b.url",
                    "no map: buckets.text",
                ],
            ),
            ("empty.*.url", vec![]),
            ("none.*.url", vec![]),
            ("absent.*.url", vec![]),
            ("list.*.url", vec!["no map: list"]),
            (
                "deep.*.in.*",
                vec![
                    "deep.x.in.p",
                    "deep.x.in.q",
                    "no map: deep.y.in",
                    "no map: deep.z",
                ],
            ),
            // Also a value that is not a map on the way to the `*`.
            ("list.0.in.*.url", vec!["no map: list"]),
            ("buckets.text.in.*", vec!["no map: buckets.text"]),
            ("none.in.*", vec![]),
            (
                "deep.*.*.p",
                vec!["deep.x.in.p", "no map: deep.y.in", "no map: deep.z"],
            ),
            // `*` is a whole part only.
            ("buckets.b*.url", vec!["buckets.b*.url"]),
            ("buckets.b.url", vec!["buckets.b.url"]),
        ] {
            assert_eq!(keys(key), want, "{key}");
        }
        assert_eq!(keys("*"), ["buckets", "deep", "empty", "list"]);
        assert_eq!(keys("*.b").len(), 4);

        let many = |count: usize| {
            let entries: Obj = (0..count).map(|n| (n.to_string(), json("{}"))).collect();
            Json::Object(fx_obj! { "m" => entries })
        };
        assert_eq!(
            entry_keys(&many(MAX_ENTRIES), "m.*.url").map(|keys| keys.len()),
            Ok(MAX_ENTRIES)
        );
        assert_eq!(
            entry_keys(&many(MAX_ENTRIES + 1), "m.*.url"),
            Err(TooManyEntries)
        );
        assert_eq!(
            entry_keys(&many(MAX_ENTRIES + 1), "m.*"),
            Err(TooManyEntries)
        );
    }

    fn sees(found: &Found, host: &str, port: u16) -> bool {
        let seen = super::super::judge::Thing::External {
            protocol: "tcp".into(),
            host: host.into(),
            port,
        };
        super::super::judge::covers(found.effect.as_ref(), &seen)
    }

    /// The list keeps the key and the default of the type; the check has the place of each
    /// entry that the worker gets, and no other one.
    #[test]
    fn a_key_with_each_has_the_address_of_each_entry_in_the_check() {
        let post =
            r#"{"kind": "post", "config": "buckets.*.url", "default": "https://s3.example"}"#;
        let real = given(
            "{}",
            r#"{"buckets": {"a": {"url": "http://a.example:9000"}}}"#,
        );
        let test = given(
            "{}",
            r#"{"buckets": {"b": {}, "c": {"url": "http://c.test"}}}"#,
        );
        let mut types = vec![found(post)];
        resolve_addresses(&mut types, &real, &test);
        assert_eq!(
            Json::from(public(types[0].effect.as_ref().expect("readable"))),
            json(
                r#"{"kind": "post", "config": "buckets.*.url", "default": "https://s3.example",
                    "host": "s3.example", "port": 443}"#
            )
        );
        assert!(sees(&types[0], "a.example", 9000));
        assert!(sees(&types[0], "s3.example", 443), "`b` has no value");
        assert!(sees(&types[0], "c.test", 80));
        assert!(!sees(&types[0], "c.test", 443));

        // With no default, the list has no one address, and still says that there is one.
        let mut types = vec![found(
            r#"{"kind": "read", "table": "t", "config": "buckets.*.url"}"#,
        )];
        let test = given("{}", r#"{"buckets": {"a": {"url": "http://c.test"}}}"#);
        resolve_addresses(&mut types, &Given::default(), &test);
        assert_eq!(
            Json::from(public(types[0].effect.as_ref().expect("readable"))),
            json(
                r#"{"kind": "read", "table": "t", "config": "buckets.*.url",
                    "host": null, "port": null}"#
            )
        );
        assert!(sees(&types[0], "c.test", 80));

        // Each entry has a value: the default is no place of this run.
        let test = given("{}", r#"{"buckets": {"c": {"url": "http://c.test"}}}"#);
        let mut types = vec![found(post)];
        resolve_addresses(&mut types, &Given::default(), &test);
        assert!(sees(&types[0], "c.test", 80));
        assert!(!sees(&types[0], "s3.example", 443));

        // No entry: the default, as a key with no value has it.
        let mut types = vec![found(post)];
        resolve_addresses(&mut types, &Given::default(), &Given::default());
        assert!(sees(&types[0], "s3.example", 443));

        for (config, why) in [
            (
                r#"{"buckets": {"a": {"url": "nowhere"}}}"#,
                "the configuration has no address at `buckets.a.url`, in the compose file or in the test",
            ),
            (
                r#"{"buckets": ["a"]}"#,
                "the configuration has no map at `buckets`, in the compose file or in the test",
            ),
        ] {
            let mut types = vec![found(post)];
            resolve_addresses(&mut types, &given("{}", config), &Given::default());
            assert!(types[0].effect.is_none());
            assert_eq!(types[0].why, why);
        }
    }

    #[test]
    fn a_key_with_each_has_the_path_of_each_entry_in_the_check() {
        let writes = |found: &Found, path: &str| {
            let seen = super::super::judge::Thing::File {
                access: "write".into(),
                path: path.into(),
            };
            super::super::judge::covers(found.effect.as_ref(), &seen)
        };
        let test = given(
            "{}",
            r#"{"dbs": {"a": {"path": "/tmp/a"}, "b": {"path": "/tmp/b"}}}"#,
        );
        for (place, inside) in [("file", false), ("folder", true)] {
            let mut types = vec![found(&format!(
                r#"{{"kind": "write", "{place}": null, "config": "dbs.*.path"}}"#
            ))];
            resolve_paths(&mut types, &Given::default(), &test);
            for path in ["/tmp/a", "/tmp/b"] {
                assert!(writes(&types[0], path), "{place} {path}");
            }
            assert_eq!(writes(&types[0], "/tmp/a/x"), inside);
            assert!(!writes(&types[0], "/tmp/c"));
            // No one path: the key says where it is.
            assert_eq!(
                Json::from(public(types[0].effect.as_ref().expect("readable"))),
                json(&format!(
                    r#"{{"kind": "write", "{place}": null, "config": "dbs.*.path"}}"#
                ))
            );
        }
    }

    /// What the key of a type of a file gives, for a value of the compose file: its path, that it
    /// has none, or that the type is not readable.
    fn path_of(value: &str) -> Result<Option<String>, ()> {
        let config = Json::Object(fx_obj! { "url" => value });
        let real = Given {
            config,
            ..Given::default()
        };
        let mut types = [found(r#"{"kind": "write", "file": null, "config": "url"}"#)];
        resolve_paths(&mut types, &real, &Given::default());
        let effect = types[0].effect.as_ref().ok_or(())?;
        let path = effect["file"].as_str().map(str::to_string);
        assert_eq!(path.is_some(), resolved(effect), "{value}");
        Ok(path)
    }

    /// As sqlx reads `sqlite:`, and SQLite reads `file:`.
    #[test]
    fn the_url_of_a_file_gives_its_path() {
        for (value, path) in [
            ("sqlite:./data/events.db", "./data/events.db"),
            ("sqlite:/data/x.db", "/data/x.db"),
            ("sqlite://rel.db", "rel.db"),
            ("sqlite:///data/x.db", "/data/x.db"),
            ("SQLite:/data/x.db", "/data/x.db"),
            ("sqlite:x.db?mode=ro&cache=shared", "x.db"),
            (
                "sqlite:/data/a%20b%3Fc%C3%A9.db?mode=rwc",
                "/data/a b?c\u{e9}.db",
            ),
            ("sqlite:a%2.db%", "a%2.db%"),
            ("sqlite:a+b#c.db", "a+b#c.db"),
            ("sqlite:%2e%2e/x.db", "../x.db"),
            ("sqlite:~/x.db", "~/x.db"),
            ("sqlite:file:/data/x.db?mode=ro", "/data/x.db"),
            ("sqlite:7000", "7000"),
            ("file:x.db", "x.db"),
            ("file:/data/x%20y", "/data/x y"),
            ("file:///data/x?mode=ro#part", "/data/x"),
            ("file://localhost/data/x", "/data/x"),
            // A plain path, and a text with a scheme that is not known: as they are.
            ("./data/x.db", "./data/x.db"),
            ("/data/a%20b?c", "/data/a%20b?c"),
            ("data:/x.db", "data:/x.db"),
            ("amqp://mq.example/x", "amqp://mq.example/x"),
            ("postgres:x", "postgres:x"),
            ("C:/data/x.db", "C:/data/x.db"),
            (":memory:", ":memory:"),
        ] {
            assert_eq!(path_of(value), Ok(Some(path.to_string())), "{value}");
        }
        // A database in memory, and the URL of a server: no file, and no error.
        for value in [
            "sqlite::memory:",
            "sqlite://:memory:",
            "sqlite::memory:?cache=shared",
            "sqlite:x.db?cache=shared&mode=memory",
            "sqlite://?mode=memory",
            "sqlite:file::memory:?cache=shared",
            "file::memory:",
            "file:x?mode=memory",
            "postgres://u:p@pg.example/x",
            "postgresql:///x",
            "MySQL://my.example",
            "https://files.example/x.db",
        ] {
            assert_eq!(path_of(value), Ok(None), "{value}");
        }
        // No path, or one that is no text.
        for value in [
            "sqlite:",
            "sqlite://",
            "sqlite:?mode=ro",
            "file://",
            "file://files.example/x",
            "sqlite:%FF.db",
            "sqlite:a%00.db",
        ] {
            assert_eq!(path_of(value), Err(()), "{value}");
        }
    }

    #[test]
    fn a_key_with_each_has_the_path_of_each_file_url() {
        let config = r#"{"dbs": {"a": {"url": "sqlite:/data/a.db?mode=ro"}, "b": {"url": "/data/b.db"},
            "m": {"url": "sqlite::memory:"}, "pg": {"url": "postgres://pg.example/x"}, "d": {}}}"#;
        let mut types = [found(
            r#"{"kind": "write", "file": null, "config": "dbs.*.url", "default": "sqlite:./data/d.db"}"#,
        )];
        resolve_paths(&mut types, &given("{}", config), &Given::default());
        assert_eq!(
            Json::from(types[0].effect.clone()),
            json(
                r#"{"kind": "write", "file": "./data/d.db", "config": "dbs.*.url",
                    "default": "sqlite:./data/d.db",
                    "test_places": ["/data/a.db", "/data/b.db", "./data/d.db"]}"#
            )
        );
        // One entry whose value is no path: the type is not readable, and the text has no value.
        let config = r#"{"dbs": {"a": {"url": "file://CANARY/x"}}}"#;
        resolve_paths(&mut types, &given("{}", config), &Given::default());
        assert!(types[0].effect.is_none());
        assert!(
            types[0].why.contains("`dbs.a.url` has no path"),
            "{}",
            types[0].why
        );
        assert!(!types[0].why.contains("CANARY"), "{}", types[0].why);
    }

    /// The list has the path of the compose file, and the check the one of the test.
    #[test]
    fn a_file_url_in_the_compose_file_or_in_the_test() {
        let on = |real: &str, test: &str| {
            let mut types = [found(r#"{"kind": "write", "folder": null, "env": "DB"}"#)];
            resolve_paths(&mut types, &given(real, "{}"), &given(test, "{}"));
            Json::from(types[0].effect.clone())
        };
        let (server, file) = (r#"{"DB": "mysql://h/x"}"#, r#"{"DB": "sqlite:/data"}"#);
        for (real, test, want) in [
            (file, r#"{"DB": "file:/data"}"#, r#""folder": "/data""#),
            (
                file,
                r#"{"DB": "/tmp/t"}"#,
                r#""folder": "/data", "test_folder": "/tmp/t""#,
            ),
            ("{}", file, r#""folder": "/data""#),
            (file, server, r#""folder": "/data", "test_places": []"#),
            (server, file, r#""folder": null, "test_places": ["/data"]"#),
            (server, "{}", r#""folder": null, "test_places": []"#),
        ] {
            let want = json(&format!(r#"{{"kind": "write", "env": "DB", {want}}}"#));
            assert_eq!(on(real, test), want, "{real} {test}");
        }
    }

    #[test]
    fn the_list_has_the_compose_address_and_the_check_the_test_one() {
        let mut types = vec![found(r#"{"kind": "post", "env": "CARRIER_URL"}"#)];
        resolve_addresses(
            &mut types,
            &given(r#"{"CARRIER_URL": "https://api.carrier.example"}"#, "{}"),
            &given(r#"{"CARRIER_URL": "http://carrier.mock:8080"}"#, "{}"),
        );
        assert_eq!(
            Json::from(types[0].effect.clone()),
            json(
                r#"{"kind": "post", "env": "CARRIER_URL", "host": "api.carrier.example", "port": 443,
                    "test_host": "carrier.mock", "test_port": 8080}"#
            )
        );
    }

    #[test]
    fn the_default_of_a_key_when_compose_has_no_value() {
        let mut types = vec![found(
            r#"{"kind": "connect", "config": "adapter.redis_url", "default": "redis://localhost:6379"}"#,
        )];
        resolve_addresses(&mut types, &Given::default(), &Given::default());
        let effect = types[0].effect.clone().expect("readable");
        assert_eq!(effect.get("host"), Some(&json(r#""localhost""#)));
        assert!(!effect.contains_key("test_host"));
    }

    /// A key with no value and no default: the effect stays, with its key and no place, and it
    /// explains nothing that the test sees.
    #[test]
    fn a_key_with_no_value_keeps_the_effect_with_no_place() {
        let mut types = vec![
            found(r#"{"kind": "post", "env": "NONE_URL"}"#),
            found(r#"{"kind": "read", "table": "t", "config": "a.url"}"#),
            found(r#"{"kind": "write", "file": null, "env": "LOG_FILE"}"#),
            found(r#"{"kind": "write", "folder": null, "config": "a.dir"}"#),
            found(r#"{"kind": "post", "config": "dbs.*.url"}"#),
            found(r#"{"kind": "write", "file": null, "config": "dbs.*.ca"}"#),
        ];
        let real = given("{}", r#"{"dbs": {"a": {}, "b": {"url": null}}}"#);
        resolve_addresses(&mut types, &real, &Given::default());
        resolve_paths(&mut types, &real, &Given::default());
        for (found, want) in types.iter().zip([
            r#"{"kind": "post", "env": "NONE_URL", "host": null, "port": null}"#,
            r#"{"kind": "read", "table": "t", "config": "a.url", "host": null, "port": null}"#,
            r#"{"kind": "write", "file": null, "env": "LOG_FILE"}"#,
            r#"{"kind": "write", "folder": null, "config": "a.dir"}"#,
            r#"{"kind": "post", "config": "dbs.*.url", "host": null, "port": null}"#,
            r#"{"kind": "write", "file": null, "config": "dbs.*.ca"}"#,
        ]) {
            let effect = found.effect.as_ref().expect("readable");
            assert_eq!(Json::from(public(effect)), json(want));
            assert!(!resolved(effect), "{want}");
            for path in ["", "/", "/tmp/a", "None", "null"] {
                let seen = super::super::judge::Thing::File {
                    access: "write".into(),
                    path: path.into(),
                };
                assert!(!super::super::judge::covers(Some(effect), &seen), "{want}");
            }
            for host in ["", "None", "null", "localhost"] {
                assert!(!sees(found, host, 0) && !sees(found, host, 443), "{want}");
            }
        }
        // The warning names the first entry, and says how many more there are.
        assert_eq!(
            types[4].effect.as_ref().and_then(unset_key),
            Some(("config", "dbs.a.url (and 1 more)".to_string()))
        );
        // One entry with a value, and one with none: the check sees the first, and does not know
        // each place.
        let mut types = vec![found(r#"{"kind": "post", "config": "dbs.*.url"}"#)];
        let real = given(
            "{}",
            r#"{"dbs": {"a": {}, "b": {"url": "http://b.example"}}}"#,
        );
        resolve_addresses(&mut types, &real, &Given::default());
        assert!(!resolved(types[0].effect.as_ref().expect("readable")));
        assert!(sees(&types[0], "b.example", 80));
        // A place with no key, and a key with a default.
        for effect in [
            r#"{"kind": "read", "memory": "m"}"#,
            r#"{"kind": "post", "env": "A", "default": "http://a", "host": "a", "port": 80}"#,
        ] {
            assert!(resolved(json(effect).as_obj().expect("object")));
        }
    }

    #[test]
    fn a_value_with_no_address_makes_the_type_unreadable() {
        let mut types = vec![
            found(r#"{"kind": "post", "env": "NONE_URL"}"#),
            found(r#"{"kind": "post", "config": "a.url"}"#),
        ];
        resolve_addresses(
            &mut types,
            &given(r#"{"NONE_URL": "nowhere"}"#, "{}"),
            &given("{}", r#"{"a": {"url": 1}}"#),
        );
        assert!(types.iter().all(|t| t.effect.is_none()));
        assert_eq!(
            types[0].why,
            "the env NONE_URL has no address in the compose file or in the test"
        );
        assert_eq!(
            types[1].why,
            "the configuration has no address at `a.url`, in the compose file or in the test"
        );
    }

    /// A value that is there with the wrong shape is not a key with no value: the type is not
    /// readable, with a default too, and the text has the key and never the value.
    #[test]
    fn a_value_with_the_wrong_shape_makes_the_type_unreadable() {
        let above = "the configuration has a list above";
        for (key, config, address, path) in [
            (
                "a.url",
                r#"{"a": {"url": {}}}"#,
                "the configuration has no address at `a.url`",
                "the configuration at `a.url` has no path",
            ),
            (
                "a.url",
                r#"{"a": {"url": {"CANARY": 1}}}"#,
                "the configuration has no address at `a.url`",
                "the configuration at `a.url` has no path",
            ),
            (
                "a.url",
                r#"{"a": {"url": 1}}"#,
                "the configuration has no address at `a.url`",
                "the configuration at `a.url` has no path",
            ),
            (
                "a.url",
                r#"{"a": {"url": ["CANARY"]}}"#,
                "the configuration has no address at `a.url`",
                "the configuration at `a.url` has no path",
            ),
            ("a.b.url", r#"{"a": [{"b": "CANARY"}]}"#, above, above),
            ("0.url", r#"[{"url": "redis://CANARY:1"}]"#, above, above),
            (
                "m.*.url",
                r#"{"m": {"a": {"url": {}}}}"#,
                "the configuration has no address at `m.a.url`",
                "the configuration at `m.a.url` has no path",
            ),
            (
                "m.*.url",
                r#"{"m": {"a": {"url": "http://a.example"}, "b": "redis://:CANARY@h:1"}}"#,
                "the configuration has no map at `m.b`",
                "the configuration has no map at `m.b`",
            ),
            (
                "m.*.url",
                r#"{"m": {"a": ["CANARY"]}}"#,
                "the configuration has no map at `m.a`",
                "the configuration has no map at `m.a`",
            ),
            (
                "*.url",
                r#"[{"url": "redis://CANARY:1"}]"#,
                "the configuration has no map at its root",
                "the configuration has no map at its root",
            ),
        ] {
            for default in ["", r#", "default": "redis://cache.example:6379""#] {
                for in_test in [false, true] {
                    let mut types = vec![
                        found(&format!(
                            r#"{{"kind": "post", "config": "{key}"{default}}}"#
                        )),
                        found(&format!(
                            r#"{{"kind": "write", "file": null, "config": "{key}"{default}}}"#
                        )),
                    ];
                    let (real, test) = if in_test {
                        (Given::default(), given("{}", config))
                    } else {
                        (given("{}", config), Given::default())
                    };
                    resolve_addresses(&mut types, &real, &test);
                    resolve_paths(&mut types, &real, &test);
                    for (found, want) in types.iter().zip([address, path]) {
                        let case = format!("{key} {config} {default} {in_test}: {:?}", found.why);
                        assert!(found.effect.is_none(), "{case}");
                        assert!(found.why.starts_with(want), "{case}");
                        assert!(!found.why.contains("CANARY"), "{case}");
                    }
                }
            }
        }
    }

    /// What a value gives to a type with an address, by its default: for an env, for a key, and
    /// for an entry of a key with `*` beside one that has an address.
    #[test]
    fn a_host_alone_has_the_port_of_the_default_and_a_file_url_has_no_address() {
        enum Gives {
            At(&'static str, u16),
            NoAddress,
            Error,
        }
        use Gives::*;
        let ssh = "localhost:22";
        let pg = "postgres://localhost:5432";
        for (value, default, want) in [
            // A host and nothing else.
            ("ssh.example", ssh, At("ssh.example", 22)),
            ("SSH_1.Example", ssh, At("ssh_1.example", 22)),
            ("localhost", pg, At("localhost", 5432)),
            ("10.0.0.5", ssh, At("10.0.0.5", 22)),
            ("[2001:db8::1]", ssh, At("2001:db8::1", 22)),
            ("2001:db8::1", ssh, At("2001:db8::1", 22)),
            ("ssh.example:2222", ssh, At("ssh.example", 2222)),
            // No default, or one that writes no port.
            ("ssh.example", "", Error),
            ("ssh.example", "localhost", Error),
            ("ssh.example", "https://s3.example", Error),
            ("ssh.example", "sqlite:/x.db", Error),
            ("ssh.example", "sqlite://data:7000/x.db", Error),
            // More than a host, or a typing error.
            ("ssh.example:", ssh, Error),
            ("ssh.example:0", ssh, Error),
            ("ssh.example:abc", ssh, Error),
            ("ssh.example/x", ssh, Error),
            ("me@ssh.example", ssh, Error),
            ("ssh example", ssh, Error),
            ("*.example", ssh, Error),
            ("22", ssh, Error),
            ("10.0.5", ssh, Error),
            ("", ssh, Error),
            // A URL with no port has the one of its scheme, whatever the default of the type is.
            ("postgres://u:p@pg.example/x", pg, At("pg.example", 5432)),
            ("postgresql://pg.example", "", At("pg.example", 5432)),
            ("mysql://u@my.example/x", pg, At("my.example", 3306)),
            ("redis://cache.example", "", At("cache.example", 6379)),
            ("REDISS://cache.example/0", ssh, At("cache.example", 6379)),
            ("amqp://mq.example", "amqp://localhost:5672", Error),
            // The URL of a file.
            ("sqlite:/tmp/x.db", pg, NoAddress),
            ("sqlite:x.db", pg, NoAddress),
            ("SQLite::memory:", pg, NoAddress),
            ("sqlite:///tmp/x.db", pg, NoAddress),
            ("sqlite://data/x.db", pg, NoAddress),
            ("sqlite://data:5/x.db", pg, NoAddress),
            ("file:/tmp/x", pg, NoAddress),
            ("file:///tmp/x", "", NoAddress),
            ("sqlite:/tmp/x.db", "", NoAddress),
            // No host in a scheme that needs one: a local socket is a connection too.
            ("postgres:///db", pg, Error),
            ("postgres:db", pg, Error),
            ("postgres://%2Frun%2Fpostgresql/db", pg, Error),
            ("postgres://pg.example:0/db", pg, Error),
            ("https://", pg, Error),
            ("sqlite://x:abc/y.db", pg, Error),
        ] {
            let case = format!("{value:?}, default {default:?}");
            let of = |key: &str| {
                let default = Json::from(default);
                let default = match default.as_str() {
                    Some("") => String::new(),
                    _ => format!(r#", "default": {}"#, super::super::json::dumps(&default)),
                };
                found(&format!(r#"{{"kind": "connect", {key}{default}}}"#))
            };
            let mut types = vec![
                of(r#""env": "DB_URL""#),
                of(r#""config": "db.url""#),
                of(r#""config": "dbs.*.url""#),
                of(r#""config": "one.*.url""#),
            ];
            let mut real = given(
                "{}",
                r#"{"dbs": {"b": {"url": "tcp://b.example:7"}}, "db": {}, "one": {}}"#,
            );
            let config = |text: &str| {
                let value = super::super::json::dumps(&Json::from(value));
                json(&text.replace('@', &value))
            };
            real.env = config(r#"{"DB_URL": @}"#);
            real.config = over(
                &real.config,
                &config(
                    r#"{"db": {"url": @}, "dbs": {"a": {"url": @}}, "one": {"a": {"url": @}}}"#,
                ),
            );
            resolve_addresses(&mut types, &real, &Given::default());
            let [env, key, two, one] = &types[..] else {
                panic!("four types");
            };
            for (found, key) in [
                (env, "DB_URL"),
                (key, "`db.url`"),
                (two, "`dbs.a.url`"),
                (one, "`one.a.url`"),
            ] {
                let case = format!("{case}, {key}");
                let Some(effect) = &found.effect else {
                    assert!(matches!(want, Error), "{case}: {}", found.why);
                    assert!(
                        found.why.contains("has no address"),
                        "{case}: {}",
                        found.why
                    );
                    assert!(found.why.contains(key), "{case}: {}", found.why);
                    continue;
                };
                let beside = key == "`dbs.a.url`";
                assert_eq!(sees(found, "b.example", 7), beside, "{case}");
                match want {
                    Error => panic!("{case}: no error"),
                    At(host, port) => {
                        assert!(sees(found, host, port), "{case}");
                        assert!(resolved(effect), "{case}");
                    }
                    NoAddress => {
                        for (host, port) in [("localhost", 5432), ("sqlite", 0), ("data", 5)] {
                            assert!(!sees(found, host, port), "{case} {host}:{port}");
                        }
                        // Alone, no run proves the type; beside an address, the run can.
                        assert_eq!(resolved(effect), beside, "{case}");
                        assert!(unset_key(effect).is_none(), "{case}");
                    }
                }
            }
            if let (NoAddress, Some(effect)) = (want, &key.effect) {
                let effect = public(effect);
                assert_eq!(
                    [&effect["host"], &effect["port"]],
                    [&Json::Null; 2],
                    "{case}"
                );
            }
        }
    }

    /// The compose file and the test can differ: the check has what the worker under test reads.
    #[test]
    fn a_file_url_in_the_test_is_no_proof_of_the_address_of_compose() {
        let address = r#"{"db": {"url": "postgres://pg.example:5432"}}"#;
        let file = r#"{"db": {"url": "sqlite:/tmp/x.db"}}"#;
        // The list has the address of the compose file or the default, never the one of the test.
        for (real, test, proof, listed) in [
            (address, file, false, Json::from("pg.example")),
            (file, address, true, Json::Null),
            (file, "{}", false, Json::Null),
            ("{}", file, false, Json::from("my.example")),
        ] {
            let mut types = vec![found(
                r#"{"kind": "connect", "config": "db.url", "default": "mysql://my.example:3306"}"#,
            )];
            resolve_addresses(&mut types, &given("{}", real), &given("{}", test));
            let effect = types[0].effect.as_ref().expect("readable");
            assert_eq!(resolved(effect), proof, "{real} {test}");
            assert_eq!(sees(&types[0], "pg.example", 5432), proof, "{real} {test}");
            assert!(!sees(&types[0], "my.example", 3306), "{real} {test}");
            assert_eq!(public(effect)["host"], listed, "{real} {test}");
        }
    }

    /// The worker under test reads the value of the test: when it is no address, the address of
    /// the compose file does not cover what the worker does.
    #[test]
    fn a_value_of_the_test_that_is_no_address_is_an_error() {
        let real = given("{}", r#"{"db": {"url": "postgres://pg.example:5432"}}"#);
        for value in ["postgres:///db", "pg.example:abc", ""] {
            let mut test = given("{}", r#"{"db": {"url": ""}}"#);
            let text = super::super::json::dumps(&Json::from(value));
            test.config = json(&format!(r#"{{"db": {{"url": {text}}}}}"#));
            for key in ["db.url", "*.url"] {
                let mut types = vec![found(&format!(
                    r#"{{"kind": "connect", "config": "{key}"}}"#
                ))];
                resolve_addresses(&mut types, &real, &test);
                assert!(types[0].effect.is_none(), "{key} {value:?}");
                assert!(types[0].why.contains("has no address"), "{}", types[0].why);
            }
        }
    }

    /// `tls: false` switches a part off: a key under it is not set, also in an entry of a map.
    #[test]
    fn a_key_under_a_part_that_is_off_is_not_set() {
        for (key, config) in [
            ("tls.ca", r#"{"tls": false}"#),
            ("dbs.*.tls.ca", r#"{"dbs": {"a": {"tls": false}}}"#),
        ] {
            let effect = |default: &str| {
                let mut types = vec![found(&format!(
                    r#"{{"kind": "read", "file": null, "config": "{key}"{default}}}"#
                ))];
                resolve_paths(&mut types, &given("{}", config), &Given::default());
                types.remove(0).effect.expect("readable")
            };
            assert!(!resolved(&effect("")), "{key}");
            assert!(resolved(&effect(r#", "default": "/etc/ca.pem""#)), "{key}");
        }
    }

    #[test]
    fn a_folder_has_the_path_of_compose_or_the_default() {
        let effect = r#"{"kind": "write", "folder": null, "config": "adapter.config.file_path", "default": "data/state"}"#;
        let test = given(
            "{}",
            r#"{"adapter": {"name": "kv", "config": {"file_path": "/tmp/state"}}}"#,
        );
        let mut types = vec![found(effect)];
        resolve_paths(&mut types, &Given::default(), &test);
        // The key stays in its place, the test path comes after the others.
        assert_eq!(
            dumps_of(&types[0]),
            r#"{"kind": "write", "folder": "data/state", "config": "adapter.config.file_path", "default": "data/state", "test_folder": "/tmp/state"}"#
        );
        let mut types = vec![found(effect)];
        resolve_paths(
            &mut types,
            &given(
                "{}",
                r#"{"adapter": {"config": {"file_path": "/srv/state"}}}"#,
            ),
            &Given::default(),
        );
        assert_eq!(
            types[0].effect.as_ref().and_then(|e| e.get("folder")),
            Some(&json(r#""/srv/state""#))
        );
        // No value and no default: only the test gives a path.
        let mut types = vec![found(
            r#"{"kind": "write", "file": null, "env": "LOG_FILE"}"#,
        )];
        resolve_paths(
            &mut types,
            &Given::default(),
            &given(r#"{"LOG_FILE": "/tmp/a.log"}"#, "{}"),
        );
        assert_eq!(
            dumps_of(&types[0]),
            r#"{"kind": "write", "file": "/tmp/a.log", "env": "LOG_FILE"}"#
        );
        let mut types = vec![found(
            r#"{"kind": "write", "file": null, "env": "LOG_FILE"}"#,
        )];
        resolve_paths(
            &mut types,
            &Given::default(),
            &given(r#"{"LOG_FILE": 1}"#, "{}"),
        );
        assert_eq!(
            types[0].why,
            "the env LOG_FILE has no path in the compose file or in the test, and the type has no default"
        );
    }

    fn dumps_of(found: &Found) -> String {
        super::super::json::dumps(&Json::from(found.effect.clone()))
    }

    #[test]
    fn over_merges_as_compose_and_a_new_name_replaces() {
        let base = json(
            r#"{"adapter": {"name": "kv", "config": {"store_method": "file_based", "x": 1}}, "port": 1}"#,
        );
        let top = json(r#"{"adapter": {"config": {"file_path": "/tmp/state"}}, "extra": [1]}"#);
        assert_eq!(
            super::super::json::dumps(&over(&base, &top)),
            r#"{"adapter": {"name": "kv", "config": {"store_method": "file_based", "x": 1, "file_path": "/tmp/state"}}, "port": 1, "extra": [1]}"#
        );
        let top = json(r#"{"adapter": {"name": "redis", "config": {"url": "redis://r:6379"}}}"#);
        assert_eq!(
            super::super::json::dumps(&over(&base, &top)),
            r#"{"adapter": {"name": "redis", "config": {"url": "redis://r:6379"}}, "port": 1}"#
        );
    }

    #[test]
    fn public_drops_the_place_of_the_test() {
        let effect =
            json(r#"{"kind": "post", "host": "a", "port": 1, "test_host": "b", "test_port": 2}"#);
        let effect = effect.as_obj().expect("object");
        assert_eq!(
            Json::from(public(effect)),
            json(r#"{"kind": "post", "host": "a", "port": 1}"#)
        );
    }
}
