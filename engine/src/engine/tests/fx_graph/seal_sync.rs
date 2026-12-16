// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The seal evidence reaches the graph: a lease that ends lowers the grade even when a
//! reader saw it first, and a breach loaded at start holds from the first registration.

use super::*;
use crate::fx::seal::testing;
use iii_sandbox_contract::SealBoundary;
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
