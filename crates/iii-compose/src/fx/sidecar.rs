// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! What a case gives to its call beside the payload: `metadata`, `baggage` and `caller`. The first
//! two are words of a caller, as the payload is: the engine takes no worker, no namespace and no
//! effects context from them. A name that the engine writes itself is refused, and so is a baggage that a worker
//! would not get as it is written.

use iii_helpers::observability::{
    extract_baggage, inject_baggage,
    opentelemetry::{Context, KeyValue, baggage::BaggageExt},
};
use indexmap::IndexMap;

use super::error::FxError;
use super::json::{Json, Obj, py_str};
use super::own;
use super::run::CallFrom;

/// The baggage key that the engine sets to the function of each call.
const FUNCTION_ID: &str = "iii.function.id";
/// The names that the engine writes in a call, or beside it.
const RESERVED: [&str; 3] = ["_caller_worker_id", "fx_context", FUNCTION_ID];
/// The longest entry of a baggage that each SDK reads.
const MAX_ENTRY: usize = 4096;

/// The `metadata` of the case `case`.
pub fn metadata_of(case: &str, given: Option<&Json>) -> Result<Option<Obj>, FxError> {
    let Some(given) = given else {
        return Ok(None);
    };
    let Json::Object(metadata) = given else {
        return Err(FxError::bad(format!(
            "case `{case}`: `metadata` must be an object."
        )));
    };
    not_reserved(case, "metadata", metadata)?;
    Ok(Some(metadata.clone()))
}

/// The `caller` of the case `case`, which calls `function`. It has no name: no case can say that it is
/// another worker.
pub fn caller_of(
    case: &str,
    function: &str,
    given: Option<&Json>,
) -> Result<Option<CallFrom>, FxError> {
    let Some(given) = given else {
        return Ok(None);
    };
    let caller = given.as_obj().filter(|caller| caller.len() == 1);
    let observer = caller.and_then(|caller| caller.get("observer"));
    match observer.and_then(Json::as_obj) {
        Some(options) if options.is_empty() => match own::hosted(function) {
            Some(why) => Err(FxError::bad(format!("case `{case}`: `{function}` {why}."))),
            None => Ok(Some(CallFrom::Observer)),
        },
        _ => Err(FxError::bad(format!(
            "case `{case}`: `caller` is `{}`. It is `{{ \"observer\": {{}} }}`, for the call of an observer. \
             With no `caller`, no function makes the call.",
            py_str(given)
        ))),
    }
}

/// The `baggage` of the case `case`, which calls `function`.
pub fn baggage_of(
    case: &str,
    function: &str,
    given: Option<&Json>,
) -> Result<IndexMap<String, String>, FxError> {
    let Some(given) = given else {
        return Ok(IndexMap::new());
    };
    let shape = || {
        FxError::bad(format!(
            "case `{case}`: `baggage` must be an object of texts."
        ))
    };
    let given = given.as_obj().ok_or_else(shape)?;
    not_reserved(case, "baggage", given)?;
    let baggage = given
        .iter()
        .map(|(key, value)| Some((key.clone(), value.as_str()?.to_string())))
        .collect::<Option<IndexMap<_, _>>>()
        .ok_or_else(shape)?;
    let mut entries = baggage.iter();
    let percent = entries.find(|(key, value)| key.contains('%') || value.contains('%'));
    let percent = percent.map(|(key, _)| key.as_str());
    if let Some(key) = percent.or_else(|| lost(&baggage, function)) {
        return Err(FxError::bad(format!(
            "case `{case}`: the `baggage` entry `{key}` does not reach the worker as it is \
             written. A key is an HTTP token. A value has no space at its start or end. None of \
             the two has a `%`. A baggage has at most 63 entries, 4096 bytes in an entry and 8192 \
             bytes in all."
        )));
    }
    Ok(baggage)
}

fn not_reserved(case: &str, part: &str, given: &Obj) -> Result<(), FxError> {
    match RESERVED.iter().find(|name| given.contains_key(**name)) {
        None => Ok(()),
        Some(name) => Err(FxError::bad(format!(
            "case `{case}`: `{part}` has the key `{name}`, which only the engine sets."
        ))),
    }
}

/// The first entry that a worker does not get as it is: the header drops or changes it. The
/// header is the one that the engine sends, with its own entry.
fn lost<'a>(baggage: &'a IndexMap<String, String>, function: &str) -> Option<&'a str> {
    // Its own entry first: the last ones are lost when there are too many.
    let own = KeyValue::new(FUNCTION_ID, function.to_string());
    let given = baggage.iter();
    let given = given.map(|(key, value)| KeyValue::new(key.clone(), value.clone()));
    let entries = [own].into_iter().chain(given);
    let header = {
        let _sent = Context::new().with_baggage(entries).attach();
        inject_baggage().unwrap_or_default()
    };
    let got = extract_baggage(&header);
    let got = got.baggage();
    let long = |key: &str| {
        let start = format!("{key}=");
        let mut entries = header.split(',');
        entries.any(|entry| entry.starts_with(&start) && entry.len() > MAX_ENTRY)
    };
    baggage
        .iter()
        .find(|(key, value)| {
            got.get(key.as_str()).map(|got| got.as_str()) != Some(value.as_str()) || long(key)
        })
        .map(|(key, _)| key.as_str())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn json(text: &str) -> Json {
        serde_json::from_str(text).expect("JSON")
    }

    fn baggage(text: &str) -> Result<IndexMap<String, String>, String> {
        baggage_of("c", "w::f", Some(&json(text))).map_err(|error| error.to_string())
    }

    #[test]
    fn a_case_gives_what_the_harness_gives() {
        let given = json(r#"{"__harness_session": "s-1", "deep": {"a": [1, null]}}"#);
        let metadata = metadata_of("c", Some(&given)).expect("metadata");
        assert_eq!(metadata.map(Json::Object), Some(given));
        assert_eq!(metadata_of("c", None).expect("none"), None);

        let text = r#"{"iii.session.id": "console-7f3a deepwork, a=b; \"é\" 100",
                       "iii.message.id": "m-1", "iii.tag.hidden": "", "x": "a"}"#;
        let read = baggage(text).expect("baggage");
        assert_eq!(
            read["iii.session.id"],
            "console-7f3a deepwork, a=b; \"é\" 100"
        );
        assert_eq!(read.len(), 4);
        assert!(baggage("{}").expect("empty").is_empty());
        assert!(baggage_of("c", "w::f", None).expect("none").is_empty());
    }

    /// No name of the engine: the caller, the effects context, the function of the call.
    #[test]
    fn a_name_of_the_engine_is_refused() {
        for name in RESERVED {
            let given = json(&format!(r#"{{"a": "b", "{name}": "x"}}"#));
            let refused = metadata_of("c", Some(&given)).expect_err("refused");
            assert_eq!(
                refused.to_string(),
                format!("case `c`: `metadata` has the key `{name}`, which only the engine sets.")
            );
            let refused = baggage_of("c", "w::f", Some(&given)).expect_err("refused");
            assert_eq!(
                refused.to_string(),
                format!("case `c`: `baggage` has the key `{name}`, which only the engine sets.")
            );
        }
        // The header decodes it to the key of the engine.
        let hidden = baggage(r#"{"iii%2Efunction%2Eid": "w::other"}"#).expect_err("refused");
        assert!(hidden.contains("`iii%2Efunction%2Eid` does not reach the worker"));
    }

    /// The engine sends a `%` as it is, and each SDK reads it in its own way: a Node worker gets
    /// no entry with `100%`.
    #[test]
    fn a_percent_is_refused() {
        for (key, value) in [("a", "100%"), ("b", "a%zz"), ("c", "%41"), ("d%", "x")] {
            let text = serde_json::json!({ "first": "x", key: value }).to_string();
            let why = baggage(&text).expect_err("refused");
            let start = format!("case `c`: the `baggage` entry `{key}` does not reach the worker");
            assert!(why.starts_with(&start), "{why}");
        }
    }

    #[test]
    fn a_wrong_shape_is_refused() {
        for text in ["null", "[]", "\"x\"", "1"] {
            let refused = metadata_of("c", Some(&json(text))).expect_err("refused");
            assert_eq!(
                refused.to_string(),
                "case `c`: `metadata` must be an object."
            );
            let why = "case `c`: `baggage` must be an object of texts.";
            assert_eq!(baggage(text).expect_err("refused"), why);
        }
        for text in [r#"{"a": 1}"#, r#"{"a": null}"#, r#"{"a": {"b": "c"}}"#] {
            let why = "case `c`: `baggage` must be an object of texts.";
            assert_eq!(baggage(text).expect_err("refused"), why);
        }
    }

    #[test]
    fn a_baggage_that_changes_on_its_way_is_refused() {
        let long = |bytes: usize| format!(r#"{{"k": "{}"}}"#, "x".repeat(bytes));
        let many = |entries: usize| {
            let entries: Vec<String> = (0..entries).map(|n| format!(r#""k{n}": "v""#)).collect();
            format!("{{{}}}", entries.join(","))
        };
        let four = format!(
            "{{{}}}",
            ["a", "b", "c", "d"]
                .map(|key| format!(r#""{key}": "{}""#, "x".repeat(2100)))
                .join(",")
        );
        for text in [
            r#"{"": "v"}"#,
            r#"{"a b": "v"}"#,
            r#"{"é": "v"}"#,
            r#"{"a,b": "v"}"#,
            r#"{"k": " v"}"#,
            r#"{"k": "v "}"#,
            r#"{"k": "a%20b"}"#,
            &long(4095),
            &many(64),
            &four,
        ] {
            let refused = baggage(text).expect_err(text);
            assert!(refused.contains("does not reach the worker"), "{refused}");
        }
        assert!(baggage(&long(4094)).is_ok());
        assert!(baggage(&many(63)).is_ok());
    }
}
