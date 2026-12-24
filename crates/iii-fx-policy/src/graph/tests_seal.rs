// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! Tests of the seal mark: when a function counts as `enforced` in the graph.

use crate::{EarnedGrade as G, Origin, ScopeLimit, builtin};

use super::tests::*;
use super::*;

fn sealed(mut registration: Registration) -> Registration {
    registration.evidence.sealed = true;
    registration
}

fn copy_from(mut registration: Registration, from: &str, name: &str) -> Registration {
    registration.items.copies.insert(CopyItem {
        from: f(from),
        grade: G::Confirmed,
        fact: Fact::Resource(Access::Write, e(name)),
    });
    registration
}

fn enforced_path() -> Vec<ScopeLimit> {
    let origin = Origin::Worker(crate::Name::new("agent").unwrap());
    vec![ScopeLimit::new(origin, vec![builtin::enforced()]).unwrap()]
}

#[test]
fn set_owner_seal_raises_and_lowers_at_once_and_changes_the_version() {
    let mut graph = graph_of("shop");
    graph
        .register(effect(
            reg("orders::create", "orders", G::Confirmed),
            Access::Write,
            "orders:Orders",
        ))
        .unwrap();
    let before = graph.snapshot().version().to_owned();
    assert_eq!(view(&graph, "orders::create").run_grade(), G::Confirmed);

    assert!(graph.set_owner_seal("orders", true));
    let raised = view(&graph, "orders::create");
    assert_eq!(raised.run_grade(), G::Enforced);
    assert_eq!(raised.hop.effective_grade(), G::Enforced);
    assert_eq!(raised.entry.effective_grade(), G::Enforced);
    assert!(raised.evaluate_entry(&enforced_path()).is_ok());
    let sealed_version = graph.snapshot().version().to_owned();
    assert_ne!(before, sealed_version);

    assert!(
        !graph.set_owner_seal("orders", true),
        "no change, no new snapshot"
    );
    assert!(!graph.set_owner_seal("other", false));
    assert!(graph.set_owner_seal("orders", false));
    assert_eq!(view(&graph, "orders::create").run_grade(), G::Confirmed);
    assert!(
        view(&graph, "orders::create")
            .evaluate_entry(&enforced_path())
            .is_err()
    );
    assert_eq!(graph.snapshot().version(), before);
    assert_matches_rebuild(&graph);
}

#[test]
fn only_a_confirmed_trusted_function_is_promoted() {
    let mut graph = graph_of("shop");
    graph
        .register(sealed(reg("a::declared", "a", G::Declared)))
        .unwrap();
    let mut untrusted = sealed(reg("b::untrusted", "b", G::Confirmed));
    untrusted.ceiling = G::SelfDeclared;
    graph.register(untrusted).unwrap();
    let mut breached = sealed(reg("c::breached", "c", G::Confirmed));
    breached.ceiling = G::Unknown;
    graph.register(breached).unwrap();
    graph
        .register(sealed(reg("d::ok", "d", G::Confirmed)))
        .unwrap();
    assert_eq!(view(&graph, "a::declared").run_grade(), G::Declared);
    assert_eq!(view(&graph, "b::untrusted").run_grade(), G::SelfDeclared);
    assert_eq!(view(&graph, "c::breached").run_grade(), G::Unknown);
    assert_eq!(view(&graph, "d::ok").run_grade(), G::Enforced);
}

#[test]
fn a_lowered_ceiling_blocks_promotion_and_a_restored_one_returns_it() {
    let mut graph = graph_of("shop");
    graph
        .register(sealed(reg("orders::create", "orders", G::Confirmed)))
        .unwrap();
    assert!(graph.set_owner_ceiling("orders", G::Unknown));
    assert_eq!(view(&graph, "orders::create").run_grade(), G::Unknown);
    assert!(graph.set_owner_ceiling("orders", G::Confirmed));
    assert_eq!(view(&graph, "orders::create").run_grade(), G::Enforced);
    assert_matches_rebuild(&graph);
}

#[test]
fn a_retained_node_is_never_enforced() {
    let mut graph = graph_of("shop");
    graph
        .register(sealed(reg("x::run", "x", G::Confirmed)))
        .unwrap();
    graph
        .register(sealed(calls(reg("a::run", "a", G::Confirmed), &["x::run"])))
        .unwrap();
    assert_eq!(view(&graph, "a::run").entry.effective_grade(), G::Enforced);

    graph.disconnect(&f("x::run"), "x").unwrap();
    let retained = view(&graph, "x::run");
    assert!(!retained.live && retained.evidence.sealed);
    assert_eq!(retained.run_grade(), G::Confirmed);
    assert_eq!(view(&graph, "a::run").entry.effective_grade(), G::Confirmed);
    assert!(
        !graph.set_owner_seal("x", false),
        "a retained mark is not changed"
    );
    assert_matches_rebuild(&graph);
}

#[test]
fn one_unsealed_confirmed_function_keeps_the_chain_confirmed() {
    let mut graph = graph_of("shop");
    graph
        .register(reg("pricing::quote", "pricing", G::Confirmed))
        .unwrap();
    graph
        .register(sealed(calls(
            reg("orders::create", "orders", G::Confirmed),
            &["pricing::quote"],
        )))
        .unwrap();
    let orders = view(&graph, "orders::create");
    assert_eq!(orders.run_grade(), G::Enforced);
    assert_eq!(orders.hop.effective_grade(), G::Enforced);
    assert_eq!(orders.entry.effective_grade(), G::Confirmed);
    graph.set_owner_seal("pricing", true);
    assert_eq!(
        view(&graph, "orders::create").entry.effective_grade(),
        G::Enforced
    );
    assert_matches_rebuild(&graph);
}

#[test]
fn a_confirmed_copy_from_a_sealed_function_does_not_cap_the_guard() {
    let mut graph = graph_of("shop");
    graph
        .register(sealed(effect(
            reg("b::run", "b", G::Confirmed),
            Access::Write,
            "b:B",
        )))
        .unwrap();
    graph
        .register(sealed(copy_from(
            calls(reg("a::run", "a", G::Confirmed), &["b::run"]),
            "b::run",
            "b:B",
        )))
        .unwrap();
    assert!(
        view(&graph, "a::run")
            .evaluate_entry(&enforced_path())
            .is_ok()
    );

    // The copy never counts above its live `from`.
    graph.set_owner_seal("b", false);
    let denial = view(&graph, "a::run")
        .evaluate_entry(&enforced_path())
        .expect_err("b runs unsealed");
    assert!(matches!(
        denial.reason,
        crate::Reason::Grade {
            found: G::Confirmed,
            ..
        }
    ));
    assert_matches_rebuild(&graph);
}

#[test]
fn a_confirmed_copy_from_a_breached_function_names_the_breach() {
    let mut graph = graph_of("shop");
    graph
        .register(sealed(effect(
            reg("b::run", "b", G::Confirmed),
            Access::Write,
            "b:B",
        )))
        .unwrap();
    graph
        .register(sealed(copy_from(
            reg("a::run", "a", G::Confirmed),
            "b::run",
            "b:B",
        )))
        .unwrap();
    assert!(
        view(&graph, "a::run")
            .evaluate_entry(&enforced_path())
            .is_ok()
    );

    // b keeps its seal; its breach lowers its ceiling.
    assert!(graph.set_owner_ceiling("b", G::Unknown));
    let denial = view(&graph, "a::run")
        .evaluate_entry(&enforced_path())
        .expect_err("the copy is no longer enforced");
    assert!(matches!(
        denial.reason,
        crate::Reason::Grade {
            found: G::Confirmed,
            ..
        }
    ));
    let details = crate::denial_details(&denial, G::Confirmed, &["a::run".to_owned()], None);
    let message = details["missing_text"].as_str().unwrap();
    assert!(message.contains("recorded breach"), "{message}");
}

#[test]
fn a_copy_from_a_missing_or_unsealed_function_stays_confirmed() {
    let mut graph = graph_of("shop");
    graph
        .register(effect(
            reg("b::run", "b", G::Confirmed),
            Access::Write,
            "b:B",
        ))
        .unwrap();
    graph
        .register(sealed(copy_from(
            reg("a::run", "a", G::Confirmed),
            "b::run",
            "b:B",
        )))
        .unwrap();
    assert!(
        view(&graph, "a::run")
            .evaluate_entry(&enforced_path())
            .is_err()
    );
    graph
        .register(sealed(copy_from(
            reg("c::run", "c", G::Confirmed),
            "gone::run",
            "b:B",
        )))
        .unwrap();
    assert!(
        view(&graph, "c::run")
            .evaluate_entry(&enforced_path())
            .is_err()
    );
}

#[test]
fn a_copy_counts_at_its_file_grade_and_a_called_from_at_its_live_grade() {
    let declared_writer: ScopeLimit = serde_json::from_value(serde_json::json!({
        "origin": {"worker": "support"},
        "tiers": [{"name": "writer", "effects": {"write": ["b"]}, "grade": "declared"}]
    }))
    .unwrap();
    let path = [declared_writer];
    let mut graph = graph_of("shop");
    graph
        .register(effect(
            reg("b::run", "b", G::Confirmed),
            Access::Write,
            "b:B",
        ))
        .unwrap();
    // `a` keeps only the copy; `c` also calls `b`, so `b` runs on its chain.
    graph
        .register(copy_from(reg("a::run", "a", G::Confirmed), "b::run", "b:B"))
        .unwrap();
    graph
        .register(copy_from(
            calls(reg("c::run", "c", G::Confirmed), &["b::run"]),
            "b::run",
            "b:B",
        ))
        .unwrap();
    for (ceiling, found) in [(G::SelfDeclared, G::SelfDeclared), (G::Unknown, G::Unknown)] {
        assert!(graph.set_owner_ceiling("b", ceiling));
        assert!(view(&graph, "a::run").evaluate_entry(&path).is_ok());
        let denial = view(&graph, "c::run")
            .evaluate_entry(&path)
            .expect_err("a capped or breached b lowers the chain that runs it");
        assert!(
            matches!(denial.reason, crate::Reason::Grade { found: f, .. } if f == found),
            "{denial:?}"
        );
        assert_matches_rebuild(&graph);
    }
}

#[test]
fn the_view_names_the_function_that_sets_each_grade() {
    let mut graph = graph_of("shop");
    graph
        .register(reg("orders::create", "orders", G::Confirmed))
        .unwrap();
    graph
        .register(copy_from(
            calls(
                reg("front::order", "front", G::Confirmed),
                &["orders::create"],
            ),
            "audit::log",
            "audit:Log",
        ))
        .unwrap();
    graph
        .register(reg("audit::log", "audit", G::Confirmed))
        .unwrap();
    graph
        .register(reg("refs::low", "refs", G::Declared))
        .unwrap();
    assert!(graph.set_owner_ceiling("orders", G::Unknown));
    let front = view(&graph, "front::order");
    let low = view(&graph, "refs::low");
    let lowest = |mode, guard, refs: &[&FunctionView]| {
        front
            .lowest_from(mode, guard, refs)
            .map(|id| id.as_str().to_owned())
    };
    use SummaryMode::{Entry, Hop};
    assert_eq!(lowest(Hop, false, &[]).as_deref(), Some("front::order"));
    // The breached callee sets the entry and the guard, not the caller.
    assert_eq!(lowest(Entry, false, &[]).as_deref(), Some("orders::create"));
    assert_eq!(lowest(Entry, true, &[]).as_deref(), Some("orders::create"));
    // A lower reference sets a joined summary; an equal one does not.
    assert_eq!(lowest(Hop, false, &[&low]).as_deref(), Some("refs::low"));
    assert_eq!(
        lowest(Entry, false, &[&low]).as_deref(),
        Some("orders::create")
    );
    // On a tie the first linked function is kept.
    assert!(graph.set_owner_ceiling("orders", G::Confirmed));
    let front = view(&graph, "front::order");
    assert_eq!(
        front
            .lowest_from(Entry, true, &[])
            .map(|id| id.as_str().to_owned()),
        Some("front::order".to_owned())
    );
}

#[test]
fn a_registration_carries_its_seal_mark_and_a_change_is_reported() {
    let mut graph = graph_of("shop");
    let unsealed = reg("orders::create", "orders", G::Confirmed);
    assert_eq!(
        graph.register_changed(unsealed.clone()),
        Ok((Outcome::Registered, true))
    );
    assert_eq!(
        graph.register_changed(sealed(unsealed.clone())),
        Ok((Outcome::Replaced, true))
    );
    assert_eq!(view(&graph, "orders::create").run_grade(), G::Enforced);
    assert_eq!(
        graph.register_changed(sealed(unsealed)),
        Ok((Outcome::Replaced, false))
    );
}

#[test]
fn set_seals_asks_once_per_owner_and_marks_only_live_registrations() {
    let mut graph = graph_of("shop");
    graph.register(reg("a::one", "a", G::Confirmed)).unwrap();
    graph.register(reg("a::two", "a", G::Confirmed)).unwrap();
    graph.register(reg("b::run", "b", G::Confirmed)).unwrap();
    graph
        .register(reg("gone::run", "gone", G::Confirmed))
        .unwrap();
    graph
        .register(calls(reg("c::run", "c", G::Confirmed), &["gone::run"]))
        .unwrap();
    graph.disconnect(&f("gone::run"), "gone").unwrap();
    let mut asked = Vec::new();
    assert!(graph.set_seals(|owner| {
        asked.push(owner.to_owned());
        owner != "b"
    }));
    asked.sort();
    assert_eq!(asked, ["a", "b", "c"]);
    assert_eq!(view(&graph, "a::one").run_grade(), G::Enforced);
    assert_eq!(view(&graph, "a::two").run_grade(), G::Enforced);
    assert_eq!(view(&graph, "b::run").run_grade(), G::Confirmed);
    assert!(!view(&graph, "gone::run").evidence.sealed);
    assert!(!graph.set_seals(|owner| owner != "b"), "no change");
    assert!(graph.set_seals(|_| false));
    assert_eq!(view(&graph, "a::one").run_grade(), G::Confirmed);
    assert_matches_rebuild(&graph);
}
