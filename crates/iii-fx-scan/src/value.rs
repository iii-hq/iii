// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The values in a type definition, and what an effect type means.

use std::collections::HashMap;
use std::sync::LazyLock;

use anyhow::{Result, anyhow, bail};
use regex::Regex;
use serde::de::{self, MapAccess, SeqAccess, Visitor};
use serde::ser::{Error as _, SerializeMap, SerializeSeq};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::tree::{N, last_name, last_part, python_int, squeeze, strip, text, unquote};

/// A value in a type definition.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Value {
    /// A text: `"pg.internal"`.
    Text(String),
    /// A number: `5432`. Its range is the range of i64 and of u64.
    Int(i128),
    /// Another type, by its name: `Pg`. JSON `["ref", "Pg"]`.
    Ref(String),
    /// The address of a host: `fixed` (host, port), `env` or `config` (key,
    /// default). JSON `["fixed", "pg.internal", 5432]`.
    Address {
        kind: String,
        parts: Vec<Option<Value>>,
    },
}

impl Serialize for Value {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Value::Text(text) => serializer.serialize_str(text),
            Value::Int(number) => match u64::try_from(*number) {
                Ok(positive) => serializer.serialize_u64(positive),
                Err(_) => serializer.serialize_i64(
                    i64::try_from(*number)
                        .map_err(|_| S::Error::custom("an integer out of range"))?,
                ),
            },
            Value::Ref(name) => {
                let mut seq = serializer.serialize_seq(Some(2))?;
                seq.serialize_element("ref")?;
                seq.serialize_element(name)?;
                seq.end()
            }
            Value::Address { kind, parts } => {
                let mut seq = serializer.serialize_seq(Some(parts.len() + 1))?;
                seq.serialize_element(kind)?;
                for part in parts {
                    seq.serialize_element(part)?;
                }
                seq.end()
            }
        }
    }
}

impl<'de> Deserialize<'de> for Value {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_any(ValueVisitor)
    }
}

struct ValueVisitor;

impl<'de> Visitor<'de> for ValueVisitor {
    type Value = Value;

    fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("a text, an integer, or an array of a ref or an address")
    }

    fn visit_str<E: de::Error>(self, text: &str) -> Result<Value, E> {
        Ok(Value::Text(text.to_string()))
    }

    fn visit_i64<E: de::Error>(self, number: i64) -> Result<Value, E> {
        Ok(Value::Int(number.into()))
    }

    fn visit_u64<E: de::Error>(self, number: u64) -> Result<Value, E> {
        Ok(Value::Int(number.into()))
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Value, A::Error> {
        let kind: String = seq
            .next_element()?
            .ok_or_else(|| de::Error::custom("an empty array"))?;
        let mut parts: Vec<Option<Value>> = Vec::new();
        while let Some(part) = seq.next_element()? {
            parts.push(part);
        }
        // `["ref", "Pg"]`: an address kind is never "ref".
        if kind == "ref"
            && let [Some(Value::Text(name))] = parts.as_slice()
        {
            return Ok(Value::Ref(name.clone()));
        }
        Ok(Value::Address { kind, parts })
    }
}

/// What an effect type means, as `{"kind": "write", "table": "orders", "host": ..}`,
/// with its keys in the order of the reference scanner.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Effect(pub Vec<(String, Option<Value>)>);

impl Effect {
    pub fn get(&self, key: &str) -> Option<&Value> {
        self.0
            .iter()
            .find(|(k, _)| k == key)
            .and_then(|(_, v)| v.as_ref())
    }
}

impl Serialize for Effect {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(self.0.len()))?;
        for (key, value) in &self.0 {
            map.serialize_entry(key, value)?;
        }
        map.end()
    }
}

impl<'de> Deserialize<'de> for Effect {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct EffectVisitor;

        impl<'de> Visitor<'de> for EffectVisitor {
            type Value = Effect;

            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("an object")
            }

            // The keys stay in the order of the text.
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Effect, A::Error> {
                let mut out = Vec::new();
                while let Some((key, value)) = map.next_entry::<String, Option<Value>>()? {
                    out.push((key, value));
                }
                Ok(Effect(out))
            }
        }

        deserializer.deserialize_map(EffectVisitor)
    }
}

/// A Python dict of text keys: the order of the first write, and the last value.
pub(crate) type Dict = Vec<(String, Option<Value>)>;

pub(crate) fn dict_set(dict: &mut Dict, key: &str, value: Option<Value>) {
    match dict.iter_mut().find(|(k, _)| k == key) {
        Some(entry) => entry.1 = value,
        None => dict.push((key.to_string(), value)),
    }
}

fn dict_get<'d>(dict: &'d Dict, key: &str) -> Option<&'d Option<Value>> {
    dict.iter().find(|(k, _)| k == key).map(|(_, v)| v)
}

fn text_value(text: &str) -> Option<Value> {
    Some(Value::Text(text.to_string()))
}

/// A kind of thing that an effect type can name, or the address of a host. The
/// values of another definition (`type Ratio = Promise<1.5>`) are not read.
pub(crate) fn effect_kind(kind: &str) -> bool {
    matches!(
        kind,
        "Host" | "Table" | "Folder" | "File" | "Memory" | "Function" | "Fn"
    ) || address_parts(kind).is_some()
}

/// A field that the effect of a definition reads (see `meaning`). The other
/// fields of a class or a struct are not read: `MAX = 18446744073709551616`
/// in a host does not stop the scan.
pub(crate) fn effect_field(kind: &str, key: &str) -> bool {
    let used: &[&str] = match kind {
        "Host" => &["address"],
        "Table" => &["store", "name", "table"],
        "Folder" | "File" => &["path"],
        "Memory" => &["name"],
        "Function" | "Fn" => &["id"],
        _ => &[],
    };
    used.contains(&key.to_lowercase().as_str())
}

// The address of a host, and the parts of it in their order.
fn address_parts(kind: &str) -> Option<[&'static str; 2]> {
    match kind {
        "Fixed" => Some(["host", "port"]),
        "Env" | "Config" => Some(["key", "default"]),
        _ => None,
    }
}

// A path that does not change: Rust `Location::Fixed { path }`, Go `fx.FixedPath{Path: ..}`.
const FIXED_PATHS: [&str; 2] = ["Location::Fixed", "FixedPath"];

// Rust: Pg::ADDRESS is the address of the host Pg. Python's `$` also matches before a last newline.
static OF_HOST: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(\w+)(?: as [\w:]+>)?::ADDRESS\n?\z").expect("a valid regex"));

/// A key of the parts of an address: a name, or a place.
#[derive(PartialEq)]
enum Part {
    Name(String),
    At(usize),
}

/// The address that a node gives to a host, or the path that it gives to a folder or a file. Or None.
///
/// An address is ("fixed", host, port), ("env", key, default) or ("config", key, default).
/// The default is None when the type has none. A fixed path is the path, as a text.
fn address_in(node: N) -> Result<Option<Value>> {
    // The node that gives an address, in each grammar: the field of its name, and the field of its parts.
    let (name, body) = match node.kind() {
        "generic_type" => ("name", "type_arguments"), // TypeScript: Env<'KEY'>
        "call" => ("function", "arguments"),          // Python: Fixed("pg.internal", 5432)
        "composite_literal" => ("type", "body"), // Go: fx.Fixed{Host: "pg.internal", Port: 5432}
        "struct_expression" => ("name", "body"), // Rust: Address::Fixed { host: "pg.internal", port: 5432 }
        _ => return Ok(None),
    };
    let (name, body) = (node.field(name), node.field(body));
    let full = text(name).replace(' ', "").replace('.', "::");
    let kind = last_part(&full, "::");
    let fixed_path = FIXED_PATHS
        .iter()
        .any(|form| full == *form || full.ends_with(&format!("::{form}")));
    let parts = address_parts(kind);
    if parts.is_none() && !fixed_path {
        return Ok(None);
    }
    // The value of each part, by its name or by its place.
    let mut given: Vec<(Part, Option<Value>)> = Vec::new();
    let items = body
        .map(|b| b.named_without(&["comment"]))
        .unwrap_or_default();
    for (at, item) in items.into_iter().enumerate() {
        let named = item.named();
        let (key, value) = if item.is(&["keyword_argument", "keyed_element", "field_initializer"])
            && named.len() == 2
        {
            (
                Part::Name(named[0].text().to_lowercase()),
                value_of(Some(named[1]))?,
            )
        } else {
            (Part::At(at), value_of(Some(item))?)
        };
        match given.iter_mut().find(|(k, _)| *k == key) {
            Some(entry) => entry.1 = value,
            None => given.push((key, value)),
        }
    }
    // `given.get(name, given.get(at))`: a part given by its name, even None, comes first.
    let get = |name: &str, at: usize| -> Option<Value> {
        let by_name = given
            .iter()
            .find(|(k, _)| *k == Part::Name(name.to_string()));
        match by_name {
            Some((_, value)) => value.clone(),
            None => given
                .iter()
                .find(|(k, _)| *k == Part::At(at))
                .and_then(|(_, v)| v.clone()),
        }
    };
    if fixed_path {
        return Ok(get("path", 0));
    }
    let parts = parts.expect("an address kind");
    Ok(Some(Value::Address {
        kind: kind.to_lowercase(),
        parts: parts
            .iter()
            .enumerate()
            .map(|(at, part)| get(part, at))
            .collect(),
    }))
}

/// The value in a type definition: a text, a number, a reference to another
/// type, or the address of a host (see `address_in`).
pub(crate) fn value_of(node: Option<N>) -> Result<Option<Value>> {
    let Some(node) = node else {
        return Ok(None);
    };
    if node.is(&["literal_type", "literal_element"])
        && let Some(first) = node.named().first()
    {
        return value_of(Some(*first));
    }
    // Rust: the default of a key, `Some("data/state")` or `None`.
    if node.kind() == "call_expression" && text(node.field("function")) == "Some" {
        let arguments = node.field("arguments").ok_or_else(|| {
            anyhow!(
                "a call `Some` without arguments at line {}",
                node.first_line()
            )
        })?;
        let args = arguments.named_without(&["comment"]);
        return if args.len() == 1 {
            value_of(Some(args[0]))
        } else {
            Ok(None)
        };
    }
    if node.kind() == "identifier" && node.text() == "None" {
        return Ok(None);
    }
    if let Some(address) = address_in(node)? {
        return Ok(Some(address));
    }
    if let Some(text) = unquote(Some(node)) {
        return Ok(Some(Value::Text(text)));
    }
    if node.is(&["number", "integer", "int_literal", "integer_literal"]) {
        let text = node.text();
        // Not a decimal integer of the range of i64 or u64, as `0x10`, `1.5` or `5432u16`:
        // the scan stops. Only the values of an effect definition come here (see `effect_kind`).
        return match python_int(&text) {
            Some(number) => Ok(Some(Value::Int(number))),
            None => bail!(
                "invalid literal for int() with base 10: {text:?} (line {})",
                node.first_line()
            ),
        };
    }
    if node.kind() == "composite_literal" {
        // Go: Pg{}
        return Ok(Some(Value::Ref(
            last_part(&text(node.field("type")), ".").to_string(),
        )));
    }
    if let Some(found) = OF_HOST.captures(&node.text()) {
        return Ok(Some(Value::Ref(found[1].to_string())));
    }
    if node.is(&[
        "identifier",
        "type_identifier",
        "field_identifier",
        "scoped_identifier",
        "selector_expression",
        "qualified_type",
    ]) {
        return Ok(Some(Value::Ref(last_name(&node.text()).to_string())));
    }
    Ok(None)
}

// ------------------------------------------------------- what a type means

/// A thing that the types name: its kind, its fields by name, and its values by place.
pub(crate) struct Definition {
    pub(crate) kind: String,
    pub(crate) fields: Dict,
    pub(crate) values: Vec<Option<Value>>,
}

pub(crate) type Defined = HashMap<String, Definition>;

/// The regex of an effect type, as written: `Write<Orders>`, `fx.Write[Stock]`.
/// Group 1 is the kind, group 2 the name of the thing.
pub static EFFECT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:\w+(?:\.|::))*(\w+)\s*[<\[]\s*(?:\w+(?:\.|::))*(\w+)\s*[>\]]$")
        .expect("a valid regex")
});

fn kind_of(name: &str) -> Option<&'static str> {
    Some(match name {
        "Read" => "read",
        "Write" => "write",
        "Delete" => "delete",
        "Get" => "get",
        "Post" => "post",
        "Connect" => "connect",
        "Call" => "call",
        _ => return None,
    })
}

fn needs(kind: &str) -> &'static str {
    match kind {
        "read" | "write" | "delete" => "resource",
        "get" | "post" | "connect" => "host",
        _ => "function",
    }
}

fn law_of(name: &str) -> Option<&'static str> {
    Some(match name {
        "Idempotent" => "idempotent",
        "Commutative" => "commutative",
        "Deterministic" => "deterministic",
        _ => return None,
    })
}

/// {"env": key} or {"config": key}, with the default when the type has one. Or None.
fn by_key(address: &Option<Value>) -> Option<Dict> {
    let Some(Value::Address { kind, parts }) = address else {
        return None;
    };
    if kind != "env" && kind != "config" {
        return None;
    }
    let mut out = vec![(kind.clone(), parts.first().cloned().flatten())];
    if let Some(default) = parts.get(1).cloned().flatten() {
        out.push(("default".to_string(), Some(default)));
    }
    Some(out)
}

/// Where a host is, from the address in its definition: {"host", "port"}, or the key
/// of an env or of the configuration ({"env"} or {"config"}, and the "default").
///
/// With an env or a key of the configuration, the type has the key and not the value.
fn place_of(address: Option<Value>, defined: &Defined, port: Option<Value>) -> Result<Dict> {
    let mut address = address;
    if let Some(Value::Ref(name)) = &address
        && let Some(definition) = defined.get(name)
        && address_parts(&definition.kind).is_some()
    {
        // TypeScript: type Url = Env<'KEY'>
        let values = if definition.values.is_empty() {
            vec![None]
        } else {
            definition.values.clone()
        };
        address = Some(Value::Address {
            kind: definition.kind.to_lowercase(),
            parts: values,
        });
    }
    if let Some(keyed) = by_key(&address) {
        return Ok(keyed);
    }
    let mut port = port;
    if let Some(Value::Address { kind, parts }) = &address
        && kind == "fixed"
    {
        // Python unpacks `_, host, port = address`, and raises for another length.
        let [host, fixed_port] = parts.as_slice() else {
            bail!(
                "the address `fixed` has {} values, and it needs 2 (host, port)",
                parts.len()
            );
        };
        let (host, fixed_port) = (host.clone(), fixed_port.clone());
        address = host;
        port = fixed_port;
    }
    Ok(vec![
        ("host".to_string(), address),
        ("port".to_string(), port),
    ])
}

/// What a name is, from its definition: a host, a resource or a function. Or (None, why).
fn meaning(name: &str, defined: &Defined, depth: usize) -> Result<(Option<Dict>, String)> {
    let Some(definition) = defined.get(name).filter(|_| depth <= 4) else {
        return Ok((None, format!("no definition of `{name}` in the source")));
    };
    let mut fields = Dict::new();
    for (key, value) in &definition.fields {
        dict_set(&mut fields, &key.to_lowercase(), value.clone());
    }
    let values = &definition.values;
    let pick = |keys: &[&str], at: Option<usize>| -> Option<Value> {
        for key in keys {
            if let Some(Some(value)) = dict_get(&fields, key) {
                return Some(value.clone());
            }
        }
        at.and_then(|at| values.get(at).cloned().flatten())
    };
    let kind = if definition.kind == "Fn" {
        "Function"
    } else {
        definition.kind.as_str()
    };
    let mut out: Dict = Vec::new();
    match kind {
        "Host" => {
            // TypeScript: Host<'pg.internal', 5432>
            dict_set(&mut out, "is", text_value("host"));
            for (key, value) in place_of(pick(&["address"], Some(0)), defined, pick(&[], Some(1)))?
            {
                dict_set(&mut out, &key, value);
            }
        }
        "Table" => {
            let store = pick(&["store"], Some(0));
            let store = if let Some(Value::Ref(host_name)) = &store {
                let (host, _) = meaning(host_name, defined, depth + 1)?;
                match host {
                    Some(host) if dict_get(&host, "is") == Some(&text_value("host")) => {
                        host.into_iter().filter(|(key, _)| key != "is").collect()
                    }
                    _ => return Ok((None, format!("the store of `{name}` is not a host"))),
                }
            } else {
                place_of(store, defined, None)?
            };
            dict_set(&mut out, "is", text_value("resource"));
            dict_set(&mut out, "table", pick(&["name", "table"], Some(1)));
            for (key, value) in store {
                dict_set(&mut out, &key, value);
            }
        }
        "Folder" | "File" => {
            let path = pick(&["path"], Some(0));
            // A path from an env or from the configuration: the test gives the value (see validate.py).
            dict_set(&mut out, "is", text_value("resource"));
            match by_key(&path) {
                Some(keyed) => {
                    dict_set(&mut out, &kind.to_lowercase(), None);
                    for (key, value) in keyed {
                        dict_set(&mut out, &key, value);
                    }
                }
                None => dict_set(&mut out, &kind.to_lowercase(), path),
            }
        }
        "Memory" => {
            dict_set(&mut out, "is", text_value("resource"));
            dict_set(&mut out, "memory", pick(&["name"], Some(0)));
        }
        "Function" => {
            dict_set(&mut out, "is", text_value("function"));
            dict_set(&mut out, "function", pick(&["id"], Some(0)));
        }
        _ => {
            return Ok((
                None,
                format!("`{name}` is a {kind}: not a host, a resource or a function"),
            ));
        }
    }
    // Its folder or file has no value yet.
    let from_key = dict_get(&out, "env").is_some() || dict_get(&out, "config").is_some();
    let not_fixed = out.iter().any(|(key, value)| {
        key != "is"
            && !(from_key && (key == "folder" || key == "file"))
            && matches!(
                value,
                None | Some(Value::Ref(_)) | Some(Value::Address { .. })
            )
    });
    if not_fixed {
        return Ok((
            None,
            format!("a value of `{name}` is not fixed in its definition"),
        ));
    }
    Ok((Some(out), String::new()))
}

/// What an effect type means: (Some(effect), "") or (None, why).
pub(crate) fn read_type(text: &str, defined: &Defined) -> Result<(Option<Effect>, String)> {
    let normal = squeeze(text);
    let Some(found) = EFFECT.captures(&normal) else {
        return Ok((None, "not an effect type".to_string()));
    };
    let Some(kind) = kind_of(&found[1]) else {
        return Ok((None, "not an effect type".to_string()));
    };
    let name = &found[2];
    let (thing, why) = meaning(name, defined, 0)?;
    let Some(thing) = thing else {
        return Ok((None, why));
    };
    let need = needs(kind);
    let is = dict_get(&thing, "is").cloned().flatten();
    if is != Some(Value::Text(need.to_string())) {
        return Ok((None, format!("`{name}` is not a {need}")));
    }
    let mut effect = vec![("kind".to_string(), text_value(kind))];
    effect.extend(thing.into_iter().filter(|(key, _)| key != "is"));
    Ok((Some(Effect(effect)), String::new()))
}

/// What a type on the registration says of the whole function: its laws and its errors.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Stated {
    pub(crate) laws: Vec<String>,
    /// The codes of `Throws`. None: the type names no errors.
    pub(crate) throws: Option<Vec<String>>,
}

/// What a type says of a function, or None when it is not such a type: the law `idempotent` for
/// `Idempotent` and for `fx.Idempotent`, and the codes of `Throws<'NOT_FOUND' | 'SOLD_OUT'>`.
/// TypeScript can join them: `Idempotent & Throws<'NOT_FOUND'>`. An error says why the scan cannot
/// read a code.
pub(crate) fn read_stated(text: &str, defined: &Defined) -> Option<Result<Stated, String>> {
    let mut out = Stated::default();
    let mut why = None;
    for part in parts_of(text, &['&']) {
        let part = strip(part);
        if let Some(law) = law_of(last_name(part)) {
            out.laws.push(law.to_string());
            continue;
        }
        let codes = inside(part, "Throws")?;
        for code in codes_in(codes) {
            match code_of(code, defined) {
                Ok(code) => out.throws.get_or_insert_default().push(code),
                Err(error) => why = why.or(Some(error)),
            }
        }
        if out.throws.is_none() {
            why = why.or(Some("`Throws` names no error".to_string()));
        }
    }
    Some(why.map_or(Ok(out), Err))
}

/// `a, b` of `fx.Throws[a, b]`, for the name `Throws`.
fn inside<'a>(text: &'a str, name: &str) -> Option<&'a str> {
    let open = text.find(['<', '['])?;
    let inner = text[open + 1..].strip_suffix(['>', ']'])?;
    (last_name(strip(&text[..open])) == name).then(|| strip(inner))
}

/// The pieces between these signs, where no quotes and no brackets are open.
fn parts_of<'a>(text: &'a str, signs: &[char]) -> Vec<&'a str> {
    let (mut out, mut from, mut depth, mut quote) = (Vec::new(), 0, 0, None);
    for (at, c) in text.char_indices() {
        match (quote, c) {
            (Some(open), _) => quote = (c != open).then_some(open),
            (None, '\'' | '"' | '`') => quote = Some(c),
            (None, '<' | '[' | '(') => depth += 1,
            (None, '>' | ']' | ')') => depth -= 1,
            (None, c) if depth == 0 && signs.contains(&c) => {
                out.push(&text[from..at]);
                from = at + c.len_utf8();
            }
            _ => (),
        }
    }
    out.push(&text[from..]);
    out
}

/// Each code of a list, as written: `'A' | 'B'` of TypeScript, `Literal["A", "B"]` of Python and
/// `(A, B)` of Rust.
fn codes_in(text: &str) -> Vec<&str> {
    let text = strip(text);
    let tuple = text.strip_prefix('(').and_then(|t| t.strip_suffix(')'));
    let listed = inside(text, "Literal").or(tuple);
    let parts = parts_of(listed.unwrap_or(text), &['|', ',']);
    if parts.len() > 1 || listed.is_some() {
        return parts.into_iter().flat_map(codes_in).collect();
    }
    Vec::from_iter((!text.is_empty()).then_some(text))
}

/// The code of an error: a text, or a type with a fixed one.
fn code_of(text: &str, defined: &Defined) -> Result<String, String> {
    let quoted = |quote: char| {
        let inner = text.strip_prefix(quote)?.strip_suffix(quote)?;
        (!inner.is_empty() && !inner.contains(['\\', quote])).then(|| inner.to_string())
    };
    if let Some(code) = quoted('\'').or_else(|| quoted('"')) {
        return Ok(code);
    }
    let name = last_name(text);
    let Some(definition) = defined.get(name) else {
        return Err(format!(
            "no definition of the error `{name}` in the source: write its code as a text, or as the \
             fixed `CODE` of a type"
        ));
    };
    let code = definition.fields.iter().map(|(_, value)| value.clone());
    let code = code
        .chain(definition.values.iter().cloned())
        .next()
        .flatten();
    match (definition.kind.as_str(), code) {
        ("ErrorCode", Some(Value::Text(code))) if !code.is_empty() => Ok(code),
        ("ErrorCode", _) => Err(format!("the code of `{name}` is not a fixed text")),
        (kind, _) => Err(format!("`{name}` is a {kind}: not an error")),
    }
}

const STATEMENTS: [&str; 4] = [
    "lexical_declaration",
    "variable_declaration",
    "let_declaration",
    "short_var_declaration",
];

/// What holds statements, or the items of a file or of a class.
const LISTS: [&str; 7] = [
    "block",
    "class_body",
    "declaration_list",
    "module",
    "program",
    "source_file",
    "statement_block",
];

/// The first and the last line of the statement that holds a node. The last expression of a Rust
/// block is one too: it has no `;`, and the rest of the file is no part of it.
pub(crate) fn statement(node: N) -> (usize, usize) {
    let mut node = node;
    while let Some(parent) = node.parent() {
        if node.kind().ends_with("statement")
            || STATEMENTS.contains(&node.kind())
            || LISTS.contains(&parent.kind())
        {
            break;
        }
        node = parent;
    }
    (node.first_line(), node.last_line())
}
