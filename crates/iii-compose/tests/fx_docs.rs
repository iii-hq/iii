// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The `cases.json` examples of the docs: `fx::check` reads each one, and the engine takes the
//! filter of each observer.

use iii_compose::fx::json::Json;
use iii_compose::fx::target::cases_of;
use iii_filter::Filter;
use serde_json::{Value, json};

const REFERENCE: &str = include_str!("../../../docs/next/reference/fx-check.mdx");
const HOW_TO: &str = include_str!("../../../docs/next/how-to/define-functions-with-fn.mdx");

/// The JSON blocks of a page, each with the line of its fence.
fn blocks(page: &str) -> Vec<(usize, Value)> {
    let mut lines = (1..).zip(page.lines());
    let mut out = Vec::new();
    while let Some((at, line)) = lines.next() {
        if line.trim_start().starts_with("```json") {
            let block = lines.by_ref().map(|(_, line)| line);
            let text: Vec<&str> = block.take_while(|line| line.trim() != "```").collect();
            let value = serde_json::from_str(&text.join("\n"));
            out.push((
                at,
                value.unwrap_or_else(|error| panic!("line {at}: {error}")),
            ));
        }
    }
    out
}

/// Why `fx::check` or the engine refuses this `cases.json`.
fn refusal(file: &Value) -> Option<String> {
    let file: Json = serde_json::from_value(file.clone()).expect("JSON");
    let cases = match cases_of(&file, "w") {
        Ok(cases) => cases,
        Err(error) => return Some(error.to_string()),
    };
    let observers = cases.each_run().flat_map(|run| &run.observe);
    let mut filters = observers.filter_map(|observer| observer.filters.as_ref());
    filters.find_map(|filter| {
        let filter = serde_json::to_value(filter).expect("JSON");
        Filter::parse(&filter).err().map(|error| error.to_string())
    })
}

/// The number of examples in the page. A block with cases alone is a part of the file example
/// before it. A block that is none of these fails the test: say here what it is.
fn check(name: &str, page: &str) -> usize {
    let mut last = json!({});
    let mut examples = 0;
    for (at, block) in blocks(page) {
        let parts = match &block {
            Value::Array(parts) => parts.clone(),
            one => vec![one.clone()],
        };
        let all_have = |key: &str| parts.iter().all(|part| part.get(key).is_some());
        let file = if all_have("cases") {
            last = block;
            last.clone()
        } else if all_have("kind") {
            continue; // The effects of an `interface.json`.
        } else if all_have("function") {
            json!({ "fixtures": last.get("fixtures").unwrap_or(&json!([])), "cases": parts })
        } else {
            panic!("{name}:{at}: no example of a `cases.json`: {block}");
        };
        if let Some(why) = refusal(&file) {
            panic!("{name}:{at}: {why}");
        }
        examples += 1;
    }
    examples
}

#[test]
fn each_example_of_a_cases_file_is_one() {
    assert!(check("fx-check.mdx", REFERENCE) >= 9);
    // Its other JSON blocks are of other files.
    let of_cases = blocks(HOW_TO);
    let mut of_cases = of_cases.iter().filter(|(_, b)| b.get("cases").is_some());
    let (at, file) = of_cases.next().expect("an example");
    assert_eq!(refusal(file), None, "define-functions-with-fn.mdx:{at}");
}

#[test]
fn a_wrong_example_is_found() {
    let with = |filters: Value| json!({ "observe": [{ "function": "w::on-x", "filters": filters }], "cases": [] });
    assert_eq!(
        refusal(&with(json!({ "input.scope": { "$eq": "fx" } }))),
        None
    );
    let why = refusal(&with(json!({ "input.scope": "fx" }))).expect("a refusal");
    assert!(why.contains("expected an operator object"), "{why}");
    let why = refusal(&json!({ "cases": [{ "function": "w::f", "take": {} }] }));
    assert!(why.expect("a refusal").contains("`take` must be a list"));
}
