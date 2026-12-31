// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The seal evidence reaches the graph: a lease that ends lowers the grade even when a
//! reader saw it first, and a breach loaded at start holds from the first registration.

use super::*;
use crate::fx::seal::testing;
use iii_sandbox_contract::{SealBoundary, SealRevokeReason};
use std::time::Duration;

const NS: &str = "shop";

fn confirmed() -> Option<Value> {
    effects(json!([{"kind":"write","name":"orders:Orders"}]))
}

fn grade(engine: &Engine, name: &str) -> EarnedGrade {
    view(engine, NS, name).expect("in the graph").run_grade()
}

fn sealing_engine() -> Engine {
    ensure_default_meter();
    let engine = Engine::new();
    testing::enable(&engine);
    engine
}

#[tokio::test(start_paused = true)]
async fn a_lease_that_ends_lowers_the_grade_even_after_an_early_read() {
    let engine = sealing_engine();
    let seal = testing::arm(&engine, NS, "orders", Some(json!({"ceiling": "confirmed"})));
    let (orders, _rx) = testing::connect(&engine, &seal).await;
    register(&engine, &orders, "orders::create", confirmed()).await;
    testing::ready(&engine, &seal, SealBoundary::Vm);
    assert_eq!(grade(&engine, "orders::create"), EarnedGrade::Enforced);

    tokio::time::advance(Duration::from_millis(10_001)).await;
    // A reader before or after the watcher: it never takes the transition away.
    assert!(engine.live_seal(&orders.id).is_none());
    assert!(engine.fx_seal.live_seal(orders.id).is_none());
    for _ in 0..8 {
        tokio::task::yield_now().await;
    }
    assert_eq!(grade(&engine, "orders::create"), EarnedGrade::Confirmed);
}

#[tokio::test]
async fn a_breach_loaded_at_start_holds_from_the_first_registration() {
    let dir = tempfile::tempdir().unwrap();
    let table = dir.path().join("fx-breaches.v1.json");
    {
        let first = sealing_engine();
        first.fx_seal.breaches.load(&table, 1);
        testing::breach(&first, NS, "orders", true);
    }

    let engine = sealing_engine();
    engine.fx_seal.breaches.load(&table, 2);
    // Sealed: the bond names the worker before its first frame; no sync ran yet.
    let seal = testing::arm(&engine, NS, "orders", Some(json!({"ceiling": "confirmed"})));
    let (sealed, _rx) = testing::connect(&engine, &seal).await;
    register(&engine, &sealed, "orders::create", confirmed()).await;
    assert_eq!(grade(&engine, "orders::create"), EarnedGrade::Unknown);

    // Unsealed, under the same worker name.
    let (plain, _prx) = connect(&engine, NS).await;
    let mut named = engine.worker_registry.get_worker(&plain.id).unwrap();
    named.name = Some("orders".into());
    named.namespace = Some(NS.into());
    engine.worker_registry.register_worker(named);
    register(&engine, &plain, "orders::list", confirmed()).await;
    assert_eq!(grade(&engine, "orders::list"), EarnedGrade::Unknown);
}

#[tokio::test]
async fn a_retained_node_of_a_worker_breached_after_it_left_counts_as_unknown() {
    let engine = sealing_engine();
    let (front, _frx) = connect(&engine, NS).await;
    register(
        &engine,
        &front,
        "front::order",
        effects(json!([{"kind":"call", "function":"orders::create"}])),
    )
    .await;
    let mut seal = testing::arm(&engine, NS, "orders", Some(json!({"ceiling": "confirmed"})));
    let (orders, _rx) = testing::connect(&engine, &seal).await;
    register(&engine, &orders, "orders::create", confirmed()).await;
    testing::ready(&engine, &seal, SealBoundary::Vm);
    assert_eq!(grade(&engine, "orders::create"), EarnedGrade::Enforced);

    // Compose revokes, the guest leaves, and its function stays as a retained node.
    testing::revoke(&engine, &seal, SealRevokeReason::Stop);
    engine.cleanup_worker(&orders).await;
    let retained = view(&engine, NS, "orders::create").expect("retained for its caller");
    assert!(!retained.live);
    assert_eq!(
        retained.run_grade(),
        EarnedGrade::Confirmed,
        "never enforced"
    );

    // The final page after the revoke records a breach of the worker that left.
    let page = testing::page(&engine, &mut seal, &[("203.0.113.9", 443)], 0, true);
    assert!(page.unwrap().breached);
    assert_eq!(grade(&engine, "orders::create"), EarnedGrade::Unknown);
    assert_eq!(
        view(&engine, NS, "front::order")
            .unwrap()
            .entry
            .effective_grade(),
        EarnedGrade::Unknown
    );
}

#[tokio::test]
async fn a_clear_gives_a_retained_node_its_own_ceiling_back() {
    let engine = sealing_engine();
    let (front, _frx) = connect(&engine, NS).await;
    register(
        &engine,
        &front,
        "front::order",
        effects(json!([{"kind":"call", "function":"orders::create"}])),
    )
    .await;
    let seal = testing::arm(&engine, NS, "orders", Some(json!({"ceiling": "declared"})));
    let (orders, _rx) = testing::connect(&engine, &seal).await;
    register(&engine, &orders, "orders::create", confirmed()).await;
    testing::revoke(&engine, &seal, SealRevokeReason::Stop);
    engine.cleanup_worker(&orders).await;
    assert_eq!(grade(&engine, "orders::create"), EarnedGrade::Declared);

    testing::breach(&engine, NS, "orders", true);
    assert_eq!(grade(&engine, "orders::create"), EarnedGrade::Unknown);
    testing::breach(&engine, NS, "orders", false);
    assert_eq!(
        grade(&engine, "orders::create"),
        EarnedGrade::Declared,
        "its own ceiling, not confirmed"
    );
    assert_eq!(
        view(&engine, NS, "front::order")
            .unwrap()
            .entry
            .effective_grade(),
        EarnedGrade::Declared
    );
}
