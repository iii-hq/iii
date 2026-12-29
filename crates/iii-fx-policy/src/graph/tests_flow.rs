// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! Second part of the call graph tests: learned edges, copies, ceilings,
//! disconnects, overlapping workers, engine-hosted functions, namespace isolation
//! and snapshot versions.

use std::collections::BTreeSet;

use crate::EarnedGrade as G;

use super::tests::*;
use super::*;

#[test]
fn learn_is_idempotent_and_keeps_the_edge_of_a_refused_call() {
    let mut graph = graph_of("shop");
    graph
        .register(reg("orders::create", "orders", G::Declared))
        .unwrap();
    graph
        .register(effect(
            reg("pricing::quote", "pricing", G::Declared),
            Access::Read,
            "pricing:Prices",
        ))
        .unwrap();
    assert_eq!(
        graph.learn(&f("orders::create"), &f("pricing::quote")),
        Ok(true)
    );
    assert_eq!(
        graph.learn(&f("orders::create"), &f("pricing::quote")),
        Ok(false)
    );
    assert_eq!(
        names(&view(&graph, "orders::create").entry, Access::Read),
        ["pricing:Prices"]
    );
    assert!(
        graph
            .learn(&f("nobody::here"), &f("pricing::quote"))
            .is_err()
    );
    assert_matches_rebuild(&graph);
}

#[test]
fn registering_a_caller_drops_its_own_learned_edges_and_no_one_elses() {
    let mut graph = graph_of("shop");
    graph.register(reg("x::a", "x", G::Declared)).unwrap();
    graph.register(reg("y::b", "y", G::Declared)).unwrap();
    graph
        .register(effect(
            reg("t::run", "t", G::Declared),
            Access::Write,
            "t:T",
        ))
        .unwrap();
    graph.learn(&f("x::a"), &f("t::run")).unwrap();
    graph.learn(&f("y::b"), &f("t::run")).unwrap();

    graph.register(reg("x::a", "x", G::Declared)).unwrap();
    assert_eq!(
        names(&view(&graph, "x::a").entry, Access::Write),
        Vec::<String>::new()
    );
    assert_eq!(names(&view(&graph, "y::b").entry, Access::Write), ["t:T"]);
    assert_matches_rebuild(&graph);
}

#[test]
fn copies_add_a_restriction_and_never_an_effect_an_edge_or_a_grade() {
    let mut graph = graph_of("shop");
    graph
        .register(effect(
            reg("b::run", "b", G::Declared),
            Access::Write,
            "w:W",
        ))
        .unwrap();
    let mut a = reg("a::run", "a", G::Confirmed);
    a.items.copies.insert(CopyItem {
        from: f("b::run"),
        grade: G::Declared,
        fact: Fact::Resource(Access::Write, e("w:W")),
    });
    graph.register(a).unwrap();
    let a_view = view(&graph, "a::run");
    assert_eq!(names(&a_view.entry, Access::Write), Vec::<String>::new());
    assert!(a_view.learned.is_empty());
    assert_eq!(a_view.entry.effective_grade(), G::Confirmed);
    let restriction = a_view.restrictions.iter().next().expect("one restriction");
    assert_eq!(restriction.copy.grade, G::Declared);
    assert_matches_rebuild(&graph);
}

#[test]
fn a_ceiling_changes_without_registering_the_function_again() {
    let mut graph = graph_of("shop");
    graph
        .register(effect(
            reg("x::run", "x", G::Confirmed),
            Access::Read,
            "r:R",
        ))
        .unwrap();
    graph
        .register(calls(reg("a::run", "a", G::Confirmed), &["x::run"]))
        .unwrap();
    let own_before = view(&graph, "x::run").own.clone();

    graph.set_ceiling(&f("x::run"), G::SelfDeclared).unwrap();
    assert_eq!(
        view(&graph, "a::run").entry.effective_grade(),
        G::SelfDeclared
    );
    assert_eq!(view(&graph, "x::run").own, own_before);

    graph.set_ceiling(&f("x::run"), G::Confirmed).unwrap();
    assert_eq!(view(&graph, "a::run").entry.effective_grade(), G::Confirmed);
    assert!(graph.set_ceiling(&f("nope::run"), G::Confirmed).is_err());
    assert_matches_rebuild(&graph);
}

#[test]
fn a_disconnect_keeps_the_facts_for_callers_and_stops_routing() {
    let mut graph = graph_of("shop");
    graph
        .register(effect(
            reg("b::run", "b-owner", G::Declared),
            Access::Read,
            "b:B",
        ))
        .unwrap();
    graph
        .register(calls(reg("a::run", "a", G::Declared), &["b::run"]))
        .unwrap();

    assert_eq!(graph.disconnect(&f("b::run"), "b-owner"), Ok(true));
    let a_view = view(&graph, "a::run");
    assert_eq!(names(&a_view.entry, Access::Read), ["b:B"]);
    assert_eq!(a_view.retained, BTreeSet::from([f("b::run")]));
    assert!(!view(&graph, "b::run").live);
    assert_eq!(graph.disconnect(&f("b::run"), "b-owner"), Ok(false));
    assert_matches_rebuild(&graph);

    graph
        .register(effect(
            reg("b::run", "b-owner", G::Declared),
            Access::Read,
            "b:B",
        ))
        .unwrap();
    assert!(view(&graph, "b::run").live);
    assert!(view(&graph, "a::run").retained.is_empty());
    assert_matches_rebuild(&graph);
}

#[test]
fn a_stale_owner_cannot_disconnect_the_registration_that_replaced_it() {
    let mut graph = graph_of("shop");
    graph.register(reg("b::run", "old", G::Declared)).unwrap();
    assert_eq!(
        graph.register(reg("b::run", "new", G::Declared)),
        Ok(Outcome::Replaced)
    );
    assert_eq!(graph.disconnect(&f("b::run"), "old"), Ok(false));
    assert!(view(&graph, "b::run").live);
    assert_eq!(graph.disconnect(&f("b::run"), "new"), Ok(true));
}

#[test]
fn an_engine_hosted_registration_is_ignored_by_its_source_mark() {
    let mut graph = graph_of("shop");
    let mut hosted = reg("engine::workers::list", "engine", G::Confirmed);
    hosted.source = Source::EngineHosted;
    assert_eq!(graph.register(hosted), Ok(Outcome::Ignored));
    assert!(
        graph
            .snapshot()
            .function(&f("engine::workers::list"))
            .is_none()
    );
}

#[test]
fn namespaces_never_see_each_other() {
    let mut graphs = NamespaceGraphs::default();
    let shop = ns("shop");
    let billing = ns("billing");
    graphs
        .get_or_create(&shop)
        .register(calls(reg("a::run", "a", G::Confirmed), &["b::run"]))
        .unwrap();
    graphs
        .get_or_create(&billing)
        .register(effect(
            reg("b::run", "b", G::Confirmed),
            Access::Write,
            "billing:B",
        ))
        .unwrap();

    let shop_a = view(graphs.get(&shop).unwrap(), "a::run");
    assert_eq!(shop_a.entry.unknown(), [f("b::run")]);
    assert!(names(&shop_a.entry, Access::Write).is_empty());
    assert!(
        graphs
            .get(&billing)
            .unwrap()
            .snapshot()
            .function(&f("a::run"))
            .is_none()
    );
    assert!(graphs.get(&ns("other")).is_none());
    assert_eq!(
        graphs.get(&billing).unwrap().snapshot().namespace(),
        &billing
    );
}

#[test]
fn snapshots_are_immutable_and_versioned_by_content() {
    let mut first = graph_of("shop");
    first.register(reg("x::run", "x", G::Confirmed)).unwrap();
    first.register(reg("y::run", "y", G::Confirmed)).unwrap();
    let mut second = graph_of("shop");
    second.register(reg("y::run", "y", G::Confirmed)).unwrap();
    second.register(reg("x::run", "x", G::Confirmed)).unwrap();
    assert_eq!(first.snapshot().version(), second.snapshot().version());
    assert!(first.snapshot().version().starts_with("sha256:"));
    assert_eq!(first.snapshot().version().len(), "sha256:".len() + 64);

    let before = first.snapshot();
    let version_before = before.version().to_owned();
    first.set_ceiling(&f("y::run"), G::SelfDeclared).unwrap();
    assert_eq!(
        view(&first, "y::run").entry.effective_grade(),
        G::SelfDeclared
    );
    assert_ne!(first.snapshot().version(), version_before);
    // The earlier snapshot did not move.
    assert_eq!(before.version(), version_before);
    assert_eq!(
        before
            .function(&f("y::run"))
            .unwrap()
            .entry
            .effective_grade(),
        G::Confirmed
    );

    first.set_ceiling(&f("y::run"), G::Confirmed).unwrap();
    assert_eq!(first.snapshot().version(), version_before);
}

#[test]
fn incremental_views_equal_a_full_rebuild_after_every_kind_of_change() {
    let mut graph = graph_of("shop");
    graph
        .register(calls(reg("a::run", "a", G::Declared), &["b::run"]))
        .unwrap();
    assert_matches_rebuild(&graph);
    graph
        .register(calls(
            reg("b::run", "b", G::Declared),
            &["a::run", "c::run"],
        ))
        .unwrap();
    assert_matches_rebuild(&graph);
    graph
        .register(effect(
            reg("c::run", "c", G::Confirmed),
            Access::Delete,
            "c:C",
        ))
        .unwrap();
    assert_matches_rebuild(&graph);
    graph.learn(&f("c::run"), &f("a::run")).unwrap();
    assert_matches_rebuild(&graph);
    graph.disconnect(&f("c::run"), "c").unwrap();
    assert_matches_rebuild(&graph);
    graph.set_ceiling(&f("a::run"), G::SelfDeclared).unwrap();
    assert_matches_rebuild(&graph);
    graph.register(reg("c::run", "c2", G::Declared)).unwrap();
    assert_matches_rebuild(&graph);
    assert_eq!(
        view(&graph, "a::run").entry.effective_grade(),
        G::SelfDeclared
    );
}

#[test]
fn disconnecting_independent_exports_does_not_scan_the_namespace() {
    let mut graph = graph_of("shop");
    let ids: Vec<_> = (0..500).map(|i| format!("leaf::f{i}")).collect();
    for id in &ids {
        graph.register(reg(id, "leaf", G::Declared)).unwrap();
    }
    let before = graph.snapshot();
    for id in &ids {
        assert_eq!(graph.disconnect(&f(id), "leaf"), Ok(true));
    }
    assert!(graph.is_empty());
    assert_eq!(graph.snapshot().functions().count(), 0);
    assert_eq!(before.functions().count(), 500);
    assert_eq!(graph.orphan_sweeps, 0);
}

#[test]
fn graph_order_local_learning_and_disconnect() {
    for learn_first in [false, true] {
        let mut graph = graph_of("shop");
        let caller = f("x::a");
        let target = f("t::run");
        graph.register(reg("x::a", "x", G::Declared)).unwrap();
        graph
            .register(effect(reg("t::run", "t", G::Declared), Access::Read, "t:T"))
            .unwrap();
        if learn_first {
            assert!(graph.learn_owned("x", &caller, &target, None));
        }
        assert_eq!(graph.disconnect(&target, "t"), Ok(true));
        assert!(!graph.learn_owned("x", &caller, &target, None));
        assert_eq!(view(&graph, "x::a").learned.contains(&target), learn_first);
        assert_eq!(graph.snapshot().function(&target).is_some(), learn_first);
        if learn_first {
            graph
                .register(reg("other::run", "other", G::Confirmed))
                .unwrap();
            assert!(!graph.learn_owned("other", &f("other::run"), &target, None));
            assert!(view(&graph, "other::run").learned.is_empty());
            assert_eq!(names(&view(&graph, "x::a").entry, Access::Read), ["t:T"]);
        } else {
            assert!(names(&view(&graph, "x::a").entry, Access::Read).is_empty());
        }
    }
}

#[test]
fn learn_owned_needs_a_live_caller_of_that_owner_and_is_idempotent() {
    let mut graph = graph_of("shop");
    graph.register(reg("x::a", "x", G::Declared)).unwrap();
    graph.register(reg("t::run", "t", G::Declared)).unwrap();
    assert!(!graph.learn_owned("y", &f("x::a"), &f("t::run"), None));
    assert!(graph.learn_owned("x", &f("x::a"), &f("t::run"), None));
    assert!(!graph.learn_owned("x", &f("x::a"), &f("t::run"), None));
    graph
        .register(calls(reg("root::run", "r", G::Confirmed), &["x::a"]))
        .unwrap();
    assert_eq!(graph.disconnect(&f("x::a"), "x"), Ok(true));
    assert!(!graph.learn_owned("x", &f("x::a"), &f("ghost::z"), None));
    assert!(view(&graph, "x::a").learned.contains(&f("t::run")));
    assert!(!view(&graph, "x::a").learned.contains(&f("ghost::z")));
    assert_matches_rebuild(&graph);
}

#[test]
fn foreign_evidence_is_unknown_and_never_resolves_a_local_homonym() {
    let mut graph = graph_of("shop");
    graph
        .register(effect(
            reg("pay::run", "pay", G::Confirmed),
            Access::Write,
            "p:P",
        ))
        .unwrap();
    graph.register(reg("x::a", "x", G::Confirmed)).unwrap();
    assert!(graph.learn_owned("x", &f("x::a"), &f("pay::run"), Some("billing")));
    let v = view(&graph, "x::a");
    assert_eq!(v.entry.effective_grade(), G::Unknown);
    assert!(names(&v.entry, Access::Write).is_empty());
    assert!(v.entry.unknown().is_empty());
    assert!(v.learned.is_empty());
    assert!(v.foreign.contains(&(ns("billing"), f("pay::run"))));
    assert_matches_rebuild(&graph);
    graph.register(reg("x::a", "x", G::Confirmed)).unwrap();
    assert_eq!(view(&graph, "x::a").entry.effective_grade(), G::Confirmed);
    assert_matches_rebuild(&graph);
}

#[test]
fn owner_ceiling_changes_only_live_records_of_that_owner_at_once() {
    let mut graph = graph_of("shop");
    graph.register(reg("p::one", "x", G::Confirmed)).unwrap();
    graph.register(reg("p::two", "x", G::Confirmed)).unwrap();
    graph
        .register(calls(reg("c::run", "y", G::Confirmed), &["p::one"]))
        .unwrap();
    graph.set_owner_ceiling("x", G::SelfDeclared);
    assert_eq!(
        view(&graph, "c::run").entry.effective_grade(),
        G::SelfDeclared
    );
    assert_eq!(view(&graph, "p::two").ceiling, G::SelfDeclared);
    assert_eq!(view(&graph, "c::run").ceiling, G::Confirmed);
    assert_matches_rebuild(&graph);
    graph
        .register(calls(reg("root::run", "r", G::Confirmed), &["p::two"]))
        .unwrap();
    assert_eq!(graph.disconnect(&f("p::two"), "x"), Ok(true));
    graph.set_owner_ceiling("x", G::Declared);
    assert_eq!(view(&graph, "p::two").ceiling, G::SelfDeclared);
    assert_eq!(view(&graph, "p::one").ceiling, G::Declared);
    assert_matches_rebuild(&graph);
}

#[test]
fn hosted_functions_join_no_sum_and_absent_ids_stay_unknown() {
    let mut graph = graph_of("shop");
    graph
        .register(effect(
            reg("host::run", "host", G::Confirmed),
            Access::Write,
            "h:H",
        ))
        .unwrap();
    graph
        .register(calls(
            reg("a::run", "a", G::Confirmed),
            &["host::run", "ghost::x"],
        ))
        .unwrap();
    graph.set_hosted(&f("host::run"), true);
    let v = view(&graph, "a::run");
    assert!(names(&v.entry, Access::Write).is_empty());
    assert_eq!(v.entry.unknown(), [f("ghost::x")]);
    assert!(v.hosted.contains(&f("host::run")));
    assert!(graph.snapshot().is_hosted(&f("host::run")));
    assert!(!graph.snapshot().is_hosted(&f("ghost::x")));
    assert!(graph.snapshot().function(&f("host::run")).is_none());
    assert_matches_rebuild(&graph);
    graph.set_hosted(&f("host::run"), false);
    assert_eq!(names(&view(&graph, "a::run").entry, Access::Write), ["h:H"]);
    assert_matches_rebuild(&graph);
}

fn engine_hosted(ids: &[&str]) -> std::sync::Arc<BTreeSet<FunctionId>> {
    std::sync::Arc::new(ids.iter().map(|id| f(id)).collect())
}

#[test]
fn engine_hosted_ids_join_no_sum_in_a_namespace_that_holds_no_function_of_them() {
    let mut graph = graph_of("shop");
    let mut a = calls(reg("a::run", "a", G::Confirmed), &["configuration::get"]);
    a.items.copies.insert(CopyItem {
        from: f("engine::functions::info"),
        grade: G::Confirmed,
        fact: Fact::Call(f("configuration::get")),
    });
    graph.register(a).unwrap();
    let before = graph.snapshot();
    let v = view(&graph, "a::run");
    assert_eq!(v.hop.unknown(), [f("configuration::get")]);
    assert_eq!(v.entry.unknown(), [f("configuration::get")]);
    let guard = v.summaries_with_refs(SummaryMode::Entry, &[]).1;
    assert_eq!(
        guard.unknown(),
        [f("configuration::get"), f("engine::functions::info")]
    );

    let ids = ["configuration::get", "engine::functions::info"];
    assert!(graph.set_engine_hosted(engine_hosted(&ids)));
    let v = view(&graph, "a::run");
    assert!(v.hop.unknown().is_empty());
    assert!(v.entry.unknown().is_empty());
    assert_eq!(v.entry.effective_grade(), G::Confirmed);
    assert!(v.hosted.contains(&f("configuration::get")));
    // A copy from a hosted id, or of a call to one, adds no placeholder.
    let guard = v.summaries_with_refs(SummaryMode::Entry, &[]).1;
    assert!(guard.unknown().is_empty());
    let after = graph.snapshot();
    // This namespace does not host it: the engine does, in its own namespace.
    assert!(!after.is_hosted(&f("configuration::get")));
    assert!(after.function(&f("configuration::get")).is_none());
    assert_ne!(after.version(), before.version());
    assert_matches_rebuild(&graph);

    // The same set changes nothing, and the snapshot stays.
    assert!(!graph.set_engine_hosted(engine_hosted(&ids)));
    assert!(Arc::ptr_eq(&after, &graph.snapshot()));

    // The engine stops hosting it: the call is unknown again.
    assert!(graph.set_engine_hosted(engine_hosted(&["engine::functions::info"])));
    let v = view(&graph, "a::run");
    assert_eq!(v.entry.unknown(), [f("configuration::get")]);
    assert!(!v.hosted.contains(&f("configuration::get")));
    assert_matches_rebuild(&graph);
}

#[test]
fn only_the_engine_ids_that_a_namespace_calls_are_in_its_version() {
    let mut graph = graph_of("shop");
    graph.register(reg("a::run", "a", G::Confirmed)).unwrap();
    let before = graph.snapshot();
    // No function here calls it: the snapshot and its version stay.
    assert!(!graph.set_engine_hosted(engine_hosted(&["engine::workers::list"])));
    assert!(Arc::ptr_eq(&before, &graph.snapshot()));

    let mut b = calls(reg("b::run", "b", G::Confirmed), &["engine::workers::list"]);
    b.items.copies.insert(CopyItem {
        from: f("engine::functions::info"),
        grade: G::Confirmed,
        fact: Fact::Io,
    });
    graph.register(b).unwrap();
    let calling = graph.snapshot();
    let a_view = view(&graph, "a::run");
    // A reload: the engine stops hosting a called id, then hosts it again.
    assert!(graph.set_engine_hosted(engine_hosted(&[])));
    let reloading = graph.snapshot();
    assert_ne!(reloading.version(), calling.version());
    assert_eq!(
        view(&graph, "b::run").entry.unknown(),
        [f("engine::workers::list")]
    );
    // A view that calls none of them is shared with the earlier snapshot.
    assert!(Arc::ptr_eq(
        &a_view,
        reloading.function(&f("a::run")).unwrap()
    ));
    assert!(graph.set_engine_hosted(engine_hosted(&["engine::workers::list"])));
    assert_eq!(graph.snapshot().version(), calling.version());
    // The source of a copy is called too.
    let both = ["engine::functions::info", "engine::workers::list"];
    assert!(graph.set_engine_hosted(engine_hosted(&both)));
    let snapshot = graph.snapshot();
    let guard = view(&graph, "b::run")
        .summaries_with_refs(SummaryMode::Entry, &[])
        .1
        .unknown()
        .to_vec();
    assert!(guard.is_empty());
    assert!(!graph.set_engine_hosted(engine_hosted(&[both[0], both[1], "engine::other"])));
    assert!(Arc::ptr_eq(&snapshot, &graph.snapshot()));
    assert_matches_rebuild(&graph);

    // No local evidence: the graph is empty with only engine-hosted ids.
    let mut empty = graph_of("other");
    empty.set_engine_hosted(engine_hosted(&["engine::workers::list"]));
    assert!(empty.is_empty());
}

#[test]
fn a_local_function_wins_over_an_engine_hosted_id_of_the_same_name() {
    let mut graph = graph_of("shop");
    graph.set_engine_hosted(engine_hosted(&["configuration::get"]));
    graph
        .register(calls(
            reg("a::run", "a", G::Confirmed),
            &["configuration::get"],
        ))
        .unwrap();
    assert!(view(&graph, "a::run").entry.unknown().is_empty());

    // A worker of this namespace registers the same id: its effects count.
    graph
        .register(effect(
            reg("configuration::get", "shadow", G::Declared),
            Access::Write,
            "shadow:Config",
        ))
        .unwrap();
    let v = view(&graph, "a::run");
    assert_eq!(names(&v.entry, Access::Write), ["shadow:Config"]);
    assert_eq!(v.entry.effective_grade(), G::Declared);
    assert!(!v.hosted.contains(&f("configuration::get")));
    assert!(
        graph
            .snapshot()
            .function(&f("configuration::get"))
            .is_some()
    );
    assert_matches_rebuild(&graph);

    // Retained after a disconnect, it still wins: the facts stay for callers.
    assert_eq!(
        graph.disconnect(&f("configuration::get"), "shadow"),
        Ok(true)
    );
    let v = view(&graph, "a::run");
    assert_eq!(names(&v.entry, Access::Write), ["shadow:Config"]);
    assert!(v.retained.contains(&f("configuration::get")));
    assert!(!v.hosted.contains(&f("configuration::get")));
    assert_matches_rebuild(&graph);

    // An unknown local registration wins too: it never becomes hosted.
    graph
        .register(reg("configuration::get", "shadow", G::Unknown))
        .unwrap();
    assert_eq!(view(&graph, "a::run").entry.effective_grade(), G::Unknown);
    // The local registration also wins when the set changes after it.
    let snapshot = graph.snapshot();
    assert!(!graph.set_engine_hosted(engine_hosted(&[])));
    assert!(!graph.set_engine_hosted(engine_hosted(&["configuration::get"])));
    assert!(Arc::ptr_eq(&snapshot, &graph.snapshot()));
    assert_eq!(view(&graph, "a::run").entry.effective_grade(), G::Unknown);
    assert_matches_rebuild(&graph);
}
