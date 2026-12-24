// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! Tests of the proof mark: when a function counts as `proven` in the graph.

use super::tests::*;
use super::*;
use crate::EarnedGrade as G;
use crate::{NamedTier, Origin};

fn proven_path(grade: &str) -> Vec<ScopeLimit> {
    let tier: NamedTier = serde_json::from_value(serde_json::json!({
        "name": "t",
        "effects": {"delete": "all", "io": true, "connects": "all"},
        "grade": grade
    }))
    .unwrap();
    let origin = Origin::Worker(crate::Name::new("agent").unwrap());
    vec![ScopeLimit::new(origin, vec![tier]).unwrap()]
}

fn write(id: &str, owner: &str, grade: G) -> Registration {
    effect(reg(id, owner, grade), Access::Write, "stock:Stock")
}

/// Marks every function of `owner` as proven when its effects have a write of `stock:Stock`.
fn prove(graph: &mut NamespaceGraph, owner: &str) -> bool {
    graph.set_owner_proofs(owner, |_, items| {
        items.effects.contains(&(Access::Write, e("stock:Stock")))
    })
}

#[test]
fn a_proof_counts_only_with_a_live_seal() {
    let mut graph = graph_of("shop");
    graph
        .register(write("stock::adjust", "stock", G::Confirmed))
        .unwrap();
    let grade = |graph: &NamespaceGraph| view(graph, "stock::adjust").run_grade();
    let before = graph.snapshot().version().to_owned();

    assert!(prove(&mut graph, "stock"));
    assert_eq!(
        grade(&graph),
        G::Confirmed,
        "nothing says that the program runs"
    );
    assert_ne!(graph.snapshot().version(), before);

    assert!(graph.set_owner_seal("stock", true));
    assert_eq!(grade(&graph), G::Proven);
    assert!(
        view(&graph, "stock::adjust")
            .evaluate_entry(&proven_path("proven"))
            .is_ok()
    );
    assert!(
        view(&graph, "stock::adjust")
            .evaluate_entry(&proven_path("enforced"))
            .is_ok()
    );

    // The proof goes and the seal stays: enforced is still earned, proven is not.
    assert!(graph.set_owner_proofs("stock", |_, _| false));
    assert_eq!(grade(&graph), G::Enforced);
    assert!(
        view(&graph, "stock::adjust")
            .evaluate_entry(&proven_path("proven"))
            .is_err()
    );
    assert!(
        view(&graph, "stock::adjust")
            .evaluate_entry(&proven_path("enforced"))
            .is_ok()
    );

    // The seal goes and the proof stays: neither.
    prove(&mut graph, "stock");
    assert!(graph.set_owner_seal("stock", false));
    assert_eq!(grade(&graph), G::Confirmed);
    assert_matches_rebuild(&graph);
}

#[test]
fn a_proof_stands_in_for_lines_that_no_case_ran_and_for_nothing_else() {
    for (entry, ceiling, expected) in [
        (G::Declared, G::Confirmed, G::Proven),
        (G::Confirmed, G::Confirmed, G::Proven),
        // The check could not read it, or only the author says so.
        (G::Unknown, G::Confirmed, G::Unknown),
        (G::SelfDeclared, G::Confirmed, G::SelfDeclared),
        // An untrusted package, and a breach.
        (G::Confirmed, G::SelfDeclared, G::SelfDeclared),
        (G::Confirmed, G::Unknown, G::Unknown),
        (G::Confirmed, G::Declared, G::Declared),
    ] {
        let mut graph = graph_of("shop");
        let mut registration = write("stock::adjust", "stock", entry);
        registration.ceiling = ceiling;
        graph.register(registration).unwrap();
        graph.set_owner_seal("stock", true);
        prove(&mut graph, "stock");
        assert_eq!(
            view(&graph, "stock::adjust").run_grade(),
            expected,
            "{entry:?} {ceiling:?}"
        );
    }
}

#[test]
fn a_new_registration_does_not_inherit_the_proof_of_the_old_one() {
    let mut graph = graph_of("shop");
    graph
        .register(write("stock::adjust", "stock", G::Confirmed))
        .unwrap();
    graph.set_owner_seal("stock", true);
    prove(&mut graph, "stock");
    assert_eq!(view(&graph, "stock::adjust").run_grade(), G::Proven);

    // The same id and owner, registered again without evidence.
    graph
        .register(write("stock::adjust", "stock", G::Confirmed))
        .unwrap();
    assert_eq!(view(&graph, "stock::adjust").run_grade(), G::Confirmed);

    // The worker leaves: its retained node has no evidence.
    graph.set_owner_seal("stock", true);
    prove(&mut graph, "stock");
    graph
        .register(calls(
            reg("shop::sell", "shop", G::Confirmed),
            &["stock::adjust"],
        ))
        .unwrap();
    graph.disconnect(&f("stock::adjust"), "stock").unwrap();
    assert_eq!(view(&graph, "stock::adjust").run_grade(), G::Confirmed);
}

#[test]
fn one_function_without_a_proof_keeps_the_chain_out_of_a_proven_tier() {
    let mut graph = graph_of("shop");
    graph
        .register(write("stock::adjust", "stock", G::Confirmed))
        .unwrap();
    graph
        .register(calls(
            reg("shop::sell", "shop", G::Confirmed),
            &["stock::adjust"],
        ))
        .unwrap();
    for owner in ["stock", "shop"] {
        graph.set_owner_seal(owner, true);
    }
    graph.set_owner_proofs("shop", |_, _| true);
    let sell = view(&graph, "shop::sell");
    assert_eq!(sell.run_grade(), G::Proven, "its own grade");
    assert_eq!(sell.entry.effective_grade(), G::Enforced, "its chain");
    let denial = sell.evaluate_entry(&proven_path("proven")).unwrap_err();
    assert!(matches!(
        denial.reason,
        crate::Reason::Grade {
            found: G::Enforced,
            ..
        }
    ));

    prove(&mut graph, "stock");
    assert_eq!(
        view(&graph, "shop::sell").entry.effective_grade(),
        G::Proven
    );
    assert!(
        view(&graph, "shop::sell")
            .evaluate_entry(&proven_path("proven"))
            .is_ok()
    );
}

#[test]
fn a_cycle_of_proven_functions_is_proven_only_when_each_one_is() {
    let mut graph = graph_of("shop");
    graph
        .register(calls(reg("a::run", "a", G::Declared), &["b::run"]))
        .unwrap();
    graph
        .register(calls(reg("b::run", "b", G::Declared), &["a::run"]))
        .unwrap();
    for owner in ["a", "b"] {
        graph.set_owner_seal(owner, true);
    }
    graph.set_owner_proofs("a", |_, _| true);
    // `b` does not get a grade from `a` being proven, nor the other way round.
    assert_eq!(view(&graph, "a::run").entry.effective_grade(), G::Declared);
    assert_eq!(view(&graph, "b::run").entry.effective_grade(), G::Declared);
    graph.set_owner_proofs("b", |_, _| true);
    assert_eq!(view(&graph, "a::run").entry.effective_grade(), G::Proven);
}

#[test]
fn a_copied_effect_counts_as_proven_only_while_its_source_is() {
    let mut graph = graph_of("shop");
    graph
        .register(write("stock::adjust", "stock", G::Confirmed))
        .unwrap();
    let mut sell = reg("shop::sell", "shop", G::Confirmed);
    sell.items.copies.insert(CopyItem {
        from: f("stock::adjust"),
        grade: G::Confirmed,
        fact: Fact::Resource(Access::Write, e("stock:Stock")),
    });
    graph.register(sell).unwrap();
    for owner in ["stock", "shop"] {
        graph.set_owner_seal(owner, true);
        graph.set_owner_proofs(owner, |_, _| true);
    }
    assert!(
        view(&graph, "shop::sell")
            .evaluate_entry(&proven_path("proven"))
            .is_ok()
    );
    graph.set_owner_proofs("stock", |_, _| false);
    assert!(
        view(&graph, "shop::sell")
            .evaluate_entry(&proven_path("proven"))
            .is_err()
    );
    assert!(
        view(&graph, "shop::sell")
            .evaluate_entry(&proven_path("enforced"))
            .is_ok()
    );
}
