// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

use std::path::Path;
use std::sync::Arc;

use iii_fx_policy::EarnedGrade;
use iii_sandbox_contract::{
    FX_BREACH_NOT_PERSISTED, FxBreachClearReason, FxBreachTable, FxBreachesRequest, SealBoundary,
    SealRevokeReason, SealState,
};
use serde_json::{Value, json};

use super::breach::{BreachClearer, now_ms};
use super::testing::{self, TestSeal};
use super::*;
use crate::observer::events::{ON_FX_BREACH, register_engine_event_sources, test_support};
use crate::workers::observability::metrics::ensure_default_meter;

fn engine() -> Engine {
    ensure_default_meter();
    let engine = Engine::new();
    testing::enable(&engine);
    engine
}

fn engine_at(table: &Path) -> Engine {
    let engine = engine();
    engine.fx_seal.breaches.load(table, now_ms());
    engine
}

/// An unsealed operator connection the engine does not know.
fn operator() -> Option<BreachClearer> {
    Some(BreachClearer::connection(Uuid::new_v4()))
}

fn read_table(path: &Path) -> FxBreachTable {
    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
}

async fn breach_events(engine: &Engine) -> tokio::sync::mpsc::UnboundedReceiver<Value> {
    let shared = Arc::new(engine.clone());
    register_engine_event_sources(&shared);
    let sink = test_support::capture(&shared, "test::breaches");
    let socket = test_support::observe_input(
        &shared,
        "obs-breaches",
        ON_FX_BREACH,
        "test::breaches",
        None,
    )
    .await;
    std::mem::forget(socket);
    sink
}

async fn live(engine: &Engine, worker: &str) -> (TestSeal, Uuid) {
    let seal = testing::arm(engine, "orders", worker, None);
    let (connection, rx) = testing::connect(engine, &seal).await;
    std::mem::forget(rx);
    testing::ready(engine, &seal, SealBoundary::Vm);
    (seal, connection.id)
}

#[tokio::test]
async fn refusals_breach_the_worker_keep_the_run_live_and_emit_one_event_each() {
    let dir = tempfile::tempdir().unwrap();
    let table = dir.path().join("fx-breaches.v1.json");
    let engine = engine_at(&table);
    let mut events = breach_events(&engine).await;
    let (mut seal, connection) = live(&engine, "orders").await;

    let answer = testing::page(
        &engine,
        &mut seal,
        &[("203.0.113.9", 443), ("198.51.100.7", 5432)],
        0,
        false,
    )
    .unwrap();
    assert_eq!(answer.state, SealState::Live);
    assert!(answer.breached);
    assert!(
        engine.live_seal(&connection).is_some(),
        "the seal still holds"
    );
    assert_eq!(engine.effective_ceiling(&connection), EarnedGrade::Unknown);

    assert_eq!(
        test_support::next(&mut events).await,
        json!({"namespace": "orders", "worker": "orders", "host": "203.0.113.9", "port": 443})
    );
    assert_eq!(
        test_support::next(&mut events).await,
        json!({"namespace": "orders", "worker": "orders", "host": "198.51.100.7", "port": 5432})
    );

    let written = read_table(&table);
    let record = &written.breaches[0];
    assert_eq!((record.count, record.dropped), (2, 0));
    assert_eq!(
        record.packages,
        vec![
            ContentDigest::try_from(format!("sha256:{}", "1".repeat(64))).unwrap(),
            testing::package_post(),
        ]
    );
    assert_eq!(record.first.as_ref().unwrap().port.get(), 443);
    assert_eq!(record.last.as_ref().unwrap().port.get(), 5432);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&table).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }
    let leftovers: Vec<_> = std::fs::read_dir(dir.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(leftovers.len(), 1, "no temporary file stays: {leftovers:?}");
}

#[tokio::test]
async fn lost_events_breach_the_worker_and_end_the_run() {
    let engine = engine();
    let mut events = breach_events(&engine).await;
    let (mut seal, connection) = live(&engine, "orders").await;
    let answer = testing::page(&engine, &mut seal, &[], 3, false).unwrap();
    assert_eq!(answer.state, SealState::Invalid);
    assert!(answer.breached);
    assert!(engine.live_seal(&connection).is_none());
    assert_eq!(
        test_support::next(&mut events).await,
        json!({"namespace": "orders", "worker": "orders", "dropped": 3})
    );
}

#[tokio::test]
async fn a_refusal_in_the_final_page_after_revoke_is_a_breach() {
    let engine = engine();
    let mut events = breach_events(&engine).await;
    let (mut seal, _) = live(&engine, "orders").await;
    testing::renew(&engine, &mut seal);
    testing::revoke(&engine, &seal, SealRevokeReason::Stop);

    let error = testing::page(&engine, &mut seal, &[("203.0.113.9", 443)], 0, false).unwrap_err();
    assert_eq!(error.code, iii_sandbox_contract::FX_SEAL_UNBOUND);
    assert!(!engine.fx_seal.is_breached("orders", "orders"));

    let answer = testing::page(&engine, &mut seal, &[("203.0.113.9", 443)], 0, true).unwrap();
    assert_eq!(answer.state, SealState::Revoked);
    assert!(answer.breached);
    assert_eq!(
        test_support::next(&mut events).await,
        json!({"namespace": "orders", "worker": "orders", "host": "203.0.113.9", "port": 443})
    );
}

/// Events lost only on the final page after revoke still record a breach.
#[tokio::test]
async fn a_drop_in_the_final_page_after_revoke_is_a_breach() {
    let engine = engine();
    let mut events = breach_events(&engine).await;
    let (mut seal, _) = live(&engine, "orders").await;
    testing::renew(&engine, &mut seal);
    testing::revoke(&engine, &seal, SealRevokeReason::Stop);

    let answer = testing::page(&engine, &mut seal, &[], 2, true).unwrap();
    assert_eq!(answer.state, SealState::Revoked);
    assert!(answer.breached);
    assert!(engine.fx_seal.is_breached("orders", "orders"));
    assert_eq!(
        test_support::next(&mut events).await,
        json!({"namespace": "orders", "worker": "orders", "dropped": 2})
    );
}

#[tokio::test]
async fn a_breach_reaches_unsealed_connections_of_the_worker_and_survives_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let table = dir.path().join("fx-breaches.v1.json");
    let engine = engine_at(&table);
    let (mut seal, _) = live(&engine, "orders").await;
    testing::page(&engine, &mut seal, &[("203.0.113.9", 443)], 0, false).unwrap();

    let restarted = engine_at(&table);
    assert!(restarted.fx_seal.is_breached("orders", "orders"));
    assert!(!restarted.fx_seal.is_breached("orders", "billing"));
    let again = testing::arm(&restarted, "orders", "orders", None);
    let answer = testing::rearm(&restarted, &again).unwrap();
    assert!(answer.breached, "arm answers breached");
}

#[tokio::test]
async fn only_a_start_whose_two_packages_are_new_clears_the_breach() {
    let engine = engine();
    let (mut seal, _) = live(&engine, "orders").await;
    testing::page(&engine, &mut seal, &[("203.0.113.9", 443)], 0, false).unwrap();
    testing::revoke(&engine, &seal, SealRevokeReason::Stop);

    // Same package: arm and ready send the packages of the breached run.
    let same = testing::arm(&engine, "orders", "orders", None);
    assert!(testing::ready(&engine, &same, SealBoundary::Vm).breached);
    testing::revoke(&engine, &same, SealRevokeReason::Stop);

    // A new package after the start, but the same one before it, still stays.
    let half = testing::arm(&engine, "orders", "orders", None);
    let answer = engine
        .fx_seal_ready(json!({
            "control_token": ControlSecret::from_bytes([0x5d; 32]).as_str(),
            "namespace": "orders",
            "worker": "orders",
            "package": format!("sha256:{}", "9".repeat(64)),
            "receipt": {"run": half.run, "boundary": "vm"},
        }))
        .unwrap();
    assert!(answer.breached);
    testing::revoke(&engine, &half, SealRevokeReason::Stop);

    // Both new: cleared, with reason new-package.
    let fresh = testing::arm(&engine, "orders", "orders", None);
    let mut request = json!({
        "control_token": ControlSecret::from_bytes([0x5d; 32]).as_str(),
        "namespace": "orders",
        "worker": "orders",
        "seal_id": fresh.seal_id,
        "generation": format!("sha256:{}", "3".repeat(64)),
        "package": format!("sha256:{}", "7".repeat(64)),
        "token_hash": TokenHash::of("another-token"),
        "config_name": "orders-orders",
    });
    testing::revoke(&engine, &fresh, SealRevokeReason::Stop);
    let id = Uuid::new_v4().simple().to_string();
    request["seal_id"] = json!(id);
    engine.fx_seal_arm(request).unwrap();
    let answer = engine
        .fx_seal_ready(json!({
            "control_token": ControlSecret::from_bytes([0x5d; 32]).as_str(),
            "namespace": "orders",
            "worker": "orders",
            "package": format!("sha256:{}", "8".repeat(64)),
            "receipt": {"run": {"vm_id": "orders-sandbox", "instance": 1, "seal_id": id}, "boundary": "vm"},
        }))
        .unwrap();
    assert!(!answer.breached);
    let listed = engine.fx_seal.breaches.list(&FxBreachesRequest::default());
    assert!(listed.breaches.is_empty());
    assert_eq!(listed.clears[0].reason, FxBreachClearReason::NewPackage);
    assert_eq!(
        listed.clears[0].package.as_ref().map(ContentDigest::as_str),
        Some(format!("sha256:{}", "8".repeat(64)).as_str())
    );
}

#[tokio::test]
async fn the_operator_clear_restores_the_ceiling_and_records_who() {
    let engine = engine();
    let (mut seal, connection) = live(&engine, "orders").await;
    testing::page(&engine, &mut seal, &[("203.0.113.9", 443)], 0, false).unwrap();
    assert_eq!(engine.effective_ceiling(&connection), EarnedGrade::Unknown);

    let error = engine
        .fx_clear_breach(
            "orders".into(),
            "orders".into(),
            Some(BreachClearer::connection(connection)),
        )
        .unwrap_err();
    assert_eq!(error.code, crate::protocol::FORBIDDEN, "a sealed caller");

    let operator = Uuid::new_v4();
    assert!(
        engine
            .fx_clear_breach(
                "orders".into(),
                "orders".into(),
                Some(BreachClearer::connection(operator)),
            )
            .unwrap()
    );
    assert_eq!(
        engine.effective_ceiling(&connection),
        EarnedGrade::Confirmed
    );
    assert!(
        !engine
            .fx_clear_breach(
                "orders".into(),
                "orders".into(),
                Some(BreachClearer::connection(operator)),
            )
            .unwrap(),
        "nothing left to clear"
    );
    let listed = engine.fx_seal.breaches.list(&FxBreachesRequest {
        namespace: Some("orders".into()),
        worker: Some("orders".into()),
    });
    assert_eq!(listed.clears.len(), 1);
    assert_eq!(listed.clears[0].reason, FxBreachClearReason::Operator);
    assert_eq!(listed.clears[0].by, Some(operator.to_string()));
}

#[tokio::test]
async fn an_unreadable_table_fails_closed_until_the_operator_clears() {
    let dir = tempfile::tempdir().unwrap();
    let table = dir.path().join("fx-breaches.v1.json");
    std::fs::write(&table, b"{not json").unwrap();
    let engine = engine_at(&table);
    assert!(engine.fx_seal.is_breached("orders", "orders"));
    assert!(engine.fx_seal.is_breached("any", "worker"));
    let aside: Vec<_> = std::fs::read_dir(dir.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .filter(|name| name.contains(".corrupt-"))
        .collect();
    assert_eq!(aside.len(), 1, "the unreadable table is kept aside");
    assert!(read_table(&table).unreadable_since_ms.is_some());

    assert!(
        engine
            .fx_clear_breach("orders".into(), "orders".into(), operator())
            .unwrap()
    );
    assert!(!engine.fx_seal.is_breached("orders", "orders"));
    assert!(engine.fx_seal.is_breached("orders", "billing"));

    let restarted = engine_at(&table);
    assert!(!restarted.fx_seal.is_breached("orders", "orders"));
    assert!(restarted.fx_seal.is_breached("orders", "billing"));
    assert!(
        restarted
            .fx_seal
            .breaches
            .list(&FxBreachesRequest::default())
            .unreadable_since_ms
            .is_some()
    );
}

fn failing_writes(engine: &Engine, on: bool) {
    engine
        .fx_seal
        .breaches
        .fail_writes
        .store(on, std::sync::atomic::Ordering::SeqCst);
}

#[tokio::test]
async fn an_unreadable_table_whose_replacement_is_not_written_fails_closed_at_the_next_start() {
    let dir = tempfile::tempdir().unwrap();
    let table = dir.path().join("fx-breaches.v1.json");
    std::fs::write(&table, b"{not json").unwrap();
    let engine = engine();
    failing_writes(&engine, true);
    engine.fx_seal.breaches.load(&table, now_ms());
    assert!(engine.fx_seal.is_breached("orders", "orders"));
    assert_eq!(
        std::fs::read(&table).unwrap(),
        b"{not json",
        "the unreadable table stays in place"
    );

    let restarted = engine_at(&table);
    assert!(restarted.fx_seal.is_breached("orders", "orders"));
    assert!(read_table(&table).unreadable_since_ms.is_some());
}

fn failing_empties(engine: &Engine, on: bool) {
    engine
        .fx_seal
        .breaches
        .fail_empties
        .store(on, std::sync::atomic::Ordering::SeqCst);
}

const NO_BREACH: &[u8] = br#"{"version":1,"breaches":[],"cleared":[]}"#;

fn not_persisted_listed(engine: &Engine) -> bool {
    engine
        .fx_seal
        .breaches
        .list(&FxBreachesRequest::default())
        .not_persisted
}

#[tokio::test]
async fn a_failed_write_never_empties_the_unreadable_table_kept_aside() {
    let dir = tempfile::tempdir().unwrap();
    let table = dir.path().join("fx-breaches.v1.json");
    std::fs::write(&table, b"{not json").unwrap();
    let engine = engine();
    failing_writes(&engine, true);
    engine.fx_seal.breaches.load(&table, now_ms());
    let (mut seal, _connection) = live(&engine, "orders").await;
    let error = testing::page(&engine, &mut seal, &[("203.0.113.9", 443)], 0, false).unwrap_err();
    assert_eq!(error.code, FX_BREACH_NOT_PERSISTED);
    for entry in std::fs::read_dir(dir.path()).unwrap() {
        let path = entry.unwrap().path();
        assert_eq!(std::fs::read(&path).unwrap(), b"{not json", "{path:?}");
    }
    assert!(
        !not_persisted_listed(&engine),
        "the next start fails closed"
    );
}

#[tokio::test]
async fn a_failed_write_never_empties_the_unreadable_table_once_its_aside_name_moved() {
    let dir = tempfile::tempdir().unwrap();
    let table = dir.path().join("fx-breaches.v1.json");
    std::fs::write(&table, b"{not json").unwrap();
    let engine = engine();
    failing_writes(&engine, true);
    engine.fx_seal.breaches.load(&table, now_ms());
    let aside = std::fs::read_dir(dir.path())
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path != &table)
        .expect("kept aside");
    let moved = dir.path().join("moved-by-the-operator");
    std::fs::rename(&aside, &moved).unwrap();

    let (mut seal, _connection) = live(&engine, "orders").await;
    let error = testing::page(&engine, &mut seal, &[("203.0.113.9", 443)], 0, false).unwrap_err();
    assert_eq!(error.code, FX_BREACH_NOT_PERSISTED);
    assert_eq!(std::fs::read(&table).unwrap(), b"{not json");
    assert_eq!(std::fs::read(&moved).unwrap(), b"{not json");
    assert!(
        !not_persisted_listed(&engine),
        "the next start fails closed"
    );
}

fn failing_after_writes(engine: &Engine, on: bool) {
    engine
        .fx_seal
        .breaches
        .fail_after_writes
        .store(on, std::sync::atomic::Ordering::SeqCst);
}

#[tokio::test]
async fn a_failed_write_empties_the_table_after_a_write_that_failed_once_written() {
    let dir = tempfile::tempdir().unwrap();
    let table = dir.path().join("fx-breaches.v1.json");
    std::fs::write(&table, NO_BREACH).unwrap();
    let engine = engine_at(&table);
    let (mut seal, _connection) = live(&engine, "orders").await;
    let mut refused_page = |engine: &Engine| {
        let error =
            testing::page(engine, &mut seal, &[("203.0.113.9", 443)], 0, false).unwrap_err();
        assert_eq!(error.code, FX_BREACH_NOT_PERSISTED);
        // The run took the page: only the table write failed.
        seal.cursor += 1;
    };

    failing_writes(&engine, true);
    refused_page(&engine);
    assert!(std::fs::read(&table).unwrap().is_empty());

    failing_writes(&engine, false);
    failing_after_writes(&engine, true);
    refused_page(&engine);
    assert!(
        std::fs::read(&table).unwrap().is_empty(),
        "replaced, then failed: emptied too"
    );

    failing_after_writes(&engine, false);
    failing_writes(&engine, true);
    refused_page(&engine);
    assert!(std::fs::read(&table).unwrap().is_empty(), "emptied again");

    let restarted = engine_at(&table);
    assert!(
        restarted.fx_seal.is_breached("orders", "billing"),
        "fails closed"
    );
}

#[tokio::test]
async fn a_table_that_can_be_neither_written_nor_emptied_lists_the_breach_as_not_persisted() {
    let dir = tempfile::tempdir().unwrap();
    let table = dir.path().join("fx-breaches.v1.json");
    std::fs::write(&table, NO_BREACH).unwrap();
    let engine = engine_at(&table);
    let (mut seal, _connection) = live(&engine, "orders").await;
    assert!(!not_persisted_listed(&engine));
    failing_writes(&engine, true);
    failing_empties(&engine, true);

    let error = testing::page(&engine, &mut seal, &[("203.0.113.9", 443)], 0, false).unwrap_err();
    assert_eq!(error.code, FX_BREACH_NOT_PERSISTED);
    assert!(
        error.message.contains("only until the engine restarts"),
        "{}",
        error.message
    );
    assert!(
        engine.fx_seal.is_breached("orders", "orders"),
        "kept in memory"
    );
    assert!(not_persisted_listed(&engine));
    assert_eq!(
        std::fs::read(&table).unwrap(),
        NO_BREACH,
        "the old table stays"
    );

    failing_empties(&engine, false);
    let error = engine
        .fx_clear_breach("orders".into(), "orders".into(), operator())
        .unwrap_err();
    assert_eq!(error.code, FX_BREACH_NOT_PERSISTED);
    assert!(std::fs::read(&table).unwrap().is_empty());
    assert!(
        !not_persisted_listed(&engine),
        "a later failed write that empties the table fails closed"
    );

    failing_writes(&engine, false);
    assert!(
        engine
            .fx_clear_breach("orders".into(), "orders".into(), operator())
            .unwrap()
    );
    assert!(
        !not_persisted_listed(&engine),
        "a later write rewrites the whole table"
    );
}

fn failing_reads(engine: &Engine, on: bool) {
    engine
        .fx_seal
        .breaches
        .fail_reads
        .store(on, std::sync::atomic::Ordering::SeqCst);
}

#[tokio::test]
async fn a_table_that_cannot_be_read_after_a_failed_write_lists_not_persisted() {
    let dir = tempfile::tempdir().unwrap();
    let table = dir.path().join("fx-breaches.v1.json");
    std::fs::write(&table, NO_BREACH).unwrap();
    let engine = engine_at(&table);
    let (mut seal, _connection) = live(&engine, "orders").await;
    failing_writes(&engine, true);
    failing_reads(&engine, true);

    let error = testing::page(&engine, &mut seal, &[("203.0.113.9", 443)], 0, false).unwrap_err();
    assert_eq!(error.code, FX_BREACH_NOT_PERSISTED);
    assert!(
        error.message.contains("only until the engine restarts"),
        "{}",
        error.message
    );
    assert_eq!(std::fs::read(&table).unwrap(), NO_BREACH, "never emptied");
    assert!(
        not_persisted_listed(&engine),
        "the memory is ahead of a table that may still read"
    );

    failing_reads(&engine, false);
    failing_writes(&engine, false);
    assert!(
        engine
            .fx_clear_breach("orders".into(), "orders".into(), operator())
            .unwrap()
    );
    assert!(!not_persisted_listed(&engine), "a later write catches up");
}

#[tokio::test]
async fn a_table_made_by_the_fallback_whose_folder_sync_fails_lists_not_persisted() {
    let dir = tempfile::tempdir().unwrap();
    let table = dir.path().join("fx-breaches.v1.json");
    let engine = engine_at(&table);
    let (mut seal, _connection) = live(&engine, "orders").await;
    failing_writes(&engine, true);
    engine
        .fx_seal
        .breaches
        .fail_folder_syncs
        .store(true, std::sync::atomic::Ordering::SeqCst);

    let error = testing::page(&engine, &mut seal, &[("203.0.113.9", 443)], 0, false).unwrap_err();
    assert_eq!(error.code, FX_BREACH_NOT_PERSISTED);
    assert!(
        error.message.contains("only until the engine restarts"),
        "{}",
        error.message
    );
    assert!(std::fs::read(&table).unwrap().is_empty(), "made empty");
    assert!(
        not_persisted_listed(&engine),
        "the new file may not survive a crash"
    );

    // A later failed write finds the empty file, whose name is still not synced.
    let error = engine
        .fx_clear_breach("orders".into(), "orders".into(), operator())
        .unwrap_err();
    assert_eq!(error.code, FX_BREACH_NOT_PERSISTED);
    assert!(
        not_persisted_listed(&engine),
        "a later failed write does not make the new file durable"
    );
}

/// A table replaced before its write failed (its folder sync, say) is emptied in place, and
/// that is durable only with its folder synced: a crash can bring the older table back.
#[tokio::test]
async fn a_table_emptied_after_a_late_write_failure_needs_its_folder_synced() {
    let dir = tempfile::tempdir().unwrap();
    let table = dir.path().join("fx-breaches.v1.json");
    std::fs::write(&table, NO_BREACH).unwrap();
    let engine = engine_at(&table);
    let (mut seal, _connection) = live(&engine, "orders").await;
    failing_after_writes(&engine, true);
    engine
        .fx_seal
        .breaches
        .fail_folder_syncs
        .store(true, std::sync::atomic::Ordering::SeqCst);

    let error = testing::page(&engine, &mut seal, &[("203.0.113.9", 443)], 0, false).unwrap_err();
    assert_eq!(error.code, FX_BREACH_NOT_PERSISTED);
    assert!(
        not_persisted_listed(&engine),
        "the emptied table may not survive a crash"
    );
}

/// Makes `dir` read-only for the test: no file in it can be written, renamed or made. `false`
/// when the mode does not hold (as root): the test then has nothing to show.
#[cfg(unix)]
fn read_only(dir: &Path, on: bool) -> bool {
    use std::os::unix::fs::PermissionsExt;
    let mode = if on { 0o500 } else { 0o700 };
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(mode)).unwrap();
    let probe = dir.join(".probe");
    if on && std::fs::write(&probe, b"").is_ok() {
        let _ = std::fs::remove_file(&probe);
        read_only(dir, false);
        return false;
    }
    true
}

#[cfg(unix)]
#[tokio::test]
async fn a_failed_write_keeps_the_breach_and_reports_not_persisted() {
    let dir = tempfile::tempdir().unwrap();
    let table = dir.path().join("fx-breaches.v1.json");
    let engine = engine_at(&table);
    let (mut seal, connection) = live(&engine, "orders").await;
    assert!(
        !engine.fx_seal.is_breached("orders", "billing"),
        "a readable table"
    );

    if !read_only(dir.path(), true) {
        return;
    }
    let error = testing::page(&engine, &mut seal, &[("203.0.113.9", 443)], 0, false).unwrap_err();
    assert_eq!(error.code, FX_BREACH_NOT_PERSISTED);
    assert!(
        engine.fx_seal.is_breached("orders", "orders"),
        "kept in memory"
    );
    assert_eq!(engine.effective_ceiling(&connection), EarnedGrade::Unknown);
    assert!(!engine.fx_seal.is_breached("orders", "billing"));

    let error = engine
        .fx_clear_breach("orders".into(), "orders".into(), operator())
        .unwrap_err();
    read_only(dir.path(), false);
    assert_eq!(error.code, FX_BREACH_NOT_PERSISTED);
    assert!(
        engine.fx_seal.is_breached("orders", "orders"),
        "a clear that is not written changes nothing"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn a_failed_write_empties_the_table_so_the_next_start_breaches_every_worker() {
    let dir = tempfile::tempdir().unwrap();
    let table = dir.path().join("fx-breaches.v1.json");
    std::fs::write(&table, NO_BREACH).unwrap();
    let engine = engine_at(&table);
    let (mut seal, _connection) = live(&engine, "orders").await;
    if !read_only(dir.path(), true) {
        return;
    }
    let error = testing::page(&engine, &mut seal, &[("203.0.113.9", 443)], 0, false).unwrap_err();
    let on_disk = std::fs::read(&table).unwrap();
    read_only(dir.path(), false);
    assert_eq!(error.code, FX_BREACH_NOT_PERSISTED);
    assert!(
        error
            .message
            .contains(r#"iii call engine::fx::clear-breach --json '{"namespace":"<namespace>","worker":"<worker>"}'"#),
        "{}",
        error.message
    );
    assert!(on_disk.is_empty(), "emptied in place");
    assert!(!not_persisted_listed(&engine));
    assert!(
        !engine.fx_seal.is_breached("orders", "billing"),
        "the memory stays as it is"
    );

    let restarted = engine_at(&table);
    assert!(restarted.fx_seal.is_breached("orders", "orders"));
    assert!(restarted.fx_seal.is_breached("orders", "billing"));
    assert!(
        restarted
            .fx_seal
            .breaches
            .list(&FxBreachesRequest::default())
            .unreadable_since_ms
            .is_some()
    );
}

#[cfg(unix)]
#[tokio::test]
async fn an_unreadable_table_that_cannot_be_kept_aside_is_never_written_over() {
    let dir = tempfile::tempdir().unwrap();
    let table = dir.path().join("fx-breaches.v1.json");
    std::fs::write(&table, b"{ not json").unwrap();
    if !read_only(dir.path(), true) {
        return;
    }
    let engine = engine_at(&table);
    let (mut seal, _connection) = live(&engine, "orders").await;
    let error = testing::page(&engine, &mut seal, &[("203.0.113.9", 443)], 0, false).unwrap_err();
    read_only(dir.path(), false);
    assert_eq!(error.code, FX_BREACH_NOT_PERSISTED);
    assert!(engine.fx_seal.is_breached("notes", "notes"), "fails closed");
    assert_eq!(std::fs::read(&table).unwrap(), b"{ not json");
    // The table may have been unreadable for a passing reason: the breach is in memory only.
    assert!(not_persisted_listed(&engine));
}

/// The same as above without a read-only folder, which a root user can still write: an
/// unreadable table that cannot be kept aside is held, and every breach since is in memory only.
#[tokio::test]
async fn a_held_table_lists_every_breach_since_as_not_persisted() {
    let dir = tempfile::tempdir().unwrap();
    let table = dir.path().join("fx-breaches.v1.json");
    std::fs::write(&table, b"{ not json").unwrap();
    let engine = engine();
    engine
        .fx_seal
        .breaches
        .fail_keep_asides
        .store(true, std::sync::atomic::Ordering::SeqCst);
    engine.fx_seal.breaches.load(&table, now_ms());
    let (mut seal, _connection) = live(&engine, "orders").await;
    assert!(!not_persisted_listed(&engine));

    let error = testing::page(&engine, &mut seal, &[("203.0.113.9", 443)], 0, false).unwrap_err();
    assert_eq!(error.code, FX_BREACH_NOT_PERSISTED);
    assert!(not_persisted_listed(&engine));
    assert_eq!(std::fs::read(&table).unwrap(), b"{ not json");
    seal.cursor = 1;
    let error = testing::page(&engine, &mut seal, &[], 0, false).unwrap_err();
    assert_eq!(error.code, FX_BREACH_NOT_PERSISTED, "a clean page");
}

#[tokio::test]
async fn breaches_lists_active_records_and_the_last_clear_of_each_worker() {
    let engine = engine();
    testing::breach(&engine, "orders", "orders", true);
    testing::breach(&engine, "orders", "billing", true);
    testing::breach(&engine, "orders", "billing", false);
    testing::breach(&engine, "orders", "billing", true);
    testing::breach(&engine, "orders", "billing", false);
    let all = engine.fx_seal.breaches.list(&FxBreachesRequest::default());
    assert_eq!(all.breaches.len(), 1);
    assert_eq!(all.breaches[0].worker, "orders");
    assert_eq!(all.clears.len(), 1, "the last clear of billing only");
    let none = engine.fx_seal.breaches.list(&FxBreachesRequest {
        namespace: Some("billing".into()),
        worker: None,
    });
    assert!(none.breaches.is_empty() && none.clears.is_empty());
}

#[tokio::test]
async fn a_breach_tells_the_views_of_every_connection_of_the_worker() {
    let engine = engine();
    let (_seal, sealed) = live(&engine, "orders").await;
    assert_eq!(
        engine.worker_registry.fx_owners_of("orders", "orders"),
        vec![sealed]
    );
    testing::breach(&engine, "orders", "orders", true);
    assert!(engine.fx_breached(&sealed));
}

#[tokio::test]
async fn a_page_refused_as_a_gap_still_records_its_refusals() {
    let engine = engine();
    let (mut seal, connection) = live(&engine, "orders").await;
    seal.cursor = 5;
    let error = testing::page(&engine, &mut seal, &[("203.0.113.9", 443)], 0, false).unwrap_err();
    assert_eq!(error.code, iii_sandbox_contract::FX_SEAL_GAP);
    assert!(engine.fx_seal.is_breached("orders", "orders"));
    assert_eq!(engine.effective_ceiling(&connection), EarnedGrade::Unknown);
}

/// A refused page that sends a seen interval again adds only the losses past the cursor:
/// those up to it are counted already.
#[tokio::test]
async fn a_refused_page_counts_only_the_losses_past_the_cursor() {
    let dir = tempfile::tempdir().unwrap();
    let table = dir.path().join("fx-breaches.v1.json");
    let engine = engine_at(&table);
    let (mut seal, _connection) = live(&engine, "orders").await;
    testing::page(&engine, &mut seal, &[], 3, false).unwrap();
    assert_eq!(seal.cursor, 3);
    assert_eq!(read_table(&table).breaches[0].dropped, 3);

    // The final page from 0 again: the three seen losses, one refusal and two losses past
    // the cursor, and one loss too many, so the page does not hold.
    let error = engine
        .fx_seal_events(json!({
            "control_token": testing::secret().as_str(),
            "namespace": seal.namespace,
            "worker": seal.worker,
            "after": 0,
            "final": true,
            "page": {
                "run": seal.run,
                "events": [{"sequence": 4, "at_ms": 1_700_000_000_000_u64,
                            "host": "203.0.113.9", "port": 443}],
                "next": 6,
                "dropped": 6,
            },
        }))
        .unwrap_err();
    assert_eq!(error.code, iii_sandbox_contract::FX_SEAL_INVALID);
    assert!(
        error.message.contains("does not account for its interval"),
        "{}",
        error.message
    );
    let record = &read_table(&table).breaches[0];
    assert_eq!((record.count, record.dropped), (1, 5));
}

/// A page past the cursor with one refusal at sequence 1 and `dropped` lost events.
fn page_from_zero(seal: &TestSeal, next: u64, dropped: u64, last: bool) -> Value {
    json!({
        "control_token": testing::secret().as_str(),
        "namespace": seal.namespace,
        "worker": seal.worker,
        "after": 0,
        "final": last,
        "page": {
            "run": seal.run,
            "events": [{"sequence": 1, "at_ms": 1_700_000_000_000_u64,
                        "host": "203.0.113.9", "port": 443}],
            "next": next,
            "dropped": dropped,
        },
    })
}

/// A refused page does not move the cursor: a later page of the same interval adds only
/// what the refused one did not record.
#[tokio::test]
async fn a_page_after_a_refused_one_counts_its_interval_once() {
    for refused_last in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let table = dir.path().join("fx-breaches.v1.json");
        let engine = engine_at(&table);
        let (seal, _connection) = live(&engine, "orders").await;
        if refused_last {
            testing::revoke(&engine, &seal, SealRevokeReason::Stop);
        }
        // One refusal and three losses in two free slots: the page does not hold.
        let error = engine
            .fx_seal_events(page_from_zero(&seal, 3, 3, refused_last))
            .unwrap_err();
        assert_eq!(error.code, iii_sandbox_contract::FX_SEAL_INVALID);
        let record = &read_table(&table).breaches[0];
        assert_eq!((record.count, record.dropped), (1, 2), "{refused_last}");

        // The final page of the same interval holds.
        engine
            .fx_seal_events(page_from_zero(&seal, 3, 2, true))
            .unwrap();
        let record = &read_table(&table).breaches[0];
        assert_eq!((record.count, record.dropped), (1, 2), "{refused_last}");
    }
}

/// The page that holds gives the exact count: losses it has past what a refused page
/// recorded are added.
#[tokio::test]
async fn a_page_that_holds_adds_the_losses_a_refused_one_did_not_claim() {
    let dir = tempfile::tempdir().unwrap();
    let table = dir.path().join("fx-breaches.v1.json");
    let engine = engine_at(&table);
    let (seal, _connection) = live(&engine, "orders").await;
    testing::revoke(&engine, &seal, SealRevokeReason::Stop);
    // One refusal and two losses, but next leaves four slots: the page does not hold.
    let error = engine
        .fx_seal_events(page_from_zero(&seal, 5, 2, true))
        .unwrap_err();
    assert_eq!(error.code, iii_sandbox_contract::FX_SEAL_INVALID);
    engine
        .fx_seal_events(page_from_zero(&seal, 5, 4, true))
        .unwrap();
    let record = &read_table(&table).breaches[0];
    assert_eq!((record.count, record.dropped), (1, 4));
}

/// Refused pages that name two refusals at one sequence, A then B then A: each counts once.
#[tokio::test]
async fn refused_pages_count_each_refusal_at_a_sequence_once() {
    let dir = tempfile::tempdir().unwrap();
    let table = dir.path().join("fx-breaches.v1.json");
    let engine = engine_at(&table);
    let (seal, _connection) = live(&engine, "orders").await;
    testing::revoke(&engine, &seal, SealRevokeReason::Stop);
    for host in ["203.0.113.9", "203.0.113.10", "203.0.113.9"] {
        let mut page = page_from_zero(&seal, 3, 3, true);
        page["page"]["events"][0]["host"] = json!(host);
        let error = engine.fx_seal_events(page).unwrap_err();
        assert_eq!(error.code, iii_sandbox_contract::FX_SEAL_INVALID);
    }
    assert_eq!(read_table(&table).breaches[0].count, 2);
    engine
        .fx_seal_events(page_from_zero(&seal, 3, 2, true))
        .unwrap();
    let record = &read_table(&table).breaches[0];
    assert_eq!((record.count, record.dropped), (2, 2));
}

/// The late final page of a replaced seal: a refused one and its retry count once.
#[tokio::test]
async fn a_replaced_seal_counts_a_refused_final_page_once() {
    let dir = tempfile::tempdir().unwrap();
    let table = dir.path().join("fx-breaches.v1.json");
    let engine = engine_at(&table);
    let (first, _connection) = live(&engine, "orders").await;
    testing::revoke(&engine, &first, SealRevokeReason::Stop);
    let _next = testing::arm_with_package(&engine, "orders", "orders", '7');
    let error = engine
        .fx_seal_events(page_from_zero(&first, 3, 3, true))
        .unwrap_err();
    assert_eq!(error.code, iii_sandbox_contract::FX_SEAL_INVALID);
    engine
        .fx_seal_events(page_from_zero(&first, 3, 2, true))
        .expect("the final page of the replaced seal");
    let record = &read_table(&table).breaches[0];
    assert_eq!((record.count, record.dropped), (1, 2));
}

/// A refused page that names another run records nothing against the run's own pages: its
/// refusals at the same sequences still count when the run sends them.
#[tokio::test]
async fn a_refused_page_of_another_run_does_not_hide_the_runs_refusals() {
    let dir = tempfile::tempdir().unwrap();
    let table = dir.path().join("fx-breaches.v1.json");
    let engine = engine_at(&table);
    let (seal, _connection) = live(&engine, "orders").await;
    let mut other = page_from_zero(&seal, 1, 0, true);
    other["page"]["run"]["instance"] = json!(99);
    let error = engine.fx_seal_events(other).unwrap_err();
    assert_eq!(error.code, iii_sandbox_contract::FX_SEAL_INVALID);
    assert_eq!(read_table(&table).breaches[0].count, 1);
    testing::revoke(&engine, &seal, SealRevokeReason::Stop);
    engine
        .fx_seal_events(page_from_zero(&seal, 1, 0, true))
        .unwrap();
    assert_eq!(read_table(&table).breaches[0].count, 2);
}

#[tokio::test]
async fn a_refused_page_whose_breach_is_not_written_answers_not_persisted() {
    let dir = tempfile::tempdir().unwrap();
    let table = dir.path().join("fx-breaches.v1.json");
    let engine = engine_at(&table);
    let (mut seal, connection) = live(&engine, "orders").await;
    failing_writes(&engine, true);
    seal.cursor = 5;
    let error = testing::page(&engine, &mut seal, &[("203.0.113.9", 443)], 0, false).unwrap_err();
    assert_eq!(error.code, FX_BREACH_NOT_PERSISTED);
    assert!(
        error.message.contains(iii_sandbox_contract::FX_SEAL_GAP),
        "{}",
        error.message
    );
    assert!(engine.fx_seal.is_breached("orders", "orders"), "in memory");
    assert_eq!(engine.effective_ceiling(&connection), EarnedGrade::Unknown);
    assert_eq!(
        engine.fx_seal.state("orders", "orders"),
        Some(SealState::Invalid)
    );
}

/// The answer FX_BREACH_NOT_PERSISTED can be lost. While the breach is in memory only, every
/// later page of the worker answers the same: a page sent again with nothing new, and a clean
/// one. A page of another worker does not. Once a write goes through, pages answer as before.
#[tokio::test]
async fn every_page_of_a_worker_whose_breach_is_in_memory_only_answers_not_persisted() {
    let dir = tempfile::tempdir().unwrap();
    let table = dir.path().join("fx-breaches.v1.json");
    std::fs::write(&table, NO_BREACH).unwrap();
    let engine = engine_at(&table);
    let (mut seal, _connection) = live(&engine, "orders").await;
    let (mut billing, _billing_connection) = live(&engine, "billing").await;
    failing_writes(&engine, true);
    failing_empties(&engine, true);

    let lost = seal.clone();
    let error = testing::page(&engine, &mut seal, &[("203.0.113.9", 443)], 0, false).unwrap_err();
    assert_eq!(error.code, FX_BREACH_NOT_PERSISTED);
    let error = testing::page(
        &engine,
        &mut lost.clone(),
        &[("203.0.113.9", 443)],
        0,
        false,
    )
    .unwrap_err();
    assert_eq!(error.code, FX_BREACH_NOT_PERSISTED, "the same page again");
    seal.cursor = 1;
    let error = testing::page(&engine, &mut seal, &[], 0, false).unwrap_err();
    assert_eq!(error.code, FX_BREACH_NOT_PERSISTED, "a clean page");
    assert!(!testing::renew(&engine, &mut billing).breached);

    failing_writes(&engine, false);
    failing_empties(&engine, false);
    testing::page(&engine, &mut billing, &[("198.51.100.7", 5432)], 0, false).unwrap();
    assert!(!not_persisted_listed(&engine));
    assert!(testing::renew(&engine, &mut seal).breached);
}

/// A page refused for a gap, of a worker whose breach is in memory only, answers
/// FX_BREACH_NOT_PERSISTED with the gap as its cause.
#[tokio::test]
async fn a_refused_page_of_a_worker_whose_breach_is_in_memory_only_answers_not_persisted() {
    let dir = tempfile::tempdir().unwrap();
    let table = dir.path().join("fx-breaches.v1.json");
    std::fs::write(&table, NO_BREACH).unwrap();
    let engine = engine_at(&table);
    let (mut seal, _connection) = live(&engine, "orders").await;
    failing_writes(&engine, true);
    failing_empties(&engine, true);
    testing::page(&engine, &mut seal, &[("203.0.113.9", 443)], 0, false).unwrap_err();

    seal.cursor = 50;
    let error = testing::page(&engine, &mut seal, &[], 0, false).unwrap_err();
    assert_eq!(error.code, FX_BREACH_NOT_PERSISTED);
    assert!(
        error.message.contains(iii_sandbox_contract::FX_SEAL_GAP),
        "{}",
        error.message
    );
}

/// While the breach of a worker is in memory only, a new start of it is refused with
/// FX_BREACH_NOT_PERSISTED, and a start of another worker is not. The arm writes the table
/// again first: the first write that goes through lets the worker start, with its breach.
#[tokio::test]
async fn a_worker_whose_breach_is_in_memory_only_is_not_armed_until_a_write_works() {
    let dir = tempfile::tempdir().unwrap();
    let table = dir.path().join("fx-breaches.v1.json");
    std::fs::write(&table, NO_BREACH).unwrap();
    let engine = engine_at(&table);
    let (mut seal, _connection) = live(&engine, "orders").await;
    failing_writes(&engine, true);
    failing_empties(&engine, true);
    let error = testing::page(&engine, &mut seal, &[("203.0.113.9", 443)], 0, false).unwrap_err();
    assert_eq!(error.code, FX_BREACH_NOT_PERSISTED);
    testing::revoke(&engine, &seal, SealRevokeReason::Failed);

    let next = testing::new_seal("orders", "orders", None);
    let error = testing::rearm(&engine, &next).unwrap_err();
    assert_eq!(error.code, FX_BREACH_NOT_PERSISTED, "{}", error.message);
    assert!(
        not_persisted_listed(&engine),
        "the arm's own write failed too"
    );
    testing::arm(&engine, "orders", "billing", None);

    failing_writes(&engine, false);
    failing_empties(&engine, false);
    let answer = testing::rearm(&engine, &next).expect("armed after a write");
    assert_eq!(answer.state, SealState::Armed);
    assert!(!not_persisted_listed(&engine));
    assert!(engine.fx_seal.is_breached("orders", "orders"));
    assert!(
        read_table(&table)
            .breaches
            .iter()
            .any(|record| record.worker == "orders"),
        "the breach is on disk"
    );
}

fn count_of(engine: &Engine) -> u64 {
    let all = engine.fx_seal.breaches.list(&FxBreachesRequest::default());
    all.breaches.iter().map(|record| record.count).sum()
}

#[tokio::test]
async fn a_page_sent_again_after_a_lost_answer_records_only_its_new_refusals() {
    let engine = engine();
    let (mut seal, connection) = live(&engine, "orders").await;
    let lost = seal.clone();
    testing::page(&engine, &mut seal, &[("203.0.113.9", 443)], 0, false).unwrap();

    // Compose did not get the answer: it reads again from its own cursor.
    let mut again = lost.clone();
    let answer = testing::page(
        &engine,
        &mut again,
        &[("203.0.113.9", 443), ("198.51.100.7", 80)],
        0,
        false,
    )
    .unwrap();
    assert_eq!(answer.state, SealState::Live);
    assert_eq!(answer.cursor, Some(2));
    assert!(engine.live_seal(&connection).is_some());
    assert_eq!(count_of(&engine), 2);

    let mut stale = lost;
    let error = testing::page(&engine, &mut stale, &[("203.0.113.9", 443)], 0, false).unwrap_err();
    assert_eq!(
        error.code,
        iii_sandbox_contract::FX_SEAL_INVALID,
        "ends before the cursor"
    );
    assert_eq!(count_of(&engine), 2, "nothing past the cursor");
}

#[tokio::test]
async fn a_final_page_sent_from_an_earlier_cursor_records_only_its_new_refusals() {
    let engine = engine();
    let (mut seal, _connection) = live(&engine, "orders").await;
    let lost = seal.clone();
    testing::page(&engine, &mut seal, &[("203.0.113.9", 443)], 0, false).unwrap();
    testing::revoke(&engine, &seal, SealRevokeReason::Stop);
    assert_eq!(count_of(&engine), 1);

    let mut last = lost;
    let answer = testing::page(
        &engine,
        &mut last,
        &[("203.0.113.9", 443), ("198.51.100.7", 80)],
        1,
        true,
    )
    .unwrap();
    assert_eq!(answer.cursor, Some(3));
    let all = engine.fx_seal.breaches.list(&FxBreachesRequest::default());
    assert_eq!((all.breaches[0].count, all.breaches[0].dropped), (2, 1));
}

/// A breach of (`orders`, `orders`) recorded in memory.
async fn breached_orders(engine: &Engine) {
    let (mut seal, _connection) = live(engine, "orders").await;
    testing::page(engine, &mut seal, &[("203.0.113.9", 443)], 0, false).unwrap();
    assert!(engine.fx_seal.is_breached("orders", "orders"));
}

/// An unsealed connection named `name` in `namespace`, registered with the engine.
fn plain_connection(engine: &Engine, namespace: &str, name: &str) -> Uuid {
    let (tx, rx) = tokio::sync::mpsc::channel(8);
    std::mem::forget(rx);
    let mut worker = crate::worker_connections::WorkerConnection::new(tx);
    worker.name = Some(name.into());
    worker.namespace = Some(namespace.into());
    engine.worker_registry.register_worker(worker.clone());
    worker.id
}

#[tokio::test]
async fn a_clear_without_a_caller_is_refused() {
    let engine = engine();
    breached_orders(&engine).await;
    let error = engine
        .fx_clear_breach("orders".into(), "orders".into(), None)
        .unwrap_err();
    assert_eq!(error.code, crate::protocol::FORBIDDEN);
    assert!(engine.fx_seal.is_breached("orders", "orders"));

    // The function, outside any call context and with no caller stamp.
    let functions = crate::workers::engine_fn::EngineFunctionsWorker::new(Arc::new(engine.clone()));
    let input = serde_json::from_value(json!({"namespace": "orders", "worker": "orders"})).unwrap();
    match functions.fx_clear_breach(input, None).await {
        crate::function::FunctionResult::Failure(error) => {
            assert_eq!(error.code, crate::protocol::FORBIDDEN)
        }
        _ => panic!("a clear without a caller must fail"),
    }
    assert!(engine.fx_seal.is_breached("orders", "orders"));

    // Outside a call context, a stamp in the payload is the sender's word, not a caller.
    let operator = plain_connection(&engine, "ops", "operator");
    let input = serde_json::from_value(json!({
        "namespace": "orders", "worker": "orders", "_caller_worker_id": operator.to_string(),
    }))
    .unwrap();
    match functions.fx_clear_breach(input, None).await {
        crate::function::FunctionResult::Failure(error) => {
            assert_eq!(error.code, crate::protocol::FORBIDDEN)
        }
        _ => panic!("a stamp outside a call context is no caller"),
    }
    assert!(engine.fx_seal.is_breached("orders", "orders"));
    assert!(
        engine
            .fx_seal
            .breaches
            .list(&FxBreachesRequest::default())
            .clears
            .is_empty()
    );
}

#[tokio::test]
async fn a_worker_cannot_clear_its_own_breach() {
    let engine = engine();
    breached_orders(&engine).await;
    let own = plain_connection(&engine, "orders", "orders");
    let error = engine
        .fx_clear_breach(
            "orders".into(),
            "orders".into(),
            Some(BreachClearer::connection(own)),
        )
        .unwrap_err();
    assert_eq!(error.code, crate::protocol::FORBIDDEN);
    assert_eq!(error.message, "a worker cannot clear its own breach");
    assert!(engine.fx_seal.is_breached("orders", "orders"));

    // An observing worker whose connection is gone is known by its name.
    let error = engine
        .fx_clear_breach(
            "orders".into(),
            "orders".into(),
            Some(BreachClearer {
                connection: Uuid::new_v4(),
                worker: Some(("orders".into(), "orders".into())),
                session: None,
            }),
        )
        .unwrap_err();
    assert_eq!(error.message, "a worker cannot clear its own breach");

    // The same name in another namespace is another worker.
    let other = plain_connection(&engine, "billing", "orders");
    assert!(
        engine
            .fx_clear_breach(
                "orders".into(),
                "orders".into(),
                Some(BreachClearer::connection(other)),
            )
            .unwrap()
    );
    let listed = engine.fx_seal.breaches.list(&FxBreachesRequest::default());
    assert_eq!(listed.clears[0].by, Some(format!("orders ({other})")));
}

fn rbac_session(
    engine: &Engine,
    grants: Value,
) -> Arc<crate::workers::worker::rbac_session::Session> {
    Arc::new(crate::workers::worker::rbac_session::Session {
        engine: Arc::new(engine.clone()),
        config: Arc::new(crate::workers::worker::WorkerManagerConfig {
            rbac: Some(serde_json::from_value(json!({})).unwrap()),
            ..Default::default()
        }),
        ip_address: String::new(),
        session_id: Uuid::new_v4(),
        namespaces: serde_json::from_value(grants).unwrap(),
        allowed_functions: vec!["engine::fx::clear-breach".into()],
        forbidden_functions: Vec::new(),
        allow_function_registration: false,
        context: json!({}),
        function_registration_prefix: None,
        fx_seal: None,
        standing: Default::default(),
    })
}

#[tokio::test]
async fn an_rbac_session_needs_a_grant_in_the_target_namespace_to_clear() {
    let engine = engine();
    breached_orders(&engine).await;
    let caller = plain_connection(&engine, "ops", "ops");
    let clear = |grants: Value| {
        engine.fx_clear_breach(
            "orders".into(),
            "orders".into(),
            Some(BreachClearer {
                connection: caller,
                worker: None,
                session: Some(rbac_session(&engine, grants)),
            }),
        )
    };
    // A grant in `default` (where the function runs) and in another namespace.
    let error = clear(json!({"billing": ["engine::fx::clear-breach"]})).unwrap_err();
    assert_eq!(error.code, crate::protocol::FORBIDDEN);
    assert!(error.message.contains("orders"), "{}", error.message);
    assert!(engine.fx_seal.is_breached("orders", "orders"));

    assert!(clear(json!({"orders": ["engine::fx::*"]})).unwrap());
    assert!(!engine.fx_seal.is_breached("orders", "orders"));
}

#[tokio::test]
async fn an_observer_activation_clears_as_its_observing_worker() {
    let engine = engine();
    breached_orders(&engine).await;
    let shared = Arc::new(engine.clone());
    register_engine_event_sources(&shared);
    let _sink = test_support::capture(&shared, "test::cleared");
    let socket =
        test_support::observe_input(&shared, "obs-clear", ON_FX_BREACH, "test::cleared", None)
            .await;
    std::mem::forget(socket);
    let observing = engine
        .observers
        .get("obs-clear")
        .unwrap()
        .observing()
        .worker();

    let functions = crate::workers::engine_fn::EngineFunctionsWorker::new(shared);
    // A stamp in the activation's payload is not the caller.
    let forged = Uuid::new_v4();
    let input = serde_json::from_value(json!({
        "namespace": "orders", "worker": "orders", "_caller_worker_id": forged.to_string(),
    }))
    .unwrap();
    let ctx = crate::observer::InvocationCtx::activation(
        crate::protocol::Caller::default(),
        1,
        crate::protocol::Activation {
            observer_id: "obs-clear".into(),
            activation_id: Some("activation-1".into()),
        },
    )
    .with_observing(observing.clone());
    let result = crate::observer::InvocationCtx::scope(
        Arc::new(ctx),
        functions.fx_clear_breach(input, None),
    )
    .await;
    assert!(matches!(
        result,
        crate::function::FunctionResult::Success(ref answer) if answer.cleared
    ));
    let listed = engine.fx_seal.breaches.list(&FxBreachesRequest::default());
    assert_eq!(listed.clears[0].by, Some(observing.connection.to_string()));
}

/// An unsealed connection named `name` in `namespace` that may observe, and its socket.
fn observing_connection(
    engine: &Engine,
    namespace: &str,
    name: &str,
) -> (
    crate::worker_connections::WorkerConnection,
    tokio::sync::mpsc::Receiver<crate::engine::Outbound>,
) {
    let (tx, rx) = tokio::sync::mpsc::channel(1024);
    let mut worker = crate::worker_connections::WorkerConnection::new(tx);
    worker.name = Some(name.into());
    worker.namespace = Some(namespace.into());
    assert!(worker.features.set(&["observe.capture".to_string()]));
    engine.worker_registry.register_worker(worker.clone());
    (worker, rx)
}

/// `observer` (at most one fire) from `worker` activates `test::clear-orders` on the breach
/// of `orders`. The target holds until `go` is notified, then asks to clear that breach; its
/// answer comes on the receiver.
async fn a_held_clear_by(
    shared: &Arc<Engine>,
    worker: &crate::worker_connections::WorkerConnection,
) -> (
    Arc<tokio::sync::Notify>,
    tokio::sync::mpsc::UnboundedReceiver<Result<bool, (String, String)>>,
) {
    register_engine_event_sources(shared);
    let go = Arc::new(tokio::sync::Notify::new());
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let functions = Arc::new(crate::workers::engine_fn::EngineFunctionsWorker::new(
        shared.clone(),
    ));
    let held = go.clone();
    crate::engine::EngineTrait::register_function_handler(
        shared.as_ref(),
        crate::engine::RegisterFunctionRequest {
            function_id: "test::clear-orders".into(),
            description: None,
            request_format: None,
            response_format: None,
            metadata: None,
        },
        crate::engine::Handler::new(move |_input: Value| {
            let (held, tx, functions) = (held.clone(), tx.clone(), functions.clone());
            async move {
                held.notified().await;
                let input =
                    serde_json::from_value(json!({"namespace": "orders", "worker": "orders"}))
                        .unwrap();
                let answer = match functions.fx_clear_breach(input, None).await {
                    crate::function::FunctionResult::Success(answer) => Ok(answer.cleared),
                    crate::function::FunctionResult::Failure(error) => {
                        Err((error.code, error.message))
                    }
                    _ => panic!("a clear answers"),
                };
                let _ = tx.send(answer);
                crate::function::FunctionResult::Success(None)
            }
        }),
    );
    let mut request = test_support::request("obs-clear", ON_FX_BREACH, "test::clear-orders", None);
    request.source.raw_input = true;
    request.max_fires = Some(1);
    test_support::observe_request(shared, worker, request).await;
    (go, rx)
}

/// Waits until the observer that fired its last time is forgotten.
async fn forgotten(engine: &Engine, id: &str) {
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while engine.observers.get(id).is_some() {
            tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        }
    })
    .await
    .expect("the observer is forgotten after its max_fires");
}

#[tokio::test]
async fn an_activation_whose_observer_is_gone_clears_as_its_observing_worker() {
    let engine = engine();
    let shared = Arc::new(engine.clone());
    let (ops, _socket) = observing_connection(&engine, "ops", "ops");
    let (go, mut answers) = a_held_clear_by(&shared, &ops).await;
    breached_orders(&engine).await;
    forgotten(&engine, "obs-clear").await;

    go.notify_one();
    let answer = tokio::time::timeout(std::time::Duration::from_secs(5), answers.recv())
        .await
        .expect("the clear answers")
        .unwrap();
    assert_eq!(answer, Ok(true));
    assert!(!engine.fx_seal.is_breached("orders", "orders"));
    let listed = engine.fx_seal.breaches.list(&FxBreachesRequest::default());
    assert_eq!(listed.clears[0].by, Some(format!("ops ({})", ops.id)));
}

#[tokio::test]
async fn an_observer_id_taken_by_another_worker_does_not_lend_its_identity() {
    let engine = engine();
    let shared = Arc::new(engine.clone());
    let (orders, _orders_socket) = observing_connection(&engine, "orders", "orders");
    let (go, mut answers) = a_held_clear_by(&shared, &orders).await;
    breached_orders(&engine).await;
    forgotten(&engine, "obs-clear").await;
    let (ops, _ops_socket) = observing_connection(&engine, "ops", "ops");
    test_support::observe_request(
        &shared,
        &ops,
        test_support::request("obs-clear", ON_FX_BREACH, "test::clear-orders", None),
    )
    .await;

    go.notify_one();
    let (code, message) = tokio::time::timeout(std::time::Duration::from_secs(5), answers.recv())
        .await
        .expect("the clear answers")
        .unwrap()
        .unwrap_err();
    assert_eq!(code, crate::protocol::FORBIDDEN);
    assert_eq!(message, "a worker cannot clear its own breach");
    assert!(engine.fx_seal.is_breached("orders", "orders"));
}

fn package(byte: char) -> iii_sandbox_contract::ContentDigest {
    iii_sandbox_contract::ContentDigest::try_from(format!("sha256:{}", byte.to_string().repeat(64)))
        .unwrap()
}

#[tokio::test]
async fn a_late_final_page_of_a_replaced_seal_records_its_own_packages() {
    let engine = engine();
    let (mut first, _connection) = live(&engine, "orders").await;
    testing::page(&engine, &mut first, &[("198.51.100.1", 80)], 0, false).unwrap();
    assert_eq!(first.cursor, 1);
    testing::revoke(&engine, &first, SealRevokeReason::Stop);
    let _next = testing::arm_with_package(&engine, "orders", "orders", '7');

    let answer = testing::page(&engine, &mut first, &[("203.0.113.9", 443)], 0, true)
        .expect("the final page of the replaced seal");
    assert_eq!(answer.cursor, Some(2), "from its own cursor");
    let listed = engine.fx_seal.breaches.list(&FxBreachesRequest::default());
    assert_eq!(listed.breaches.len(), 1);
    assert_eq!(
        listed.breaches[0].packages,
        vec![package('1'), package('2')]
    );
    assert_eq!(listed.breaches[0].count, 2);

    let again = testing::page(&engine, &mut first, &[("203.0.113.10", 443)], 0, true).unwrap_err();
    assert_eq!(
        again.code,
        iii_sandbox_contract::FX_SEAL_UNBOUND,
        "taken once"
    );
    assert_eq!(
        engine.fx_seal.state("orders", "orders"),
        Some(SealState::Armed),
        "the successor is untouched"
    );
}

#[tokio::test]
async fn a_late_page_of_a_replaced_seal_leaves_the_successor_live() {
    let engine = engine();
    let (mut first, _connection) = live(&engine, "orders").await;
    testing::revoke(&engine, &first, SealRevokeReason::Stop);
    let (mut next, _next_connection) = live(&engine, "orders").await;

    for refused in [&[][..], &[("203.0.113.9", 443)][..]] {
        let error = testing::page(&engine, &mut first, refused, 0, false).unwrap_err();
        assert_eq!(error.code, iii_sandbox_contract::FX_SEAL_UNBOUND);
    }
    assert_eq!(
        engine.fx_seal.state("orders", "orders"),
        Some(SealState::Live)
    );
    assert!(!engine.fx_seal.is_breached("orders", "orders"));
    assert_eq!(testing::renew(&engine, &mut next).state, SealState::Live);
}
