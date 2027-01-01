// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! Tests of the per-namespace call graph. Each test names the guarantee it checks.

use std::collections::BTreeSet;

use crate::{CallSummary, Connection, EarnedGrade as G, EffectName, FunctionId};

use super::*;

pub(super) fn f(id: &str) -> FunctionId {
    FunctionId::new(id).expect("valid test function id")
}

pub(super) fn e(name: &str) -> EffectName {
    EffectName::new(name).expect("valid test effect")
}

pub(super) fn c(name: &str) -> Connection {
    Connection::new(name).expect("valid test connection")
}

pub(super) fn ns(value: &str) -> Namespace {
    Namespace::new(value).expect("valid namespace")
}

pub(super) fn graph_of(value: &str) -> NamespaceGraph {
    NamespaceGraph::new(ns(value))
}

pub(super) fn reg(id: &str, owner: &str, grade: G) -> Registration {
    Registration {
        function_id: f(id),
        source: Source::Worker,
        owner: owner.to_owned(),
        grade,
        ceiling: G::Confirmed,
        sealed: false,
        items: OwnItems::default(),
    }
}

pub(super) fn calls(mut registration: Registration, targets: &[&str]) -> Registration {
    for target in targets {
        registration.items.calls.insert(f(target));
    }
    registration
}

pub(super) fn effect(mut registration: Registration, access: Access, name: &str) -> Registration {
    registration.items.effects.insert((access, e(name)));
    registration
}

pub(super) fn view(graph: &NamespaceGraph, id: &str) -> std::sync::Arc<FunctionView> {
    graph
        .snapshot()
        .function(&f(id))
        .cloned()
        .expect("function is in the snapshot")
}

pub(super) fn names(summary: &CallSummary, access: Access) -> Vec<String> {
    summary
        .effects(access.level())
        .iter()
        .map(|name| name.as_str().to_owned())
        .collect()
}

/// Every view of the namespace, computed from scratch with `view_of`.
pub(super) fn rebuilt_views(
    graph: &NamespaceGraph,
) -> std::collections::BTreeMap<FunctionId, FunctionView> {
    graph
        .nodes
        .keys()
        .filter_map(|id| graph.view_of(id).map(|view| (id.clone(), view)))
        .collect()
}

/// Every view of the snapshot equals a view computed from scratch from the
/// current nodes: the affected set of each change was complete.
pub(super) fn assert_matches_rebuild(graph: &NamespaceGraph) {
    let snapshot = graph.snapshot();
    let rebuilt = rebuilt_views(graph);
    assert_eq!(snapshot.functions().count(), rebuilt.len());
    for (id, live) in snapshot.functions() {
        assert_eq!(**live, rebuilt[id], "view of {id} is stale");
    }
}

#[test]
fn own_effects_come_from_the_declaration_and_the_entry_joins_the_chain() {
    let mut graph = graph_of("shop");
    graph
        .register(effect(
            reg("state::get", "state", G::Confirmed),
            Access::Read,
            "state:Kv",
        ))
        .unwrap();
    let mut stock = effect(
        reg("stock::reserve", "stock", G::Declared),
        Access::Write,
        "stock:Items",
    );
    stock.items.connections.insert(c("stock:DB_URL"));
    graph.register(calls(stock, &["state::get"])).unwrap();
    let orders = effect(
        reg("orders::create", "orders", G::Declared),
        Access::Write,
        "orders:Orders",
    );
    graph.register(calls(orders, &["stock::reserve"])).unwrap();

    let orders_view = view(&graph, "orders::create");
    assert_eq!(
        names(&orders_view.entry, Access::Write),
        ["orders:Orders", "stock:Items"]
    );
    assert_eq!(names(&orders_view.entry, Access::Read), ["state:Kv"]);
    assert_eq!(orders_view.entry.effective_grade(), G::Declared);
    // The current hop holds only the own items and the direct calls.
    assert_eq!(names(&orders_view.hop, Access::Read), Vec::<String>::new());
    assert_eq!(names(&orders_view.hop, Access::Write), ["orders:Orders"]);
    assert_eq!(
        orders_view.provenance[&e("stock:Items")],
        BTreeSet::from([f("stock::reserve")])
    );
    assert_eq!(
        view(&graph, "stock::reserve").entry.connects(),
        [c("stock:DB_URL")]
    );
    assert_matches_rebuild(&graph);
}

#[test]
fn a_cycle_and_a_diamond_neither_recurse_nor_count_an_effect_twice() {
    let mut graph = graph_of("shop");
    graph
        .register(calls(
            reg("a::run", "a", G::Declared),
            &["b::run", "c::run"],
        ))
        .unwrap();
    graph
        .register(calls(reg("b::run", "b", G::Declared), &["d::run"]))
        .unwrap();
    graph
        .register(calls(reg("c::run", "c", G::Declared), &["d::run"]))
        .unwrap();
    graph
        .register(calls(
            effect(reg("d::run", "d", G::Declared), Access::Read, "x:Y"),
            &["a::run"],
        ))
        .unwrap();

    let a = view(&graph, "a::run");
    assert_eq!(names(&a.entry, Access::Read), ["x:Y"]);
    assert_eq!(
        a.provenance[&e("x:Y")],
        BTreeSet::from([f("d::run")]),
        "one provenance per function, however many paths reach it"
    );
    assert_eq!(a.retained, BTreeSet::new());
    assert_matches_rebuild(&graph);
}

#[test]
fn narrowing_inside_a_cycle_removes_the_old_effect_and_can_raise_the_grade() {
    let mut graph = graph_of("shop");
    graph
        .register(calls(reg("a::run", "a", G::Confirmed), &["b::run"]))
        .unwrap();
    let b = effect(reg("b::run", "b", G::SelfDeclared), Access::Write, "w:W");
    graph.register(calls(b, &["a::run"])).unwrap();
    let before = view(&graph, "a::run");
    assert_eq!(names(&before.entry, Access::Write), ["w:W"]);
    assert_eq!(before.entry.effective_grade(), G::SelfDeclared);

    // b narrows: the write goes, and the grade of its chain goes up.
    graph
        .register(calls(reg("b::run", "b", G::Confirmed), &["a::run"]))
        .unwrap();
    let after = view(&graph, "a::run");
    assert_eq!(names(&after.entry, Access::Write), Vec::<String>::new());
    assert_eq!(after.entry.effective_grade(), G::Confirmed);
    assert_matches_rebuild(&graph);
}

#[test]
fn a_missing_target_is_reported_as_unknown_and_never_as_pure() {
    let mut graph = graph_of("shop");
    graph
        .register(calls(reg("a::run", "a", G::Confirmed), &["ghost::x"]))
        .unwrap();
    let before = view(&graph, "a::run");
    assert_eq!(before.entry.unknown(), [f("ghost::x")]);
    assert_eq!(before.entry.effective_grade(), G::Unknown);

    graph
        .register(effect(
            reg("ghost::x", "ghost", G::Confirmed),
            Access::Read,
            "g:G",
        ))
        .unwrap();
    let after = view(&graph, "a::run");
    assert_eq!(after.entry.unknown(), Vec::<FunctionId>::new());
    assert_eq!(names(&after.entry, Access::Read), ["g:G"]);
    assert_eq!(after.entry.effective_grade(), G::Confirmed);
    assert_matches_rebuild(&graph);
}

#[test]
fn churn_collects_copy_reachable_cycles_only_after_the_last_edge_is_gone() {
    let mut graph = graph_of("shop");
    for i in 0..100 {
        let a = format!("cycle::a{i}");
        let b = format!("cycle::b{i}");
        let leaf = format!("leaf::f{i}");
        graph
            .register(calls(reg(&a, "w", G::Declared), &[&b]))
            .unwrap();
        graph
            .register(calls(reg(&b, "w", G::Declared), &[&a]))
            .unwrap();
        graph.register(reg(&leaf, "w", G::Confirmed)).unwrap();
        let mut root = reg("root::run", "r", G::Declared);
        root.items.copies.insert(CopyItem {
            from: f(&a),
            grade: G::Declared,
            fact: Fact::Call(f(&leaf)),
        });
        graph.register(root).unwrap();
        for id in [&a, &b, &leaf] {
            graph.disconnect(&f(id), "w").unwrap();
        }
        let held = graph.snapshot();
        assert_eq!(held.functions().count(), 4);
        graph.register(reg("root::run", "r", G::Declared)).unwrap();
        assert_eq!(graph.nodes.len(), 1);
        assert_eq!(held.functions().count(), 4);
        assert!(graph.is_live_worker(&f("root::run")));
        assert!(!graph.has_learned(&f("root::run"), &f(&a)));
        assert!(!graph.snapshot_is_cached());
        let fresh = graph.snapshot();
        assert_eq!(fresh.functions().count(), 1);
        assert!(std::sync::Arc::ptr_eq(&fresh, &graph.snapshot()));
    }
}

#[test]
#[ignore = "synthetic timing probe"]
fn chain_500_timing() {
    use std::{hint::black_box, time::Instant};
    let mut graph = graph_of("shop");
    let ids: Vec<_> = (0..500).map(|i| format!("chain::f{i}")).collect();
    let registrations: Vec<_> = ids
        .iter()
        .enumerate()
        .map(|(i, id)| {
            let mut r = reg(id, "owner", G::Declared);
            if let Some(next) = ids.get(i + 1) {
                r.items.calls.insert(f(next));
            }
            r
        })
        .collect();
    let caller = f(&ids[0]);
    let target = f(&ids[1]);
    let start = Instant::now();
    for registration in registrations {
        graph.register(registration).unwrap();
    }
    let register = start.elapsed();
    let start = Instant::now();
    let snapshot = black_box(graph.snapshot());
    let read = start.elapsed();
    assert_eq!(snapshot.functions().count(), 500);
    let start = Instant::now();
    for _ in 0..10000 {
        black_box(graph.is_live_worker(black_box(&target)));
        black_box(graph.has_learned(black_box(&caller), &target));
    }
    eprintln!(
        "register={register:?} snapshot={read:?} dispatch_10000={:?}",
        start.elapsed()
    );
}

#[test]
fn a_trial_shows_what_a_registration_would_do_and_changes_nothing() {
    let mut graph = graph_of("shop");
    let get = reg("state::get", "state", G::Confirmed);
    graph
        .register(effect(get, Access::Read, "state:Kv"))
        .unwrap();
    graph.snapshot();
    let mut trial = graph.trial();
    assert_matches_rebuild(&trial);
    trial
        .register(calls(
            reg("shop::price", "new", G::Confirmed),
            &["state::get"],
        ))
        .unwrap();
    let price = view(&trial, "shop::price");
    assert_eq!(names(&price.entry, Access::Read), ["state:Kv"]);
    assert!(graph.snapshot().function(&f("shop::price")).is_none());
}
