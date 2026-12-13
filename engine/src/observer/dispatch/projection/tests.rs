// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

use super::*;
use crate::fx::function_policy::FunctionPolicy;
use serde_json::json;
use std::sync::Arc;

fn plan(path: &[&str]) -> ReferencePlan {
    let mut schema = json!({"type":"string", "x-iii-function-ref":true});
    for &key in path.iter().rev() {
        schema = json!({"properties":{(key):schema}});
    }
    FunctionPolicy::compile("test::target", None, Some(&schema), None, false)
        .unwrap()
        .unwrap()
        .references
        .unwrap()
}

fn budget(scan: usize) -> ProjectionBudget {
    ProjectionBudget { scan, shape: 1024 }
}

#[test]
fn nested_paths_share_one_scan_without_sharing_a_policy_result() {
    let text = r#" { "cfg": {"details":[{"note":"brackets ] } and \"quotes\""}], "left":"old"},
        "\u0063fg": {"left":"first", "right":"test::next", "\u006ceft":"test::\u0063all"} } "#;
    let raw = PayloadText::new(Arc::from(text));
    let first = plan(&["cfg", "left"]);
    assert!(
        raw.fx_shape(&mut budget(text.len() - 1), &first, 0, true)
            .is_err()
    );
    assert!(raw.index.get().is_none()); // a partial activation budget did not poison the event
    let mut cold = budget(text.len());
    assert_eq!(
        raw.fx_shape(&mut cold, &first, 0, true).unwrap(),
        json!({"cfg":{"left":"test::call"}})
    );
    assert_eq!(cold.scan, 0);
    let next = plan(&["cfg", "right"]);
    for encoded in [false, true] {
        assert_eq!(
            raw.fx_shape(&mut budget(0), &next, 0, encoded).unwrap(),
            json!({"cfg":{"right":"test::next"}})
        );
    }
    assert_eq!(raw.text.as_ref(), text);
}

#[test]
fn projection_preserves_presence_and_the_last_whole_object() {
    let marked = plan(&["cfg", "callback"]);
    for text in [
        r#"{"cfg":{"callback":"old"},"cfg":{}}"#,
        r#"{"cfg":{"callback":"old","callback":null}}"#,
        r#"{"cfg":[{"callback":"not an object path"}]}"#,
        r#"{"cfg":{"callback":"test::\ud83d\ude80"}}"#,
        r#"{"unrelated":true}"#,
    ] {
        let decoded: Value = serde_json::from_str(text).unwrap();
        let expected = budget(0).value_shape(&decoded, &marked, 0).unwrap();
        let raw = PayloadText::new(Arc::from(text));
        for encoded in [true, false] {
            assert_eq!(
                raw.fx_shape(&mut budget(text.len()), &marked, 0, encoded)
                    .unwrap(),
                expected
            );
        }
    }
}

#[test]
fn raw_only_values_do_not_authorize_a_local_delivery() {
    let marked = plan(&["callback"]);
    for text in [
        r#"{"unused":[1e9999],"callback":"test::call"}"#,
        r#"{"unused":["\ud800"],"callback":"test::call"}"#,
        r#"{"unused":{"\u0024serde_json::private::RawValue":"0"},"callback":"test::call"}"#,
    ] {
        let raw = PayloadText::new(Arc::from(text));
        assert!(
            raw.fx_shape(&mut budget(text.len()), &marked, 0, false)
                .is_err()
        );
        assert_eq!(
            raw.fx_shape(&mut budget(0), &marked, 0, true).unwrap(),
            json!({"callback":"test::call"})
        );
    }
}

#[test]
fn directory_limits_do_not_publish_partial_optional_paths() {
    let text = r#"{"name":"one","other":"two"}"#;
    let size = 2 * size_of::<Member>() + "nameother".len();
    assert!(Index::build(text, size - 1).is_err());
    let exact = Index::build(text, size).ok().unwrap();
    assert_eq!(
        exact.members.len() * size_of::<Member>() + exact.names.len(),
        size
    );

    let mut reader = Reader {
        text: "[null]",
        at: 0,
        members: Vec::new(),
        names: String::new(),
        remaining: 0,
        values: 1,
        value_compatible: true,
    };
    assert!(reader.value(0, true).is_err());
    reader.at = 0;
    reader.values = 2;
    assert!(reader.value(MAX_DEPTH, true).is_err());

    let raw = PayloadText::new(Arc::from(text));
    let marked = plan(&["name"]);
    let mut small = ProjectionBudget {
        scan: text.len(),
        shape: 64,
    };
    assert!(raw.fx_shape(&mut small, &marked, 0, true).is_err());
    assert_eq!(
        raw.fx_shape(&mut budget(0), &marked, 0, true).unwrap(),
        json!({"name":"one"})
    );
}
