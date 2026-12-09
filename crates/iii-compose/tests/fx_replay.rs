// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! `fx::check` over recorded runs of the demo: the list and the interface of
//! each worker must be the bytes that the demo wrote. See `tests/fx/README.md`.

mod fx_fixture;

use fx_fixture::{CheckFile, Fixture, Resolved};
use iii_compose::fx::json::{Json, to_json};
use iii_compose::fx::list::Fault;
use iii_compose::fx::run::{Observed, Plan, Replay, check};

fn replay(worker: &str) {
    let fixture = Fixture::new(worker);
    let observed: Observed = fixture.json("observed.json");
    let wanted: CheckFile = fixture.json("check.json");
    let plan = fixture.plan(&observed);
    assert_eq!(
        plan.has_source(),
        observed.has_source,
        "{worker}: has source"
    );

    // The places, before the run.
    let resolved: Vec<Resolved> = plan
        .types
        .iter()
        .map(|t| Resolved {
            effect: t.effect.clone(),
            why: t.why.clone(),
        })
        .collect();
    assert_eq!(resolved, wanted.resolved, "{worker}: the resolved types");

    let mut driver = Replay::new(observed.clone());
    let checked = futures::executor::block_on(check(&plan, &mut driver)).expect("the replay");
    assert_eq!(driver.left(), 0, "{worker}: steps that no call asked for");

    // `build_list` adds the client problems and the refusal after the dump.
    let mut errors = wanted.errors.clone();
    errors.extend(observed.client_problems.iter().cloned());
    assert_eq!(checked.error_texts(), errors, "{worker}: errors");
    assert_eq!(checked.warnings, wanted.warnings, "{worker}: warnings");

    let list = fixture.text("effects.json").expect("effects.json");
    assert_eq!(checked.list_text(), list, "{worker}: effects.json");
    // The list of the file, parsed and written again, is the same text.
    let parsed: Json = serde_json::from_str(&list).expect("effects.json");
    assert_eq!(
        to_json(&parsed) + "\n",
        list,
        "{worker}: to_json of effects.json"
    );

    let interface = fixture.text("interface.json").expect("interface.json");
    assert_eq!(
        checked.interface_text(),
        interface,
        "{worker}: interface.json"
    );
}

#[test]
fn orders_typescript_with_mocks_and_observers() {
    replay("orders");
}

#[test]
fn notes_rust() {
    replay("notes");
}

#[test]
fn stock_go() {
    replay("stock");
}

#[test]
fn audit_python() {
    replay("audit");
}

#[test]
fn http_package_with_no_source() {
    replay("http");
}

#[test]
fn state_rust_golden() {
    replay("state");
}

/// A step of another run is an error of the replay, not a wrong list.
#[test]
fn the_replay_refuses_a_step_of_another_run() {
    let fixture = Fixture::new("orders");
    let mut observed: Observed = fixture.json("observed.json");
    let plan = fixture.plan(&observed);
    observed.runs.swap(0, 1);
    let mut driver = Replay::new(observed);
    let error =
        futures::executor::block_on(check(&plan, &mut driver)).expect_err("a step of another run");
    assert!(
        error.to_string().starts_with("the replay: the step 0 is"),
        "{error}"
    );
}

/// The check of `stock` with a change to its plan: the ERRORs, and the entries
/// of its interface that differ from the fixture.
fn stock_with(change: impl FnOnce(&mut Plan)) -> (Vec<Fault>, Vec<String>) {
    let fixture = Fixture::new("stock");
    let observed: Observed = fixture.json("observed.json");
    let mut plan = fixture.plan(&observed);
    change(&mut plan);
    let mut driver = Replay::new(observed);
    let checked = futures::executor::block_on(check(&plan, &mut driver)).expect("the replay");
    let wanted: Json =
        serde_json::from_str(&fixture.text("interface.json").expect("interface")).expect("JSON");
    let entries = |interface: &Json| -> Vec<Json> {
        interface
            .get("functions")
            .and_then(Json::as_array)
            .expect("functions")
            .to_vec()
    };
    let changed = entries(&Json::Object(checked.interface.clone()))
        .iter()
        .zip(entries(&wanted))
        .filter(|(new, old)| *new != old)
        .map(|(new, _)| {
            let id = new.get("id").and_then(Json::as_str).expect("id");
            assert_eq!(new.get("grade"), Some(&Json::from("unknown")), "{id}");
            id.to_string()
        })
        .collect();
    (checked.errors, changed)
}

#[test]
fn an_unreadable_type_makes_its_functions_unknown() {
    let (errors, changed) = stock_with(|plan| {
        let post = plan
            .types
            .iter_mut()
            .find(|t| t.text == "fx.Post[Supplier]")
            .expect("the type");
        post.effect = None;
        post.why = "a test".into();
    });
    assert!(
        errors
            .iter()
            .any(|e| e.text.contains("the test cannot read it: a test")),
        "{errors:?}"
    );
    for error in &errors {
        assert_eq!(
            error.functions,
            Some(vec!["stock::refill".to_string()]),
            "{error:?}"
        );
    }
    assert_eq!(changed, ["stock::refill"]);
}

#[test]
fn a_call_type_of_another_function_makes_the_callers_unknown() {
    let (errors, changed) = stock_with(|plan| {
        let mut call = plan.types[0].clone();
        call.lines = (52, 52);
        call.line = 52;
        call.text = "fx.Call[audit.Other]".into();
        call.effect = Some(
            [("kind", "call"), ("function", "audit::other")]
                .into_iter()
                .map(|(k, v)| (k.to_string(), Json::from(v)))
                .collect(),
        );
        plan.types.push(call);
    });
    assert!(
        errors
            .iter()
            .any(|e| e.text == "main.go:52: the type says audit::other, the call is to audit::log"),
        "{errors:?}"
    );
    for error in &errors {
        assert_eq!(
            error.functions,
            Some(vec!["stock::reserve".to_string()]),
            "{error:?}"
        );
    }
    assert_eq!(changed, ["stock::reserve"]);
}
