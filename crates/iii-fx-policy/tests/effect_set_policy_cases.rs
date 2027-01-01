//! Runs the black-box cases of sdk/fixtures/fx/effect set-policy-cases.json.
//!
//! Each case builds the inputs through the public serde formats, calls
//! `evaluate`, and compares the result with the expected JSON. A denial is
//! compared as the JSON of `Denial`, so its field names are part of the contract.

use iii_fx_policy::{
    CallSummary, Denial, NamedEffectSet, PolicyError, ScopeLimit, builtin, evaluate,
};
use serde_json::{Value, json};

const FIXTURE: &str = include_str!("../../../sdk/fixtures/fx/effect-set-policy-cases.json");

fn fixture() -> Value {
    serde_json::from_str(FIXTURE).expect("the fixture is valid JSON")
}

fn cases(fixture: &Value) -> &Vec<Value> {
    fixture["cases"].as_array().expect("cases is an array")
}

fn path_of(case: &Value) -> Vec<ScopeLimit> {
    serde_json::from_value(case["path"].clone()).expect("path case parses")
}

fn call_of(case: &Value) -> CallSummary {
    serde_json::from_value(case["call"].clone()).expect("call case parses")
}

#[test]
fn every_case_matches_its_expected_outcome() {
    let fixture = fixture();
    let cases = cases(&fixture);
    assert!(!cases.is_empty());
    for case in cases {
        let name = case["name"].as_str().unwrap_or("?");
        let outcome = evaluate(&path_of(case), &call_of(case));
        match (&case["expect"], outcome) {
            (expect, Ok(())) if expect.get("allow") == Some(&json!(true)) => {}
            (expect, Err(denial)) if expect.get("deny").is_some() => {
                let actual = serde_json::to_value(&denial).expect("a denial serializes");
                assert_eq!(actual, expect["deny"], "case: {name}");
            }
            (expect, outcome) => panic!("case {name}: expected {expect}, got {outcome:?}"),
        }
    }
}

#[test]
fn refusal_does_not_depend_on_the_order_of_the_call_lists() {
    let fixture = fixture();
    for case in cases(&fixture) {
        let Some(expected) = case["expect"].get("deny") else {
            continue;
        };
        let mut call = case["call"].clone();
        for key in ["read", "write", "delete", "connects", "unknown"] {
            if let Some(list) = call[key].as_array_mut() {
                list.reverse();
            }
        }
        let call: CallSummary = serde_json::from_value(call).expect("reversed call parses");
        let denial: Denial = *evaluate(&path_of(case), &call).expect_err("still refused");
        assert_eq!(
            &serde_json::to_value(&denial).expect("serializes"),
            expected
        );
    }
}

#[test]
fn refusal_is_the_same_on_every_evaluation() {
    let fixture = fixture();
    for case in cases(&fixture) {
        let path = path_of(case);
        let call = call_of(case);
        assert_eq!(
            evaluate(&path, &call),
            evaluate(&path, &call),
            "case {}",
            case["name"]
        );
    }
}

#[test]
fn every_validation_case_is_refused() {
    let fixture = fixture();
    let cases = fixture["validation_cases"]
        .as_array()
        .expect("validation_cases is an array");
    assert!(!cases.is_empty());
    for case in cases {
        let input = case["input"].clone();
        let name = case["name"].as_str().unwrap_or("?");
        let refused = match case["target"].as_str() {
            Some("named_effect_set") => serde_json::from_value::<NamedEffectSet>(input).is_err(),
            Some("scope") => serde_json::from_value::<ScopeLimit>(input).is_err(),
            Some("call") => serde_json::from_value::<CallSummary>(input).is_err(),
            other => panic!("case {name}: unknown target {other:?}"),
        };
        assert!(refused, "validation case accepted: {name}");
    }
}

#[test]
fn a_star_for_every_type_of_a_worker_is_refused_with_what_to_write() {
    let set = json!({"name": "a", "effects": {"read": ["orders:*"]}, "grade": "declared"});
    let refused = serde_json::from_value::<NamedEffectSet>(set).expect_err("no type is called *");
    let refused = refused.to_string();
    assert!(refused.contains("write 'orders'"), "{refused}");
}

#[test]
fn built_in_read_only_reads_but_does_not_write() {
    let read_only = vec![
        ScopeLimit::new(
            serde_json::from_value(json!({"worker": "support"})).expect("origin"),
            vec![builtin::read_only()],
        )
        .expect("scope"),
    ];
    let read: CallSummary = serde_json::from_value(json!({
        "function_id": "orders::get", "read": ["orders:Orders"], "write": [], "delete": [],
        "connects": [], "io": false, "grade": "declared", "unknown": []
    }))
    .expect("call parses");
    assert!(evaluate(&read_only, &read).is_ok());
    let write: CallSummary = serde_json::from_value(json!({
        "function_id": "orders::create", "read": [], "write": ["orders:Orders"], "delete": [],
        "connects": [], "io": false, "grade": "declared", "unknown": []
    }))
    .expect("call parses");
    assert!(evaluate(&read_only, &write).is_err());
}

fn effect_set(name: &str) -> NamedEffectSet {
    serde_json::from_value(json!({"name": name, "effects": {}, "grade": "declared"}))
        .expect("valid effect set")
}

#[test]
fn effect_set_validation_reports_the_first_repeated_name_in_input_order() {
    let allowed_effects = [
        effect_set("a"),
        effect_set("z"),
        effect_set("z"),
        effect_set("a"),
    ];
    assert!(matches!(
        ScopeLimit::validate_effect_sets(&allowed_effects),
        Err(PolicyError::Repeated { what: "effect set name", value }) if value == "z"
    ));
}

#[test]
fn scope_preserves_the_written_order_of_unique_effect_sets() {
    let origin = serde_json::from_value(json!({"worker": "support"})).expect("origin");
    let allowed_effects = vec![effect_set("z"), effect_set("a")];
    let scope = ScopeLimit::new(origin, allowed_effects.clone()).expect("unique effect sets");
    assert_eq!(scope.allowed_effects(), allowed_effects);
}
