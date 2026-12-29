// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The stamp the engine adds to the payload of every call a worker makes: the
//! calling connection's id.

use serde_json::Value;
use uuid::Uuid;

const CALLER_STAMP: &str = "_caller_worker_id";

/// `c` as a reader that ignores the case of an object's keys compares it: by
/// Unicode's simple folding, as Go's `encoding/json` does.
fn fold(c: char) -> char {
    match c {
        '\u{212A}' => 'k',
        c => c.to_ascii_lowercase(),
    }
}

/// Whether a reader may take `key` for the caller stamp. SDKs differ in how
/// they match the keys of an object, so every spelling is the engine's.
pub(crate) fn is_caller_stamp(key: &str) -> bool {
    key.starts_with('_') && key.chars().map(fold).eq(CALLER_STAMP.chars())
}

/// Whether the JSON `text` may hold a caller stamp: it spells one somewhere, or
/// has a `\u` escape that could.
pub(crate) fn may_hold_caller_stamp(text: &str) -> bool {
    text.contains("\\u")
        || text.match_indices('_').any(|(at, _)| {
            let mut rest = text[at..].chars().map(fold);
            CALLER_STAMP.chars().all(|c| rest.next() == Some(c))
        })
}

/// Takes every top-level caller stamp out of `data`.
pub(crate) fn remove_caller_stamps(data: &mut Value) {
    if let Value::Object(map) = data
        && map.keys().any(|key| is_caller_stamp(key))
    {
        map.retain(|key, _| !is_caller_stamp(key));
    }
}

/// Stamps `data`, the payload of a call that `worker_id` makes. Only an object
/// carries the stamp, and only the engine's.
pub(crate) fn stamp_caller(data: &mut Value, worker_id: Uuid) {
    remove_caller_stamps(data);
    if let Value::Object(map) = data {
        map.insert(CALLER_STAMP.to_string(), worker_id.to_string().into());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const SPELLINGS: [&str; 4] = [
        "_caller_worker_id",
        "_CALLER_WORKER_ID",
        "_Caller_Worker_Id",
        "_caller_wor\u{212A}er_id",
    ];

    #[test]
    fn a_stamped_payload_holds_one_spelling_of_the_stamp() {
        let worker_id = Uuid::new_v4();
        for spelling in SPELLINGS {
            let mut data = json!({ "a": 1, "b": { spelling: "x" }, spelling: "x" });
            stamp_caller(&mut data, worker_id);
            assert_eq!(
                data,
                json!({ "a": 1, "b": { spelling: "x" }, "_caller_worker_id": worker_id.to_string() }),
                "{spelling}"
            );
        }
    }

    #[test]
    fn other_keys_and_payloads_stay() {
        for key in [
            "caller_worker_id",
            "_caller_worker_ids",
            "_caller_worker",
            "_",
            "",
        ] {
            assert!(!is_caller_stamp(key), "{key}");
        }
        for mut data in [json!([1]), json!("_caller_worker_id"), json!(null)] {
            let given = data.clone();
            stamp_caller(&mut data, Uuid::new_v4());
            assert_eq!(data, given);
        }
    }

    #[test]
    fn text_that_spells_the_stamp_is_found() {
        for spelling in SPELLINGS {
            assert!(may_hold_caller_stamp(&format!(
                r#"{{"_a_":1,"{spelling}":2}}"#
            )));
        }
        assert!(may_hold_caller_stamp(r#"{"_caller\u005fworker_id":1}"#));
        assert!(!may_hold_caller_stamp(
            r#"{"_caller_worker":"é_","_caller_":1}"#
        ));
    }
}
