// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The values that a case took from an answer, and the large texts of `repeat`: nothing that the
//! check writes has them. A value can be a secret, and it is another one in each check.
//!
//! ```text
//! a name that the worker made (a path, a host, a table, an id, an error code)
//!                          each value of it is hidden, also a short one            Hidden::name
//! a text of the check, with such names and its own words
//!                          a value of 8 characters or more that is no plain word
//!                          and that the source of the worker does not have         Hidden::text
//! a log                    a value of 8 characters or more                         Hidden::log
//! ```
//!
//! In its place is `<take begin /transaction/id>`: the case and the place in its answer.

use std::borrow::Cow;
use std::cmp::Reverse;
use std::collections::HashMap;

use base64::Engine as _;
use base64::prelude::{BASE64_STANDARD_NO_PAD, BASE64_URL_SAFE_NO_PAD};
use serde::Serialize;
use serde_json::Value;

use super::json::{Json, Obj};
use super::judge::Thing;
use super::refusals::{SHOWN, shown};
use super::repeat::Repeat;

/// A shorter value is a word of many texts, and no secret.
const LONG: usize = 8;
/// The most characters of a plain word, such as `confirmed` or `transactionId`.
const WORD: usize = 24;
/// The fewest bytes of a repeated text that a name does not show.
const LARGE: usize = 256;
/// What is between the parts of a value: `Bearer <token>`, a URL, a key such as `<tenant>/<id>`.
const BETWEEN: [char; 11] = ['/', ':', '@', '?', '&', '=', '#', ',', ';', '"', '\\'];
/// How many characters [`Hidden::starts`] has.
const START: usize = 4;

#[derive(Clone, Debug, Default)]
pub struct Hidden {
    forms: Vec<Form>,
    /// The places in `forms` of the ones with this start: a text can be long, and a value can be a
    /// list with many texts.
    starts: HashMap<[char; START], Vec<usize>>,
    /// What the check knew before the cases: names that the result has, and no secret.
    source: String,
    /// The part of each long name that a text shows, and its text with no value.
    cut: Vec<(String, String)>,
}

/// A text that is hidden.
#[derive(Clone, Debug, PartialEq)]
struct Form {
    /// What it is, for the text in its place.
    what: String,
    text: String,
    kind: Kind,
    /// `source` of [`Hidden`] has the text.
    in_source: bool,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Kind {
    Text,
    /// A part of a value. One that the source has, such as a host, is hidden nowhere.
    Part,
    /// A digit beside it makes it another number. Beside a short one, a letter does too: `c7f`.
    Number,
    /// `text` is there again and again, at most this number of times.
    Repeated(u64),
}

impl Hidden {
    /// Hides `value`, of the place `from` in the answer of `case`, and each value in it.
    pub fn take(&mut self, case: &str, from: &str, value: &Value) {
        self.value(&format!("take {case} {from}"), value);
    }

    fn value(&mut self, what: &str, value: &Value) {
        match value {
            Value::Null | Value::Bool(_) => {}
            Value::Number(number) => self.add(what, &number.to_string(), Kind::Number),
            Value::String(text) => self.add_text(what, text),
            Value::Array(list) => {
                for (at, value) in list.iter().enumerate() {
                    self.value(&format!("{what}/{at}"), value);
                }
            }
            Value::Object(map) => {
                for (at, (key, value)) in map.iter().enumerate() {
                    // A key can be such a value too: `{ "<id>": { .. } }`.
                    let part = match is_word(key) {
                        true => key.clone(),
                        false => {
                            self.add_text(&format!("{what}/{at}"), key);
                            at.to_string()
                        }
                    };
                    self.value(&format!("{what}/{part}"), value);
                }
            }
        }
    }

    /// Hides the id of the connection that calls: the engine gives each one another id.
    pub fn caller(&mut self, id: &str) {
        self.add_text("id of the caller", id);
    }

    /// Hides the large text of `case`.
    pub fn repeat(&mut self, case: &str, repeat: &Repeat) {
        let what = format!("repeat {case} {}", repeat.to);
        self.add(&what, &repeat.text, Kind::Repeated(repeat.times));
    }

    /// `text` and its parts: a worker makes a host of a URL, and a folder of `a/b`.
    fn add_text(&mut self, what: &str, text: &str) {
        self.add_forms(what, text, Kind::Text);
        for part in text.split(|char: char| BETWEEN.contains(&char) || char.is_whitespace()) {
            // `sessions` and `index.html` are words of a path.
            let is_odd = part.contains(|char: char| char.is_numeric() || char.is_uppercase());
            if part.chars().count() >= LONG && is_odd && !is_word(part) {
                self.add_forms(what, part, Kind::Part);
            }
        }
    }

    fn add_forms(&mut self, what: &str, text: &str, kind: Kind) {
        self.add(what, text, kind);
        if text.chars().count() < LONG {
            return;
        }
        for form in [
            hex::encode(text),
            BASE64_STANDARD_NO_PAD.encode(text),
            BASE64_URL_SAFE_NO_PAD.encode(text),
            text.replace('-', ""),
        ] {
            self.add(what, &form, kind);
        }
    }

    fn add(&mut self, what: &str, text: &str, kind: Kind) {
        let Some(start) = starts_of(text, Code::None).last() else {
            return;
        };
        let same = self.starts.entry(start).or_default();
        let known = same.iter().find(|at| self.forms[**at].text == text);
        match known.map(|at| &mut self.forms[*at]) {
            // The first one with a text gives it its name, and a value goes before a part.
            Some(form) if form.kind != Kind::Part || kind == Kind::Part => {}
            Some(form) => (form.what, form.kind) = (what.into(), kind),
            None => {
                same.push(self.forms.len());
                self.forms.push(Form {
                    what: what.into(),
                    text: text.into(),
                    kind,
                    in_source: false,
                });
            }
        }
    }

    /// The places in `forms` of the ones that can be at the start of `rest` in `code`.
    fn starting(&self, rest: &str, code: Code) -> impl Iterator<Item = usize> {
        let starts = starts_of(rest, code).filter_map(|start| self.starts.get(&start));
        starts.flatten().copied()
    }

    /// Hides what `other` hides too.
    pub fn extend(&mut self, other: &Hidden) {
        for form in &other.forms {
            self.add(&form.what, &form.text, form.kind);
        }
    }

    /// `source`: what the check knew before the cases.
    pub fn know(&mut self, source: impl FnOnce() -> String) {
        if self.forms.is_empty() {
            return;
        }
        self.source = source();
        // The source of a large worker has many megabytes, and almost no place in it has the first
        // two bytes of a form.
        let pair = |one: u8, two: u8| usize::from(one) << 8 | usize::from(two);
        let mut begins = vec![false; 1 << 16];
        for form in &self.forms {
            match *form.text.as_bytes() {
                [] => {}
                [one] => begins[pair(one, 0)..=pair(one, u8::MAX)].fill(true),
                [one, two, ..] => begins[pair(one, two)] = true,
            }
        }
        let bytes = self.source.as_bytes();
        for (at, _) in self.source.char_indices() {
            let next = bytes.get(at + 1).copied().unwrap_or_default();
            if !begins[pair(bytes[at], next)] {
                continue;
            }
            let rest = &self.source[at..];
            let there = Vec::from_iter(self.starting(rest, Code::None));
            for form in there {
                let form = &mut self.forms[form];
                form.in_source = form.in_source || rest.starts_with(&form.text);
            }
        }
    }

    /// Reads the long names in `record`. A text of the check has only their start (see [`shown`]),
    /// and there a value can have no end.
    pub fn cut(&mut self, record: &impl Serialize) {
        if self.forms.is_empty() {
            return;
        }
        let record = serde_json::to_value(record).unwrap_or_default();
        let mut names = Vec::new();
        let mut values = vec![&record];
        while let Some(value) = values.pop() {
            match value {
                Value::String(name) => names.push(name),
                Value::Array(list) => values.extend(list),
                Value::Object(map) => {
                    names.extend(map.keys());
                    values.extend(map.values());
                }
                _ => {}
            }
        }
        for name in names.into_iter().filter(|name| name.len() > SHOWN) {
            let clean = self.id(name);
            let pair = (shown(name).into_owned(), shown(&clean).into_owned());
            if pair.0 != pair.1 && !self.cut.contains(&pair) {
                self.cut.push(pair);
            }
        }
    }

    /// A name that the worker made.
    pub fn name<'a>(&self, name: &'a str) -> Cow<'a, str> {
        self.replace(name, |form| !form.is_known_part())
    }

    /// A name of the worker that can be a constant: one that the source has says no value.
    pub fn id<'a>(&self, id: &'a str) -> Cow<'a, str> {
        // As a text of the source is in its `Debug`.
        match self.source.contains(&format!("{id:?}")) {
            true => id.into(),
            false => self.name(id),
        }
    }

    /// The names of `thing`. After each comparison: a type can say `<take ..>` too.
    pub fn thing(&self, thing: &Thing) -> Thing {
        let name = |name: &str| self.id(name).into_owned();
        match thing {
            Thing::External {
                protocol,
                host,
                port,
            } => Thing::External {
                protocol: protocol.clone(),
                host: name(host),
                port: *port,
            },
            Thing::Http { host, port, method } => Thing::Http {
                host: name(host),
                port: *port,
                method: method.clone(),
            },
            Thing::Table {
                access,
                table,
                host,
                port,
            } => Thing::Table {
                access: access.clone(),
                table: name(table),
                host: name(host),
                port: *port,
            },
            Thing::File { access, path } => Thing::File {
                access: access.clone(),
                path: name(path),
            },
            Thing::Folder { path } => Thing::Folder { path: name(path) },
            Thing::Call(function) => Thing::Call(self.id(function).into_owned()),
        }
    }

    /// A log, with the words of many programs.
    pub fn log<'a>(&self, log: &'a str) -> Cow<'a, str> {
        self.replace(log, |form| form.is_long() && !form.is_known_part())
    }

    /// A text of the check.
    pub fn text<'a>(&self, text: &'a str) -> Cow<'a, str> {
        let mut whole = Cow::Borrowed(text);
        for (cut, clean) in &self.cut {
            if whole.contains(cut) {
                whole = whole.replace(cut, clean).into();
            }
        }
        match self.replace(&whole, Form::is_secret) {
            Cow::Owned(hidden) => hidden.into(),
            Cow::Borrowed(_) => whole,
        }
    }

    /// Each text and each key of `json`, as [`Self::text`].
    pub fn json(&self, json: &mut Json) {
        match json {
            Json::String(text) => self.string(text),
            Json::Array(list) => list.iter_mut().for_each(|json| self.json(json)),
            Json::Object(object) => self.object(object),
            Json::Null | Json::Bool(_) | Json::Number(_) => {}
        }
    }

    pub fn object(&self, object: &mut Obj) {
        for (key, mut value) in std::mem::take(object) {
            self.json(&mut value);
            let mut key = self.text(&key).into_owned();
            // Two keys do not become one.
            while object.contains_key(&key) {
                key.push('+');
            }
            object.insert(key, value);
        }
    }

    pub fn string(&self, text: &mut String) {
        if let Cow::Owned(hidden) = self.text(text) {
            *text = hidden;
        }
    }

    /// One pass: what is in the place of a value is not read again. Of two values at one place,
    /// the longest one is hidden.
    fn replace<'a>(&self, text: &'a str, which: impl Fn(&Form) -> bool) -> Cow<'a, str> {
        let (mut out, mut done, mut at, mut before) = (String::new(), 0, 0, None);
        while let Some(char) = text[at..].chars().next() {
            let rest = &text[at..];
            let found = CODES.into_iter().flat_map(|code| self.starting(rest, code));
            let found = found.filter(|place| which(&self.forms[*place]));
            let found = found.filter_map(|place| {
                let bytes = self.forms[place].length(before, rest)?;
                Some((bytes, Reverse(place)))
            });
            let Some((bytes, Reverse(place))) = found.max() else {
                before = Some(char);
                at += char.len_utf8();
                continue;
            };
            out.push_str(&text[done..at]);
            out.push_str(&self.forms[place].shown(bytes));
            before = text[at..at + bytes].chars().last();
            at += bytes;
            done = at;
        }
        if done == 0 {
            return text.into();
        }
        out.push_str(&text[done..]);
        out.into()
    }
}

impl Form {
    fn is_long(&self) -> bool {
        self.text.chars().count() >= LONG || matches!(self.kind, Kind::Repeated(_))
    }

    fn is_known_part(&self) -> bool {
        self.kind == Kind::Part && self.in_source
    }

    fn is_secret(&self) -> bool {
        matches!(self.kind, Kind::Repeated(_))
            || (self.is_long() && !is_word(&self.text) && !self.in_source)
    }

    fn shown(&self, bytes: usize) -> String {
        match self.kind {
            Kind::Repeated(_) => format!("<{}: {bytes} bytes>", self.what),
            _ => format!("<{}>", self.what),
        }
    }

    /// The bytes at the start of `rest` that are this value.
    fn length(&self, before: Option<char>, rest: &str) -> Option<usize> {
        if let Kind::Repeated(times) = self.kind {
            let times = usize::try_from(times).unwrap_or(usize::MAX);
            let each = rest.as_bytes().chunks(self.text.len());
            let there = each
                .take(times)
                .take_while(|part| *part == self.text.as_bytes());
            let bytes = there.count() * self.text.len();
            return (bytes >= LARGE).then_some(bytes);
        }
        let bytes = CODES
            .iter()
            .filter_map(|code| self.read(rest, *code))
            .max()?;
        let is_part = |char: char| match self.kind {
            Kind::Number if self.is_long() => char.is_ascii_digit(),
            _ => !self.is_long() && char.is_alphanumeric(),
        };
        let after = rest[bytes..].chars().next();
        (!before.is_some_and(is_part) && !after.is_some_and(is_part)).then_some(bytes)
    }

    /// The bytes of `rest` that are this value in `code`, in small or capital letters.
    fn read(&self, rest: &str, code: Code) -> Option<usize> {
        let mut bytes = 0;
        for wanted in self.text.chars() {
            let (char, length) = code.first(&rest[bytes..])?;
            let same = char == wanted
                || char.to_lowercase().eq(wanted.to_lowercase())
                || (code == Code::Url && char == '+' && wanted == ' ');
            if !same {
                return None;
            }
            bytes += length;
        }
        Some(bytes)
    }
}

/// How a text can have a value.
#[derive(Clone, Copy, PartialEq)]
enum Code {
    None,
    /// `%20`, or `+` for a space.
    Url,
    /// `\n`, or `\u00e9`.
    Json,
}

const CODES: [Code; 3] = [Code::None, Code::Url, Code::Json];

/// The first character of `text` in `code`, its first two, and so on, up to [`START`]. Two texts
/// that [`Form::read`] takes for the same have the same ones.
fn starts_of(text: &str, code: Code) -> impl Iterator<Item = [char; START]> {
    let (mut start, mut at) = (['\0'; START], 0);
    (0..START).map_while(move |place| {
        let (char, length) = code.first(&text[at..])?;
        at += length;
        start[place] = match char {
            '+' => ' ',
            char => char.to_lowercase().next().unwrap_or(char),
        };
        Some(start)
    })
}

impl Code {
    /// The first character of `text`, and its bytes there.
    fn first(self, text: &str) -> Option<(char, usize)> {
        let first = text.chars().next()?;
        let coded = match (self, first) {
            (Code::Url, '%') => url_char(text),
            (Code::Json, '\\') => json_char(text),
            _ => None,
        };
        Some(coded.unwrap_or((first, first.len_utf8())))
    }
}

fn url_char(text: &str) -> Option<(char, usize)> {
    let mut bytes = Vec::new();
    while bytes.len() < 4 {
        let at = bytes.len() * 3;
        let part = text.get(at..at + 3)?.strip_prefix('%')?;
        bytes.extend(hex::decode(part).ok()?);
        if let Ok(text) = std::str::from_utf8(&bytes) {
            return Some((text.chars().next()?, at + 3));
        }
    }
    None
}

fn json_char(text: &str) -> Option<(char, usize)> {
    // One character has two parts at most: `\ud83d\ude00`.
    let ends = [2, 6, 12];
    let mut parts = ends
        .into_iter()
        .filter_map(|end| Some((text.get(..end)?, end)));
    parts.find_map(|(part, end)| {
        let read: String = serde_json::from_str(&format!("\"{part}\"")).ok()?;
        Some((read.chars().next()?, end))
    })
}

/// `confirmed`, `in_progress`, `transactionId`, `NOT_FOUND`: no secret looks so.
fn is_word(text: &str) -> bool {
    let parts = || text.split(['_', '-', ' ']);
    let capitals =
        parts().all(|part| part.len() > 1 && part.chars().all(|c| c.is_ascii_uppercase()));
    let small = |part: &str| {
        let mut run = 0;
        let each = part.chars().all(|char| {
            let good = char.is_ascii_lowercase() || (char.is_ascii_uppercase() && run != 1);
            run = if char.is_ascii_uppercase() {
                1
            } else {
                run + 1
            };
            good
        });
        each && run > 1
    };
    text.len() <= WORD && (capitals || parts().all(small))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const ID: &str = "7F3a91c2-0b1d-4e5f-8a6b-1c2d3e4f5a6b";

    fn hidden(values: &[(&str, Value)]) -> Hidden {
        let mut hidden = Hidden::default();
        for (from, value) in values {
            hidden.take("begin", from, value);
        }
        hidden
    }

    #[test]
    fn a_value_is_hidden_in_each_form() {
        let odd = format!("a b+{ID}é\"q\n/x");
        let hidden = hidden(&[("/id", json!(ID)), ("/odd", json!(odd))]);
        let id = "<take begin /id>";
        for form in [
            ID.to_string(),
            ID.to_lowercase(),
            ID.to_uppercase(),
            ID.replace('-', ""),
            ID.replace('-', "").to_uppercase(),
            ID.replace('-', "%2D"),
            hex::encode(ID),
            hex::encode_upper(ID),
            BASE64_STANDARD_NO_PAD.encode(ID),
        ] {
            let text = format!("write of the file /work/x{form}y.leak");
            let clean = format!("write of the file /work/x{id}y.leak");
            assert_eq!(hidden.name(&text), clean, "{form}");
            assert_eq!(hidden.text(&text), clean, "{form}");
            assert_eq!(hidden.log(&text), clean, "{form}");
        }
        let odd_json = serde_json::to_string(&odd).expect("JSON");
        for form in [
            odd.clone(),
            format!("a%20b%2B{ID}%C3%A9%22q%0A%2Fx"),
            format!("a+b%2b{ID}%c3%a9%22q%0a/x"),
            odd_json[1..odd_json.len() - 1].to_string(),
            format!("a b+{ID}\\u00e9\\\"q\\n\\/x"),
        ] {
            let text = format!("x{form}y");
            assert_eq!(hidden.name(&text), "x<take begin /odd>y", "{form}");
        }
    }

    /// Also a value of one character, at the end of the source, and of other than ASCII.
    #[test]
    fn a_value_of_the_source_is_known_at_each_place() {
        let values = ["7", "é", "ab", "7é", "orders-7f3a", "zz", "8"];
        for source in ["7", "é", "x ab", "orders-7f3a 7é", "é7éab", "a b", "AB zZ"] {
            let mut hidden = Hidden::default();
            for value in values {
                hidden.add(value, value, Kind::Text);
            }
            hidden.know(|| source.into());
            for form in &hidden.forms {
                let there = source.contains(&form.text);
                assert_eq!(form.in_source, there, "{} in {source}", form.text);
            }
        }
    }

    /// The longest value, one time each, and a text in the place of a value is not read again.
    #[test]
    fn one_value_can_be_in_another() {
        let tail = format!("{ID}-tail");
        for values in [
            [("/id", json!(ID)), ("/long", json!(tail))],
            [("/long", json!(tail)), ("/id", json!(ID))],
        ] {
            let mut hidden = hidden(&values);
            hidden.take("begin", "/word", &json!("take"));
            hidden.take("begin", "/case", &json!("begin"));
            let text = format!("{tail}.f {ID}.g take");
            let clean = "<take begin /long>.f <take begin /id>.g <take begin /word>";
            assert_eq!(hidden.name(&text), clean);
        }
    }

    /// `7` and `write` are words of the check too: only a name of the worker loses them.
    #[test]
    fn a_short_value_is_a_whole_word_of_a_name() {
        let hidden = hidden(&[
            ("/n", json!(7)),
            ("/short", json!("9")),
            ("/word", json!("write")),
            ("/grade", json!("confirmed")),
            ("/number", json!(151_008_493)),
            ("/yes", json!(true)),
            ("/no", json!(null)),
            ("/empty", json!("")),
        ]);
        let name = "/work/7-write.17.x7y/9.x9/confirmed/rewrite/1151008493/151008493.f/true";
        let clean = "/work/<take begin /n>-<take begin /word>.17.x7y/<take begin /short>.x9/<take begin /grade>/rewrite/1151008493/<take begin /number>.f/true";
        assert_eq!(hidden.name(name), clean);
        let text = "w.ts:7: write of the file x, line 9, confirmed, 151008493";
        let clean = "w.ts:7: write of the file x, line 9, confirmed, <take begin /number>";
        assert_eq!(hidden.text(text), clean);
    }

    /// The worker uses the value with no change, and only a part of it is in the name.
    #[test]
    fn a_part_of_a_value_is_hidden() {
        let url = format!(
            "https://user:s3cret-pass@tenant-{ID}.example.invalid:444/files/a%20b?sig=9f8e7d6c5b4a#x"
        );
        let mut hidden = hidden(&[
            ("/key", json!(format!("acme-{ID}/reports/sessions/2025"))),
            ("/url", json!(url)),
            ("/auth", json!("Bearer 7f3a91c20b1d4e5f")),
            ("/line", json!(" row-90210-x\n")),
            ("/api", json!("https://api2.example.com/v1")),
        ]);
        hidden.know(|| "connect to api2.example.com:443".into());
        for (name, clean) in [
            (format!("/work/acme-{ID}"), "/work/<take begin /key>"),
            (
                format!("/work/ACME-{ID}/reports").to_uppercase(),
                "/WORK/<take begin /key>/REPORTS",
            ),
            (
                format!("tcp tenant-{ID}.example.invalid:444"),
                "tcp <take begin /url>:444",
            ),
            ("/work/s3cret-pass".into(), "/work/<take begin /url>"),
            ("/work/9f8e7d6c5b4a.f".into(), "/work/<take begin /url>.f"),
            (hex::encode("7f3a91c20b1d4e5f"), "<take begin /auth>"),
            ("/work/row-90210-x.f".into(), "/work/<take begin /line>.f"),
        ] {
            assert_eq!(hidden.name(&name), clean);
            assert_eq!(hidden.text(&name), clean);
            assert_eq!(hidden.log(&name), clean);
        }
        // Plain words, short parts, and a host that the source has.
        for name in ["/work/reports/sessions/2025", "tcp api2.example.com:443"] {
            assert_eq!(hidden.name(name), name);
            assert_eq!(hidden.log(name), name);
        }
        // A value that is also a part of an earlier one is a value.
        hidden.take("next", "/host", &json!("api2.example.com"));
        assert_eq!(hidden.name("api2.example.com"), "<take next /host>");
    }

    /// Each check has another number, and one constant name.
    #[test]
    fn a_name_of_the_source_stays() {
        let mut hidden = hidden(&[("/n", json!(7))]);
        hidden.know(|| format!("{:?}", ["/work/slot-7.txt"]));
        let file = |path: &str| Thing::File {
            access: "write".into(),
            path: path.into(),
        };
        let constant = file("/work/slot-7.txt");
        assert_eq!(hidden.thing(&constant), constant);
        assert_eq!(
            hidden.thing(&file("/work/slot-7.log")),
            file("/work/slot-<take begin /n>.log")
        );
        assert_eq!(hidden.name("tenant-bc2b-7ea23"), "tenant-bc2b-7ea23");
    }

    /// A list with 1600 ids is 64 KiB, and a log can be long.
    #[test]
    fn many_values_in_a_long_text() {
        let id = |n: usize| format!("{n:08x}-0b1d-4e5f-8a6b-1c2d3e4f5a6b");
        let ids = Vec::from_iter((0..1600).map(id));
        let mut hidden = hidden(&[("/ids", json!(ids))]);
        hidden.know(|| "x".repeat(100_000));
        let line = "2026-12-23T18:00:00Z INFO call store::put 0a1b2c3d4e\n";
        let log = line.repeat(1000) + &id(1599);
        let clean = line.repeat(1000) + "<take begin /ids/1599>";
        assert_eq!(hidden.log(&log), clean);
    }

    /// The source of the worker is in the result: a value that it has is no secret.
    #[test]
    fn a_value_of_the_source_stays_in_a_text() {
        let mut hidden = hidden(&[
            ("/f", json!("store::put")),
            ("/id", json!(ID)),
            ("/n", json!(7)),
        ]);
        hidden.know(|| format!("{:?}", ["store::put", "store::7up"]));
        let text = format!("call store::put, call x::{ID}");
        let clean = "call store::put, call x::<take begin /id>";
        assert_eq!(hidden.text(&text), clean);
        assert_eq!(hidden.id("store::put"), "store::put");
        assert_eq!(hidden.id("store::7"), "store::<take begin /n>");
        assert_eq!(hidden.name("/work/store::put"), "/work/<take begin /f>");
    }

    /// Each value has a name of its own, and no name has a value.
    #[test]
    fn an_object_hides_each_value_and_each_key() {
        let hidden = hidden(&[(
            "/rows",
            json!({ "deep": { "tok": "sk-1234-5678" }, "list": [ID],
                    "k-90210-x": { "a/b": "v-1111-2222" } }),
        )]);
        let mut json: Json = serde_json::from_value(json!({
            "/work/sk-1234-5678": [ID, 1, null, true, "confirmed"],
            "k-90210-x": { "x": "v-1111-2222" },
        }))
        .expect("JSON");
        hidden.json(&mut json);
        let text = serde_json::to_string(&json).expect("JSON");
        for name in ["/rows/deep/tok>", "/rows/list/0>"] {
            assert!(text.contains(name), "{text}");
        }
        for value in ["1234", "90210", "1111", &ID[..8]] {
            assert!(!text.contains(value), "{text}");
        }
        assert!(text.contains(r#",1,null,true,"confirmed"]"#), "{text}");
    }

    #[test]
    fn two_keys_do_not_become_one() {
        let hidden = hidden(&[("/id", json!(ID))]);
        let mut json: Json =
            serde_json::from_value(json!({ ID: 1, ID.replace('-', ""): 2 })).expect("JSON");
        hidden.json(&mut json);
        assert_eq!(json.as_obj().map(|object| object.len()), Some(2));
    }

    #[test]
    fn a_large_text_shows_its_length() {
        let mut hidden = Hidden::default();
        let repeat = Repeat {
            text: "-- filler\n".into(),
            times: 1000,
            to: "/sql".into(),
        };
        hidden.repeat("too large", &repeat);
        let name = |times: usize| format!("x::{}y", "-- filler\n".repeat(times));
        let clean = "x::<repeat too large /sql: 10000 bytes>y";
        for clean_name in [hidden.name(&name(1000)), hidden.text(&name(1000))] {
            assert_eq!(clean_name, clean);
        }
        // A part of it, and a short text that is no part.
        assert_eq!(
            hidden.name(&name(30)),
            "x::<repeat too large /sql: 300 bytes>y"
        );
        assert_eq!(hidden.name(&name(3)), name(3));
    }

    #[test]
    fn a_word_is_no_secret() {
        for word in [
            "confirmed",
            "in progress",
            "order_created",
            "transactionId",
            "NOT_FOUND",
        ] {
            assert!(is_word(word), "{word}");
        }
        for secret in [
            ID,
            "sk-1234",
            "xKqJzvPwAbCd",
            "abcdefghijklmnopqrstuvwxyz",
            "",
            "a",
            "k9",
        ] {
            assert!(!is_word(secret), "{secret}");
        }
    }

    /// A warning has the first 256 bytes of a name. The value has its end after them.
    #[test]
    fn a_value_in_the_start_of_a_long_name_is_hidden() {
        let token = "k9".repeat(200);
        let mut hidden = hidden(&[("/token", json!(token))]);
        let large = Repeat {
            text: "-- filler\n".into(),
            times: 9000,
            to: "/sql".into(),
        };
        hidden.repeat("big", &large);
        let names = [format!("x::{token}"), large.text.repeat(9000)];
        let text = |name: &str| format!("w::a calls `{}`: no.", shown(name));
        hidden.cut(&json!({ "calls": [{ "id": names[0] }], (names[1].as_str()): 1 }));
        assert_eq!(
            hidden.text(&text(&names[0])),
            "w::a calls `x::<take begin /token>`: no."
        );
        assert_eq!(
            hidden.text(&text(&names[1])),
            "w::a calls `<repeat big /sql: 90000 bytes>`: no."
        );
        // A long name with no value stays as it is.
        let other = text(&"y".repeat(300));
        assert_eq!(hidden.text(&other), other);
    }
}
