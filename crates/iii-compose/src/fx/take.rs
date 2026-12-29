// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! `take` of a case: values from the answers of earlier cases of the same run, for its payload.
//!
//! ```text
//!  case `begin` ─► its answer {"transaction": {"id": "7f3a"}}
//!                                │ from: /transaction/id
//!  case `commit`, its payload ◄──┘ to: /transaction_id    as each caller of the worker does
//! ```
//!
//! The file says where each value goes. The value is data of the worker under test: it goes into
//! the payload and nowhere else, not into an error text, the list or a log of the check.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::error::FxError;
use super::hide::Hidden;
use super::json::{Json, Obj};
use super::repeat::{check_run, check_size, json_bytes};
use super::run::{Case, by_function};

const KEYS: [&str; 3] = ["case", "from", "to"];
/// The most JSON text that a value has.
pub const MAX_BYTES: usize = 64 * 1024;
/// The most lists and objects, one in the other, that a value has. A message has at most 128.
const MAX_DEPTH: usize = 32;

/// The start of the error of a case that did not get its value, and so was not called. No worker
/// can give this error: the check writes the code of a worker's error in a text of its own.
pub const NO_VALUE: &str = "no value for its `take`";

/// One value of an earlier case.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Take {
    /// The name of the earlier case.
    pub case: String,
    /// A JSON pointer in its answer.
    pub from: String,
    /// A JSON pointer in the payload of this case.
    pub to: String,
}

/// The `take` of the case `case`.
pub fn takes_of(case: &str, given: Option<&Json>) -> Result<Vec<Take>, FxError> {
    let list = match given {
        None => return Ok(Vec::new()),
        Some(Json::Array(list)) => list,
        Some(_) => {
            return Err(FxError::bad(format!(
                "case `{case}`: `take` must be a list."
            )));
        }
    };
    (1..)
        .zip(list)
        .map(|(number, entry)| {
            let bad = |why: String| FxError::bad(format!("case `{case}`: `take` {number} {why}"));
            let none = Obj::new();
            let entry = entry.as_obj();
            let of = entry.unwrap_or(&none);
            if let Some(key) = of.keys().find(|key| !KEYS.contains(&key.as_str())) {
                return Err(bad(format!(
                    "has the key `{key}`. The keys are: {}.",
                    KEYS.join(", ")
                )));
            }
            let texts = KEYS.map(|key| of.get(key).and_then(Json::as_str).map(String::from));
            let [Some(case), Some(from), Some(to)] = texts else {
                return Err(bad(
                    "must be an object with a `case`, a `from` and a `to`, each a text.".into(),
                ));
            };
            for (key, pointer) in [("from", &from), ("to", &to)] {
                if !is_pointer(pointer) {
                    return Err(bad(format!(
                        "has the {key} `{pointer}`, which is not a JSON pointer such as `/a/b`."
                    )));
                }
            }
            Ok(Take { case, from, to })
        })
        .collect()
}

/// Each `take` and each `repeat` of the cases of one run has its place in the payload, each `take`
/// has its case, which runs before, and no payload is too large.
pub fn check_payloads(cases: &[Case]) -> Result<(), FxError> {
    let in_order: Vec<&Case> = by_function(cases).into_values().flatten().collect();
    let mut bytes = 0;
    for (at, case) in in_order.iter().enumerate() {
        let mut places = Places {
            payload: payload_of(case),
            used: Vec::new(),
        };
        for (number, take) in (1..).zip(&case.take) {
            let what = format!("`take` {number}");
            let of = &take.case;
            let mut named = in_order.iter().enumerate().filter(|(_, c)| c.name == *of);
            let wrong = match (named.next(), named.next()) {
                (None, _) => "this run has no such case.",
                (_, Some(_)) => "more than one case of this run has this name.",
                (Some((_, named)), _) if named.has_error_answer() => {
                    "a call or a request gets an error in that case, so only one of the two runs \
                     has its answer. Take the value from a case that works."
                }
                (Some((earlier, _)), _) if earlier >= at => {
                    return Err(FxError::bad(format!(
                        "case `{}`: {what} names the case `{of}`, which does not run before this \
                         one. The functions run in the order of their first case, each with all \
                         of its cases.",
                        case.name
                    )));
                }
                _ => "",
            };
            if !wrong.is_empty() {
                return Err(FxError::bad(format!(
                    "case `{}`: {what} names the case `{of}`, and {wrong}",
                    case.name
                )));
            }
            places.add(&case.name, what, &take.to, Value::Null)?;
        }
        for (number, repeat) in (1..).zip(&case.repeat) {
            let what = format!("`repeat` {number}");
            places.add(&case.name, what, &repeat.to, Value::String(String::new()))?;
        }
        let runs = 1 + u128::from(!case.mocks.is_empty());
        bytes += runs * check_size(case, &places.payload)?;
    }
    check_run(bytes)
}

/// The places of a payload that a case fills.
struct Places {
    payload: Value,
    /// What fills each one, and where.
    used: Vec<(String, String)>,
}

impl Places {
    /// `value` stands for the one of the call: an empty text for a `repeat`.
    fn add(&mut self, case: &str, what: String, to: &str, value: Value) -> Result<(), FxError> {
        let bad = |why: String| {
            Err(FxError::bad(format!(
                "case `{case}`: {what} goes to `{to}`, and {why}"
            )))
        };
        let one_in_other = |a: &str, b: &str| a == b || b.starts_with(&format!("{a}/"));
        let mut used = self.used.iter();
        if let Some((other, at)) = used.find(|(_, at)| one_in_other(at, to) || one_in_other(to, at))
        {
            return bad(format!("{other} goes to `{at}`: one is in the other."));
        }
        // A `take` replaces a placeholder. The file says a `repeat` in full: another value at its
        // place is a mistake.
        if value.is_string() && self.payload.pointer(to).is_some() {
            return bad("the payload has a value there.".into());
        }
        if !put(&mut self.payload, to, value) {
            return bad("the payload has no object or list for it.".into());
        }
        self.used.push((what, to.to_string()));
        Ok(())
    }
}

/// What the cases of a run take, from the answers so far.
#[derive(Debug, Default)]
pub struct Answers {
    /// By the case and the pointer in its answer: the value, or why there is none.
    values: BTreeMap<(String, String), Result<Value, String>>,
    /// The values, and the large texts of the cases.
    hidden: Hidden,
}

impl Answers {
    pub fn new(cases: &[Case]) -> Self {
        let takes = cases.iter().flat_map(|case| &case.take);
        let none = |take: &Take| Err(format!("the case `{}` did not run", take.case));
        let values = takes.map(|take| ((take.case.clone(), take.from.clone()), none(take)));
        let mut hidden = Hidden::default();
        for case in cases {
            for repeat in &case.repeat {
                hidden.repeat(&case.name, repeat);
            }
        }
        Self {
            values: values.collect(),
            hidden,
        }
    }

    /// No text of the check has these.
    pub fn hidden(&self) -> &Hidden {
        &self.hidden
    }

    /// Hides the id of the connection that makes the call of a case.
    pub fn hide_caller(&mut self, id: &str) {
        self.hidden.caller(id);
    }

    /// Hides what the cases take from `answer`, of one run of `case`. `is_case`: they take it from
    /// this run.
    pub fn hide(&mut self, case: &str, answer: &Value, is_case: bool) {
        for (_, from) in self.values.keys().filter(|(of, _)| of == case) {
            let run = if is_case { "" } else { ", no mocks:" };
            if let Ok(value) = value_at(answer, from) {
                self.hidden.take(&format!("{case}{run}"), from, &value);
            }
        }
    }

    /// Keeps what other cases take from the answer of `case`; None: the case did not pass.
    pub fn keep(&mut self, case: &str, answer: Option<&Value>) {
        for ((of, from), value) in &mut self.values {
            if of == case {
                *value = match answer {
                    None => Err(format!("the case `{case}` did not pass")),
                    Some(answer) => value_at(answer, from).map_err(|why| {
                        format!("`{from}` of the answer of the case `{case}` {why}")
                    }),
                };
            }
        }
    }

    /// The payload of the call of `case`, with the values that it takes and its large texts; else
    /// why there is none.
    pub fn payload(&self, case: &Case) -> Result<Value, String> {
        let mut payload = payload_of(case);
        for (number, take) in (1..).zip(&case.take) {
            let key = (take.case.clone(), take.from.clone());
            let value = match self.values.get(&key) {
                Some(Ok(value)) => value.clone(),
                Some(Err(why)) => return Err(format!("{NO_VALUE} {number}: {why}")),
                None => return Err(format!("{NO_VALUE} {number}")),
            };
            if !put(&mut payload, &take.to, value) {
                return Err(format!(
                    "{NO_VALUE} {number}: the payload has no place for it"
                ));
            }
        }
        for repeat in &case.repeat {
            put(&mut payload, &repeat.to, repeat.value());
        }
        Ok(payload)
    }
}

/// A case with no `payload` is called with `{}`.
fn payload_of(case: &Case) -> Value {
    case.payload.as_ref().map_or_else(
        || json!({}),
        |payload| serde_json::to_value(payload).unwrap_or(Value::Null),
    )
}

/// The value at `from`, if it has the size of a value that a caller gives back.
fn value_at(answer: &Value, from: &str) -> Result<Value, String> {
    let value = answer.pointer(from).ok_or("is not there")?;
    if !is_flat(value, MAX_DEPTH) {
        return Err(format!("has more than {MAX_DEPTH} levels"));
    }
    if json_bytes(value) > MAX_BYTES {
        return Err(format!("has more than {} KiB", MAX_BYTES / 1024));
    }
    Ok(value.clone())
}

/// `value` has at most `levels` lists and objects, one in the other.
fn is_flat(value: &Value, levels: usize) -> bool {
    let less = levels.checked_sub(1);
    match value {
        Value::Array(items) => less.is_some_and(|less| items.iter().all(|v| is_flat(v, less))),
        Value::Object(map) => less.is_some_and(|less| map.values().all(|v| is_flat(v, less))),
        _ => true,
    }
}

/// RFC 6901: empty, or each part after a `/`, with `~` only in `~0` and `~1`.
pub fn is_pointer(text: &str) -> bool {
    let mut after = text.split('~').skip(1);
    (text.is_empty() || text.starts_with('/')) && after.all(|rest| rest.starts_with(['0', '1']))
}

/// Puts `value` at `to`: replaces what is there, or adds it to the object or at the end of the
/// list. False: nothing is there that can have it.
pub(super) fn put(payload: &mut Value, to: &str, value: Value) -> bool {
    let Some((parent, key)) = to.rsplit_once('/') else {
        return false;
    };
    let key = key.replace("~1", "/").replace("~0", "~");
    match payload.pointer_mut(parent) {
        Some(Value::Object(map)) => {
            map.insert(key, value);
            true
        }
        Some(Value::Array(items)) => {
            let at = key.parse::<usize>().ok();
            match at.filter(|at| at.to_string() == key && *at <= items.len()) {
                Some(at) if at == items.len() => items.push(value),
                Some(at) => items[at] = value,
                None => return false,
            }
            true
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn json(text: &str) -> Json {
        serde_json::from_str(text).expect("JSON")
    }

    fn case(function: &str, name: &str, payload: &str, take: &[(&str, &str, &str)]) -> Case {
        let take = take.iter().map(|(case, from, to)| Take {
            case: (*case).into(),
            from: (*from).into(),
            to: (*to).into(),
        });
        Case {
            function: function.into(),
            name: name.into(),
            payload: Some(json(payload)),
            take: take.collect(),
            ..Case::default()
        }
    }

    #[test]
    fn a_case_takes_nothing_from_a_case_with_an_error_answer() {
        let answer = r#"{"type": "function", "function": "x::y", "response": {"error": {}}}"#;
        let mut begin = case("db::begin", "begin", "{}", &[]);
        begin
            .mocks
            .push(json(answer).as_obj().cloned().expect("a mock"));
        let take = [("begin", "/id", "/id")];
        let commit = case("db::commit", "commit", r#"{"id": ""}"#, &take);
        let error = check_payloads(&[begin, commit]).expect_err("a refusal");
        let error = error.to_string();
        assert!(
            error.contains("a call or a request gets an error in that case"),
            "{error}"
        );
    }

    #[test]
    fn a_case_gets_the_values_of_earlier_answers() {
        let commit = case(
            "db::commit",
            "commit",
            r#"{"id": "old", "a/b": {}, "list": ["x"], "stays": 1}"#,
            &[
                ("begin", "/transaction/id", "/id"),
                ("begin", "/rows/1", "/a~1b/new~0"),
                ("begin", "", "/list/1"),
                ("other", "/n", "/list/0"),
            ],
        );
        let cases = [
            case("db::begin", "begin", "{}", &[]),
            case("db::begin", "other", "{}", &[]),
            commit.clone(),
        ];
        check_payloads(&cases).expect("a good file");
        let mut answers = Answers::new(&cases);
        let answer = json!({ "transaction": { "id": "7f3a" }, "rows": [1, { "r": 2 }] });
        answers.keep("begin", Some(&answer));
        let refused = answers.payload(&commit).expect_err("no answer yet");
        assert_eq!(
            refused,
            "no value for its `take` 4: the case `other` did not run"
        );
        answers.keep("other", Some(&json!({ "n": null, "id": "not this" })));
        assert_eq!(
            answers.payload(&commit).expect("a payload"),
            json!({ "id": "7f3a", "a/b": { "new~": { "r": 2 } }, "list": [null, answer],
                    "stays": 1 })
        );
        // With no payload, the value goes into `{}`.
        let mut bare = case("db::commit", "commit", "{}", &[("begin", "/rows", "/rows")]);
        bare.payload = None;
        let mut answers = Answers::new(std::slice::from_ref(&bare));
        answers.keep("begin", Some(&answer));
        let payload = answers.payload(&bare).expect("a payload");
        assert_eq!(payload, json!({ "rows": [1, { "r": 2 }] }));
    }

    #[test]
    fn a_case_with_no_value_says_why() {
        let commit = case("w::b", "b", "{}", &[("a", "/id", "/id")]);
        let ends = |answer: Option<Value>| {
            let mut answers = Answers::new(std::slice::from_ref(&commit));
            answers.keep("a", answer.as_ref());
            answers.payload(&commit)
        };
        let why = |text: &str| Err(format!("no value for its `take` 1: {text}"));
        assert_eq!(ends(None), why("the case `a` did not pass"));
        for answer in [json!({}), json!([{ "id": 1 }]), json!("id"), Value::Null] {
            let there = "`/id` of the answer of the case `a` is not there";
            assert_eq!(ends(Some(answer)), why(there));
        }
        let nested = |levels: usize| (0..levels).fold(json!(1), |value, _| json!([value]));
        let of = |value: Value| ends(Some(json!({ "id": value })));
        assert_eq!(of(nested(32)), Ok(json!({ "id": nested(32) })));
        let deep = "`/id` of the answer of the case `a` has more than 32 levels";
        assert_eq!(of(nested(33)), why(deep));
        assert_eq!(of(json!({ "x": nested(32) })), why(deep));
        // The quotes count.
        let text = |length: usize| json!("x".repeat(length));
        assert_eq!(of(text(65_534)), Ok(json!({ "id": text(65_534) })));
        let huge = "`/id` of the answer of the case `a` has more than 64 KiB";
        assert_eq!(of(text(65_535)), why(huge));
        // What is in the answer beside the value does not count.
        let beside = json!({ "id": 1, "huge": text(100_000), "deep": nested(100) });
        assert_eq!(ends(Some(beside)), Ok(json!({ "id": 1 })));
    }

    /// The names in a value are data: only the file says where a value goes, and from where.
    #[test]
    fn a_value_with_special_names_is_only_a_value() {
        let cases = [
            case("w::a", "a", "{}", &[]),
            case(
                "w::b",
                "b",
                r#"{"keep": 1, "to": {}}"#,
                &[("a", "/v", "/to/v"), ("a", "/~0~1", "/to/w")],
            ),
        ];
        check_payloads(&cases).expect("a good file");
        let value = json!({ "take": [{ "case": "a", "from": "", "to": "/keep" }], "": 2,
            "_caller_worker_id": "x", "fx_context": { "tier": "all" }, "metadata": { "a": 1 },
            "baggage": { "a": "b" }, "mocks": [], "__proto__": { "x": 1 }, "/keep": 2 });
        let mut answers = Answers::new(&cases);
        answers.keep("a", Some(&json!({ "v": value, "~/": "../../etc/$(id)" })));
        assert_eq!(
            answers.payload(&cases[1]).expect("a payload"),
            json!({ "keep": 1, "to": { "v": value, "w": "../../etc/$(id)" } })
        );
    }

    #[test]
    fn each_refusal_of_a_take() {
        let keys = "The keys are: case, from, to.";
        let shape = "must be an object with a `case`, a `from` and a `to`, each a text.";
        let pointer = |key: &str, text: &str| {
            format!("has the {key} `{text}`, which is not a JSON pointer such as `/a/b`.")
        };
        for (entry, why) in [
            ("1", shape.to_string()),
            (r#"{"case": "a", "from": "/x"}"#, shape.into()),
            (r#"{"case": 1, "from": "/x", "to": "/y"}"#, shape.into()),
            (
                r#"{"case": "a", "from": "/x", "to": "/y", "run": "b"}"#,
                format!("has the key `run`. {keys}"),
            ),
            (
                r#"{"case": "a", "from": "x", "to": "/y"}"#,
                pointer("from", "x"),
            ),
            (
                r#"{"case": "a", "from": "/~2", "to": "/y"}"#,
                pointer("from", "/~2"),
            ),
            (
                r#"{"case": "a", "from": "", "to": "/y~"}"#,
                pointer("to", "/y~"),
            ),
        ] {
            let good = r#"{"case": "a", "from": "", "to": "/a"}"#;
            let refused = takes_of("c", Some(&json(&format!("[{good}, {entry}]"))));
            let refused = refused.expect_err(entry).to_string();
            assert_eq!(refused, format!("case `c`: `take` 2 {why}"));
        }
        let refused = takes_of("c", Some(&json("{}"))).expect_err("refused");
        assert_eq!(refused.to_string(), "case `c`: `take` must be a list.");
        assert_eq!(takes_of("c", None).expect("none"), []);
    }

    /// The order is the one of the run, not the one of the file.
    #[test]
    fn a_take_that_cannot_work_is_refused_before_the_start() {
        let order = "which does not run before this one. The functions run in the order of their \
                     first case, each with all of its cases.";
        let refused = |cases: &[Case]| check_payloads(cases).expect_err("refused").to_string();
        let taking = |take: &[(&str, &str, &str)]| {
            let payload = r#"{"list": [1], "text": "x", "in": {}}"#;
            refused(&[
                case("w::a", "a", "{}", &[]),
                case("w::a", "two", "{}", &[]),
                case("w::a", "two", "{}", &[]),
                case("w::b", "b", payload, take),
                case("w::b", "c", "{}", &[]),
            ])
        };
        for (of, why) in [
            ("x", "and this run has no such case.".to_string()),
            (
                "two",
                "and more than one case of this run has this name.".into(),
            ),
            ("b", order.into()),
            ("c", order.into()),
        ] {
            let text = format!("case `b`: `take` 1 names the case `{of}`, {why}");
            assert_eq!(taking(&[(of, "/id", "/id")]), text);
        }
        for to in [
            "",
            "/no/id",
            "/text/id",
            "/list/2",
            "/list/-",
            "/list/x",
            "/list/01",
            "/list/0/x",
        ] {
            assert_eq!(
                taking(&[("a", "", to)]),
                format!(
                    "case `b`: `take` 1 goes to `{to}`, and the payload has no object or list for it."
                )
            );
        }
        for (one, two) in [
            ("/in", "/in"),
            ("/in", "/in/x"),
            ("/in/x", "/in"),
            ("/n", "/n/x"),
        ] {
            assert_eq!(
                taking(&[("a", "", one), ("a", "", two)]),
                format!(
                    "case `b`: `take` 2 goes to `{two}`, and `take` 1 goes to `{one}`: one is in the other."
                )
            );
        }
        // `w::b` has an earlier case, so all of its cases run before `w::a`.
        let late = refused(&[
            case("w::b", "first", "{}", &[]),
            case("w::a", "a", "{}", &[]),
            case("w::b", "b", "{}", &[("a", "/id", "/id")]),
        ]);
        assert_eq!(
            late,
            format!("case `b`: `take` 1 names the case `a`, {order}")
        );
    }
}
