// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! `repeat` of a case: a large text in its payload, for the size limits of a worker. The file has
//! a short text and a number. The large text is there only while its call runs: the sizes are
//! counted, never built, and no result has it.

use std::io;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::error::FxError;
use super::json::{Json, Obj};
use super::run::Case;
use super::take::{self, is_pointer};

const KEYS: [&str; 3] = ["text", "times", "to"];
const MIB: usize = 1024 * 1024;
/// The most JSON text of the payload of a case with a `repeat`.
const MAX_PAYLOAD: usize = 20 * MIB;
/// The most JSON text of these payloads in one run: the engine of the check keeps the payload of
/// each call to the end of the run.
const MAX_RUN: usize = 256 * MIB;

/// One large text.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Repeat {
    pub text: String,
    pub times: u64,
    /// A JSON pointer in the payload of the case. Nothing is there.
    pub to: String,
}

impl Repeat {
    /// Of a case that [`check_size`] took: `times` has no more than its bytes.
    pub fn value(&self) -> Value {
        let times = usize::try_from(self.times).unwrap_or(0);
        Value::String(self.text.repeat(times))
    }

    /// The bytes of the large text in JSON, without its quotes.
    fn bytes(&self) -> u128 {
        let one = json_bytes(&Value::String(self.text.clone())) - 2;
        one as u128 * u128::from(self.times)
    }
}

/// The `repeat` of the case `case`.
pub fn repeats_of(case: &str, given: Option<&Json>) -> Result<Vec<Repeat>, FxError> {
    let list = match given {
        None => return Ok(Vec::new()),
        Some(Json::Array(list)) => list,
        Some(_) => {
            return Err(FxError::bad(format!(
                "case `{case}`: `repeat` must be a list."
            )));
        }
    };
    (1..)
        .zip(list)
        .map(|(number, entry)| {
            repeat_of(entry)
                .map_err(|why| FxError::bad(format!("case `{case}`: `repeat` {number} {why}")))
        })
        .collect()
}

fn repeat_of(entry: &Json) -> Result<Repeat, String> {
    let none = Obj::new();
    let of = entry.as_obj().unwrap_or(&none);
    if let Some(key) = of.keys().find(|key| !KEYS.contains(&key.as_str())) {
        return Err(format!(
            "has the key `{key}`. The keys are: {}.",
            KEYS.join(", ")
        ));
    }
    let text = |key: &str| of.get(key).and_then(Json::as_str).map(String::from);
    let (Some(text), Some(times), Some(to)) = (text("text"), of.get("times"), text("to")) else {
        return Err("must be an object with a `text`, a `times` and a `to`.".into());
    };
    if text.is_empty() {
        return Err("has an empty `text`.".into());
    }
    let times = times.as_i64().and_then(|times| u64::try_from(times).ok());
    let Some(times) = times.filter(|times| *times > 0) else {
        return Err("must have a whole number from 1 as its `times`.".into());
    };
    if !is_pointer(&to) {
        return Err(format!(
            "has the to `{to}`, which is not a JSON pointer such as `/a/b`."
        ));
    }
    Ok(Repeat { text, times, to })
}

/// The size of the payload of `case`: `payload` has each other value of it, and an empty text for
/// each `repeat`. A value of a `take` counts as the largest one.
pub fn check_size(case: &Case, payload: &Value) -> Result<u128, FxError> {
    if case.repeat.is_empty() {
        return Ok(0);
    }
    let texts: u128 = case.repeat.iter().map(Repeat::bytes).sum();
    let taken = case.take.len() * take::MAX_BYTES;
    let bytes = texts + (json_bytes(payload) + taken) as u128;
    if bytes > MAX_PAYLOAD as u128 {
        return Err(FxError::bad(format!(
            "case `{}`: its payload has {bytes} bytes of JSON, and a case with a `repeat` has at \
             most {MAX_PAYLOAD} (20 MiB).",
            case.name
        )));
    }
    Ok(bytes)
}

/// `bytes`: of the payload of each call of the run ([`check_size`]).
pub fn check_run(bytes: u128) -> Result<(), FxError> {
    if bytes <= MAX_RUN as u128 {
        return Ok(());
    }
    Err(FxError::bad(format!(
        "the payloads of the cases with a `repeat` have {bytes} bytes of JSON in one run, and the \
         most is {MAX_RUN} (256 MiB). A case with mocks counts two times."
    )))
}

/// The bytes of the JSON text of `value`.
pub fn json_bytes(value: &Value) -> usize {
    let mut room = Room(usize::MAX);
    match serde_json::to_writer(&mut room, value) {
        Ok(()) => usize::MAX - room.0,
        Err(_) => usize::MAX,
    }
}

/// Takes this number of bytes, and keeps none.
struct Room(usize);

impl io::Write for Room {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let left = self.0.checked_sub(bytes.len());
        self.0 = left.ok_or_else(|| io::Error::other("no room"))?;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::super::take::{Answers, Take, check_payloads};
    use super::*;
    use serde_json::json;

    fn json(text: &str) -> Json {
        serde_json::from_str(text).expect("JSON")
    }

    fn case(name: &str, payload: &str, repeat: &[(&str, u64, &str)]) -> Case {
        let repeat = repeat.iter().map(|(text, times, to)| Repeat {
            text: (*text).into(),
            times: *times,
            to: (*to).into(),
        });
        Case {
            function: format!("w::{name}"),
            name: name.into(),
            payload: Some(json(payload)),
            repeat: repeat.collect(),
            ..Case::default()
        }
    }

    fn refused(cases: &[Case]) -> String {
        check_payloads(cases).expect_err("refused").to_string()
    }

    #[test]
    fn a_case_gets_its_large_texts() {
        let mut query = case(
            "q",
            r#"{"db": "main", "list": [1], "in": {}}"#,
            &[
                ("-- filler\n", 110_000, "/sql"),
                ("é\"", 2, "/in/a~1b"),
                ("ab", 1, "/list/1"),
            ],
        );
        query.take = vec![Take {
            case: "a".into(),
            from: "/id".into(),
            to: "/id".into(),
        }];
        let cases = [case("a", "{}", &[]), query.clone()];
        check_payloads(&cases).expect("a good file");
        let mut answers = Answers::new(&cases);
        answers.keep("a", Some(&json!({ "id": 7 })));
        let payload = answers.payload(&query).expect("a payload");
        assert_eq!(payload["sql"].as_str().map(str::len), Some(1_100_000));
        assert_eq!(payload["sql"], "-- filler\n".repeat(110_000));
        assert_eq!(payload["in"], json!({ "a/b": "é\"é\"" }));
        assert_eq!(payload["list"], json!([1, "ab"]));
        assert_eq!(
            [&payload["id"], &payload["db"]],
            [&json!(7), &json!("main")]
        );
        // With no payload, the text goes into `{}`.
        query.payload = None;
        query.take.clear();
        query.repeat.truncate(1);
        let payload = Answers::default().payload(&query).expect("a payload");
        assert_eq!(payload.as_object().map(|map| map.len()), Some(1));
    }

    #[test]
    fn each_refusal_of_a_repeat() {
        let shape = "must be an object with a `text`, a `times` and a `to`.";
        let whole = "must have a whole number from 1 as its `times`.";
        for (entry, why) in [
            ("1", shape),
            (r#"{"text": "x", "to": "/a"}"#, shape),
            (r#"{"text": 1, "times": 2, "to": "/a"}"#, shape),
            (
                r#"{"text": "x", "times": 2, "to": "/a", "end": "y"}"#,
                "has the key `end`. The keys are: text, times, to.",
            ),
            (
                r#"{"text": "", "times": 2, "to": "/a"}"#,
                "has an empty `text`.",
            ),
            (r#"{"text": "x", "times": 0, "to": "/a"}"#, whole),
            (r#"{"text": "x", "times": -1, "to": "/a"}"#, whole),
            (r#"{"text": "x", "times": 1.5, "to": "/a"}"#, whole),
            (r#"{"text": "x", "times": "2", "to": "/a"}"#, whole),
            (r#"{"text": "x", "times": 1e30, "to": "/a"}"#, whole),
            (
                r#"{"text": "x", "times": 2, "to": "a"}"#,
                "has the to `a`, which is not a JSON pointer such as `/a/b`.",
            ),
        ] {
            let good = r#"{"text": "x", "times": 1, "to": "/x"}"#;
            let refused = repeats_of("c", Some(&json(&format!("[{good}, {entry}]"))));
            let refused = refused.expect_err(entry).to_string();
            assert_eq!(refused, format!("case `c`: `repeat` 2 {why}"));
        }
        let refused = repeats_of("c", Some(&json("{}"))).expect_err("refused");
        assert_eq!(refused.to_string(), "case `c`: `repeat` must be a list.");
        assert_eq!(repeats_of("c", None).expect("none"), []);
    }

    #[test]
    fn each_place_has_one_value() {
        let payload = r#"{"list": [1], "text": "x", "null": null, "in": {}}"#;
        let to = |to: &str| refused(&[case("c", payload, &[("x", 1, to)])]);
        let there = "the payload has a value there.";
        for at in ["", "/text", "/null", "/in", "/list/0"] {
            assert_eq!(
                to(at),
                format!("case `c`: `repeat` 1 goes to `{at}`, and {there}")
            );
        }
        for at in ["/no/x", "/text/x", "/null/x", "/list/2", "/list/-"] {
            let none = "the payload has no object or list for it.";
            assert_eq!(
                to(at),
                format!("case `c`: `repeat` 1 goes to `{at}`, and {none}")
            );
        }
        let both = |take: &str, repeat: &str| {
            let mut both = case("c", payload, &[("x", 1, "/other"), ("x", 1, repeat)]);
            both.take = vec![Take {
                case: "a".into(),
                from: String::new(),
                to: take.into(),
            }];
            refused(&[case("a", "{}", &[]), both])
        };
        for (take, repeat) in [
            ("/n", "/n"),
            ("/in", "/in/x"),
            ("/in/x", "/in"),
            ("/n", "/n/x"),
        ] {
            assert_eq!(
                both(take, repeat),
                format!(
                    "case `c`: `repeat` 2 goes to `{repeat}`, and `take` 1 goes to `{take}`: one is in the other."
                )
            );
        }
        assert_eq!(
            both("/n", "/other"),
            "case `c`: `repeat` 2 goes to `/other`, and `repeat` 1 goes to `/other`: one is in the other."
        );
    }

    /// The bytes are the ones of the JSON, as a message has them, and are counted before any
    /// text is built.
    #[test]
    fn a_payload_and_a_run_have_a_limit() {
        // `{"a":""}` has 8 bytes.
        let most = (MAX_PAYLOAD - 8) as u64;
        let of = |text: &str, times: u64| case("c", "{}", &[(text, times, "/a")]);
        let size = |payload: &Case| {
            let payload = Answers::default().payload(payload).expect("a payload");
            serde_json::to_string(&payload).expect("JSON").len()
        };
        check_payloads(&[of("x", most)]).expect("the largest one");
        assert_eq!(size(&of("x", most)), MAX_PAYLOAD);
        let why = |bytes: &str| {
            format!(
                "case `c`: its payload has {bytes} bytes of JSON, and a case with a `repeat` has at most 20971520 (20 MiB)."
            )
        };
        assert_eq!(refused(&[of("x", most + 1)]), why("20971521"));
        // One byte of text can be six of JSON.
        assert_eq!(refused(&[of("\u{1}", most / 6 + 1)]), why("20971526"));
        check_payloads(&[of("\n\u{1}é", most / 10)]).expect("less");
        assert!(size(&of("\n\u{1}é", most / 10)) <= MAX_PAYLOAD);
        // No number is too large to count.
        let huge = refused(&[of(&"x".repeat(1000), i64::MAX as u64)]);
        assert_eq!(huge, why("9223372036854775807008"));
        // The rest of the payload counts, and a `take` as its largest value.
        let rest = format!(r#"{{"b": "{}"}}"#, "y".repeat(MAX_PAYLOAD));
        assert!(refused(&[case("c", &rest, &[("x", 1, "/a")])]).contains("20971536 bytes"));
        check_payloads(&[case("c", &rest, &[])]).expect("no `repeat`");
        let mut taking = of("x", most);
        taking.take = vec![Take {
            case: "a".into(),
            from: String::new(),
            to: "/b".into(),
        }];
        assert!(refused(&[case("a", "{}", &[]), taking]).contains(" bytes of JSON"));

        // Twelve of the largest payloads fit in a run, and a case with mocks has two calls.
        let mut run = vec![of("x", most); 12];
        check_payloads(&run).expect("240 MiB");
        run[0].mocks = vec![Obj::new()];
        let two = "the payloads of the cases with a `repeat` have 272629760 bytes of JSON in one run, and the most is 268435456 (256 MiB). A case with mocks counts two times.";
        assert_eq!(refused(&run), two);
    }
}
