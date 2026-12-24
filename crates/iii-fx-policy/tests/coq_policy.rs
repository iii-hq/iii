// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.
//! The Rust evaluator against the evaluator that `proofs/coq/Policy.v` proves things of.
//!
//! `policy-cases.txt` holds generated paths and calls with the answer of the function
//! extracted from Coq. The two must agree on each of them.

use iii_fx_policy::{
    CallBuilder, CallSummary, Connection, EarnedGrade, EffectName, Evidence, FunctionId, Level,
    NamedTier, Origin, ScopeLimit, evaluate,
};
use serde_json::{Value, json};

fn function(id: &Value) -> String {
    format!("f::f{id}")
}

fn connection(id: &Value) -> String {
    format!("w{id}:V")
}

fn selector(item: &Value) -> String {
    match item.as_array().unwrap().as_slice() {
        [worker] => format!("w{worker}"),
        [worker, kind] => format!("w{worker}:T{kind}"),
        _ => panic!("{item}"),
    }
}

/// `null` is no grant, `0` is `all`, and a list is the list. A tier has no item twice.
fn grant(raw: &Value, name: fn(&Value) -> String) -> Option<Value> {
    match raw {
        Value::Null => None,
        Value::Array(items) => {
            let mut names: Vec<String> = items.iter().map(name).collect();
            names.sort();
            names.dedup();
            Some(json!(names))
        }
        _ => Some(json!("all")),
    }
}

fn tier(index: usize, raw: &Value) -> NamedTier {
    let mut effects = serde_json::Map::new();
    for (key, value) in [
        ("read", grant(&raw[1], selector)),
        ("write", grant(&raw[2], selector)),
        ("delete", grant(&raw[3], selector)),
        ("io", (raw[4] == 1).then_some(json!(true))),
        ("connects", grant(&raw[5], connection)),
    ] {
        effects.extend(value.map(|value| (key.to_owned(), value)));
    }
    let grade = [
        "",
        "self-declared",
        "declared",
        "confirmed",
        "enforced",
        "proven",
    ][raw[0].as_u64().unwrap() as usize];
    let mut tier = json!({"name": format!("t{index}"), "effects": effects, "grade": grade});
    if let Some(unknown) = grant(&raw[6], function) {
        tier["unknown"] = unknown;
    }
    serde_json::from_value(tier).unwrap()
}

fn call(raw: &Value) -> CallSummary {
    let id = |raw: &Value| FunctionId::new(&function(raw)).unwrap();
    let mut call = CallBuilder::new(id(&raw[0]));
    for effect in raw[1].as_array().unwrap() {
        let level = Level::ALL[effect[0].as_u64().unwrap() as usize];
        let name = format!("w{}:T{}", effect[1], effect[2]);
        call = call.effect(level, EffectName::new(&name).unwrap());
    }
    if raw[2] == 1 {
        call = call.io();
    }
    for name in raw[3].as_array().unwrap() {
        call = call.connection(Connection::new(&connection(name)).unwrap());
    }
    call = call.unnamed_connections(raw[4].as_u64().unwrap() as u32);
    let evidence = |sealed, proved| Evidence { sealed, proved };
    let (entry, evidence) = match raw[6].as_u64().unwrap() {
        0 => (EarnedGrade::Unknown, Evidence::NONE),
        1 => (EarnedGrade::SelfDeclared, Evidence::NONE),
        2 => (EarnedGrade::Declared, Evidence::NONE),
        3 => (EarnedGrade::Confirmed, Evidence::NONE),
        4 => (EarnedGrade::Confirmed, Evidence::SEALED),
        _ => (EarnedGrade::Confirmed, evidence(true, true)),
    };
    call = call.link_live(&id(&json!(9)), entry, EarnedGrade::Confirmed, evidence);
    for unknown in raw[5].as_array().unwrap() {
        call = call.unknown(id(unknown));
    }
    call.build().0
}

#[test]
fn the_evaluator_is_the_one_of_the_coq_proof() {
    let mut answers = [0, 0];
    for (line, text) in include_str!("../../../proofs/coq/policy-cases.txt")
        .lines()
        .enumerate()
    {
        let case: Value = serde_json::from_str(text).unwrap();
        let path: Vec<ScopeLimit> = case[0]
            .as_array()
            .unwrap()
            .iter()
            .map(|tiers| {
                let tiers = tiers.as_array().unwrap().iter().enumerate();
                let origin: Origin = serde_json::from_value(json!({"worker": "agent"})).unwrap();
                ScopeLimit::new(origin, tiers.map(|(index, raw)| tier(index, raw)).collect())
                    .unwrap()
            })
            .collect();
        let allowed = evaluate(&path, &call(&case[1])).is_ok();
        assert_eq!(allowed, case[2] == 1, "case {}: {text}", line + 1);
        answers[usize::from(allowed)] += 1;
    }
    assert_eq!(answers, [1500, 1500]);
}
