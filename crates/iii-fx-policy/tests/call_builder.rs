//! Tests of the Rust builder and of the rules it relies on: the grade ceiling is
//! computed here (not read from a fixture), unnamed connections, effect names,
//! and the built-in `enforced` effect set.

use iii_fx_policy::{
    CallBuilder, EarnedGrade, EffectName, FunctionId, Level, Origin, PolicyGrade, ScopeLimit,
    builtin, evaluate,
};
use serde_json::json;

fn id(value: &str) -> FunctionId {
    FunctionId::new(value).expect("valid function id")
}

fn support_scope(effect_set: iii_fx_policy::NamedEffectSet) -> Vec<ScopeLimit> {
    let origin: Origin = serde_json::from_value(json!({"worker": "support"})).expect("origin");
    vec![ScopeLimit::new(origin, vec![effect_set]).expect("scope")]
}

fn declared_reader() -> iii_fx_policy::NamedEffectSet {
    serde_json::from_value(json!({
        "name": "reader",
        "effects": {"read": "all", "connects": "all"},
        "grade": "declared"
    }))
    .expect("effect_set")
}

#[test]
fn ceiling_caps_the_chain_and_names_the_function_that_set_it() {
    let (call, evidence) = CallBuilder::new(id("orders::get"))
        .effect(
            Level::Read,
            EffectName::new("orders:Orders").expect("effect"),
        )
        .link(
            &id("orders::get"),
            EarnedGrade::Confirmed,
            EarnedGrade::SelfDeclared,
        )
        .link(
            &id("orders::helper"),
            EarnedGrade::Declared,
            EarnedGrade::Confirmed,
        )
        .build();
    assert_eq!(evidence.lowest_from, Some(id("orders::get")));
    assert_eq!(call.grade(), EarnedGrade::SelfDeclared);
    let denial = evaluate(&support_scope(declared_reader()), &call).expect_err("capped chain");
    assert_eq!(
        serde_json::to_value(&denial.reason).expect("reason serializes"),
        json!({"kind": "grade", "required": "declared", "found": "self-declared",
               "source": {"kind": "effect", "level": "read", "name": "orders:Orders"}})
    );
}

#[test]
fn ceiling_is_applied_before_the_minimum_is_taken() {
    // A function earned Declared, capped to Unknown by its ceiling, is the lowest.
    let (call, evidence) = CallBuilder::new(id("orders::get"))
        .effect(
            Level::Read,
            EffectName::new("orders:Orders").expect("effect"),
        )
        .link(
            &id("orders::get"),
            EarnedGrade::Confirmed,
            EarnedGrade::Confirmed,
        )
        .link(
            &id("legacy::sync"),
            EarnedGrade::Declared,
            EarnedGrade::Unknown,
        )
        .build();
    assert_eq!(evidence.lowest_from, Some(id("legacy::sync")));
    assert_eq!(call.grade(), EarnedGrade::Unknown);
}

#[test]
fn a_chain_with_no_linked_function_is_unknown() {
    let (call, evidence) = CallBuilder::new(id("orders::get")).build();
    assert_eq!(call.grade(), EarnedGrade::Unknown);
    assert_eq!(evidence.lowest_from, None);
}

#[test]
fn an_unknown_function_makes_the_effective_grade_unknown() {
    let (call, _) = CallBuilder::new(id("orders::get"))
        .link(
            &id("orders::get"),
            EarnedGrade::Confirmed,
            EarnedGrade::Confirmed,
        )
        .unknown(id("legacy::sync"))
        .build();
    assert_eq!(call.effective_grade(), EarnedGrade::Unknown);
}

#[test]
fn an_unnamed_connection_is_refused_under_a_restricted_list_and_allowed_under_all() {
    let restricted: iii_fx_policy::NamedEffectSet = serde_json::from_value(json!({
        "name": "listed",
        "effects": {"read": "all", "connects": ["orders:DATABASE_URL"]},
        "grade": "confirmed"
    }))
    .expect("effect_set");
    let (call, _) = CallBuilder::new(id("orders::get"))
        .link(
            &id("orders::get"),
            EarnedGrade::Confirmed,
            EarnedGrade::Confirmed,
        )
        .unnamed_connection()
        .build();
    let denial = evaluate(&support_scope(restricted), &call).expect_err("unnamed under a list");
    assert_eq!(
        serde_json::to_value(&denial.reason).expect("serializes"),
        json!({"kind": "unnamed_connection"})
    );
    assert!(evaluate(&support_scope(declared_reader()), &call).is_ok());
}

#[test]
fn effect_name_follows_the_schema_and_accepts_a_slash_in_the_type() {
    assert!(EffectName::new("files:/tmp").is_ok());
    assert!(EffectName::new("orders:Orders:x").is_err());
    assert!(EffectName::new("orders:").is_err());
}

#[test]
fn built_in_enforced_admits_no_unknown_function() {
    let effect_set = builtin::enforced();
    assert_eq!(effect_set.grade(), PolicyGrade::Enforced);
    assert!(!effect_set.admits_unknown(&id("legacy::sync")));
}

#[test]
fn unnamed_connection_counts_saturate_across_batches() {
    let (summary, _) = CallBuilder::new(id("orders::get"))
        .unnamed_connections(u32::MAX - 2)
        .unnamed_connection()
        .unnamed_connections(3)
        .build();
    assert_eq!(summary.unnamed_connections(), u32::MAX);
}

fn write_orders(function: &str) -> CallBuilder {
    CallBuilder::new(id(function)).effect(
        Level::Write,
        EffectName::new("orders:Orders").expect("effect"),
    )
}

#[test]
fn a_chain_of_sealed_confirmed_functions_meets_the_built_in_enforced_effect_set() {
    let (call, _) = write_orders("orders::create")
        .link_sealed(
            &id("orders::create"),
            EarnedGrade::Confirmed,
            EarnedGrade::Confirmed,
            true,
        )
        .link_sealed(
            &id("pricing::quote"),
            EarnedGrade::Confirmed,
            EarnedGrade::Confirmed,
            true,
        )
        .build();
    assert_eq!(call.effective_grade(), EarnedGrade::Enforced);
    assert!(evaluate(&support_scope(builtin::enforced()), &call).is_ok());
}

#[test]
fn one_unsealed_function_keeps_the_chain_confirmed_and_names_it() {
    let (call, evidence) = write_orders("orders::create")
        .link_sealed(
            &id("orders::create"),
            EarnedGrade::Confirmed,
            EarnedGrade::Confirmed,
            true,
        )
        .link_sealed(
            &id("pricing::quote"),
            EarnedGrade::Confirmed,
            EarnedGrade::Confirmed,
            false,
        )
        .build();
    assert_eq!(call.effective_grade(), EarnedGrade::Confirmed);
    assert_eq!(evidence.lowest_from, Some(id("pricing::quote")));
    let denial = evaluate(&support_scope(builtin::enforced()), &call).expect_err("unsealed");
    assert_eq!(
        serde_json::to_value(&denial.reason).expect("serializes"),
        json!({"kind": "grade", "required": "enforced", "found": "confirmed",
               "source": {"kind": "effect", "level": "write", "name": "orders:Orders"}})
    );
}

#[test]
fn link_without_a_seal_never_gives_enforced() {
    let (call, _) = write_orders("orders::create")
        .link(
            &id("orders::create"),
            EarnedGrade::Enforced,
            EarnedGrade::Enforced,
        )
        .build();
    assert_eq!(call.effective_grade(), EarnedGrade::Confirmed);
    let (capped, _) = write_orders("orders::create")
        .link_sealed(
            &id("orders::create"),
            EarnedGrade::Confirmed,
            EarnedGrade::SelfDeclared,
            true,
        )
        .build();
    assert_eq!(capped.effective_grade(), EarnedGrade::SelfDeclared);
}
