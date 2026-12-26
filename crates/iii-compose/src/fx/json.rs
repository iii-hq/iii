// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! JSON values that keep the order of their keys, and the JSON text of the
//! demo (validate.py): `to_json` for the files, `dumps` for Python's
//! `json.dumps`.
//!
//! The order of the keys is part of the bytes of `interface.json`. A
//! `serde_json::Map` keeps it only with the `preserve_order` feature, and that
//! feature would change every JSON map of the `iii` binary, the engine's too.

use std::fmt;

use indexmap::IndexMap;
use serde::de::{self, Deserialize, Deserializer, MapAccess, SeqAccess, Visitor};
use serde::ser::{Serialize, SerializeMap, SerializeSeq, Serializer};
use serde_json::Number;

/// The line width of the formatter of the project (Biome).
pub const WIDTH: usize = 120;

/// A JSON object: the keys in the order of their first insert, as a Python dict.
pub type Obj = IndexMap<String, Json>;

/// A JSON value, with objects in order.
#[derive(Clone, Debug, Default, PartialEq)]
pub enum Json {
    #[default]
    Null,
    Bool(bool),
    Number(Number),
    String(String),
    Array(Vec<Json>),
    Object(Obj),
}

impl Json {
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Json::String(text) => Some(text),
            _ => None,
        }
    }

    pub fn as_obj(&self) -> Option<&Obj> {
        match self {
            Json::Object(map) => Some(map),
            _ => None,
        }
    }

    pub fn as_array(&self) -> Option<&[Json]> {
        match self {
            Json::Array(items) => Some(items),
            _ => None,
        }
    }

    pub fn as_i64(&self) -> Option<i64> {
        match self {
            Json::Number(number) => number.as_i64(),
            _ => None,
        }
    }

    pub fn is_null(&self) -> bool {
        matches!(self, Json::Null)
    }

    /// Python's `bool(value)`.
    pub fn truthy(&self) -> bool {
        match self {
            Json::Null => false,
            Json::Bool(value) => *value,
            Json::Number(number) => number.as_f64().is_some_and(|n| n != 0.0),
            Json::String(text) => !text.is_empty(),
            Json::Array(items) => !items.is_empty(),
            Json::Object(map) => !map.is_empty(),
        }
    }

    /// The value at `key` of an object.
    pub fn get(&self, key: &str) -> Option<&Json> {
        self.as_obj().and_then(|map| map.get(key))
    }
}

impl From<&str> for Json {
    fn from(text: &str) -> Self {
        Json::String(text.to_string())
    }
}

impl From<String> for Json {
    fn from(text: String) -> Self {
        Json::String(text)
    }
}

impl From<bool> for Json {
    fn from(value: bool) -> Self {
        Json::Bool(value)
    }
}

impl From<u64> for Json {
    fn from(number: u64) -> Self {
        Json::Number(number.into())
    }
}

impl From<i64> for Json {
    fn from(number: i64) -> Self {
        Json::Number(number.into())
    }
}

impl From<usize> for Json {
    fn from(number: usize) -> Self {
        Json::Number((number as u64).into())
    }
}

impl From<u32> for Json {
    fn from(number: u32) -> Self {
        Json::Number(number.into())
    }
}

impl From<u16> for Json {
    fn from(number: u16) -> Self {
        Json::Number(number.into())
    }
}

impl From<Obj> for Json {
    fn from(map: Obj) -> Self {
        Json::Object(map)
    }
}

impl From<Vec<Json>> for Json {
    fn from(items: Vec<Json>) -> Self {
        Json::Array(items)
    }
}

impl<T: Into<Json>> From<Option<T>> for Json {
    fn from(value: Option<T>) -> Self {
        value.map_or(Json::Null, Into::into)
    }
}

impl From<&serde_json::Value> for Json {
    fn from(value: &serde_json::Value) -> Self {
        match value {
            serde_json::Value::Null => Json::Null,
            serde_json::Value::Bool(value) => Json::Bool(*value),
            serde_json::Value::Number(number) => Json::Number(number.clone()),
            serde_json::Value::String(text) => Json::String(text.clone()),
            serde_json::Value::Array(items) => Json::Array(items.iter().map(Json::from).collect()),
            serde_json::Value::Object(map) => Json::Object(
                map.iter()
                    .map(|(key, value)| (key.clone(), Json::from(value)))
                    .collect(),
            ),
        }
    }
}

/// An object from `key => value` pairs, in order.
#[macro_export]
macro_rules! fx_obj {
    ($($key:expr => $value:expr),* $(,)?) => {{
        let mut map = $crate::fx::json::Obj::new();
        $(map.insert(String::from($key), $crate::fx::json::Json::from($value));)*
        map
    }};
}

impl Serialize for Json {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Json::Null => serializer.serialize_unit(),
            Json::Bool(value) => serializer.serialize_bool(*value),
            Json::Number(number) => number.serialize(serializer),
            Json::String(text) => serializer.serialize_str(text),
            Json::Array(items) => {
                let mut seq = serializer.serialize_seq(Some(items.len()))?;
                for item in items {
                    seq.serialize_element(item)?;
                }
                seq.end()
            }
            Json::Object(map) => {
                let mut out = serializer.serialize_map(Some(map.len()))?;
                for (key, value) in map {
                    out.serialize_entry(key, value)?;
                }
                out.end()
            }
        }
    }
}

impl<'de> Deserialize<'de> for Json {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_any(JsonVisitor)
    }
}

struct JsonVisitor;

impl<'de> Visitor<'de> for JsonVisitor {
    type Value = Json;

    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("a JSON value")
    }

    fn visit_bool<E: de::Error>(self, value: bool) -> Result<Json, E> {
        Ok(Json::Bool(value))
    }

    fn visit_i64<E: de::Error>(self, number: i64) -> Result<Json, E> {
        Ok(Json::Number(number.into()))
    }

    fn visit_u64<E: de::Error>(self, number: u64) -> Result<Json, E> {
        Ok(Json::Number(number.into()))
    }

    fn visit_f64<E: de::Error>(self, number: f64) -> Result<Json, E> {
        Number::from_f64(number)
            .map(Json::Number)
            .ok_or_else(|| E::custom("a number that JSON cannot hold"))
    }

    fn visit_str<E: de::Error>(self, text: &str) -> Result<Json, E> {
        Ok(Json::String(text.to_string()))
    }

    fn visit_string<E: de::Error>(self, text: String) -> Result<Json, E> {
        Ok(Json::String(text))
    }

    fn visit_unit<E: de::Error>(self) -> Result<Json, E> {
        Ok(Json::Null)
    }

    fn visit_none<E: de::Error>(self) -> Result<Json, E> {
        Ok(Json::Null)
    }

    fn visit_some<D: Deserializer<'de>>(self, deserializer: D) -> Result<Json, D::Error> {
        Json::deserialize(deserializer)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Json, A::Error> {
        let mut items = Vec::new();
        while let Some(item) = seq.next_element()? {
            items.push(item);
        }
        Ok(Json::Array(items))
    }

    // A key that comes twice keeps its first place and its last value, as in Python.
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Json, A::Error> {
        let mut out = Obj::new();
        while let Some((key, value)) = map.next_entry::<String, Json>()? {
            out.insert(key, value);
        }
        Ok(Json::Object(out))
    }
}

/// Python's `json.dumps(value)`: `", "` and `": "` between items, `\uXXXX` for
/// each character out of printable ASCII, and the float text of Python.
pub fn dumps(value: &Json) -> String {
    let mut out = String::new();
    write_dumps(&mut out, value, false);
    out
}

/// Python's `json.dumps(value, sort_keys=True)`.
pub fn dumps_sorted(value: &Json) -> String {
    let mut out = String::new();
    write_dumps(&mut out, value, true);
    out
}

fn write_dumps(out: &mut String, value: &Json, sort_keys: bool) {
    match value {
        Json::Null => out.push_str("null"),
        Json::Bool(value) => out.push_str(if *value { "true" } else { "false" }),
        Json::Number(number) => out.push_str(&number_text(number)),
        Json::String(text) => out.push_str(&quote(text)),
        Json::Array(items) => {
            out.push('[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push_str(", ");
                }
                write_dumps(out, item, sort_keys);
            }
            out.push(']');
        }
        Json::Object(map) => {
            let mut entries: Vec<_> = map.iter().collect();
            if sort_keys {
                entries.sort_by(|a, b| a.0.cmp(b.0));
            }
            out.push('{');
            for (index, (key, item)) in entries.into_iter().enumerate() {
                if index > 0 {
                    out.push_str(", ");
                }
                out.push_str(&quote(key));
                out.push_str(": ");
                write_dumps(out, item, sort_keys);
            }
            out.push('}');
        }
    }
}

/// A JSON string as Python writes it with `ensure_ascii`.
pub fn quote(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            ' '..='~' => out.push(c),
            _ => {
                let mut units = [0u16; 2];
                for unit in c.encode_utf16(&mut units) {
                    out.push_str(&format!("\\u{unit:04x}"));
                }
            }
        }
    }
    out.push('"');
    out
}

fn number_text(number: &Number) -> String {
    if number.is_f64() {
        number
            .as_f64()
            .map_or_else(|| number.to_string(), float_text)
    } else {
        number.to_string()
    }
}

/// Python's `repr(float)`: the shortest digits that read back, with `.0` on a
/// whole number, and an exponent below 1e-4 or from 1e16 (`1e-07`, `1e+16`).
pub fn float_text(number: f64) -> String {
    if number.is_nan() {
        return "NaN".to_string();
    }
    if number.is_infinite() {
        return if number > 0.0 {
            "Infinity"
        } else {
            "-Infinity"
        }
        .to_string();
    }
    // `{:e}` has the shortest digits: `-1.5e16`, `1e-7`, `0e0`.
    let scientific = format!("{number:e}");
    let (mantissa, exponent) = scientific
        .split_once('e')
        .unwrap_or((scientific.as_str(), "0"));
    let exponent: i32 = exponent.parse().unwrap_or(0);
    let (sign, mantissa) = match mantissa.strip_prefix('-') {
        Some(rest) => ("-", rest),
        None => ("", mantissa),
    };
    let digits: String = mantissa.chars().filter(|c| *c != '.').collect();
    // The place of the decimal point after the first digit, as CPython counts it.
    let point = exponent + 1;
    let body = if !(-4 < point && point <= 16) {
        let rest = &digits[1..];
        let rest = if rest.is_empty() {
            String::new()
        } else {
            format!(".{rest}")
        };
        let exponent_sign = if exponent < 0 { '-' } else { '+' };
        format!(
            "{}{rest}e{exponent_sign}{:02}",
            &digits[..1],
            exponent.abs()
        )
    } else if point <= 0 {
        format!("0.{}{digits}", "0".repeat(point.unsigned_abs() as usize))
    } else {
        let point = point as usize;
        if point < digits.len() {
            format!("{}.{}", &digits[..point], &digits[point..])
        } else {
            format!("{digits}{}.0", "0".repeat(point - digits.len()))
        }
    };
    format!("{sign}{body}")
}

/// The JSON text of the files of the demo (`to_json` of validate.py): one key per
/// line, and a list of plain values on one line when it fits in `WIDTH`.
pub fn to_json(value: &Json) -> String {
    let mut out = String::new();
    write_text(&mut out, value, "", 0);
    out
}

// `used`: the columns before the value on its line.
fn write_text(out: &mut String, value: &Json, pad: &str, used: usize) {
    match value {
        Json::Object(map) if !map.is_empty() => {
            let inner = format!("{pad}  ");
            out.push_str("{\n");
            for (index, (key, item)) in map.iter().enumerate() {
                if index > 0 {
                    out.push_str(",\n");
                }
                let key = quote(key);
                out.push_str(&inner);
                out.push_str(&key);
                out.push_str(": ");
                write_text(out, item, &inner, pad.len() + 4 + key.len());
            }
            out.push('\n');
            out.push_str(pad);
            out.push('}');
        }
        Json::Array(items) if !items.is_empty() => {
            let plain = items
                .iter()
                .all(|item| !matches!(item, Json::Object(_) | Json::Array(_)));
            if plain {
                let one_line = format!(
                    "[{}]",
                    items.iter().map(dumps).collect::<Vec<_>>().join(", ")
                );
                // The 1: the comma after the value.
                if used + one_line.len() < WIDTH {
                    out.push_str(&one_line);
                    return;
                }
            }
            let inner = format!("{pad}  ");
            out.push_str("[\n");
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push_str(",\n");
                }
                out.push_str(&inner);
                write_text(out, item, &inner, pad.len() + 2);
            }
            out.push('\n');
            out.push_str(pad);
            out.push(']');
        }
        _ => out.push_str(&dumps(value)),
    }
}

/// Python's `str(value)` of a value in a text: a text as it is, `None`,
/// `True`, an integer or a float. A list or an object as Python writes it:
/// `[True, None]`, `{'k': 'v'}`.
pub fn py_str(value: &Json) -> String {
    match value {
        Json::String(text) => text.clone(),
        _ => py_value_repr(value),
    }
}

/// Python's `repr(value)` of a value of JSON.
fn py_value_repr(value: &Json) -> String {
    match value {
        Json::Null => "None".to_string(),
        Json::Bool(value) => if *value { "True" } else { "False" }.to_string(),
        Json::String(text) => py_repr(text),
        Json::Number(number) => number_text(number),
        Json::Array(items) => {
            let items: Vec<String> = items.iter().map(py_value_repr).collect();
            format!("[{}]", items.join(", "))
        }
        Json::Object(object) => {
            let items: Vec<String> = object
                .iter()
                .map(|(key, value)| format!("{}: {}", py_repr(key), py_value_repr(value)))
                .collect();
            format!("{{{}}}", items.join(", "))
        }
    }
}

/// Python's `repr(text)`: single quotes, unless the text has one and no double quote.
pub fn py_repr(text: &str) -> String {
    let quote = if text.contains('\'') && !text.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut out = String::with_capacity(text.len() + 2);
    out.push(quote);
    for c in text.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c if (c as u32) < 0x20 || c as u32 == 0x7f => {
                out.push_str(&format!("\\x{:02x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(text: &str) -> Json {
        serde_json::from_str(text).expect("JSON")
    }

    #[test]
    fn dumps_escapes_as_python() {
        // json.dumps('a\x7fb\x00c\x1f—\U0001F600"\\/\b\f\n\r\t é')
        let text = "a\u{7f}b\u{0}c\u{1f}\u{2014}\u{1F600}\"\\/\u{8}\u{c}\n\r\t \u{e9}";
        assert_eq!(
            dumps(&Json::from(text)),
            r#""a\u007fb\u0000c\u001f\u2014\ud83d\ude00\"\\/\b\f\n\r\t \u00e9""#
        );
        assert_eq!(
            dumps(&parse(r#"{"k": [1, "x", null, true]}"#)),
            r#"{"k": [1, "x", null, true]}"#
        );
    }

    #[test]
    fn floats_have_the_text_of_python() {
        // repr() of each float in CPython 3.13.
        let cases = [
            (10000.0, "10000.0"),
            (1e-07, "1e-07"),
            (1e16, "1e+16"),
            (1e15, "1000000000000000.0"),
            (0.0001, "0.0001"),
            (0.00001, "1e-05"),
            (1.5e20, "1.5e+20"),
            (-0.0, "-0.0"),
            (0.0, "0.0"),
            (0.1, "0.1"),
            (123.456, "123.456"),
            (1e100, "1e+100"),
            (2.5e-300, "2.5e-300"),
            (5e-324, "5e-324"),
            (1.7976931348623157e308, "1.7976931348623157e+308"),
            (100.0, "100.0"),
            (12345678901234567.0, "1.2345678901234568e+16"),
            (0.000123, "0.000123"),
            (-1.5, "-1.5"),
        ];
        for (number, text) in cases {
            assert_eq!(float_text(number), text, "{number:e}");
        }
        // A number of the text keeps its kind: `1.0` is a float, `1` an integer.
        assert_eq!(dumps(&parse("[1.0, 1, -2, 1e5]")), "[1.0, 1, -2, 100000.0]");
    }

    #[test]
    fn to_json_puts_a_list_on_one_line_when_it_fits() {
        let value = parse(r#"{"a": {"b": [1, 2], "c": {}, "d": []}, "e": [{"f": 1}]}"#);
        assert_eq!(
            to_json(&value),
            "{\n  \"a\": {\n    \"b\": [1, 2],\n    \"c\": {},\n    \"d\": []\n  },\n  \"e\": [\n    {\n      \"f\": 1\n    }\n  ]\n}"
        );
        // 120 columns with the comma: `  "k": ` is 7, the list is 112.
        let fits = format!(r#"{{"k": ["{}"]}}"#, "x".repeat(108));
        assert!(to_json(&parse(&fits)).contains("\"k\": [\""));
        let longer = format!(r#"{{"k": ["{}"]}}"#, "x".repeat(109));
        assert!(to_json(&parse(&longer)).contains("\"k\": [\n    \""));
    }

    #[test]
    fn to_json_keeps_the_order_of_the_keys() {
        let value = parse(r#"{"z": 1, "a": 2, "m": {"y": 1, "b": 2}}"#);
        assert_eq!(
            to_json(&value),
            "{\n  \"z\": 1,\n  \"a\": 2,\n  \"m\": {\n    \"y\": 1,\n    \"b\": 2\n  }\n}"
        );
        assert_eq!(
            dumps_sorted(&value),
            r#"{"a": 2, "m": {"b": 2, "y": 1}, "z": 1}"#
        );
    }

    #[test]
    fn a_key_twice_keeps_its_first_place_and_last_value() {
        assert_eq!(
            dumps(&parse(r#"{"a": 1, "b": 2, "a": 3}"#)),
            r#"{"a": 3, "b": 2}"#
        );
    }

    #[test]
    fn python_text_forms() {
        assert_eq!(py_repr("it's"), r#""it's""#);
        assert_eq!(py_repr("a'b\"c"), r#"'a\'b"c'"#);
        assert_eq!(py_repr("tab\there"), r"'tab\there'");
        assert_eq!(py_str(&Json::Null), "None");
        assert_eq!(py_str(&parse("8080")), "8080");
        assert_eq!(py_str(&parse("1.0")), "1.0");
        assert_eq!(py_str(&Json::from("x")), "x");
        // A list or an object as Python's str() of it.
        assert_eq!(
            py_str(&parse("[true, null, 1.5, 2]")),
            "[True, None, 1.5, 2]"
        );
        assert_eq!(
            py_str(&parse(r#"[1e100, 1.0, -0.0, "a\nb"]"#)),
            r"[1e+100, 1.0, -0.0, 'a\nb']"
        );
        assert_eq!(
            py_str(&parse(r#"{"k": "v", "it's": [false, {}], "n": {"a": []}}"#)),
            r#"{'k': 'v', "it's": [False, {}], 'n': {'a': []}}"#
        );
    }
}
