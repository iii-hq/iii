// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The mocks of the cases, as the `Mocks` class of the demo has them.
//!
//! ```text
//! http, tcp  one listener per destination (host, port) on 127.0.0.1; a forward
//!            of the network policy of the VM sends the destination to it
//! function   the list of `engine::calls::set`; the engine answers the call
//! file       a file that the runner writes in the VM before the call
//! ```
//!
//! A listener answers with the mocks of the run ([`Mocks::give`]) and records
//! each request ([`Mocks::taken`]). Its connections end with the run, and between
//! two runs it answers nothing: the next use must connect again, and the run of
//! that use shows it.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use base64::Engine as _;
use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::header::{CONTENT_LENGTH, CONTENT_TYPE, HeaderName, HeaderValue};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Response, StatusCode};
use hyper_util::rt::TokioIo;
use iii_sandbox_contract::NetworkForward;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use tokio::task::{JoinHandle, JoinSet};

use super::error::FxError;
use super::fixtures::TYPES;
use super::json::{Json, Obj, dumps, py_str};
use super::run::{Case, Request};
use super::take::{is_pointer, put};
use super::target::known_keys;

/// The types of mock, and the keys that say where each one is.
pub const MOCK_TYPES: [(&str, &[&str]); 4] = [
    ("http", &["host", "port"]),
    ("tcp", &["host", "port"]),
    ("function", &["function"]),
    ("file", &["path"]),
];

/// The keys of a mock of the type `kind`: its own, the ones of its `request` and of its `response`.
fn keys_of(kind: &str) -> [&'static [&'static str]; 3] {
    const TCP: &[&str] = &["data", "base64"];
    match kind {
        "http" => [
            &["type", "host", "port", "request", "response"],
            &["method", "path", "query", "body"],
            &["status", "headers", "body"],
        ],
        "tcp" => [&["type", "host", "port", "request", "response"], TCP, TCP],
        "function" => [
            &["type", "function", "host", "port", "request", "response"],
            &["payload"],
            &["result", "error", "caller_id"],
        ],
        _ => [&["type", "path", "response"], &[], &["content"]],
    }
}

/// How long a tcp listener waits for each read of what the worker sends first,
/// and then for the worker to close.
const TCP_ASK: Duration = Duration::from_secs(3);
const TCP_CLOSE: Duration = Duration::from_secs(5);

/// The first byte of a TLS handshake.
const TLS_HANDSHAKE: u8 = 0x16;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Http,
    Tcp,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Http => "http",
            Kind::Tcp => "tcp",
        }
    }

    fn of(mock: &Obj) -> Option<Kind> {
        match mock.get("type").and_then(Json::as_str) {
            Some("http") => Some(Kind::Http),
            Some("tcp") => Some(Kind::Tcp),
            _ => None,
        }
    }
}

/// Where an http or a tcp mock is: the host in lower case, and the port.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct Destination {
    pub host: String,
    pub port: u16,
}

impl std::fmt::Display for Destination {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}:{}", self.host, self.port)
    }
}

impl Destination {
    pub(super) fn of(mock: &Obj) -> Option<Destination> {
        Some(Destination {
            host: mock.get("host")?.as_str()?.to_lowercase(),
            port: port_of(mock.get("port")?)?,
        })
    }
}

/// A port as Python's `int()` reads it: an integer, or its text.
pub(super) fn port_of(value: &Json) -> Option<u16> {
    let port = match value {
        Json::Number(number) => number.as_u64().and_then(|n| u16::try_from(n).ok()),
        Json::String(text) => text.trim().parse::<u16>().ok(),
        _ => None,
    };
    port.filter(|&port| port != 0)
}

// ---------------------------------------------------------------------------
// The check of a mock
// ---------------------------------------------------------------------------

/// Refuses a mock that the demo refuses (an unknown type, a key that says where
/// it is is missing), or that would stop the run (a part that is not an object,
/// a port, a status, a header or base64 that cannot be read).
pub fn check_mock(case: &str, mock: &Json) -> Result<(), FxError> {
    check(&format!("case `{case}`"), mock)
}

/// The same for a mock of a run, which is only a `function` mock: another one has its listener or
/// its file for one case, and a server for all of them is one of `fixtures`.
pub fn check_run_mock(mock: &Json) -> Result<(), FxError> {
    let of = "the `mocks` of the run";
    check(of, mock)?;
    let kind = mock.as_obj().and_then(|mock| mock.get("type")?.as_str());
    match kind.filter(|kind| *kind != "function") {
        // No run without the error can say what it hides: see `Case::has_error_answer`.
        None if mock.as_obj().is_some_and(is_error) => Err(FxError::bad(format!(
            "{of}: a mock of a run cannot answer with an `error`. Put this mock in the `mocks` of the cases that need the error."
        ))),
        None => Ok(()),
        Some(kind) => Err(FxError::bad(format!(
            "{of}: a mock of a run is a `function` mock. Put the `{kind}` mock in the `mocks` of its cases."
        ))),
    }
}

fn check(of: &str, mock: &Json) -> Result<(), FxError> {
    let bad = |what: String| Err(FxError::bad(format!("{of}: {what}")));
    let Some(mock) = mock.as_obj() else {
        return bad("a mock must be an object.".into());
    };
    let kind = mock.get("type");
    if let Some(fixture) = kind
        .and_then(Json::as_str)
        .filter(|kind| TYPES.contains(kind))
    {
        return bad(format!(
            "a `{fixture}` object is a fixture of the file, not a mock of a case. Put it in the list `fixtures` of cases.json."
        ));
    }
    let Some((name, needs)) = MOCK_TYPES
        .iter()
        .find(|(name, _)| kind.and_then(Json::as_str) == Some(*name))
    else {
        let names: Vec<&str> = MOCK_TYPES.iter().map(|(name, _)| *name).collect();
        return bad(format!(
            "a mock has the type `{}`. The types are: {}.",
            kind.map_or_else(|| "None".into(), py_str),
            names.join(", ")
        ));
    };
    if let Some(key) = needs.iter().find(|key| !mock.contains_key(**key)) {
        return bad(format!("a `{name}` mock has no `{key}`."));
    }
    let [own, asks, answers] = keys_of(name);
    let unknown = |why: String| FxError::bad(format!("{of}: {why}"));
    known_keys(mock, &format!("a `{name}` mock"), own).map_err(unknown)?;
    for (part, keys) in [("request", asks), ("response", answers)] {
        let what = format!("the `{part}` of a `{name}` mock");
        let Some(object) = part_of(mock, part) else {
            return bad(format!("{what} must be an object."));
        };
        known_keys(&object, &what, keys).map_err(unknown)?;
    }
    let text = |key: &str| mock.get(key).and_then(Json::as_str).is_some();
    let of_peer = *name == "function" && (mock.contains_key("host") || mock.contains_key("port"));
    if let Some(key) = ["host", "port"]
        .iter()
        .find(|key| of_peer && !mock.contains_key(**key))
    {
        return bad(format!(
            "a `function` mock on the engine of a peer has no `{key}`."
        ));
    }
    match *name {
        _ if of_peer && Destination::of(mock).is_none() => {
            return bad(
                "the `host` of a `function` mock must be a text, and its `port` a port number."
                    .into(),
            );
        }
        "http" | "tcp" => {
            if !text("host") {
                return bad(format!("the `host` of a `{name}` mock must be a text."));
            }
            if mock.get("port").and_then(port_of).is_none() {
                return bad(format!(
                    "the `port` of a `{name}` mock must be a port number."
                ));
            }
        }
        "function" if !text("function") => {
            return bad("the `function` of a `function` mock must be a text.".into());
        }
        "file" if !text("path") => {
            return bad("the `path` of a `file` mock must be a text.".into());
        }
        _ => {}
    }
    let request = part_of(mock, "request").unwrap_or_default();
    let response = part_of(mock, "response").unwrap_or_default();
    match *name {
        "http" => {
            if object_or_empty(request.get("query")).is_none() {
                return bad(
                    "the `query` of the request of an `http` mock must be an object.".into(),
                );
            }
            status_of(&response).map_err(|why| FxError::bad(format!("{of}: {why}")))?;
            headers_of(&response).map_err(|why| FxError::bad(format!("{of}: {why}")))?;
        }
        "function" => {
            let places = caller_places(&response).map_err(|why| {
                FxError::bad(format!("{of}: the `caller_id` of a `function` mock {why}"))
            })?;
            if of_peer && !places.is_empty() {
                return bad("a `function` mock on the engine of a peer has no `caller_id`: no caller of a case is there.".into());
            }
        }
        "tcp" => {
            for (part, value) in [("request", &request), ("response", &response)] {
                data_of(value).map_err(|why| {
                    FxError::bad(format!("{of}: the {part} of a `tcp` mock: {why}"))
                })?;
            }
        }
        _ => {}
    }
    Ok(())
}

pub fn is_http(mock: &Obj) -> bool {
    mock.get("type").and_then(Json::as_str) == Some("http")
}

/// Whether the mock answers with an error: the `error` of a function, or an HTTP status from 400.
pub fn is_error(mock: &Obj) -> bool {
    let response = part_of(mock, "response").unwrap_or_default();
    match mock.get("type").and_then(Json::as_str) {
        Some("function") => response.contains_key("error"),
        Some("http") => status_of(&response).is_ok_and(|status| status.as_u16() >= 400),
        _ => false,
    }
}

/// The `request` or the `response` of a mock: `mock.get(part) or {}`. None when
/// it is there and not an object.
fn part_of(mock: &Obj, part: &str) -> Option<Obj> {
    object_or_empty(mock.get(part))
}

fn object_or_empty(value: Option<&Json>) -> Option<Obj> {
    match value {
        Some(Json::Object(map)) => Some(map.clone()),
        Some(value) if value.truthy() => None,
        _ => Some(Obj::new()),
    }
}

/// The destination of each http and tcp mock of the cases, sorted. A
/// destination has one type.
pub fn destinations(cases: &[Case]) -> Result<Vec<(Destination, Kind)>, FxError> {
    let mut kinds: BTreeMap<Destination, Kind> = BTreeMap::new();
    for mock in cases.iter().flat_map(|case| &case.mocks) {
        let (Some(kind), Some(destination)) = (Kind::of(mock), Destination::of(mock)) else {
            continue;
        };
        let known = *kinds.entry(destination.clone()).or_insert(kind);
        if known != kind {
            return Err(FxError::bad(format!(
                "{}:{} has an http mock and a tcp mock. A destination has one type.",
                destination.host, destination.port
            )));
        }
    }
    Ok(kinds.into_iter().collect())
}

// ---------------------------------------------------------------------------
// Matching
// ---------------------------------------------------------------------------

/// Python's `==` between two JSON values: `1 == 1.0`, and `True == 1`.
pub fn py_eq(a: &Json, b: &Json) -> bool {
    match (a, b) {
        (Json::Null, Json::Null) => true,
        (Json::String(a), Json::String(b)) => a == b,
        (Json::Array(a), Json::Array(b)) => {
            a.len() == b.len() && a.iter().zip(b).all(|(a, b)| py_eq(a, b))
        }
        (Json::Object(a), Json::Object(b)) => {
            a.len() == b.len() && a.iter().all(|(k, v)| b.get(k).is_some_and(|w| py_eq(v, w)))
        }
        _ => match (number_of(a), number_of(b)) {
            (Some(a), Some(b)) => a == b,
            _ => false,
        },
    }
}

#[derive(PartialEq)]
enum PyNumber {
    Int(i128),
    Float(f64),
}

fn number_of(value: &Json) -> Option<PyNumber> {
    let number = match value {
        Json::Bool(value) => PyNumber::Int(i128::from(*value)),
        Json::Number(number) => match (number.as_i64(), number.as_u64()) {
            (Some(n), _) => PyNumber::Int(n.into()),
            (_, Some(n)) => PyNumber::Int(n.into()),
            _ => PyNumber::Float(number.as_f64().unwrap_or(f64::NAN)),
        },
        _ => return None,
    };
    Some(match number {
        // A float with no fraction is equal to its integer.
        PyNumber::Float(f) if f.fract() == 0.0 && f.abs() < 1e38 => PyNumber::Int(f as i128),
        other => other,
    })
}

/// The demo's `has`: `value` has what `want` has, each key of an object at any
/// depth, and every other value as it is. `value` None: not JSON.
pub fn has(value: Option<&Json>, want: &Json) -> bool {
    match want {
        Json::Object(want) => match value {
            Some(Json::Object(value)) => want
                .iter()
                .all(|(key, item)| value.get(key).is_some_and(|v| has(Some(v), item))),
            _ => false,
        },
        _ => value.is_some_and(|value| py_eq(value, want)),
    }
}

/// A query as `{key: its last value}`, as `parse_qs(query, keep_blank_values=True)`.
fn query_of(query: &str) -> Obj {
    let mut out = Obj::new();
    for (key, value) in url::form_urlencoded::parse(query.as_bytes()) {
        out.insert(key.into_owned(), Json::String(value.into_owned()));
    }
    out
}

/// An HTTP request, as the matching sees it.
struct Asked<'a> {
    method: &'a str,
    path: &'a str,
    query: &'a str,
    text: &'a str,
    /// The body as JSON, or None.
    parsed: Option<&'a Json>,
}

/// True when the http mock answers the request.
fn answers(mock: &Obj, asked: &Asked) -> bool {
    let wants = part_of(mock, "request").unwrap_or_default();
    // `str(asked.get("method", command)).upper() == command`.
    let method = wants
        .get("method")
        .map_or_else(|| asked.method.to_string(), py_str);
    if method.to_uppercase() != asked.method {
        return false;
    }
    if wants
        .get("path")
        .is_some_and(|path| !py_eq(path, &Json::from(asked.path)))
    {
        return false;
    }
    let query = query_of(asked.query);
    let Some(wanted) = object_or_empty(wants.get("query")) else {
        return false;
    };
    if !wanted
        .iter()
        .all(|(key, value)| query.get(key) == Some(&Json::String(py_str(value))))
    {
        return false;
    }
    match wants.get("body") {
        None | Some(Json::Null) => true,
        Some(body @ (Json::Object(_) | Json::Array(_))) => has(asked.parsed, body),
        Some(body) => asked.text == py_str(body),
    }
}

/// The status of an http mock: `int(response.get("status", 200))`.
fn status_of(response: &Obj) -> Result<StatusCode, String> {
    let Some(value) = response.get("status") else {
        return Ok(StatusCode::OK);
    };
    let number = match value {
        Json::Number(number) => number.as_u64(),
        Json::String(text) => text.trim().parse().ok(),
        _ => None,
    };
    number
        .and_then(|n| u16::try_from(n).ok())
        .and_then(|n| StatusCode::from_u16(n).ok())
        .ok_or_else(|| {
            format!(
                "the status `{}` of an `http` mock is not an HTTP status.",
                py_str(value)
            )
        })
}

/// The headers of an http mock, as the demo sends them: the mock's own after
/// the default `Content-Type`, which a mock header of any letter case replaces.
fn headers_of(response: &Obj) -> Result<Vec<(HeaderName, HeaderValue)>, String> {
    let given = object_or_empty(response.get("headers"))
        .ok_or("the `headers` of an `http` mock must be an object.")?;
    let mut out = Vec::new();
    if !given
        .keys()
        .any(|name| name.eq_ignore_ascii_case(CONTENT_TYPE.as_str()))
    {
        let kind = match response.get("body") {
            None | Some(Json::String(_)) => "text/plain",
            Some(_) => "application/json",
        };
        out.push((CONTENT_TYPE, HeaderValue::from_static(kind)));
    }
    for (name, value) in &given {
        let header = HeaderName::from_bytes(name.as_bytes())
            .map_err(|_| format!("`{name}` is not an HTTP header name."))?;
        let text = py_str(value);
        let value = HeaderValue::from_str(&text)
            .map_err(|_| format!("the header `{name}` has a value that HTTP cannot send."))?;
        out.push((header, value));
    }
    Ok(out)
}

/// The bytes of the `request` or the `response` of a tcp mock: `{"data": text}`
/// or `{"base64": text}`.
pub fn data_of(part: &Obj) -> Result<Vec<u8>, String> {
    if let Some(encoded) = part.get("base64") {
        let Some(text) = encoded.as_str() else {
            return Err("`base64` must be a text.".into());
        };
        // As `b64decode`: a character out of the alphabet is skipped.
        let digits: String = text
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '/' | '='))
            .collect();
        return LENIENT
            .decode(digits.trim_end_matches('='))
            .map_err(|error| format!("`base64` cannot be read: {error}."));
    }
    Ok(part
        .get("data")
        .map_or_else(String::new, py_str)
        .into_bytes())
}

const LENIENT: base64::engine::GeneralPurpose = base64::engine::GeneralPurpose::new(
    &base64::alphabet::STANDARD,
    base64::engine::GeneralPurposeConfig::new()
        .with_decode_padding_mode(base64::engine::DecodePaddingMode::Indifferent)
        .with_decode_allow_trailing_bits(true),
);

// ---------------------------------------------------------------------------
// Function and file mocks
// ---------------------------------------------------------------------------

/// Where a function mock is in `cases.json`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Place {
    /// Its place in the `mocks` of the case.
    Case(usize),
    /// Its place in the `mocks` of the run.
    Run(usize),
}

/// The function mocks of a run, as `engine::calls::set` takes them, and the
/// place of each one. The first one that matches a call answers it, so the ones of
/// the case are before the ones of the run.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct FunctionMocks {
    /// `{function_id, request?: {payload}, response: {result} | {error: {code, message}}}`.
    pub mocks: Vec<Value>,
    index: Vec<Place>,
    /// The places in the `result` of each one for the id of the connection that calls.
    callers: Vec<Vec<String>>,
}

impl FunctionMocks {
    /// The function mocks of `given`, each with its place in it.
    pub fn of(given: &[Obj]) -> Self {
        let given = given.iter().enumerate();
        Self::default().with(given, Place::Case, None)
    }

    /// Adds the function mocks `of_run`, after the ones of the case.
    pub fn and_run(self, of_run: &[Obj]) -> Self {
        self.with(of_run.iter().enumerate(), Place::Run, None)
    }

    /// `at`: the ones for the engine of this peer. None: for the engine of the check.
    fn with<'a>(
        mut self,
        given: impl Iterator<Item = (usize, &'a Obj)>,
        place: fn(usize) -> Place,
        at: Option<&Destination>,
    ) -> Self {
        for (index, mock) in given {
            if is_function(mock) && Destination::of(mock).as_ref() == at {
                self.mocks.push(engine_mock(mock));
                self.index.push(place(index));
                let response = part_of(mock, "response").unwrap_or_default();
                self.callers
                    .push(caller_places(&response).unwrap_or_default());
            }
        }
        self
    }

    /// The same mocks, for a call from the connection `id`. None: they are the same for each one.
    pub fn with_caller(&self, id: &str) -> Option<Self> {
        if self.callers.iter().all(Vec::is_empty) {
            return None;
        }
        let mut out = self.clone();
        for (mock, places) in out.mocks.iter_mut().zip(&self.callers) {
            for to in places {
                put(&mut mock["response"]["result"], to, json!(id));
            }
        }
        Some(out)
    }

    /// The input of `engine::calls::set`.
    pub fn set_request(&self) -> Value {
        json!({ "mocks": self.mocks })
    }

    /// The place of the mock that the engine names `mock` in a
    /// recorded call (its place in [`FunctionMocks::mocks`]).
    pub fn place(&self, mock: usize) -> Option<Place> {
        self.index.get(mock).copied()
    }

    /// [`FunctionMocks::place`] of a mock of the case.
    pub fn case_index(&self, mock: usize) -> Option<usize> {
        match self.place(mock) {
            Some(Place::Case(index)) => Some(index),
            _ => None,
        }
    }

    /// Makes `mock`, a place in these mocks, the one in `next`: a call that these answered can be
    /// read with the next ones. A mock of a case is in no other list.
    pub fn carry(&self, mock: &mut usize, next: &FunctionMocks) {
        let same =
            |place: &Place| Some(*place) == self.place(*mock) && matches!(place, Place::Run(_));
        *mock = next.index.iter().position(same).unwrap_or(usize::MAX);
    }
}

fn is_function(mock: &Obj) -> bool {
    mock.get("type").and_then(Json::as_str) == Some("function")
}

/// The peer whose engine has this function mock. None: the engine of the check has it, or it is
/// another mock.
pub(super) fn peer_of(mock: &Obj) -> Option<Destination> {
    Destination::of(mock).filter(|_| is_function(mock))
}

/// A function mock of a case, as the engine reads it. Its answer is the
/// demo engine's: an `error` wins, with `MOCK` and a text when the code or the
/// message is not a text; else the `result`, null when there is none.
fn engine_mock(mock: &Obj) -> Value {
    let mut out = serde_json::Map::new();
    out.insert(
        "function_id".into(),
        Value::from(mock.get("function").map(py_str).unwrap_or_default()),
    );
    let request = part_of(mock, "request").unwrap_or_default();
    if let Some(payload) = request.get("payload") {
        out.insert("request".into(), json!({ "payload": value_of(payload) }));
    }
    let response = part_of(mock, "response").unwrap_or_default();
    let answer = match response.get("error") {
        Some(error) => {
            let (code, message) = error_of(error);
            json!({ "error": { "code": code, "message": message } })
        }
        None => json!({ "result": response.get("result").map_or(Value::Null, value_of) }),
    };
    out.insert("response".into(), answer);
    Value::Object(out)
}

/// The `caller_id` of a response: JSON pointers in its `result`.
fn caller_places(response: &Obj) -> Result<Vec<String>, String> {
    let Some(given) = response.get("caller_id") else {
        return Ok(Vec::new());
    };
    let places = given.as_array().filter(|places| !places.is_empty());
    let texts = places.and_then(|places| {
        let texts = places
            .iter()
            .map(|to| to.as_str().filter(|to| is_pointer(to)));
        texts.collect::<Option<Vec<_>>>()
    });
    let texts =
        texts.ok_or("must be a list of JSON pointers in its `result`, such as `/worker/id`.")?;
    let mut result = response.get("result").map_or(Value::Null, value_of);
    match texts.iter().find(|to| !put(&mut result, to, Value::Null)) {
        Some(to) => Err(format!(
            "goes to `{to}`, and the `result` has no object or list for it."
        )),
        None => Ok(texts.into_iter().map(String::from).collect()),
    }
}

/// The code and the message of an `error` of `cases.json`.
pub(super) fn error_of(error: &Json) -> (String, String) {
    let text = |key: &str, or: &str| {
        let given = error.get(key).and_then(Json::as_str);
        given.unwrap_or(or).to_string()
    };
    (text("code", "MOCK"), text("message", "an error of a mock"))
}

fn value_of(value: &Json) -> Value {
    match value {
        Json::Null => Value::Null,
        Json::Bool(value) => Value::Bool(*value),
        Json::Number(number) => Value::Number(number.clone()),
        Json::String(text) => Value::String(text.clone()),
        Json::Array(items) => Value::Array(items.iter().map(value_of).collect()),
        Json::Object(map) => Value::Object(
            map.iter()
                .map(|(key, value)| (key.clone(), value_of(value)))
                .collect(),
        ),
    }
}

/// A file of a `file` mock: the runner writes it in the VM before the run with
/// the mocks, and removes it before the run without them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileMock {
    pub path: String,
    /// `response.content`: a text as it is, any other value as JSON.
    pub content: Vec<u8>,
}

pub fn file_mocks(given: &[Obj]) -> Vec<FileMock> {
    given
        .iter()
        .filter(|mock| mock.get("type").and_then(Json::as_str) == Some("file"))
        .map(|mock| {
            let response = part_of(mock, "response").unwrap_or_default();
            let content = match response.get("content") {
                None => String::new(),
                Some(Json::String(text)) => text.clone(),
                Some(other) => dumps(other),
            };
            FileMock {
                path: mock.get("path").map(py_str).unwrap_or_default(),
                content: content.into_bytes(),
            }
        })
        .collect()
}

// ---------------------------------------------------------------------------
// The listeners
// ---------------------------------------------------------------------------

/// A listener of a destination.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Listener {
    pub destination: Destination,
    pub kind: Kind,
    /// Its port on 127.0.0.1.
    pub to_port: u16,
}

/// What the listeners saw in a run.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Taken {
    /// Each request, in the order it came.
    pub requests: Vec<Request>,
    /// The places in the case of the http and tcp mocks that answered. The
    /// runner adds the function mocks (see [`FunctionMocks::place`]).
    pub used: BTreeSet<usize>,
}

#[derive(Default)]
struct State {
    /// The number of the run: a request of an older run changes nothing.
    run: u64,
    /// False between two runs: no request is recorded or answered.
    open: bool,
    /// The mocks of the run, each with its place in the case.
    active: Vec<(usize, Obj)>,
    used: BTreeSet<usize>,
    seen: Vec<Request>,
}

#[derive(Default)]
struct Shared {
    state: Mutex<State>,
    /// Changes when a run ends: each connection that is open closes.
    ended: watch::Sender<()>,
    #[cfg(test)]
    hook: std::sync::OnceLock<Box<dyn Fn(At) + Send + Sync>>,
}

/// Where a test can hold a thread, to force an order.
#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum At {
    /// A listener has a connection, which is not in a run yet.
    Enter,
    /// The connections of a run are told to close.
    Change,
    /// A request is read, and not recorded yet.
    Record,
    /// A request is recorded, and has no answer yet.
    Answer,
}

/// A request in the record: its run and its place.
struct Seen {
    run: u64,
    at: usize,
}

impl Shared {
    #[cfg(test)]
    fn at(&self, at: At) {
        if let Some(hook) = self.hook.get() {
            hook(at);
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// The run of a new connection, and the signal of its end. None between two
    /// runs. A connection cannot enter while [`Shared::change`] has the lock, so
    /// it does not miss the end of its run.
    fn enter(&self) -> Option<(u64, watch::Receiver<()>)> {
        #[cfg(test)]
        self.at(At::Enter);
        let state = self.lock();
        state.open.then(|| (state.run, self.ended.subscribe()))
    }

    /// The state, to start or to end a run. The connections that are open close.
    fn change(&self) -> MutexGuard<'_, State> {
        let state = self.lock();
        self.ended.send_replace(());
        #[cfg(test)]
        self.at(At::Change);
        state
    }

    /// Records `request` in `run`, with the mocks of that run for its
    /// destination; None when the run ended (the request is dropped: not
    /// answered, not recorded).
    fn record_in(
        &self,
        run: u64,
        kind: Kind,
        destination: &Destination,
        request: Request,
    ) -> Option<(Seen, Vec<(usize, Obj)>)> {
        #[cfg(test)]
        self.at(At::Record);
        let mut state = self.lock();
        if !state.open || state.run != run {
            return None;
        }
        let candidates = state
            .active
            .iter()
            .filter(|(_, mock)| {
                Kind::of(mock) == Some(kind) && Destination::of(mock).as_ref() == Some(destination)
            })
            .cloned()
            .collect();
        state.seen.push(request);
        let seen = Seen {
            run,
            at: state.seen.len() - 1,
        };
        Some((seen, candidates))
    }

    /// Records the answer of the mock `index`, before it goes out. False when the
    /// run ended: then no answer goes out.
    fn answered(&self, seen: &Seen, index: usize, status: Option<u16>, sent: Option<u64>) -> bool {
        #[cfg(test)]
        self.at(At::Answer);
        let mut state = self.lock();
        if !state.open || state.run != seen.run {
            return false;
        }
        state.used.insert(index);
        if let Some(request) = state.seen.get_mut(seen.at) {
            request.mock = Some(index);
            request.status = status.or(request.status);
            request.sent = sent.or(request.sent);
        }
        true
    }
}

/// The listeners of the http and tcp mocks of the cases. Dropping it stops them
/// and closes their connections.
pub struct Mocks {
    shared: Arc<Shared>,
    /// The mocks of the run: they answer in each case, and when no case runs.
    of_run: Vec<Obj>,
    listeners: Vec<Listener>,
    tasks: Vec<JoinHandle<()>>,
}

impl Drop for Mocks {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
    }
}

impl Mocks {
    /// One listener on a free port of 127.0.0.1 for each destination (see
    /// [`destinations`]). It needs a Tokio runtime.
    pub async fn start(destinations: Vec<(Destination, Kind)>) -> std::io::Result<Mocks> {
        let shared = Arc::new(Shared::default());
        let mut mocks = Mocks {
            shared: shared.clone(),
            of_run: Vec::new(),
            listeners: Vec::new(),
            tasks: Vec::new(),
        };
        for (destination, kind) in destinations {
            let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
            let to_port = listener.local_addr()?.port();
            mocks.tasks.push(iii_compose_base::task::spawn(accept(
                listener,
                kind,
                destination.clone(),
                shared.clone(),
            )));
            mocks.listeners.push(Listener {
                destination,
                kind,
                to_port,
            });
        }
        Ok(mocks)
    }

    pub fn listeners(&self) -> &[Listener] {
        &self.listeners
    }

    /// With the `mocks` of the run.
    pub fn with_run(mut self, of_run: Vec<Obj>) -> Mocks {
        self.of_run = of_run;
        self
    }

    /// The mocks of the next run, each with its place in the case. The record of
    /// the run before is dropped, and its connections close.
    pub fn give(&self, mocks: &[Obj]) {
        let mut state = self.shared.change();
        state.run += 1;
        state.open = true;
        state.active = mocks.iter().cloned().enumerate().collect();
        state.used.clear();
        state.seen.clear();
    }

    /// The forwards of the network policy for the destinations that have a mock
    /// in this run, sorted.
    pub fn forwards(&self) -> Vec<NetworkForward> {
        let wanted: BTreeSet<Destination> = self
            .shared
            .lock()
            .active
            .iter()
            .filter(|(_, mock)| Kind::of(mock).is_some())
            .filter_map(|(_, mock)| Destination::of(mock))
            .collect();
        wanted
            .into_iter()
            .filter_map(|destination| {
                let listener = self
                    .listeners
                    .iter()
                    .find(|l| l.destination == destination)?;
                Some(NetworkForward {
                    name: destination.host,
                    port: destination.port,
                    to_port: listener.to_port,
                })
            })
            .collect()
    }

    /// The function mocks of this run, on the engine of the check.
    pub fn function_mocks(&self) -> FunctionMocks {
        self.function_mocks_at(None)
    }

    /// The function mocks of this run, on the engine of the peer at `at`.
    pub fn function_mocks_at(&self, at: Option<&Destination>) -> FunctionMocks {
        let state = self.shared.lock();
        let of_case = state.active.iter().map(|(index, mock)| (*index, mock));
        let of_run = self.of_run.iter().enumerate();
        FunctionMocks::default()
            .with(of_case, Place::Case, at)
            .with(of_run, Place::Run, at)
    }

    /// What the listeners saw since [`Mocks::give`]. The run ends here: its
    /// connections close, and the worker has the time to the next run to see it.
    /// No request is answered from here to the next run.
    pub fn taken(&self) -> Taken {
        let mut state = self.shared.change();
        state.open = false;
        Taken {
            requests: state.seen.clone(),
            used: state.used.clone(),
        }
    }
}

/// Accepts the connections of one listener. Its connections end with it, and with their run.
async fn accept(listener: TcpListener, kind: Kind, destination: Destination, shared: Arc<Shared>) {
    let mut connections = JoinSet::new();
    loop {
        tokio::select! {
            accepted = listener.accept() => {
                let Ok((stream, _)) = accepted else {
                    // No file descriptor left, or the like: try again soon.
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    continue;
                };
                let (destination, shared) = (destination.clone(), shared.clone());
                let Some((run, mut ended)) = shared.enter() else {
                    continue; // between two runs: it closes at once
                };
                connections.spawn(async move {
                    let serve = async {
                        match kind {
                            Kind::Http => serve_http(stream, run, destination, shared).await,
                            Kind::Tcp => serve_tcp(stream, run, destination, shared).await,
                        }
                    };
                    tokio::select! {
                        biased;
                        _ = ended.changed() => {}
                        () = serve => {}
                    }
                });
            }
            Some(_) = connections.join_next(), if !connections.is_empty() => {}
        }
    }
}

/// No mock answers: the connection closes with no answer, as a refused one.
#[derive(Debug)]
struct NoMock;

impl std::fmt::Display for NoMock {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("no mock answers the request")
    }
}

impl std::error::Error for NoMock {}

async fn serve_http(stream: TcpStream, run: u64, destination: Destination, shared: Arc<Shared>) {
    let mut first = [0u8; 1];
    match stream.peek(&mut first).await {
        Ok(1) if first[0] == TLS_HANDSHAKE => {
            let request = Request {
                kind: Kind::Http.as_str().into(),
                host: destination.host.clone(),
                port: destination.port,
                tls: true,
                ..Request::default()
            };
            shared.record_in(run, Kind::Http, &destination, request);
            return;
        }
        Ok(1) => {}
        _ => return,
    }
    let service =
        service_fn(move |request| answer(request, run, destination.clone(), shared.clone()));
    // One request per connection, as the demo's HTTP/1.0 server: a forward
    // applies to new connections only. A client that closes its side after
    // the request still gets the answer, as from Python's server.
    let _ = http1::Builder::new()
        .keep_alive(false)
        .half_close(true)
        .title_case_headers(true)
        .serve_connection(TokioIo::new(stream), service)
        .await;
}

async fn answer(
    request: hyper::Request<hyper::body::Incoming>,
    run: u64,
    destination: Destination,
    shared: Arc<Shared>,
) -> Result<Response<Full<Bytes>>, NoMock> {
    let method = request.method().as_str().to_string();
    let path = request.uri().path().to_string();
    let query = request.uri().query().unwrap_or_default().to_string();
    let body = request
        .into_body()
        .collect()
        .await
        .map_err(|_| NoMock)?
        .to_bytes();
    let text = String::from_utf8_lossy(&body);
    let parsed: Option<Json> = serde_json::from_str(&text).ok();
    let (seen, candidates) = shared
        .record_in(
            run,
            Kind::Http,
            &destination,
            Request {
                kind: Kind::Http.as_str().into(),
                host: destination.host.clone(),
                port: destination.port,
                method: Some(method.clone()),
                path: Some(path.clone()),
                query: Some(query.clone()),
                ..Request::default()
            },
        )
        .ok_or(NoMock)?;
    let asked = Asked {
        method: &method,
        path: &path,
        query: &query,
        text: &text,
        parsed: parsed.as_ref(),
    };
    let Some((index, mock)) = candidates
        .into_iter()
        .find(|(_, mock)| answers(mock, &asked))
    else {
        return Err(NoMock);
    };
    let response = part_of(&mock, "response").unwrap_or_default();
    // The check of the cases refused a status or a header that cannot be sent.
    let status = status_of(&response).map_err(|_| NoMock)?;
    let headers = headers_of(&response).map_err(|_| NoMock)?;
    let data = match response.get("body") {
        None => String::new(),
        Some(Json::String(text)) => text.clone(),
        Some(other) => dumps(other),
    };
    if !shared.answered(&seen, index, Some(status.as_u16()), None) {
        return Err(NoMock);
    }
    let mut out = Response::new(Full::new(Bytes::from(data)));
    *out.status_mut() = status;
    for (name, value) in headers {
        // The length is the length of the body.
        if name != CONTENT_LENGTH {
            out.headers_mut().append(name, value);
        }
    }
    Ok(out)
}

/// What a tcp listener does with the bytes `got` so far.
#[derive(Debug, PartialEq, Eq)]
enum Choice {
    /// The mock at this place answers: `got` starts with its request, and no
    /// mock before it can still match.
    Answer(usize),
    /// A mock before any that matches can still match with more bytes.
    Wait,
    /// No mock can match.
    None,
}

/// The first mock in order whose request `got` starts with wins, as the demo
/// after it read the longest request; it answers as soon as no mock before it
/// can still match.
fn choose(asked: &[&[u8]], got: &[u8]) -> Choice {
    for (place, asked) in asked.iter().enumerate() {
        if got.starts_with(asked) {
            return Choice::Answer(place);
        }
        if asked.starts_with(got) {
            return Choice::Wait;
        }
    }
    Choice::None
}

async fn serve_tcp(mut stream: TcpStream, run: u64, destination: Destination, shared: Arc<Shared>) {
    let Some((seen, candidates)) = shared.record_in(
        run,
        Kind::Tcp,
        &destination,
        Request {
            kind: Kind::Tcp.as_str().into(),
            host: destination.host.clone(),
            port: destination.port,
            sent: Some(0),
            ..Request::default()
        },
    ) else {
        return;
    };
    let candidates: Vec<(usize, Vec<u8>, Vec<u8>)> = candidates
        .into_iter()
        .map(|(index, mock)| {
            let data = |part: &str| data_of(&part_of(&mock, part).unwrap_or_default());
            (
                index,
                data("request").unwrap_or_default(),
                data("response").unwrap_or_default(),
            )
        })
        .collect();
    // What the worker sends first, when a mock asks for it.
    let asked: Vec<&[u8]> = candidates
        .iter()
        .map(|(_, asked, _)| asked.as_slice())
        .collect();
    let mut got = Vec::new();
    let mut buffer = [0u8; 4096];
    let chosen = loop {
        match choose(&asked, &got) {
            Choice::Answer(place) => break Some(place),
            Choice::None => break None,
            Choice::Wait => {}
        }
        match tokio::time::timeout(TCP_ASK, stream.read(&mut buffer)).await {
            Ok(Ok(n)) if n > 0 => got.extend_from_slice(&buffer[..n]),
            // No more comes: the first mock that all of it starts with.
            _ => break asked.iter().position(|asked| got.starts_with(asked)),
        }
    };
    let Some((index, _, answer)) = chosen.map(|place| candidates[place].clone()) else {
        return; // no mock for what the worker sent: the connection closes
    };
    if !shared.answered(&seen, index, None, Some(answer.len() as u64)) {
        return; // the run ended: no answer, as for http
    }
    if stream.write_all(&answer).await.is_err() {
        shared.answered(&seen, index, None, Some(0));
    }
    // Until the worker closes, or the run ends (see `accept`).
    while let Ok(Ok(n)) = tokio::time::timeout(TCP_CLOSE, stream.read(&mut buffer)).await {
        if n == 0 {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;

    use super::*;

    fn json(text: &str) -> Json {
        serde_json::from_str(text).expect("JSON")
    }

    fn obj(text: &str) -> Obj {
        json(text).as_obj().cloned().expect("an object")
    }

    fn case(mocks: &[&str]) -> Case {
        Case {
            function: "w::f".into(),
            name: "c".into(),
            mocks: mocks.iter().map(|m| obj(m)).collect(),
            ..Case::default()
        }
    }

    fn refused(mock: &str) -> String {
        match check_mock("c", &json(mock)) {
            Err(FxError::BadRequest(message)) => message,
            other => panic!("{mock}: {other:?}"),
        }
    }

    // ---- the check of a mock

    #[test]
    fn the_mock_refusals_of_the_demo() {
        assert_eq!(
            refused(r#"{"type": "smtp", "host": "a", "port": 25}"#),
            "case `c`: a mock has the type `smtp`. The types are: http, tcp, function, file."
        );
        assert_eq!(
            refused(r#"{"host": "a"}"#),
            "case `c`: a mock has the type `None`. The types are: http, tcp, function, file."
        );
        assert_eq!(
            refused(r#"{"type": "http", "host": "a"}"#),
            "case `c`: a `http` mock has no `port`."
        );
        assert_eq!(
            refused(r#"{"type": "function"}"#),
            "case `c`: a `function` mock has no `function`."
        );
        assert_eq!(
            refused(r#"{"type": "file"}"#),
            "case `c`: a `file` mock has no `path`."
        );
        assert_eq!(
            refused(r#"{"type": "postgres", "host": "pg", "port": 5432}"#),
            "case `c`: a `postgres` object is a fixture of the file, not a mock of a case. Put it in the list `fixtures` of cases.json."
        );
    }

    #[test]
    fn a_mock_that_would_stop_the_run_is_refused() {
        for (mock, why) in [
            ("[]", "a mock must be an object."),
            (
                r#"{"type": "http", "host": 1, "port": 80}"#,
                "the `host` of a `http` mock must be a text.",
            ),
            (
                r#"{"type": "tcp", "host": "a", "port": 0}"#,
                "the `port` of a `tcp` mock must be a port number.",
            ),
            (
                r#"{"type": "tcp", "host": "a", "port": 70000}"#,
                "the `port` of a `tcp` mock must be a port number.",
            ),
            (
                r#"{"type": "http", "host": "a", "port": 80, "request": "GET"}"#,
                "the `request` of a `http` mock must be an object.",
            ),
            (
                r#"{"type": "function", "function": "a::b", "response": 5}"#,
                "the `response` of a `function` mock must be an object.",
            ),
            (
                r#"{"type": "http", "host": "a", "port": 80, "request": {"query": "x=1"}}"#,
                "the `query` of the request of an `http` mock must be an object.",
            ),
            (
                r#"{"type": "http", "host": "a", "port": 80, "response": {"status": 42}}"#,
                "the status `42` of an `http` mock is not an HTTP status.",
            ),
            (
                r#"{"type": "http", "host": "a", "port": 80, "response": {"headers": {"X-A": "a\nb"}}}"#,
                "the header `X-A` has a value that HTTP cannot send.",
            ),
            (
                r#"{"type": "tcp", "host": "a", "port": 1, "response": {"base64": "A"}}"#,
                "the response of a `tcp` mock: `base64` cannot be read",
            ),
            (
                r#"{"type": "function", "function": 3}"#,
                "the `function` of a `function` mock must be a text.",
            ),
            (
                r#"{"type": "file", "path": null}"#,
                "the `path` of a `file` mock must be a text.",
            ),
            // The check does not read these, so they do nothing.
            (
                r#"{"type": "function", "function": "a::b", "repeat": []}"#,
                "a `function` mock has no key `repeat`: its keys are type, function,",
            ),
            (
                r#"{"type": "http", "host": "a", "port": 80, "response": {"stauts": 500}}"#,
                "the `response` of a `http` mock has no key `stauts` (the nearest one is `status`)",
            ),
            (
                r#"{"type": "function", "function": "a::b", "request": {"input": 1}}"#,
                "the `request` of a `function` mock has no key `input`: its keys are payload.",
            ),
            (
                r#"{"type": "file", "path": "/a", "content": "x"}"#,
                "a `file` mock has no key `content`: its keys are type, path, response.",
            ),
        ] {
            let message = refused(mock);
            assert!(
                message.starts_with(&format!("case `c`: {why}")),
                "{mock}: {message}"
            );
        }
    }

    #[test]
    fn a_mock_the_demo_takes_is_taken() {
        for mock in [
            r#"{"type": "http", "host": "Carrier.Mock", "port": "8080", "request": {}, "response": null}"#,
            r#"{"type": "tcp", "host": "c", "port": 6379, "response": {"base64": "K1BP TkcNCg=="}}"#,
            r#"{"type": "function", "function": "a::b", "response": {"error": {}}}"#,
            r#"{"type": "file", "path": "/work/x", "response": {"content": {"a": 1}}}"#,
        ] {
            assert!(check_mock("c", &json(mock)).is_ok(), "{mock}");
        }
    }

    #[test]
    fn a_destination_has_one_type_as_in_the_demo() {
        let cases = [
            case(&[r#"{"type": "http", "host": "B", "port": 80}"#]),
            case(&[
                r#"{"type": "tcp", "host": "a", "port": 1}"#,
                r#"{"type": "http", "host": "b", "port": 80}"#,
                r#"{"type": "function", "function": "x::y"}"#,
            ]),
        ];
        assert_eq!(
            destinations(&cases).expect("one type each"),
            vec![
                (
                    Destination {
                        host: "a".into(),
                        port: 1
                    },
                    Kind::Tcp
                ),
                (
                    Destination {
                        host: "b".into(),
                        port: 80
                    },
                    Kind::Http
                ),
            ]
        );
        let both = [case(&[
            r#"{"type": "http", "host": "a", "port": 1}"#,
            r#"{"type": "tcp", "host": "A", "port": 1}"#,
        ])];
        match destinations(&both) {
            Err(FxError::BadRequest(message)) => assert_eq!(
                message,
                "a:1 has an http mock and a tcp mock. A destination has one type."
            ),
            other => panic!("{other:?}"),
        }
    }

    // ---- matching

    #[test]
    fn python_equality_of_json_values() {
        assert!(py_eq(&json("1"), &json("1.0")));
        assert!(py_eq(&json("true"), &json("1")));
        assert!(py_eq(
            &json("[1, {\"a\": 0}]"),
            &json("[1.0, {\"a\": false}]")
        ));
        assert!(!py_eq(&json("1"), &json("\"1\"")));
        assert!(!py_eq(&json("{\"a\": 1}"), &json("{\"a\": 1, \"b\": 2}")));
        assert!(!py_eq(&json("1.5"), &json("1")));
        assert!(!py_eq(&json("null"), &json("0")));
    }

    #[test]
    fn has_looks_into_objects_and_compares_the_rest() {
        let value =
            json(r#"{"id": "o-1", "filter": {"status": "open", "limit": 5}, "tags": [1, 2]}"#);
        assert!(has(
            Some(&value),
            &json(r#"{"filter": {"status": "open"}}"#)
        ));
        assert!(has(Some(&value), &json(r#"{"tags": [1, 2]}"#)));
        assert!(!has(Some(&value), &json(r#"{"tags": [1]}"#)));
        assert!(!has(
            Some(&value),
            &json(r#"{"filter": {"status": "closed"}}"#)
        ));
        assert!(!has(None, &json("{}")));
        assert!(!has(Some(&json("[]")), &json("{}")));
    }

    #[test]
    fn the_query_keeps_the_last_value_and_blank_ones() {
        assert_eq!(
            Json::from(query_of("a=1&b=&a=2&c&d=x+y%21&&")),
            json(r#"{"a": "2", "b": "", "c": "", "d": "x y!"}"#)
        );
    }

    fn asked<'a>(
        method: &'a str,
        path: &'a str,
        query: &'a str,
        text: &'a str,
        parsed: Option<&'a Json>,
    ) -> Asked<'a> {
        Asked {
            method,
            path,
            query,
            text,
            parsed,
        }
    }

    #[test]
    fn an_http_mock_answers_by_method_path_query_and_body() {
        let mock = obj(
            r#"{"type": "http", "host": "a", "port": 80, "request": {"method": "post", "path": "/v1/s",
                "query": {"service": "express", "n": 2}, "body": {"order": {"id": "o-7"}}}}"#,
        );
        let body = json(r#"{"order": {"id": "o-7", "qty": 1}}"#);
        let text = r#"{"order": {"id": "o-7", "qty": 1}}"#;
        let query = "service=express&n=2&x=1";
        assert!(answers(
            &mock,
            &asked("POST", "/v1/s", query, text, Some(&body))
        ));
        assert!(!answers(
            &mock,
            &asked("GET", "/v1/s", query, text, Some(&body))
        ));
        assert!(!answers(
            &mock,
            &asked("POST", "/v1/t", query, text, Some(&body))
        ));
        assert!(!answers(
            &mock,
            &asked("POST", "/v1/s", "service=express&n=3", text, Some(&body))
        ));
        let other = json(r#"{"order": {"id": "o-8"}}"#);
        assert!(!answers(
            &mock,
            &asked("POST", "/v1/s", query, "", Some(&other))
        ));
        assert!(!answers(
            &mock,
            &asked("POST", "/v1/s", query, "not json", None)
        ));
        // A body that is a text is the text of the request.
        let mock =
            obj(r#"{"type": "http", "host": "a", "port": 80, "request": {"body": "ord_7"}}"#);
        assert!(answers(&mock, &asked("PUT", "/", "", "ord_7", None)));
        assert!(!answers(&mock, &asked("PUT", "/", "", "ord_8", None)));
        // No request: any request with a method in capitals, as `upper()` checks.
        let mock = obj(r#"{"type": "http", "host": "a", "port": 80}"#);
        assert!(answers(&mock, &asked("DELETE", "/x", "", "", None)));
        assert!(!answers(&mock, &asked("delete", "/x", "", "", None)));
    }

    // ---- function and file mocks

    #[test]
    fn a_mock_answers_with_the_id_of_the_caller() {
        let mock = |response: &str| {
            obj(&format!(
                r#"{{"type": "function", "function": "a::b", "response": {response}}}"#
            ))
        };
        let plain = mock(r#"{"result": {"caller_id": "stays"}}"#);
        let places = mock(
            r#"{"result": {"workers": [{"id": "x"}], "of": {}}, "caller_id": ["/workers/0/id", "/of/id"]}"#,
        );
        assert!(
            FunctionMocks::of(std::slice::from_ref(&plain))
                .with_caller("c-1")
                .is_none()
        );
        let mocks = FunctionMocks::of(&[plain, places]);
        let as_given = json!({ "workers": [{ "id": "x" }], "of": {} });
        assert_eq!(mocks.mocks[1]["response"], json!({ "result": as_given }));
        let given = mocks.with_caller("c-1").expect("a place");
        assert_eq!(given.mocks[0], mocks.mocks[0]);
        let with_id = json!({ "workers": [{ "id": "c-1" }], "of": { "id": "c-1" } });
        assert_eq!(given.mocks[1]["response"], json!({ "result": with_id }));
        assert_eq!(given.case_index(1), Some(1));

        for (response, why) in [
            (
                r#"{"result": {}, "caller_id": "/id"}"#,
                "a list of JSON pointers",
            ),
            (
                r#"{"result": {}, "caller_id": []}"#,
                "a list of JSON pointers",
            ),
            (
                r#"{"result": {}, "caller_id": ["id"]}"#,
                "a list of JSON pointers",
            ),
            (
                r#"{"result": {}, "caller_id": ["/worker/id"]}"#,
                "goes to `/worker/id`",
            ),
            (r#"{"result": "x", "caller_id": [""]}"#, "goes to ``"),
            (
                r#"{"error": {"code": "X"}, "caller_id": ["/id"]}"#,
                "goes to `/id`",
            ),
        ] {
            let refused = check("the mock", &Json::Object(mock(response)));
            let refused = refused.expect_err(response).to_string();
            assert!(refused.contains(why), "{response}: {refused}");
        }
        let of_peer = r#"{"type": "function", "function": "a::b", "host": "h", "port": 1,
                          "response": {"result": {}, "caller_id": ["/id"]}}"#;
        let refused = check("the mock", &Json::Object(obj(of_peer))).expect_err("a peer");
        assert!(
            refused.to_string().contains("no caller of a case is there"),
            "{refused}"
        );
    }

    #[test]
    fn function_mocks_have_the_form_of_engine_calls_set() {
        let given = [
            obj(
                r#"{"type": "file", "path": "/work/a.json", "response": {"content": {"sku": "tea"}}}"#,
            ),
            obj(
                r#"{"type": "function", "function": "stock::reserve", "request": {"payload": {"sku": "tea"}, "x": 1},
                    "response": {"result": {"reserved": 2}}}"#,
            ),
            obj(r#"{"type": "tcp", "host": "pg", "port": 5432}"#),
            obj(r#"{"type": "function", "function": "stock::reserve",
                    "response": {"error": {"code": "OUT_OF_STOCK", "message": "no tea"}}}"#),
            obj(
                r#"{"type": "function", "function": "a::b", "request": {"payload": null}, "response": {"error": {"code": 7}}}"#,
            ),
            obj(r#"{"type": "function", "function": "a::c", "request": {}}"#),
        ];
        let mocks = FunctionMocks::of(&given);
        // The engine's `CallMock`: no other key, one of `result` and `error`.
        assert_eq!(
            mocks.set_request(),
            json!({ "mocks": [
                { "function_id": "stock::reserve", "request": { "payload": { "sku": "tea" } },
                  "response": { "result": { "reserved": 2 } } },
                { "function_id": "stock::reserve",
                  "response": { "error": { "code": "OUT_OF_STOCK", "message": "no tea" } } },
                { "function_id": "a::b", "request": { "payload": null },
                  "response": { "error": { "code": "MOCK", "message": "an error of a mock" } } },
                { "function_id": "a::c", "response": { "result": null } },
            ] })
        );
        assert_eq!(mocks.case_index(0), Some(1));
        assert_eq!(mocks.case_index(1), Some(3));
        assert_eq!(mocks.case_index(3), Some(5));
        assert_eq!(mocks.case_index(4), None);
        assert_eq!(FunctionMocks::of(&[]).set_request(), json!({ "mocks": [] }));
    }

    /// The first mock that matches answers: a mock of the case is before each one of the run. A call
    /// that the ones of a step answered can be read in the next step.
    #[test]
    fn the_mocks_of_a_run_are_after_the_ones_of_the_case() {
        let mock = |id: &str, more: &str| {
            obj(&format!(
                r#"{{"type": "function", "function": "{id}"{more}}}"#
            ))
        };
        let of_run = [
            mock("a::x", ""),
            mock("a::y", ""),
            mock("a::z", r#", "host": "p", "port": 1"#),
        ];
        let case = [mock("a::y", r#", "response": {"result": 1}"#)];
        let first = FunctionMocks::of(&case).and_run(&of_run);
        let ids: Vec<_> = first
            .mocks
            .iter()
            .map(|mock| &mock["function_id"])
            .collect();
        assert_eq!(ids, ["a::y", "a::x", "a::y"]);
        let places: Vec<_> = (0..4).map(|at| first.place(at)).collect();
        let (of_case, of_run_at) = (Some(Place::Case(0)), |at| Some(Place::Run(at)));
        assert_eq!(places, [of_case, of_run_at(0), of_run_at(1), None]);
        assert_eq!((first.case_index(0), first.case_index(1)), (Some(0), None));

        let next = FunctionMocks::default().and_run(&of_run);
        let carried = |mut at: usize| {
            first.carry(&mut at, &next);
            next.place(at)
        };
        assert_eq!(
            [0, 1, 2, 3].map(carried),
            [None, of_run_at(0), of_run_at(1), None]
        );
    }

    #[test]
    fn a_mock_of_a_run_is_a_function_mock() {
        let of = |text: &str| check_run_mock(&serde_json::from_str(text).expect("JSON"));
        of(r#"{"type": "function", "function": "a::b"}"#).expect("a mock");
        for (mock, why) in [
            (
                r#"{"type": "http", "host": "api", "port": 80}"#,
                "the `mocks` of the run: a mock of a run is a `function` mock. Put the `http` mock \
                 in the `mocks` of its cases.",
            ),
            (
                r#"{"type": "function"}"#,
                "the `mocks` of the run: a `function` mock has no `function`.",
            ),
            (
                r#"{"type": "function", "function": "a::b", "response": {"error": {"code": "NO"}}}"#,
                "the `mocks` of the run: a mock of a run cannot answer with an `error`. Put this \
                 mock in the `mocks` of the cases that need the error.",
            ),
        ] {
            assert_eq!(of(mock).expect_err(mock).to_string(), why);
        }
    }

    #[test]
    fn a_file_mock_is_its_text_or_its_json() {
        let given = [
            obj(
                r#"{"type": "file", "path": "/work/a.json", "response": {"content": {"sku": "tea", "qty": 2}}}"#,
            ),
            obj(r#"{"type": "function", "function": "a::b"}"#),
            obj(r#"{"type": "file", "path": "/work/b.txt", "response": {"content": "héllo"}}"#),
            obj(r#"{"type": "file", "path": "/work/c"}"#),
        ];
        assert_eq!(
            file_mocks(&given),
            vec![
                FileMock {
                    path: "/work/a.json".into(),
                    content: br#"{"sku": "tea", "qty": 2}"#.to_vec()
                },
                FileMock {
                    path: "/work/b.txt".into(),
                    content: "héllo".as_bytes().to_vec()
                },
                FileMock {
                    path: "/work/c".into(),
                    content: vec![]
                },
            ]
        );
    }

    #[test]
    fn tcp_data_is_a_text_or_base64() {
        assert_eq!(
            data_of(&obj(r#"{"data": "+PONG\r\n"}"#)),
            Ok(b"+PONG\r\n".to_vec())
        );
        assert_eq!(data_of(&obj(r#"{"base64": "AAEC"}"#)), Ok(vec![0, 1, 2]));
        assert_eq!(data_of(&obj(r#"{"base64": "AA\nEC"}"#)), Ok(vec![0, 1, 2]));
        assert_eq!(data_of(&obj(r#"{"data": 12}"#)), Ok(b"12".to_vec()));
        assert_eq!(data_of(&Obj::new()), Ok(vec![]));
    }

    // ---- the listeners

    async fn start(mocks: &[&str]) -> Mocks {
        let cases = [case(mocks)];
        let listeners = Mocks::start(destinations(&cases).expect("destinations"))
            .await
            .expect("listeners");
        listeners.give(&cases[0].mocks);
        listeners
    }

    fn port(mocks: &Mocks, host: &str) -> u16 {
        mocks
            .listeners()
            .iter()
            .find(|l| l.destination.host == host)
            .expect("a listener")
            .to_port
    }

    /// Sends `bytes`, closes the side of the client, and reads until the listener closes.
    async fn exchange(port: u16, bytes: &[u8]) -> Vec<u8> {
        let mut stream = TcpStream::connect(("127.0.0.1", port))
            .await
            .expect("connect");
        // The listener can close first (a TLS start): then a write fails.
        let _ = stream.write_all(bytes).await;
        let _ = stream.shutdown().await;
        let mut out = Vec::new();
        let _ = tokio::time::timeout(Duration::from_secs(10), stream.read_to_end(&mut out)).await;
        out
    }

    fn http(method: &str, target: &str, body: &str) -> Vec<u8> {
        format!(
            "{method} {target} HTTP/1.1\r\nHost: carrier.mock:8080\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )
        .into_bytes()
    }

    const CARRIER: &str = r#"{"type": "http", "host": "Carrier.Mock", "port": 8080,
        "request": {"method": "POST", "path": "/v1/shipments", "query": {"service": "express"}, "body": {"id": "o-7"}},
        "response": {"status": 201, "headers": {"X-Carrier": "mock"}, "body": {"tracking": "trk_7", "note": "—"}}}"#;

    #[tokio::test]
    async fn an_http_mock_answers_with_its_status_headers_and_json_body() {
        let mocks = start(&[r#"{"type": "tcp", "host": "pg", "port": 5432}"#, CARRIER]).await;
        let answer = exchange(
            port(&mocks, "carrier.mock"),
            &http(
                "POST",
                "/v1/shipments?service=express",
                r#"{"id": "o-7", "qty": 2}"#,
            ),
        )
        .await;
        let answer = String::from_utf8(answer).expect("text");
        let (head, body) = answer.split_once("\r\n\r\n").expect("a head");
        assert!(head.starts_with("HTTP/1.1 201 Created\r\n"), "{head}");
        assert!(
            head.contains("\r\nContent-Type: application/json\r\n"),
            "{head}"
        );
        assert!(head.contains("\r\nX-Carrier: mock\r\n"), "{head}");
        assert!(
            head.contains(&format!("\r\nContent-Length: {}", body.len())),
            "{head}"
        );
        // `json.dumps`: Python's separators, and `\uXXXX` for non-ASCII.
        assert_eq!(body, "{\"tracking\": \"trk_7\", \"note\": \"\\u2014\"}");
        let taken = mocks.taken();
        assert_eq!(
            taken.requests,
            vec![Request {
                kind: "http".into(),
                host: "carrier.mock".into(),
                port: 8080,
                method: Some("POST".into()),
                path: Some("/v1/shipments".into()),
                query: Some("service=express".into()),
                status: Some(201),
                mock: Some(1),
                ..Request::default()
            }]
        );
        assert_eq!(taken.used, BTreeSet::from([1]));
    }

    #[tokio::test]
    async fn an_http_mock_with_a_text_body_and_a_content_type_of_its_own() {
        let mocks = start(&[
            r#"{"type": "http", "host": "a", "port": 80, "response": {"status": 500,
                "headers": {"content-type": "text/csv"}, "body": "the carrier is down"}}"#,
        ])
        .await;
        let answer = String::from_utf8(exchange(port(&mocks, "a"), &http("GET", "/", "")).await)
            .expect("text");
        assert!(
            answer.starts_with("HTTP/1.1 500 Internal Server Error\r\n"),
            "{answer}"
        );
        // The mock's header replaces the default one, in any letter case.
        assert!(
            answer.contains("\r\nContent-Type: text/csv\r\n"),
            "{answer}"
        );
        assert!(!answer.contains("text/plain"), "{answer}");
        assert!(answer.ends_with("\r\n\r\nthe carrier is down"), "{answer}");
    }

    #[tokio::test]
    async fn an_http_request_no_mock_answers_closes_with_no_answer_as_the_demo() {
        let mocks = start(&[CARRIER]).await;
        let to = port(&mocks, "carrier.mock");
        // The wrong path, then the wrong body.
        assert!(
            exchange(to, &http("POST", "/v2?service=express", r#"{"id": "o-7"}"#))
                .await
                .is_empty()
        );
        assert!(
            exchange(
                to,
                &http("POST", "/v1/shipments?service=express", r#"{"id": "o-8"}"#)
            )
            .await
            .is_empty()
        );
        let taken = mocks.taken();
        assert_eq!(taken.requests.len(), 2);
        assert!(
            taken
                .requests
                .iter()
                .all(|r| r.mock.is_none() && r.status.is_none())
        );
        assert_eq!(taken.requests[0].path.as_deref(), Some("/v2"));
        assert!(taken.used.is_empty());
    }

    #[test]
    fn a_tcp_mock_answers_when_no_mock_before_it_can_still_match() {
        let asked: [&[u8]; 3] = [b"PING", b"STATUS", b"PI"];
        assert_eq!(choose(&asked, b""), Choice::Wait);
        assert_eq!(choose(&asked, b"PI"), Choice::Wait);
        assert_eq!(choose(&asked, b"PING"), Choice::Answer(0));
        assert_eq!(choose(&asked, b"PINGPONG"), Choice::Answer(0));
        // `PING` cannot match any more; `STATUS` was never a match.
        assert_eq!(choose(&asked, b"PIX"), Choice::Answer(2));
        assert_eq!(choose(&asked, b"ST"), Choice::Wait);
        assert_eq!(choose(&asked, b"STATUS"), Choice::Answer(1));
        assert_eq!(choose(&asked, b"X"), Choice::None);
        // A mock with no request answers at once when it comes first.
        assert_eq!(choose(&[b"", b"PING"], b""), Choice::Answer(0));
        assert_eq!(choose(&[], b""), Choice::None);
    }

    #[tokio::test]
    async fn a_tcp_client_that_waits_for_its_answer_gets_it_at_once() {
        let mocks = start(&[
            r#"{"type": "tcp", "host": "db", "port": 6379, "request": {"data": "PING"}, "response": {"data": "PONG"}}"#,
            r#"{"type": "tcp", "host": "db", "port": 6379, "request": {"data": "STATUS"}, "response": {"data": "UP"}}"#,
        ])
        .await;
        let mut stream = TcpStream::connect(("127.0.0.1", port(&mocks, "db")))
            .await
            .expect("connect");
        stream.write_all(b"PING").await.expect("ping");
        // Well before the wait of the listener for more bytes (3 s).
        let mut answer = [0u8; 4];
        tokio::time::timeout(Duration::from_secs(1), stream.read_exact(&mut answer))
            .await
            .expect("an answer in time")
            .expect("read");
        assert_eq!(&answer, b"PONG");
        drop(stream);
    }

    #[tokio::test]
    async fn a_request_whose_body_ends_in_the_next_run_is_dropped() {
        let mocks = start(&[CARRIER]).await;
        let mut stream = TcpStream::connect(("127.0.0.1", port(&mocks, "carrier.mock")))
            .await
            .expect("connect");
        let request = http("POST", "/v1/shipments?service=express", r#"{"id": "o-7"}"#);
        let (head, rest) = request.split_at(request.len() - 3);
        stream.write_all(head).await.expect("head");
        // The listener has the head; the next run, with a mock that matches, starts.
        tokio::time::sleep(Duration::from_millis(300)).await;
        mocks.give(&case(&[CARRIER]).mocks);
        stream.write_all(rest).await.expect("rest");
        let _ = stream.shutdown().await;
        let mut out = Vec::new();
        let _ = tokio::time::timeout(Duration::from_secs(10), stream.read_to_end(&mut out)).await;
        assert!(out.is_empty(), "{}", String::from_utf8_lossy(&out));
        let taken = mocks.taken();
        assert!(taken.requests.is_empty(), "{:?}", taken.requests);
        assert!(taken.used.is_empty());
    }

    #[tokio::test]
    async fn a_tcp_request_that_ends_in_the_next_run_gets_no_answer() {
        let ping = r#"{"type": "tcp", "host": "db", "port": 6379, "request": {"data": "PING"}, "response": {"data": "PONG"}}"#;
        let mocks = start(&[ping]).await;
        let mut stream = TcpStream::connect(("127.0.0.1", port(&mocks, "db")))
            .await
            .expect("connect");
        stream.write_all(b"PI").await.expect("head");
        // The listener waits for more; the next run, with the same mock, starts.
        tokio::time::sleep(Duration::from_millis(300)).await;
        mocks.give(&case(&[ping]).mocks);
        stream.write_all(b"NG").await.expect("rest");
        let _ = stream.shutdown().await;
        let mut out = Vec::new();
        let _ = tokio::time::timeout(Duration::from_secs(10), stream.read_to_end(&mut out)).await;
        assert!(out.is_empty(), "{}", String::from_utf8_lossy(&out));
        let taken = mocks.taken();
        assert!(taken.requests.is_empty(), "{:?}", taken.requests);
        assert!(taken.used.is_empty());
    }

    /// A connection of one run does not carry what the next run sends: the record of the next
    /// run would not show it.
    #[tokio::test]
    async fn a_connection_that_is_open_closes_when_its_run_ends() {
        let pg = r#"{"type": "tcp", "host": "pg", "port": 5432, "response": {"data": "R"}}"#;
        let mocks = start(&[pg, CARRIER]).await;
        let open = |host: &str| TcpStream::connect(("127.0.0.1", port(&mocks, host)));
        // A pool that has its answer, and an http request with a body that has no end yet.
        let mut pool = open("pg").await.expect("connect");
        let mut byte = [0u8; 1];
        pool.read_exact(&mut byte).await.expect("the answer");
        let mut upload = open("carrier.mock").await.expect("connect");
        let request = http("POST", "/v1/shipments?service=express", r#"{"id": "o-7"}"#);
        let head = &request[..request.len() - 3];
        upload.write_all(head).await.expect("head");
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(mocks.taken().requests.len(), 1, "the pool of the first run");

        mocks.give(&case(&[pg]).mocks);
        for (name, mut stream) in [("pool", pool), ("upload", upload)] {
            let _ = stream.write_all(b"DELETE FROM orders").await;
            let read = tokio::time::timeout(Duration::from_secs(1), stream.read(&mut byte)).await;
            assert!(matches!(read, Ok(Ok(0) | Err(_))), "{name}: {read:?}");
        }
        assert_eq!(mocks.taken(), Taken::default());

        // The next use connects again, and the record of its run has it.
        mocks.give(&case(&[pg]).mocks);
        let mut pool = open("pg").await.expect("connect");
        pool.read_exact(&mut byte).await.expect("the answer");
        assert_eq!(mocks.taken().requests.len(), 1);
    }

    const PG: &str = r#"{"type": "tcp", "host": "pg", "port": 5432, "response": {"data": "R"}}"#;

    fn shipment() -> Vec<u8> {
        http("POST", "/v1/shipments?service=express", r#"{"id": "o-7"}"#)
    }

    /// A worker that connects again between two runs gets no answer: no record would have it.
    #[tokio::test]
    async fn between_two_runs_a_listener_answers_nothing() {
        let mocks = start(&[PG, CARRIER]).await;
        let (pg, carrier) = (port(&mocks, "pg"), port(&mocks, "carrier.mock"));
        assert_eq!(exchange(pg, b"").await, b"R");
        let first = mocks.taken();
        assert_eq!(first.requests.len(), 1);

        assert_eq!(exchange(pg, b"").await, b"", "tcp");
        assert_eq!(exchange(carrier, &shipment()).await, b"", "http");
        assert_eq!(mocks.taken(), first);

        // The pool connects again on its next use, and the record of that run has it.
        mocks.give(&case(&[PG, CARRIER]).mocks);
        assert_eq!(exchange(pg, b"").await, b"R");
        assert!(
            exchange(carrier, &shipment())
                .await
                .starts_with(b"HTTP/1.1 201 ")
        );
        let next = mocks.taken();
        assert_eq!(next.requests.len(), 2);
        assert_eq!(next.used, BTreeSet::from([0, 1]));
    }

    // ---- the orders of a connection and the end of its run, forced with `At`

    /// A client in its own thread: it connects, sends `bytes`, and gives what it reads first.
    fn client(port: u16, bytes: Vec<u8>) -> mpsc::Receiver<Vec<u8>> {
        use std::io::{Read, Write};
        let (out, answer) = mpsc::channel();
        std::thread::spawn(move || {
            let mut stream = std::net::TcpStream::connect(("127.0.0.1", port)).expect("connect");
            let _ = stream.write_all(&bytes);
            let mut buffer = [0u8; 4096];
            let read = stream.read(&mut buffer).unwrap_or(0);
            let _ = out.send(buffer[..read].to_vec());
        });
        answer
    }

    fn hook(mocks: &Mocks, hook: impl Fn(At) + Send + Sync + 'static) {
        assert!(mocks.shared.hook.set(Box::new(hook)).is_ok(), "one hook");
    }

    const LONG: Duration = Duration::from_secs(10);

    /// A connection that the listener has, and that is not in a run yet, waits for the change of
    /// the run: it cannot get an answer of the run that ends, whose record is gone.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn no_connection_enters_a_run_while_it_changes() {
        let mocks = start(&[PG]).await;
        let (has, connection) = mpsc::channel();
        let (go, wait) = mpsc::channel();
        let answer = Arc::new(Mutex::new(None::<mpsc::Receiver<Vec<u8>>>));
        let early = Arc::new(Mutex::new(None));
        let (wait, client_answer, seen) = (Mutex::new(wait), answer.clone(), early.clone());
        hook(&mocks, move |at| match at {
            At::Enter => {
                has.send(()).expect("the test");
                wait.lock().expect("go").recv().expect("go");
            }
            // Only the change of `give`: the client is there, and the listener goes on now.
            At::Change if go.send(()).is_ok() => {
                if let Some(answer) = &*client_answer.lock().expect("answer") {
                    *seen.lock().expect("early") =
                        answer.recv_timeout(Duration::from_millis(100)).ok();
                }
            }
            _ => {}
        });
        *answer.lock().expect("answer") = Some(client(port(&mocks, "pg"), Vec::new()));
        connection.recv_timeout(LONG).expect("a connection");
        mocks.give(&case(&[PG]).mocks);
        assert_eq!(
            *early.lock().expect("early"),
            None,
            "an answer in the change"
        );
        let answer = answer.lock().expect("answer").take().expect("a client");
        assert_eq!(answer.recv_timeout(LONG).expect("an answer"), b"R");
        assert_eq!(mocks.taken().requests.len(), 1, "the record of the answer");
    }

    /// The run ends while the listener reads a request (`at`). What the worker gets, and the
    /// record of the run.
    async fn ends_at(at: At, host: &str, bytes: Vec<u8>) -> (Vec<u8>, Taken) {
        let mocks = start(&[PG, CARRIER]).await;
        let (is_there, there) = mpsc::channel();
        let (go, wait) = mpsc::channel();
        let wait = Mutex::new(wait);
        hook(&mocks, move |now| {
            if now == at {
                is_there.send(()).expect("the test");
                wait.lock().expect("go").recv().expect("go");
            }
        });
        let answer = client(port(&mocks, host), bytes);
        there.recv_timeout(LONG).expect("the listener");
        let taken = mocks.taken();
        go.send(()).expect("the listener");
        (answer.recv_timeout(LONG).expect("the client"), taken)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_request_that_is_read_when_its_run_ends_gets_no_answer() {
        for (host, bytes) in [("pg", Vec::new()), ("carrier.mock", shipment())] {
            let (answer, taken) = ends_at(At::Record, host, bytes.clone()).await;
            assert_eq!(answer, b"", "{host}: an answer with no record");
            assert_eq!(taken, Taken::default(), "{host}");

            // The record has it, with no mock: it got no answer.
            let (answer, taken) = ends_at(At::Answer, host, bytes).await;
            assert_eq!(
                answer, b"",
                "{host}: an answer that the record does not have"
            );
            assert_eq!(taken.requests.len(), 1, "{host}");
            assert_eq!(taken.requests[0].mock, None, "{host}");
            assert!(taken.used.is_empty(), "{host}");
        }
    }

    #[tokio::test]
    async fn a_tls_start_is_recorded_and_closed_as_the_demo() {
        let mocks = start(&[CARRIER]).await;
        // The first bytes of a TLS 1.0 ClientHello record.
        let hello = [0x16, 0x03, 0x01, 0x00, 0x05, 1, 2, 3, 4, 5];
        assert!(
            exchange(port(&mocks, "carrier.mock"), &hello)
                .await
                .is_empty()
        );
        assert_eq!(
            mocks.taken().requests,
            vec![Request {
                kind: "http".into(),
                host: "carrier.mock".into(),
                port: 8080,
                tls: true,
                ..Request::default()
            }]
        );
    }

    #[tokio::test]
    async fn a_tcp_mock_answers_what_starts_with_its_request() {
        let mocks = start(&[
            r#"{"type": "tcp", "host": "cache", "port": 6379, "request": {"data": "PING\r\n"}, "response": {"data": "+PONG\r\n"}}"#,
        ])
        .await;
        let to = port(&mocks, "cache");
        assert_eq!(exchange(to, b"PING\r\nmore").await, b"+PONG\r\n");
        // What the worker sends does not start with the request: no answer.
        assert!(exchange(to, b"QUIT\r\n").await.is_empty());
        let taken = mocks.taken();
        let tcp = |mock: Option<usize>, sent: u64| Request {
            kind: "tcp".into(),
            host: "cache".into(),
            port: 6379,
            mock,
            sent: Some(sent),
            ..Request::default()
        };
        assert_eq!(taken.requests, vec![tcp(Some(0), 7), tcp(None, 0)]);
        assert_eq!(taken.used, BTreeSet::from([0]));
    }

    #[tokio::test]
    async fn a_tcp_mock_with_no_data_accepts_and_sends_nothing() {
        let mocks = start(&[r#"{"type": "tcp", "host": "pg", "port": 5432}"#]).await;
        let mut stream = TcpStream::connect(("127.0.0.1", port(&mocks, "pg")))
            .await
            .expect("connect");
        stream.write_all(b"\0\0\0\x08").await.expect("send");
        stream.shutdown().await.expect("close");
        let mut out = Vec::new();
        stream.read_to_end(&mut out).await.expect("read");
        assert!(out.is_empty());
        let request = &mocks.taken().requests[0];
        assert_eq!((request.mock, request.sent), (Some(0), Some(0)));
    }

    #[tokio::test]
    async fn the_forwards_are_the_destinations_of_the_run_and_give_resets_the_record() {
        let cases = [
            case(&[r#"{"type": "tcp", "host": "pg", "port": 5432}"#, CARRIER]),
            case(&[r#"{"type": "function", "function": "a::b"}"#]),
        ];
        let mocks = Mocks::start(destinations(&cases).expect("destinations"))
            .await
            .expect("listeners");
        assert_eq!(mocks.listeners().len(), 2);
        assert!(mocks.forwards().is_empty(), "no run yet");
        mocks.give(&cases[0].mocks);
        assert_eq!(
            mocks.forwards(),
            vec![
                NetworkForward {
                    name: "carrier.mock".into(),
                    port: 8080,
                    to_port: port(&mocks, "carrier.mock")
                },
                NetworkForward {
                    name: "pg".into(),
                    port: 5432,
                    to_port: port(&mocks, "pg")
                },
            ]
        );
        exchange(port(&mocks, "pg"), b"x").await;
        assert_eq!(mocks.taken().requests.len(), 1);
        mocks.give(&cases[1].mocks);
        assert!(mocks.forwards().is_empty());
        assert_eq!(mocks.taken(), Taken::default());
        assert_eq!(mocks.function_mocks().case_index(0), Some(0));
        // A connection with no mock of the run gets no answer.
        mocks.give(&cases[1].mocks);
        assert!(
            exchange(
                port(&mocks, "carrier.mock"),
                &http("POST", "/v1/shipments", "")
            )
            .await
            .is_empty()
        );
        assert_eq!(mocks.taken().requests[0].mock, None);
    }

    #[tokio::test]
    async fn the_listeners_stop_when_the_mocks_drop() {
        let mocks = start(&[r#"{"type": "tcp", "host": "pg", "port": 5432}"#]).await;
        let to = port(&mocks, "pg");
        drop(mocks);
        let mut closed = false;
        for _ in 0..50 {
            if TcpStream::connect(("127.0.0.1", to)).await.is_err() {
                closed = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(closed, "the port {to} still listens");
    }
}
