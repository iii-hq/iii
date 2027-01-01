// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! Tests of the entry decision with copies, of the closure against an independent
//! fixed-point oracle, of narrowing and recovery of a cycle, and of the stability
//! and framing of versions.

use std::collections::BTreeSet;

use crate::{EarnedGrade as G, ScopeLimit};
use serde_json::json;

use super::tests::*;
use super::view::Enc;
use super::*;

/// A policy path with one worker scope: its effect set allows writes of worker `w`
/// at grade `declared`.
fn policy_path() -> Vec<ScopeLimit> {
    let scope: ScopeLimit = serde_json::from_value(json!({
        "origin": {"worker": "support"},
        "allowed_effects": [{"name": "writer", "effects": {"write": ["w"]}, "grade": "declared"}]
    }))
    .expect("valid scope");
    vec![scope]
}

fn copy_of(from: &str, grade: G, fact: Fact) -> CopyItem {
    CopyItem {
        from: f(from),
        grade,
        fact,
    }
}

#[test]
fn copies_restrict_with_the_declared_grade_of_their_file() {
    let path = policy_path();
    for (copy_grade, allowed) in [(G::Confirmed, true), (G::SelfDeclared, false)] {
        let mut graph = graph_of("shop");
        graph
            .register(effect(
                reg("b::run", "b", G::Declared),
                Access::Write,
                "w:W",
            ))
            .unwrap();
        let mut a = reg("a::run", "a", G::Confirmed);
        a.items.copies.insert(copy_of(
            "b::run",
            copy_grade,
            Fact::Resource(Access::Write, e("w:W")),
        ));
        graph.register(a).unwrap();
        let v = view(&graph, "a::run");
        assert!(crate::evaluate(&path, &v.entry).is_ok());
        assert_eq!(
            v.evaluate_entry(&path).is_ok(),
            allowed,
            "copy grade {copy_grade:?}"
        );
        assert_matches_rebuild(&graph);
    }
}

#[test]
fn a_copy_whose_source_is_not_provable_denies_until_the_source_arrives() {
    let path = policy_path();
    let mut graph = graph_of("shop");
    let mut a = reg("a::run", "a", G::Confirmed);
    a.items.copies.insert(copy_of(
        "ghost::x",
        G::Confirmed,
        Fact::Resource(Access::Write, e("w:W")),
    ));
    graph.register(a).unwrap();
    let v = view(&graph, "a::run");
    assert!(crate::evaluate(&path, &v.entry).is_ok());
    assert!(v.evaluate_entry(&path).is_err());

    graph
        .register(effect(
            reg("ghost::x", "ghost", G::Confirmed),
            Access::Write,
            "w:W",
        ))
        .unwrap();
    assert!(view(&graph, "a::run").evaluate_entry(&path).is_ok());
    assert_matches_rebuild(&graph);
}

#[test]
fn changing_a_copied_call_target_invalidates_the_guard_and_its_callers() {
    let mut graph = graph_of("shop");
    let mut a = reg("a::run", "a", G::Confirmed);
    a.items.copies.insert(copy_of(
        "source::run",
        G::Confirmed,
        Fact::Call(f("target::run")),
    ));
    graph
        .register(reg("source::run", "source", G::Confirmed))
        .unwrap();
    graph.register(a).unwrap();
    graph
        .register(calls(reg("outer::run", "outer", G::Confirmed), &["a::run"]))
        .unwrap();
    let path = policy_path();
    assert!(view(&graph, "outer::run").evaluate_entry(&path).is_err());
    graph
        .register(reg("target::run", "target", G::Confirmed))
        .unwrap();
    assert!(view(&graph, "outer::run").evaluate_entry(&path).is_ok());
    assert!(graph.set_owner_ceiling("target", G::Declared));
    assert!(view(&graph, "outer::run").evaluate_entry(&path).is_err());
    assert_matches_rebuild(&graph);
}

#[test]
fn evaluate_entry_never_grants_what_the_entry_denies() {
    let mut graph = graph_of("shop");
    graph
        .register(effect(
            reg("a::run", "a", G::Confirmed),
            Access::Write,
            "z:Z",
        ))
        .unwrap();
    let v = view(&graph, "a::run");
    assert!(crate::evaluate(&policy_path(), &v.entry).is_err());
    assert!(v.evaluate_entry(&policy_path()).is_err());
}

#[test]
fn resolved_refs_join_full_entries_but_copies_only_veto() {
    let mut graph = graph_of("shop");
    let mut leaf = effect(reg("leaf::run", "leaf", G::Declared), Access::Write, "w:A");
    leaf.items.connections.insert(c("w:A"));
    leaf.items.unnamed_connections = u32::MAX;
    leaf.items.io = true;
    graph.register(leaf).unwrap();
    graph
        .register(effect(
            reg("local::run", "local", G::Confirmed),
            Access::Write,
            "w:Local",
        ))
        .unwrap();

    let mut first = calls(reg("ref::first", "ref", G::Confirmed), &["leaf::run"]);
    first.items.copies.insert(copy_of(
        "leaf::run",
        G::SelfDeclared,
        Fact::Resource(Access::Write, e("stale:Only")),
    ));
    graph.register(first).unwrap();
    let mut second = effect(
        reg("ref::second", "ref", G::Confirmed),
        Access::Write,
        "w:Z",
    );
    second.items.connections.extend([c("w:Z"), c("w:A")]);
    second.items.unnamed_connections = 1;
    graph.register(second).unwrap();
    graph
        .register(effect(
            calls(reg("target::run", "target", G::Confirmed), &["local::run"]),
            Access::Write,
            "w:Z",
        ))
        .unwrap();

    let target = view(&graph, "target::run");
    let first = view(&graph, "ref::first");
    let second = view(&graph, "ref::second");
    let path = [serde_json::from_value(json!({
        "origin": {"worker": "support"},
        "allowed_effects": [{"name": "writer", "effects": {"write": ["w"], "io": true, "connects": "all"}, "grade": "declared"}]
    }))
    .unwrap()];

    for (mode, writes) in [
        (SummaryMode::Entry, &["w:A", "w:Local", "w:Z"][..]),
        (SummaryMode::Hop, &["w:A", "w:Z"][..]),
    ] {
        let summaries = target.summaries_with_refs(mode, &[&first, &second]);
        assert_eq!(
            summaries,
            target.summaries_with_refs(mode, &[&second, &first])
        );
        let (effective, guard) = summaries;
        assert_eq!(effective.function_id(), &target.function_id);
        assert_eq!(effective.effective_grade(), G::Declared);
        assert_eq!(names(&effective, Access::Write), writes);
        assert_eq!(effective.connects(), &[c("w:A"), c("w:Z")]);
        assert_eq!(effective.unnamed_connections(), u32::MAX);
        assert!(effective.io());
        assert!(crate::evaluate(&path, &effective).is_ok());

        assert_eq!(guard.effective_grade(), G::SelfDeclared);
        let denial = crate::evaluate(&path, &guard).unwrap_err();
        assert_eq!(denial.function_id, target.function_id);
        assert_eq!(
            denial.reason,
            crate::Reason::Effect {
                level: Level::Write,
                name: e("stale:Only")
            }
        );
    }
}

#[test]
fn closure_matches_an_independent_fixed_point_oracle() {
    const N: usize = 8;
    // The oracle owns its own description of the graph; it never reads the engine's maps.
    let id = |i: usize| format!("n{i}::run");
    let targets = |i: usize| -> Vec<String> {
        let mut list = vec![id((i * 3 + 1) % N), id((i * 5 + 2) % N)];
        if i == 5 {
            list.push("ghost::k".to_owned());
        }
        list
    };
    let grade = |i: usize| {
        if i.is_multiple_of(3) {
            G::Declared
        } else {
            G::Confirmed
        }
    };
    let writes = |i: usize| i.is_multiple_of(2).then(|| format!("w{i}:R"));

    let mut graph = graph_of("shop");
    for i in 0..N {
        let mut r = reg(&id(i), &format!("o{i}"), grade(i));
        for target in targets(i) {
            r.items.calls.insert(f(&target));
        }
        if let Some(name) = writes(i) {
            r.items.effects.insert((Access::Write, e(&name)));
        }
        graph.register(r).unwrap();
    }

    for start in 0..N {
        let mut reach = BTreeSet::from([id(start)]);
        loop {
            let before = reach.len();
            let current: Vec<String> = reach.iter().cloned().collect();
            for node in current {
                if let Some(i) = (0..N).find(|&i| id(i) == node) {
                    reach.extend(targets(i));
                }
            }
            if reach.len() == before {
                break;
            }
        }
        let index_of = |node: &String| (0..N).find(|&i| id(i) == *node);
        let mut effects: Vec<String> = reach
            .iter()
            .filter_map(|node| index_of(node).and_then(writes))
            .collect();
        effects.sort();
        let ghost = reach.contains("ghost::k");
        let mut floor = if ghost { G::Unknown } else { G::Confirmed };
        for node in &reach {
            if let Some(i) = index_of(node) {
                floor = floor.min(grade(i));
            }
        }
        let v = view(&graph, &id(start));
        assert_eq!(
            names(&v.entry, Access::Write),
            effects,
            "effects from {start}"
        );
        assert_eq!(v.entry.effective_grade(), floor, "grade from {start}");
        let unknown: Vec<FunctionId> = if ghost {
            vec![f("ghost::k")]
        } else {
            Vec::new()
        };
        assert_eq!(v.entry.unknown().to_vec(), unknown, "unknown from {start}");
    }
    assert_matches_rebuild(&graph);
}

#[test]
fn narrowing_then_recovering_a_cycle_restores_the_same_versions() {
    let mut graph = graph_of("shop");
    graph
        .register(calls(reg("a::run", "a", G::Confirmed), &["b::run"]))
        .unwrap();
    let b_wide = effect(
        calls(reg("b::run", "b", G::Declared), &["a::run"]),
        Access::Write,
        "w:W",
    );
    graph.register(b_wide.clone()).unwrap();
    let wide_a = view(&graph, "a::run").version.clone();
    let wide_snapshot = graph.snapshot().version().to_owned();

    graph
        .register(calls(reg("b::run", "b", G::Declared), &["a::run"]))
        .unwrap();
    let narrow_a = view(&graph, "a::run");
    assert_ne!(narrow_a.version, wide_a);
    assert_eq!(names(&narrow_a.entry, Access::Write), Vec::<String>::new());
    assert_matches_rebuild(&graph);

    graph.register(b_wide).unwrap();
    assert_eq!(view(&graph, "a::run").version, wide_a);
    assert_eq!(graph.snapshot().version(), wide_snapshot);
    assert_matches_rebuild(&graph);
}

#[test]
fn an_unrelated_registration_keeps_a_function_version_stable() {
    let mut graph = graph_of("shop");
    graph
        .register(effect(reg("y::run", "y", G::Declared), Access::Read, "y:Y"))
        .unwrap();
    let original = view(&graph, "y::run");
    let before = original.version.clone();
    graph
        .register(effect(
            reg("z::run", "z", G::Confirmed),
            Access::Write,
            "z:Z",
        ))
        .unwrap();
    assert!(std::sync::Arc::ptr_eq(&original, &view(&graph, "y::run")));
    assert_eq!(view(&graph, "y::run").version, before);
    graph
        .register(effect(reg("y::run", "y", G::Declared), Access::Read, "y:Y"))
        .unwrap();
    assert_eq!(view(&graph, "y::run").version, before);
}

#[test]
fn the_encoding_is_length_prefixed_so_no_text_can_forge_a_boundary() {
    let mut joined = Enc::default();
    joined.str("ab");
    joined.str("c");
    let mut split = Enc::default();
    split.str("a");
    split.str("bc");
    assert_ne!(joined.finish(), split.finish());

    let mut one = Enc::default();
    one.str("ab");
    assert_eq!(one.finish(), vec![0, 0, 0, 0, 0, 0, 0, 2, b'a', b'b']);

    let mut forged = graph_of("shop");
    forged
        .register(reg("x::run", "x\nlive true", G::Declared))
        .unwrap();
    let mut plain = graph_of("shop");
    plain.register(reg("x::run", "x", G::Declared)).unwrap();
    assert_ne!(
        view(&forged, "x::run").version,
        view(&plain, "x::run").version
    );
}
