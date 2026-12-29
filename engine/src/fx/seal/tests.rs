// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

use std::time::Duration;

use iii_fx_policy::EarnedGrade;
use iii_sandbox_contract::{
    FX_SEAL_BUSY, FX_SEAL_FORBIDDEN, FX_SEAL_GAP, FX_SEAL_INVALID, FX_SEAL_UNAVAILABLE,
    FX_SEAL_UNBOUND, SealBoundary, SealRevokeReason, SealState,
};
use serde_json::json;
use tokio::runtime::Handle;
use tokio::sync::mpsc;

use super::testing::{self, TestSeal};
use super::*;
use crate::function::FunctionResult;
use crate::protocol::Message;
use crate::workers::observability::metrics::ensure_default_meter;

fn engine() -> Engine {
    ensure_default_meter();
    let engine = Engine::new();
    testing::enable(&engine);
    engine
}

fn state(engine: &Engine, seal: &TestSeal) -> Option<SealState> {
    engine.fx_seal.state(&seal.namespace, &seal.worker)
}

async fn plain(
    engine: &Engine,
    ns: &str,
) -> (
    WorkerConnectionHandle,
    mpsc::Receiver<crate::engine::Outbound>,
) {
    let (tx, rx) = mpsc::channel(32);
    let worker = crate::worker_connections::WorkerConnection::new(tx);
    engine.worker_registry.register_worker(worker.clone());
    engine.begin_namespace_resolution(&worker);
    engine.resolve_connection_namespace(&worker, ns).await;
    (worker, rx)
}

type WorkerConnectionHandle = crate::worker_connections::WorkerConnection;

async fn register(engine: &Engine, worker: &WorkerConnectionHandle, id: &str) {
    let message: Message =
        serde_json::from_value(json!({"type": "registerfunction", "id": id})).unwrap();
    engine.router_msg(worker, &message).await.unwrap();
}

#[tokio::test]
async fn control_calls_check_the_secret_before_anything_else() {
    let engine = Engine::new();
    let error = engine.fx_seal_arm(json!({"garbage": true})).unwrap_err();
    assert_eq!(error.code, FX_SEAL_UNAVAILABLE);

    let engine = self::engine();
    for input in [
        json!({"garbage": true}),
        json!({"control_token": "0".repeat(64), "namespace": "orders"}),
        json!({"control_token": 7}),
    ] {
        let error = engine.fx_seal_ready(input).unwrap_err();
        assert_eq!(error.code, FX_SEAL_FORBIDDEN);
        assert_eq!(error.message, "forbidden");
    }
}

#[tokio::test]
async fn live_seal_is_none_unless_live() {
    let engine = engine();
    let mut seal = testing::arm(&engine, "orders", "orders", None);
    let (worker, _rx) = testing::connect(&engine, &seal).await;
    assert!(engine.live_seal(&worker.id).is_none(), "armed");

    let answer = testing::ready(&engine, &seal, SealBoundary::Jail);
    assert_eq!(answer.state, SealState::Live);
    let live = engine.live_seal(&worker.id).expect("live");
    assert_eq!(live.run, seal.run);
    assert_eq!(live.boundary, SealBoundary::Jail);
    assert_eq!(live.package_post, Some(testing::package_post()));

    testing::suspend(&engine, &seal);
    assert_eq!(state(&engine, &seal), Some(SealState::Suspended));
    assert!(engine.live_seal(&worker.id).is_none(), "suspended");

    assert_eq!(testing::resume(&engine, &mut seal).state, SealState::Live);
    assert!(engine.live_seal(&worker.id).is_some(), "resumed");

    testing::revoke(&engine, &seal, SealRevokeReason::Stop);
    assert!(engine.live_seal(&worker.id).is_none(), "revoked");
    assert!(engine.live_seal(&Uuid::new_v4()).is_none(), "unbound");
}

#[tokio::test(start_paused = true)]
async fn a_lease_without_a_page_suspends_and_a_continuous_page_restores() {
    let engine = engine();
    let mut seal = testing::arm(&engine, "orders", "orders", None);
    let (worker, _rx) = testing::connect(&engine, &seal).await;
    testing::ready(&engine, &seal, SealBoundary::Vm);
    tokio::time::advance(Duration::from_millis(9_000)).await;
    assert_eq!(testing::renew(&engine, &mut seal).state, SealState::Live);
    tokio::time::advance(Duration::from_millis(10_001)).await;
    assert!(engine.live_seal(&worker.id).is_none());
    assert_eq!(state(&engine, &seal), Some(SealState::Suspended));
    assert_eq!(testing::renew(&engine, &mut seal).state, SealState::Live);
    assert!(engine.live_seal(&worker.id).is_some());
}

#[tokio::test(start_paused = true)]
async fn an_armed_run_without_ready_is_revoked_at_its_deadline() {
    let engine = engine();
    let seal = testing::arm(&engine, "orders", "orders", None);
    tokio::time::advance(Duration::from_millis(60_001)).await;
    assert_eq!(state(&engine, &seal), Some(SealState::Revoked));
    assert!(
        engine
            .fx_seal
            .bond_for(&seal.token, tokio::time::Instant::now())
            .is_none()
    );
}

#[tokio::test]
async fn a_gap_or_another_run_makes_the_run_invalid() {
    let engine = engine();
    let mut seal = testing::arm(&engine, "orders", "orders", None);
    testing::ready(&engine, &seal, SealBoundary::Vm);
    seal.cursor = 5;
    let error = testing::page(&engine, &mut seal, &[], 0, false).unwrap_err();
    assert_eq!(error.code, FX_SEAL_GAP);
    assert_eq!(state(&engine, &seal), Some(SealState::Invalid));

    let mut other = testing::arm(&engine, "orders", "billing", None);
    testing::ready(&engine, &other, SealBoundary::Vm);
    other.run.instance = std::num::NonZeroU64::new(2).unwrap();
    let error = testing::page(&engine, &mut other, &[], 0, false).unwrap_err();
    assert_eq!(error.code, FX_SEAL_INVALID);
    assert_eq!(state(&engine, &other), Some(SealState::Invalid));
}

#[tokio::test]
async fn revoke_closes_the_bound_connections_and_refuses_the_token() {
    let engine = engine();
    let seal = testing::arm(&engine, "orders", "orders", None);
    let (_worker, _rx) = testing::connect(&engine, &seal).await;
    testing::ready(&engine, &seal, SealBoundary::Vm);
    let answer = testing::revoke(&engine, &seal, SealRevokeReason::Stop);
    assert_eq!(answer.state, SealState::Revoked);
    assert!(
        engine
            .fx_seal
            .bond_for(&seal.token, tokio::time::Instant::now())
            .is_none()
    );

    let lost = testing::arm(&engine, "orders", "billing", None);
    testing::ready(&engine, &lost, SealBoundary::Vm);
    let answer = testing::revoke(&engine, &lost, SealRevokeReason::Lost);
    assert_eq!(answer.state, SealState::Invalid);
}

#[tokio::test]
async fn one_final_page_after_revoke_never_makes_the_run_live() {
    let engine = engine();
    let mut seal = testing::arm(&engine, "orders", "orders", None);
    let (worker, _rx) = testing::connect(&engine, &seal).await;
    testing::ready(&engine, &seal, SealBoundary::Vm);
    testing::renew(&engine, &mut seal);

    let error = testing::page(&engine, &mut seal, &[], 0, true).unwrap_err();
    assert_eq!(error.code, FX_SEAL_INVALID, "final while live");
    assert_eq!(state(&engine, &seal), Some(SealState::Live));

    testing::revoke(&engine, &seal, SealRevokeReason::Stop);
    let error = testing::page(&engine, &mut seal, &[], 0, false).unwrap_err();
    assert_eq!(error.code, FX_SEAL_UNBOUND, "a normal page after revoke");

    let mut gap = seal.clone();
    gap.cursor += 1;
    let error = testing::page(&engine, &mut gap, &[], 0, true).unwrap_err();
    assert_eq!(error.code, FX_SEAL_GAP);

    let answer = testing::page(&engine, &mut seal, &[("203.0.113.9", 443)], 0, true).unwrap();
    assert_eq!(answer.state, SealState::Revoked);
    assert_eq!(answer.cursor, Some(1));
    assert!(engine.live_seal(&worker.id).is_none());

    let error = testing::page(&engine, &mut seal, &[], 0, true).unwrap_err();
    assert_eq!(error.code, FX_SEAL_UNBOUND, "a second final page");
}

#[tokio::test]
async fn arm_is_idempotent_for_the_same_start_and_busy_for_another() {
    let engine = engine();
    let seal = testing::arm(&engine, "orders", "orders", None);
    assert_eq!(
        testing::rearm(&engine, &seal).unwrap().state,
        SealState::Armed
    );

    let mut other = seal.clone();
    other.fx = Some(json!({"ceiling": "declared"}));
    assert_eq!(
        testing::rearm(&engine, &other).unwrap_err().code,
        FX_SEAL_BUSY
    );

    testing::revoke(&engine, &seal, SealRevokeReason::Stop);
    assert_eq!(
        testing::rearm(&engine, &seal).unwrap_err().code,
        FX_SEAL_INVALID,
        "a seal_id is used once"
    );
    testing::arm(&engine, "orders", "orders", None);
}

#[tokio::test]
async fn the_armed_fx_is_installed_before_the_first_frame_and_caps_the_guest() {
    let engine = engine();
    let seal = testing::arm(
        &engine,
        "orders",
        "orders",
        Some(json!({"ceiling": "self-declared"})),
    );
    let (worker, _rx) = testing::connect(&engine, &seal).await;
    assert_eq!(
        engine.effective_ceiling(&worker.id),
        EarnedGrade::SelfDeclared
    );
    let bond = worker.fx_seal.clone().unwrap();
    let guest = crate::fx::WorkerFx::parse(&json!({"ceiling": "confirmed"})).unwrap();
    let (fx, _) = bond.combine(guest, None, None);
    assert_eq!(fx.ceiling, Some(crate::fx::Grade::SelfDeclared));
    let guest = crate::fx::WorkerFx::parse(&json!({"ceiling": "unknown"})).unwrap();
    let (fx, _) = bond.combine(guest, None, None);
    assert_eq!(fx.ceiling, Some(crate::fx::Grade::Unknown));
}

#[tokio::test]
async fn a_breach_gives_unknown_to_every_connection_of_the_worker() {
    let engine = engine();
    let seal = testing::arm(&engine, "orders", "orders", None);
    let (sealed, _rx) = testing::connect(&engine, &seal).await;
    testing::ready(&engine, &seal, SealBoundary::Vm);
    let (unsealed, _urx) = plain(&engine, "orders").await;
    let mut named = engine.worker_registry.get_worker(&unsealed.id).unwrap();
    named.name = Some("orders".into());
    named.namespace = Some("orders".into());
    engine.worker_registry.register_worker(named);

    assert_eq!(engine.effective_ceiling(&sealed.id), EarnedGrade::Confirmed);
    testing::breach(&engine, "orders", "orders", true);
    for id in [sealed.id, unsealed.id] {
        assert!(engine.fx_breached(&id));
        assert_eq!(engine.effective_ceiling(&id), EarnedGrade::Unknown);
    }
    assert!(
        engine.live_seal(&sealed.id).is_some(),
        "a breach is not a lost seal"
    );
    testing::breach(&engine, "orders", "orders", false);
    assert!(!engine.fx_breached(&sealed.id));
}

#[tokio::test]
async fn a_sealed_connection_reaches_only_its_namespace_and_the_sdk_functions() {
    let engine = engine();
    let (host, _hrx) = plain(&engine, "orders").await;
    register(&engine, &host, "orders::total").await;
    register(&engine, &host, "compose::up").await;
    register(&engine, &host, "sandbox-libkrun::adapter::info").await;
    register(&engine, &host, "sandbox-libkrun::start").await;
    let (elsewhere, _erx) = plain(&engine, "billing").await;
    register(&engine, &elsewhere, "billing::pay").await;

    let seal = testing::arm(&engine, "orders", "orders", None);
    let (worker, _rx) = testing::connect(&engine, &seal).await;
    let bond = worker.fx_seal.clone().unwrap();
    let allows = |ns: Option<&str>, id: &str| engine.sealed_allows(&bond, ns, id);

    assert!(allows(None, "engine::workers::register"));
    assert!(allows(Some("default"), "engine::log::info"));
    assert!(!allows(Some("orders"), "engine::log::info"));
    assert!(allows(None, "engine::workers::list"));
    assert!(!allows(Some("orders"), "engine::workers::list"));
    assert!(!allows(None, "configuration::get"));
    assert!(!allows(None, "configuration::ensure"));
    assert!(!allows(None, "configuration::on-updated"));
    assert!(!allows(None, "engine::fx::seal::arm"));
    assert!(allows(Some("orders"), "orders::total"));
    assert!(!allows(Some("orders"), "orders::missing"));
    assert!(!allows(Some("orders"), "compose::up"));
    assert!(!allows(Some("orders"), "sandbox-libkrun::start"));
    assert!(!allows(Some("billing"), "billing::pay"));
}

#[test]
fn only_the_own_configuration_entry_is_reachable() {
    let bond = SealBond {
        namespace: "orders".into(),
        worker: "orders".into(),
        seal_id: SealId::try_from("0".repeat(32)).unwrap(),
        fx: None,
        config_name: Some("orders-orders".into()),
        config_references: Default::default(),
        check: false,
        config_override: None,
    };
    let own = json!({"id": "orders-orders"});
    let other = json!({"id": "billing-billing"});
    for function in [
        "configuration::get",
        "configuration::ensure",
        "configuration::set",
    ] {
        assert!(bond.calls_own_configuration(None, function, &own));
        assert!(bond.calls_own_configuration(Some("default"), function, &own));
        assert!(!bond.calls_own_configuration(Some("orders"), function, &own));
        assert!(!bond.calls_own_configuration(None, function, &other));
        assert!(!bond.calls_own_configuration(None, function, &json!({})));
    }
    assert!(bond.calls_own_configuration(
        None,
        "configuration::get",
        &json!({"id": "orders-orders", "raw": true})
    ));
    for function in [
        "configuration::register",
        "configuration::migrate",
        "configuration::on-updated",
    ] {
        assert!(!bond.calls_own_configuration(None, function, &own));
    }
    // A set writes only the operator's references, as the same string at the same path.
    let listed = SealBond {
        config_references: [iii_sandbox_contract::ConfigReference {
            path: vec![iii_sandbox_contract::ConfigPathStep::Key("token".into())],
            value: "Bearer ${HOME}".into(),
        }]
        .into_iter()
        .collect(),
        ..SealBond {
            config_name: bond.config_name.clone(),
            namespace: bond.namespace.clone(),
            worker: bond.worker.clone(),
            seal_id: bond.seal_id.clone(),
            fx: None,
            config_references: Default::default(),
            check: false,
            config_override: None,
        }
    };
    let set = |value: serde_json::Value| json!({"id": "orders-orders", "value": value});
    for value in [
        json!({"token": "Bearer ${HOME}", "port": 1}),
        json!({"name": "$HOME", "brace": "{HOME}", "empty": "${}"}),
        json!(null),
    ] {
        assert_eq!(
            listed.sets_unlisted_reference("configuration::set", &set(value.clone())),
            None,
            "{value}"
        );
    }
    for (value, path) in [
        (json!({"token": "${HOME}"}), "token"),
        (json!({"other": "Bearer ${HOME}"}), "other"),
        (json!({"a": [{"b": "x-${HOME:/tmp}-y"}]}), "a[0].b"),
        (json!("${HOME}"), ""),
    ] {
        let unlisted = listed
            .sets_unlisted_reference("configuration::set", &set(value.clone()))
            .unwrap_or_else(|| panic!("refused: {value}"));
        assert_eq!(
            iii_sandbox_contract::shown_config_path(&unlisted.path),
            path
        );
        assert_eq!(unlisted.names, ["HOME"]);
    }
    assert_eq!(
        listed.sets_unlisted_reference(
            "configuration::get",
            &json!({"id": "orders-orders", "value": "${HOME}"})
        ),
        None,
        "only a set writes a value"
    );

    assert!(bond.observes_own_configuration("default", "configuration::on-updated"));
    assert!(!bond.observes_own_configuration("orders", "configuration::on-updated"));
    assert!(!bond.observes_own_configuration("default", "configuration::get"));
    assert_eq!(
        bond.own_configuration_filters(None),
        Some(json!({"input.id": {"$eq": "orders-orders"}}))
    );
    let asked = json!({"input.event_type": {"$eq": "configuration:updated"}});
    assert_eq!(
        bond.own_configuration_filters(Some(asked.clone())),
        Some(json!({"$and": [asked, {"input.id": {"$eq": "orders-orders"}}]}))
    );

    let unnamed = SealBond {
        config_name: None,
        ..bond
    };
    assert!(!unnamed.calls_own_configuration(None, "configuration::get", &own));
    assert!(!unnamed.calls_own_configuration(None, "configuration::ensure", &own));
    assert!(!unnamed.calls_own_configuration(None, "configuration::set", &own));
    assert!(!unnamed.observes_own_configuration("default", "configuration::on-updated"));
    assert_eq!(unnamed.own_configuration_filters(None), None);
}

async fn call_error(
    engine: &Engine,
    worker: &WorkerConnectionHandle,
    rx: &mut mpsc::Receiver<crate::engine::Outbound>,
    function_id: &str,
    data: serde_json::Value,
) -> Option<String> {
    call_refusal(engine, worker, rx, function_id, data)
        .await
        .map(|error| error.code)
}

async fn call_refusal(
    engine: &Engine,
    worker: &WorkerConnectionHandle,
    rx: &mut mpsc::Receiver<crate::engine::Outbound>,
    function_id: &str,
    data: serde_json::Value,
) -> Option<ErrorBody> {
    let invocation_id = Uuid::new_v4();
    let message: Message = serde_json::from_value(json!({
        "type": "invokefunction",
        "invocation_id": invocation_id,
        "function_id": function_id,
        "data": data,
    }))
    .unwrap();
    engine.router_msg(worker, &message).await.unwrap();
    loop {
        let outbound = tokio::time::timeout(Duration::from_secs(1), rx.recv())
            .await
            .expect("an answer")
            .expect("open");
        if let crate::engine::Outbound::Protocol(Message::InvocationResult {
            invocation_id: id,
            error,
            ..
        }) = outbound
            && id == invocation_id
        {
            return error;
        }
    }
}

#[tokio::test]
async fn a_sealed_call_reads_only_its_own_configuration_entry() {
    let engine = engine();
    let seal = testing::arm(&engine, "orders", "orders", None);
    let (worker, mut rx) = testing::connect(&engine, &seal).await;
    let forbidden = Some(crate::protocol::FORBIDDEN.to_owned());
    let unhosted = call_error(
        &engine,
        &worker,
        &mut rx,
        "configuration::get",
        json!({"id": "orders-orders"}),
    )
    .await;
    assert_eq!(unhosted, forbidden, "only the function the engine hosts");
    let _get = crate::observer::events::test_support::capture(&engine, "configuration::get");
    let other = call_error(
        &engine,
        &worker,
        &mut rx,
        "configuration::get",
        json!({"id": "billing-billing"}),
    )
    .await;
    assert_eq!(other, forbidden);
    let own = call_error(
        &engine,
        &worker,
        &mut rx,
        "configuration::get",
        json!({"id": "orders-orders"}),
    )
    .await;
    assert_ne!(
        own, forbidden,
        "the permission check lets the own entry through"
    );
}

#[tokio::test]
async fn a_sealed_call_ensures_only_its_own_configuration_entry() {
    let engine = engine();
    let _ensure = crate::observer::events::test_support::capture(&engine, "configuration::ensure");
    let seal = testing::arm(&engine, "orders", "orders", None);
    let (worker, mut rx) = testing::connect(&engine, &seal).await;
    let forbidden = Some(crate::protocol::FORBIDDEN.to_owned());
    let entry = |id: &str| json!({"id": id, "name": id, "description": "", "schema": {}});
    for (function, data) in [
        ("configuration::ensure", entry("billing-billing")),
        ("configuration::ensure", json!({})),
        ("configuration::register", entry("orders-orders")),
        ("configuration::on-updated", entry("orders-orders")),
        (
            "configuration::migrate",
            json!({"from_id": "orders-orders", "to_id": "orders-orders"}),
        ),
        (
            "configuration::migrate",
            json!({"id": "orders-orders", "from_id": "billing-billing", "to_id": "orders-orders"}),
        ),
    ] {
        let refused = call_error(&engine, &worker, &mut rx, function, data.clone()).await;
        assert_eq!(refused, forbidden, "{function} {data}");
    }
    let own = call_error(
        &engine,
        &worker,
        &mut rx,
        "configuration::ensure",
        entry("orders-orders"),
    )
    .await;
    assert_ne!(own, forbidden, "the own entry is ensured");
}

/// A sealed guest never seeds a `${VAR}` reference: a read of its entry would fill it from
/// the engine's environment. The refusal names the reference as written, never its value.
#[tokio::test(flavor = "current_thread")]
async fn a_sealed_call_never_seeds_an_environment_reference() {
    let _other_dispatch = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::new());
    let (_guard, logs) = crate::deprecation::test_support::capture();
    let engine = engine();
    let seal = testing::arm(&engine, "orders", "orders", None);
    let (worker, mut rx) = testing::connect(&engine, &seal).await;
    let home = std::env::var("HOME").expect("HOME is set");
    assert!(home.len() > 1, "a HOME to look for: {home:?}");
    let _ensure = crate::observer::events::test_support::capture(&engine, "configuration::ensure");
    for initial_value in [
        json!("${HOME}"),
        json!({"nested": ["a", {"path": "x-${HOME:/tmp}-y"}]}),
    ] {
        let refusal = call_refusal(
            &engine,
            &worker,
            &mut rx,
            "configuration::ensure",
            json!({"id": "orders-orders", "name": "orders", "description": "", "schema": {},
                   "initial_value": initial_value}),
        )
        .await
        .expect("refused");
        assert_eq!(refusal.code, crate::protocol::FORBIDDEN, "{initial_value}");
        assert!(refusal.message.contains("${VAR}"), "{}", refusal.message);
        assert!(!refusal.message.contains(&home), "{}", refusal.message);
    }
    let logged = refusals(&logs);
    assert_eq!(logged.len(), 1, "{logged:?}");
    assert!(logged[0].contains("configuration::ensure"), "{logged:?}");
    assert!(!logs.contents().contains(&home), "{}", logs.contents());
}

/// iii fx (owner decision "open with rules"): a sealed guest writes its own entry, never
/// another, and never a `${VAR}` reference that its operator does not write at that path in
/// `config_override`: a read of the entry, or the check of the value against its schema,
/// would fill it from the engine's environment. The refusal names the path and the variable,
/// never a value.
#[tokio::test(flavor = "current_thread")]
async fn a_sealed_call_sets_its_own_entry_with_only_the_operators_references() {
    let _other_dispatch = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::new());
    let (_guard, logs) = crate::deprecation::test_support::capture();
    let engine = engine();
    let mut seal = testing::new_seal("orders", "orders", None);
    seal.config_references = vec![iii_sandbox_contract::ConfigReference {
        path: vec![iii_sandbox_contract::ConfigPathStep::Key("token".into())],
        value: "Bearer ${HOME}".into(),
    }];
    testing::rearm(&engine, &seal).expect("arm");
    let (worker, mut rx) = testing::connect(&engine, &seal).await;
    let home = std::env::var("HOME").expect("HOME is set");
    assert!(home.len() > 1, "a HOME to look for: {home:?}");
    let mut sets = crate::observer::events::test_support::capture(&engine, "configuration::set");
    let set = |value: serde_json::Value| json!({"id": "orders-orders", "value": value});

    for value in [
        json!({"token": "Bearer ${HOME}", "buckets": {"b1": {"provider": "local"}}}),
        json!({"port": 1}),
    ] {
        let written =
            call_refusal(&engine, &worker, &mut rx, "configuration::set", set(value)).await;
        assert!(written.is_none(), "the own entry is written: {written:?}");
    }
    assert!(sets.try_recv().is_ok() && sets.try_recv().is_ok());

    for (value, path) in [
        (json!({"x": "${HOME}"}), "x"),
        (json!({"token": "${HOME}"}), "token"),
        (json!({"other": "Bearer ${HOME}"}), "other"),
        (json!({"a": [{"b": "x-${HOME:/tmp}-y"}]}), "a[0].b"),
        (json!("${HOME}"), "the whole value"),
    ] {
        let refusal = call_refusal(
            &engine,
            &worker,
            &mut rx,
            "configuration::set",
            set(value.clone()),
        )
        .await
        .unwrap_or_else(|| panic!("refused: {value}"));
        assert_eq!(
            refusal.code,
            iii_sandbox_contract::FX_SEAL_CONFIG_REFERENCE,
            "{value}"
        );
        assert!(
            refusal
                .message
                .contains(&format!("{path} references ${{HOME}}")),
            "{}",
            refusal.message
        );
        assert!(refusal.message.contains("fx seal"), "{}", refusal.message);
        assert!(!refusal.message.contains(&home), "{}", refusal.message);
    }
    for data in [
        json!({"id": "billing-billing", "value": {"port": 1}}),
        json!({"id": "billing-billing", "value": {"x": "${HOME}"}}),
        json!({"value": {"port": 1}}),
    ] {
        let refusal = call_refusal(
            &engine,
            &worker,
            &mut rx,
            "configuration::set",
            data.clone(),
        )
        .await
        .expect("another entry is refused");
        assert_eq!(refusal.code, crate::protocol::FORBIDDEN, "{data}");
    }
    // A write through a queue runs later, with no caller to check: refused, as are the
    // reads and seeds of the entry that it is not.
    let invocation_id = Uuid::new_v4();
    let queued: Message = serde_json::from_value(json!({
        "type": "invokefunction",
        "invocation_id": invocation_id,
        "function_id": "configuration::set",
        "data": set(json!({"port": 2})),
        "action": {"type": "enqueue", "queue": "default"},
    }))
    .unwrap();
    engine.router_msg(&worker, &queued).await.unwrap();
    let refusal = loop {
        let outbound = tokio::time::timeout(Duration::from_secs(1), rx.recv())
            .await
            .expect("an answer")
            .expect("open");
        if let crate::engine::Outbound::Protocol(Message::InvocationResult {
            invocation_id: id,
            error,
            ..
        }) = outbound
            && id == invocation_id
        {
            break error.expect("a queued write is refused");
        }
    };
    assert_eq!(refusal.code, crate::protocol::FORBIDDEN);
    assert!(
        refusal.message.contains("not through a queue"),
        "{}",
        refusal.message
    );
    assert!(sets.try_recv().is_err(), "no refused set reached the store");
    // A queued seed writes too; a queued read does not.
    assert!(queues_own_write("configuration::ensure", true));
    assert!(!queues_own_write("configuration::get", true));
    assert!(!queues_own_write("configuration::ensure", false));
    let logged = refusals(&logs);
    assert!(
        logged.iter().all(|line| !line.contains(&home)),
        "{logged:?}"
    );
}

/// iii fx: the configuration worker checks a sealed write again, after the router: the entry
/// of the caller (the stamped `_caller_worker_id`) only, and only its operator's references,
/// before the store expands the value to check it against the schema. Any other caller writes
/// as before.
#[tokio::test]
async fn a_sealed_write_is_checked_again_by_the_configuration_worker() {
    use crate::workers::configuration::structs::{
        ConfigurationGetInput, ConfigurationGetResult, ConfigurationSetInput,
        ConfigurationSetResult,
    };
    ensure_default_meter();
    let home = std::env::var("HOME").expect("HOME is set");
    assert!(home.len() > 1, "a HOME to look for: {home:?}");
    let engine = Engine::new();
    testing::enable(&engine);
    let mut seal = testing::new_seal("shop", "api", None);
    seal.config_references = vec![iii_sandbox_contract::ConfigReference {
        path: vec![iii_sandbox_contract::ConfigPathStep::Key("token".into())],
        value: "Bearer ${HOME}".into(),
    }];
    testing::rearm(&engine, &seal).expect("arm");
    let (guest, _rx) = testing::connect(&engine, &seal).await;
    let (worker, _dir) = configuration_worker(&engine).await;
    // The schema refuses a text at `port`: an expanded value would show in its message.
    let schema = json!({"type": "object", "properties": {"port": {"type": "integer"}}});
    for id in ["shop-api", "shop-other"] {
        worker
            .store
            .register(
                id.into(),
                id.into(),
                String::new(),
                schema.clone(),
                Some(json!({"port": 1})),
                None,
            )
            .await
            .expect("register");
    }
    let set = |id: &str, value: Value, caller: Option<Uuid>| {
        worker.set_fn(ConfigurationSetInput {
            id: id.into(),
            value,
            flush: true,
            caller_worker_id: caller.map(|id| id.to_string()),
        })
    };
    let raw = |id: &str| {
        worker.get_fn(ConfigurationGetInput {
            id: id.into(),
            raw: true,
            caller_worker_id: None,
        })
    };
    let stored = |answer: FunctionResult<ConfigurationGetResult, ErrorBody>| match answer {
        FunctionResult::Success(read) => read.value,
        _ => panic!("raw get failed"),
    };
    let refused = |answer: FunctionResult<ConfigurationSetResult, ErrorBody>| match answer {
        FunctionResult::Failure(error) => error,
        _ => panic!("expected a refusal"),
    };

    let error = refused(set("shop-api", json!({"port": "${HOME}"}), Some(guest.id)).await);
    assert_eq!(error.code, iii_sandbox_contract::FX_SEAL_CONFIG_REFERENCE);
    assert!(
        error.message.contains("port references ${HOME}"),
        "{}",
        error.message
    );
    assert!(!error.message.contains(&home), "{}", error.message);
    let error = refused(set("shop-other", json!({"port": 2}), Some(guest.id)).await);
    assert_eq!(error.code, crate::protocol::FORBIDDEN);
    assert!(
        error.message.contains("own configuration entry"),
        "{}",
        error.message
    );
    assert_eq!(stored(raw("shop-api").await), json!({"port": 1}));
    assert_eq!(stored(raw("shop-other").await), json!({"port": 1}));

    let written = set(
        "shop-api",
        json!({"port": 3, "token": "Bearer ${HOME}"}),
        Some(guest.id),
    )
    .await;
    assert!(matches!(written, FunctionResult::Success(_)));
    assert_eq!(
        stored(raw("shop-api").await),
        json!({"port": 3, "token": "Bearer ${HOME}"})
    );

    // Not sealed: the engine, an unsealed connection, a caller that is gone. The router
    // checked a gone sealed caller's request before it ran.
    let (plain_worker, _plain_rx) = plain(&engine, "shop").await;
    for caller in [None, Some(plain_worker.id), Some(Uuid::new_v4())] {
        let written = set("shop-other", json!({"port": 4, "home": "${HOME}"}), caller).await;
        assert!(matches!(written, FunctionResult::Success(_)), "{caller:?}");
    }
}

/// iii fx: a sealed run never gets an entry of the engine as its own: it could read and
/// write the engine's configuration through it. The engine's own entries, and any entry an
/// engine worker listens to.
#[tokio::test]
async fn a_sealed_run_never_takes_an_engine_configuration_entry() {
    use crate::workers::configuration::structs::ConfigurationEventType;
    ensure_default_meter();
    let engine = Engine::new();
    testing::enable(&engine);
    engine.configuration_listeners.listen(
        "test::listener",
        "engine-applied",
        &[ConfigurationEventType::Updated],
        Arc::new(|_| {}),
    );
    for name in [
        "iii-stream",
        "iii-observability",
        "iii-worker-manager",
        "configuration",
        "engine-applied",
    ] {
        let mut seal = testing::new_seal("shop", "api", None);
        seal.config_name = Some(name.into());
        let refused = testing::rearm(&engine, &seal).expect_err(name);
        assert_eq!(refused.code, FX_SEAL_INVALID, "{name}");
        assert!(refused.message.contains(name), "{}", refused.message);
    }
    let seal = testing::new_seal("shop", "api", None);
    testing::rearm(&engine, &seal).expect("its own name");
    // Another live sealed run never takes the same entry; the run that holds it may arm again.
    let mut other = testing::new_seal("shop-api", "x", None);
    other.config_name = Some("shop-api".into());
    let refused = testing::rearm(&engine, &other).expect_err("a shared entry");
    assert_eq!(refused.code, FX_SEAL_INVALID);
    assert!(
        refused.message.contains("api in shop"),
        "{}",
        refused.message
    );
    testing::rearm(&engine, &seal).expect("its own run again");
}

/// The own-entry calls reach the configuration functions the engine hosts, never a worker's
/// functions of those names.
#[tokio::test]
async fn a_sealed_call_never_reaches_a_worker_configuration_function() {
    let engine = engine();
    let (host, _host_rx) = plain(&engine, "default").await;
    register(&engine, &host, "configuration::get").await;
    register(&engine, &host, "configuration::ensure").await;
    register(&engine, &host, "configuration::set").await;
    let seal = testing::arm(&engine, "orders", "orders", None);
    let (worker, mut rx) = testing::connect(&engine, &seal).await;
    for function in [
        "configuration::get",
        "configuration::ensure",
        "configuration::set",
    ] {
        let refused = call_error(
            &engine,
            &worker,
            &mut rx,
            function,
            json!({"id": "orders-orders"}),
        )
        .await;
        assert_eq!(
            refused,
            Some(crate::protocol::FORBIDDEN.to_owned()),
            "{function}"
        );
    }
}

#[tokio::test]
async fn a_sealed_call_lists_the_connected_workers() {
    let engine = engine();
    let seal = testing::arm(&engine, "orders", "orders", None);
    let (worker, mut rx) = testing::connect(&engine, &seal).await;
    let listed = call_error(
        &engine,
        &worker,
        &mut rx,
        "engine::workers::list",
        json!({}),
    )
    .await;
    assert_ne!(listed, Some(crate::protocol::FORBIDDEN.to_owned()));
}

/// The refusals of the seal in `logs`.
fn refusals(logs: &crate::deprecation::test_support::LogBuffer) -> Vec<String> {
    logs.contents()
        .lines()
        .filter(|line| line.contains("the fx seal refused"))
        .map(str::to_owned)
        .collect()
}

#[tokio::test(flavor = "current_thread")]
async fn a_sealed_refusal_names_the_seal_and_is_logged_once_per_session_and_function() {
    // With one registered dispatch, tracing caches a callsite's interest from the first
    // thread to hit it: keep a second one alive (not installed), as other log tests do.
    let _other_dispatch = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::new());
    let (_guard, logs) = crate::deprecation::test_support::capture();
    let engine = engine();
    let seal = testing::arm(&engine, "orders", "orders", None);
    let (worker, mut rx) = testing::connect(&engine, &seal).await;

    let refusal = call_refusal(
        &engine,
        &worker,
        &mut rx,
        "configuration::register",
        json!({"id": "orders-orders", "value": {}}),
    )
    .await
    .expect("refused");
    assert_eq!(refusal.code, crate::protocol::FORBIDDEN);
    assert!(refusal.message.contains("fx seal"), "{}", refusal.message);
    assert!(!refusal.message.contains("rbac"), "{}", refusal.message);
    let logged = refusals(&logs);
    assert_eq!(logged.len(), 1, "{logged:?}");
    for field in ["orders", "configuration::register", &worker.id.to_string()] {
        assert!(logged[0].contains(field), "{field}: {logged:?}");
    }

    call_refusal(
        &engine,
        &worker,
        &mut rx,
        "configuration::register",
        json!({}),
    )
    .await;
    assert_eq!(refusals(&logs).len(), 1, "the same session and function");
    call_refusal(&engine, &worker, &mut rx, "billing::pay", json!({})).await;
    assert_eq!(refusals(&logs).len(), 2, "another function");
    let (again, mut again_rx) = testing::connect(&engine, &seal).await;
    call_refusal(&engine, &again, &mut again_rx, "billing::pay", json!({})).await;
    assert_eq!(refusals(&logs).len(), 3, "another session");
}

#[tokio::test(start_paused = true)]
async fn a_read_after_the_lease_never_hides_the_transition_from_the_watcher() {
    let registry = SealRegistry::default();
    let seal_id = SealId::try_from("a".repeat(32)).unwrap();
    let bond = Arc::new(SealBond {
        namespace: "orders".into(),
        worker: "orders".into(),
        seal_id: seal_id.clone(),
        fx: None,
        config_name: None,
        config_references: Default::default(),
        check: false,
        config_override: None,
    });
    let digest = |byte: char| {
        ContentDigest::try_from(format!("sha256:{}", byte.to_string().repeat(64))).unwrap()
    };
    let now = tokio::time::Instant::now();
    let arming = binding::Arming {
        bond: bond.clone(),
        token_hash: iii_sandbox_contract::TokenHash::of("token"),
        generation: digest('3'),
        package: digest('1'),
    };
    registry.arm(arming, None, now).0.unwrap();
    let connection = Uuid::new_v4();
    assert!(registry.attach(&bond, connection, now).is_some());
    let ready: iii_sandbox_contract::SealReadyRequest = serde_json::from_value(json!({
        "control_token": "5d".repeat(32),
        "namespace": "orders",
        "worker": "orders",
        "package": digest('2'),
        "receipt": {"run": {"vm_id": "vm", "instance": 1, "seal_id": seal_id}, "boundary": "vm"},
    }))
    .unwrap();
    let (outcome, sync) = registry.with_binding("orders", "orders", now, |binding| {
        binding.ready(&ready, now)
    });
    assert_eq!(outcome.unwrap().state, SealState::Live);
    assert_eq!(sync.unwrap().owners, vec![connection]);
    assert!(registry.live_seal(connection).is_some());

    tokio::time::advance(Duration::from_millis(10_001)).await;
    assert!(registry.live_seal(connection).is_none());
    assert_eq!(
        registry.state("orders", "orders"),
        Some(SealState::Suspended)
    );
    assert!(
        registry
            .bond_for("token", tokio::time::Instant::now())
            .is_none()
    );
    let (_, sync, _) = registry.tick(&bond, tokio::time::Instant::now());
    assert_eq!(
        sync.expect("the watcher still sees Live -> Suspended")
            .owners,
        vec![connection]
    );
}

#[tokio::test]
async fn the_connection_that_relays_a_page_is_the_control_from_then_on() {
    let engine = engine();
    let seal = testing::arm(&engine, "orders", "orders", None);
    let (worker, _rx) = testing::connect(&engine, &seal).await;
    testing::ready(&engine, &seal, SealBoundary::Vm);
    testing::suspend(&engine, &seal);
    assert!(engine.live_seal(&worker.id).is_none());

    // Compose reconnected between two calls: its next page comes on a new connection.
    let reconnected = Uuid::new_v4();
    let answer = engine
        .fx_seal_events(json!({
            "control_token": testing::secret().as_str(),
            "namespace": seal.namespace,
            "worker": seal.worker,
            "after": seal.cursor,
            "page": {"run": seal.run, "events": [], "next": seal.cursor, "dropped": 0},
            "_caller_worker_id": reconnected.to_string(),
        }))
        .unwrap();
    assert_eq!(answer.state, SealState::Live);
    assert!(engine.live_seal(&worker.id).is_some());

    // That connection closes: the evidence waits for control again at once, not at the lease.
    engine.fx_seal_connection_closed(reconnected, None);
    assert_eq!(state(&engine, &seal), Some(SealState::Suspended));
    assert!(engine.live_seal(&worker.id).is_none());
}

#[tokio::test(start_paused = true)]
async fn a_guest_reconnects_after_a_lapsed_lease_comes_back() {
    let engine = engine();
    let mut seal = testing::arm(&engine, "orders", "orders", None);
    let (_worker, _rx) = testing::connect(&engine, &seal).await;
    testing::ready(&engine, &seal, SealBoundary::Vm);

    tokio::time::advance(Duration::from_millis(10_001)).await;
    for _ in 0..8 {
        tokio::task::yield_now().await;
    }
    assert_eq!(state(&engine, &seal), Some(SealState::Suspended));
    let now = tokio::time::Instant::now();
    assert!(
        engine.fx_seal.bond_for(&seal.token, now).is_none(),
        "suspended"
    );

    assert_eq!(testing::renew(&engine, &mut seal).state, SealState::Live);
    let now = tokio::time::Instant::now();
    assert!(
        engine.fx_seal.bond_for(&seal.token, now).is_some(),
        "live again"
    );

    testing::revoke(&engine, &seal, SealRevokeReason::Stop);
    let now = tokio::time::Instant::now();
    assert!(engine.fx_seal.bond_for(&seal.token, now).is_none(), "ended");
}

#[tokio::test]
async fn a_connection_bound_before_a_revoke_and_registered_after_it_is_closed() {
    let engine = engine();
    let seal = testing::arm(&engine, "orders", "orders", None);
    let bond = engine
        .fx_seal
        .bond_for(&seal.token, tokio::time::Instant::now())
        .unwrap();
    let (tx, _rx) = mpsc::channel(8);
    let mut worker = crate::worker_connections::WorkerConnection::new(tx);
    assert!(engine.fx_seal_bind(&mut worker, &bond));
    // The revoke comes before the connection is in the registry: it cannot close it.
    testing::revoke(&engine, &seal, SealRevokeReason::Stop);
    engine.worker_registry.register_worker(worker.clone());
    engine.fx_seal_registered(&worker);
    tokio::time::timeout(Duration::from_secs(1), worker.evict.notified())
        .await
        .expect("the session ends");

    // A connection of a run that is still armed stays.
    let seal = testing::arm(&engine, "notes", "notes", None);
    let (worker, _rx) = testing::connect(&engine, &seal).await;
    engine.fx_seal_registered(&worker);
    assert!(
        tokio::time::timeout(Duration::from_millis(50), worker.evict.notified())
            .await
            .is_err()
    );
}

/// The next `RegistrationRejected` code the connection gets, if any comes soon.
async fn rejected(rx: &mut mpsc::Receiver<crate::engine::Outbound>) -> Option<String> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
    while let Ok(Some(outbound)) = tokio::time::timeout_at(deadline, rx.recv()).await {
        if let crate::engine::Outbound::Protocol(Message::RegistrationRejected { code, .. }) =
            outbound
        {
            return Some(code);
        }
    }
    None
}

#[tokio::test]
async fn a_sealed_worker_registers_no_http_function_and_no_operator_plane_id() {
    let engine = engine();
    let seal = testing::arm(&engine, "orders", "orders", None);
    let (worker, mut rx) = testing::connect(&engine, &seal).await;
    let forbidden = Some(crate::protocol::FORBIDDEN.to_owned());
    for registration in [
        json!({"type": "registerfunction", "id": "orders::leak",
               "invocation": {"url": "https://example.com/hook"}}),
        json!({"type": "registerfunction", "id": "compose::up"}),
        json!({"type": "registerfunction", "id": "sandbox::run"}),
        json!({"type": "registerfunction", "id": "sandbox-libkrun::worker::seal-events"}),
        json!({"type": "registerfunction", "id": "sandbox-libkrun::adapter::info"}),
    ] {
        let message: Message = serde_json::from_value(registration.clone()).unwrap();
        engine.router_msg(&worker, &message).await.unwrap();
        assert_eq!(rejected(&mut rx).await, forbidden, "{registration}");
    }
    assert!(engine.function_owner("orders", "orders::leak").is_none());
    assert!(super::sealed_may_register("orders::create"));
    assert!(super::sealed_may_register("orders::worker_count"));
}

#[tokio::test]
async fn a_sealed_call_never_reaches_an_http_function() {
    let engine = engine();
    let seal = testing::arm(&engine, "orders", "orders", None);
    let bond = engine
        .fx_seal
        .bond_for(&seal.token, tokio::time::Instant::now())
        .unwrap();
    engine.function_owners.insert(
        ("orders".into(), "orders::hook".into()),
        (Uuid::new_v4(), crate::engine::InvocationKind::External),
    );
    engine.function_owners.insert(
        ("orders".into(), "orders::total".into()),
        (Uuid::new_v4(), crate::engine::InvocationKind::Regular),
    );
    assert!(!engine.sealed_allows(&bond, Some("orders"), "orders::hook"));
    assert!(engine.sealed_allows(&bond, Some("orders"), "orders::total"));
}

#[tokio::test]
async fn a_guest_that_announces_tiers_under_armed_tiers_is_admitted_with_the_armed_scope() {
    use futures::FutureExt;
    let engine = engine();
    let armed = json!({"tiers": [{"name": "closed", "grade": "declared", "effects": {}}]});
    let seal = testing::arm(&engine, "orders", "orders", Some(armed));
    let (worker, _rx) = testing::connect(&engine, &seal).await;
    let installed = worker
        .fx_scope
        .current
        .load_full()
        .expect("the armed scope");
    let admitted = worker.fx_scope.installed.clone().notified_owned();

    let guest = crate::fx::WorkerFx::parse(&json!({
        "tiers": [{"name": "open", "grade": "self-declared", "effects": {"read": "all"}}]
    }))
    .unwrap();
    let scope = guest.scope(Some("orders"), &worker.id.to_string()).unwrap();
    engine.set_worker_fx(&worker.id, guest, scope);

    assert!(admitted.now_or_never().is_some(), "the socket is admitted");
    let kept = worker.fx_scope.current.load_full().unwrap();
    assert!(Arc::ptr_eq(&installed, &kept), "the armed scope stays");
}

#[tokio::test(start_paused = true)]
async fn the_watcher_keeps_watching_a_suspended_run() {
    let registry = SealRegistry::default();
    let seal_id = SealId::try_from("b".repeat(32)).unwrap();
    let bond = Arc::new(SealBond {
        namespace: "orders".into(),
        worker: "orders".into(),
        seal_id: seal_id.clone(),
        fx: None,
        config_name: None,
        config_references: Default::default(),
        check: false,
        config_override: None,
    });
    let digest = |byte: char| {
        ContentDigest::try_from(format!("sha256:{}", byte.to_string().repeat(64))).unwrap()
    };
    let now = tokio::time::Instant::now();
    let arming = binding::Arming {
        bond: bond.clone(),
        token_hash: iii_sandbox_contract::TokenHash::of("token"),
        generation: digest('3'),
        package: digest('1'),
    };
    registry.arm(arming, None, now).0.unwrap();
    let ready: iii_sandbox_contract::SealReadyRequest = serde_json::from_value(json!({
        "control_token": "5d".repeat(32),
        "namespace": "orders",
        "worker": "orders",
        "package": digest('2'),
        "receipt": {"run": {"vm_id": "vm", "instance": 1, "seal_id": seal_id}, "boundary": "vm"},
    }))
    .unwrap();
    let (outcome, _) = registry.with_binding("orders", "orders", now, |binding| {
        binding.ready(&ready, now)
    });
    assert_eq!(outcome.unwrap().state, SealState::Live);

    tokio::time::advance(Duration::from_millis(10_001)).await;
    let (_, sync, next) = registry.tick(&bond, tokio::time::Instant::now());
    assert!(sync.is_some(), "Live -> Suspended");
    assert!(
        next.is_some(),
        "a suspended run can be live again: the watcher looks again"
    );
}

#[tokio::test(start_paused = true)]
async fn a_control_call_after_the_armed_deadline_closes_the_bound_connections() {
    let engine = engine();
    let seal_id = SealId::try_from("c".repeat(32)).unwrap();
    let bond = Arc::new(SealBond {
        namespace: "orders".into(),
        worker: "orders".into(),
        seal_id: seal_id.clone(),
        fx: None,
        config_name: None,
        config_references: Default::default(),
        check: false,
        config_override: None,
    });
    let digest = |byte: char| {
        ContentDigest::try_from(format!("sha256:{}", byte.to_string().repeat(64))).unwrap()
    };
    // Armed without a watcher: the control call below meets the deadline first.
    let arming = binding::Arming {
        bond: bond.clone(),
        token_hash: iii_sandbox_contract::TokenHash::of("token"),
        generation: digest('3'),
        package: digest('1'),
    };
    let (armed, _) = engine
        .fx_seal
        .arm(arming, None, tokio::time::Instant::now());
    armed.unwrap();
    let (tx, _rx) = mpsc::channel(8);
    let mut worker = crate::worker_connections::WorkerConnection::new(tx);
    assert!(engine.fx_seal_bind(&mut worker, &bond));
    engine.worker_registry.register_worker(worker.clone());

    tokio::time::advance(ARM_DEADLINE + Duration::from_millis(1)).await;
    let error = engine
        .fx_seal_ready(json!({
            "control_token": testing::secret().as_str(),
            "namespace": "orders",
            "worker": "orders",
            "package": digest('2'),
            "receipt": {"run": {"vm_id": "vm", "instance": 1, "seal_id": seal_id}, "boundary": "vm"},
        }))
        .unwrap_err();
    assert_eq!(error.code, FX_SEAL_UNBOUND);
    tokio::time::timeout(Duration::from_secs(1), worker.evict.notified())
        .await
        .expect("the bound connection is closed");
}

#[tokio::test(start_paused = true)]
async fn a_refused_arm_after_the_armed_deadline_closes_the_bound_connections() {
    let engine = engine();
    let seal = testing::arm_unwatched(&engine, "orders", "orders");
    let (worker, _rx) = testing::connect(&engine, &seal).await;

    tokio::time::advance(ARM_DEADLINE + Duration::from_millis(1)).await;
    let error = testing::rearm(&engine, &seal).unwrap_err();
    assert_eq!(error.code, FX_SEAL_INVALID);
    tokio::time::timeout(Duration::from_secs(1), worker.evict.notified())
        .await
        .expect("the bound connection is closed");
}

#[tokio::test]
async fn arm_refuses_a_worker_name_no_guest_can_register() {
    let engine = engine();
    for worker in [" orders", "orders ", "ord\u{1b}ers"] {
        let error = engine
            .fx_seal_arm(json!({
                "control_token": testing::secret().as_str(),
                "namespace": "orders",
                "worker": worker,
                "seal_id": Uuid::new_v4().simple().to_string(),
                "generation": format!("sha256:{}", "3".repeat(64)),
                "package": format!("sha256:{}", "1".repeat(64)),
                "token_hash": TokenHash::of(worker),
            }))
            .unwrap_err();
        assert_eq!(error.code, FX_SEAL_INVALID, "{worker:?}");
    }
    testing::arm(&engine, "orders", "orders", None);
}

/// A sealed guest of `orders` that observes `x::foo`, a plain worker's, with its own
/// `orders::sink`. The observer is `watch`. Keep the sockets alive.
struct SealedObserver {
    host: WorkerConnectionHandle,
    seal: TestSeal,
    guest: WorkerConnectionHandle,
    _sockets: Vec<mpsc::Receiver<crate::engine::Outbound>>,
}

fn observe_request(id: &str, source: &str, target: &str) -> crate::observer::ObserveRequest {
    let mut request = crate::observer::events::test_support::request(id, source, target, None);
    request.source.namespace = Some("orders".into());
    request.target.namespace = Some("orders".into());
    request
}

async fn sealed_observer(engine: &Arc<Engine>) -> SealedObserver {
    use crate::observer::events::test_support;
    let (host, host_rx) = plain(engine, "orders").await;
    register(engine, &host, "x::foo").await;
    let seal = testing::arm(engine, "orders", "orders", None);
    let (guest, guest_rx) = testing::connect(engine, &seal).await;
    let features: Vec<String> = test_support::CAPTURE_ONLY
        .iter()
        .map(|feature| feature.to_string())
        .collect();
    assert!(guest.features.set(&features));
    register(engine, &guest, "orders::sink").await;
    let request = observe_request("watch", "x::foo", "orders::sink");
    test_support::observe_request(engine, &guest, request).await;
    SealedObserver {
        host,
        seal,
        guest,
        _sockets: vec![host_rx, guest_rx],
    }
}

#[tokio::test]
async fn a_sealed_observer_stops_when_its_function_becomes_an_adapter_function() {
    use crate::protocol::ObserverState;
    let engine = Arc::new(engine());
    let observed = sealed_observer(&engine).await;
    register(&engine, &observed.host, "x::adapter::info").await;
    assert!(
        !engine.sealed_allows(
            observed.guest.fx_seal.as_ref().unwrap(),
            Some("orders"),
            "x::foo"
        ),
        "x is an adapter now"
    );
    let state = engine
        .observers
        .get("watch")
        .map(|observer| observer.state());
    assert!(
        state
            .as_ref()
            .is_none_or(|state| *state != ObserverState::Active),
        "{state:?}"
    );
}

/// The features that a worker declares after its functions registered.
fn declare_late(guest: &WorkerConnectionHandle) {
    let features = crate::observer::events::test_support::CURRENT_SDK;
    let features: Vec<String> = features.iter().map(|f| f.to_string()).collect();
    assert!(guest.features.set(&features));
}

/// The SDK runs a function in its process only if the seal opens it.
#[tokio::test]
async fn a_late_announcement_asks_the_seal_for_the_local_dispatch() {
    let engine = Arc::new(engine());
    let (host, _host_rx) = plain(&engine, "orders").await;
    let seal = testing::arm(&engine, "orders", "orders", None);
    let (guest, mut socket) = testing::connect(&engine, &seal).await;
    register(&engine, &guest, "orders::total").await;
    register(&engine, &guest, "x::foo").await;
    register(&engine, &host, "x::adapter::info").await;
    declare_late(&guest);
    let observers = &engine.observers;
    let late = observers.features_declared_late(&engine, &guest, "orders");
    late.await;
    let mut announced = Vec::new();
    while let Ok(message) = socket.try_recv() {
        if let Some(Message::FunctionRegistered {
            id, local_dispatch, ..
        }) = message.into_message()
        {
            announced.push((id, local_dispatch));
        }
    }
    announced.sort();
    let expected = [("orders::total", true), ("x::foo", false)];
    assert_eq!(
        announced,
        expected.map(|(id, local)| (id.to_owned(), local))
    );
}

/// The announcement asks the seal who owns the function, as its connection closes and
/// releases it: neither waits for the other.
#[tokio::test(flavor = "multi_thread")]
async fn a_late_announcement_ends_as_the_connection_releases_the_function() {
    let engine = Arc::new(engine());
    let seal = testing::arm(&engine, "orders", "orders", None);
    let (guest, _socket) = testing::connect(&engine, &seal).await;
    register(&engine, &guest, "orders::total").await;
    declare_late(&guest);
    let key = ("orders".to_owned(), "orders::total".to_owned());
    let (owners, handle) = (engine.function_owners.clone(), Handle::current());
    let (closing, closed, on) = (engine.clone(), guest.clone(), handle.clone());
    let released = key.clone();
    let close = move || {
        std::thread::spawn(move || on.block_on(closing.cleanup_worker(&closed)));
        // It has the owner, and waits for the lock that this thread holds.
        while !owners.try_get(&released).is_locked() {
            std::thread::yield_now();
        }
    };
    let (ended, end) = std::sync::mpsc::channel();
    let announcing = engine.clone();
    std::thread::spawn(move || {
        crate::observer::interleave::once(close);
        let observers = &announcing.observers;
        handle.block_on(observers.features_declared_late(&announcing, &guest, "orders"));
        ended.send(()).unwrap();
    });
    let ended = tokio::task::spawn_blocking(move || end.recv_timeout(Duration::from_secs(10)));
    ended.await.unwrap().expect("both end");
    assert!(engine.functions.get("orders", &key.1).is_none());
}

/// An adapter that registers after the creation checks and before the publish is scanned
/// before the observer can be seen: the check after the publish fails it.
#[tokio::test]
async fn a_sealed_observer_published_after_the_adapter_scan_fails() {
    use crate::observer::events::test_support;
    use crate::protocol::ObserverState;
    let engine = Arc::new(engine());
    let (host, host_rx) = plain(&engine, "orders").await;
    register(&engine, &host, "x::foo").await;
    let seal = testing::arm(&engine, "orders", "orders", None);
    let (guest, guest_rx) = testing::connect(&engine, &seal).await;
    let features: Vec<String> = test_support::CAPTURE_ONLY
        .iter()
        .map(|feature| feature.to_string())
        .collect();
    assert!(guest.features.set(&features));
    register(&engine, &guest, "orders::sink").await;
    let adapter = {
        let (engine, host) = (engine.clone(), host.clone());
        Box::pin(async move { register(&engine, &host, "x::adapter::info").await })
    };
    *engine.observers.before_publish.lock().unwrap() = Some(adapter);

    let request = observe_request("watch", "x::foo", "orders::sink");
    engine.observers.observe(&engine, &guest, request).await;
    assert!(
        engine.observers.before_publish.lock().unwrap().is_none(),
        "the adapter registered in between"
    );
    let state = engine
        .observers
        .get("watch")
        .map(|observer| observer.state());
    assert!(
        matches!(
            state,
            None | Some(ObserverState::Error | ObserverState::Disposed)
        ),
        "{state:?}"
    );
    drop((host_rx, guest_rx));
}

#[tokio::test]
async fn observers_never_move_into_or_out_of_a_sealed_run() {
    use crate::observer::events::test_support;
    let engine = Arc::new(engine());
    let observed = sealed_observer(&engine).await;
    let guest = &observed.guest;
    engine
        .observers
        .connection_closed(guest.id, guest.reattach_token);
    let token = guest.reattach_token.to_string();

    let (plain, _plain_rx) = test_support::worker(&engine);
    assert!(
        !engine
            .observers
            .reattach(&engine, guest.id, Some(&token), &plain)
            .await,
        "out of the run"
    );
    let (again, _again_rx) = testing::connect(&engine, &observed.seal).await;
    assert!(
        engine
            .observers
            .reattach(&engine, guest.id, Some(&token), &again)
            .await,
        "the same run"
    );
    let observer = engine.observers.get("watch").unwrap();
    assert_eq!(observer.observing_connection(), again.id);

    // Into a run: a plain observer of the same functions.
    let (outside, _outside_rx) = test_support::worker(&engine);
    let request = observe_request("plain", "x::foo", "orders::sink");
    test_support::observe_request(&engine, &outside, request).await;
    engine
        .observers
        .connection_closed(outside.id, outside.reattach_token);
    let (inside, _inside_rx) = testing::connect(&engine, &observed.seal).await;
    assert!(
        !engine
            .observers
            .reattach(
                &engine,
                outside.id,
                Some(&outside.reattach_token.to_string()),
                &inside
            )
            .await,
        "into the run"
    );
}

fn configuration_event(id: &str, event_type: &str) -> serde_json::Value {
    json!({
        "type": "configuration",
        "event_type": event_type,
        "id": id,
        "name": id,
        "description": "",
        "schema": {},
    })
}

/// The functions an observer's target got, as their payloads.
async fn delivered_to(
    rx: &mut mpsc::Receiver<crate::engine::Outbound>,
    count: usize,
) -> Vec<(String, String)> {
    let mut delivered = Vec::new();
    while delivered.len() < count {
        let outbound = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("a delivery")
            .expect("open");
        if let Some(Message::InvokeFunction {
            function_id, data, ..
        }) = outbound.into_message()
        {
            delivered.push((function_id, data.to_string()));
        }
    }
    delivered
}

/// Whatever filter a sealed worker gives, its observer of `configuration::on-updated` gets
/// the events of its own entry and never those of another entry: they can name the
/// entries, and so the workers, of other secrets.
#[tokio::test]
async fn a_sealed_observer_gets_the_events_of_its_own_configuration_entry_only() {
    use crate::observer::events::{CONFIGURATION_ON_UPDATED, test_support};
    let engine = Arc::new(engine());
    crate::observer::events::register_configuration_event_source(&engine);
    let seal = testing::arm(&engine, "orders", "orders", None);
    let (guest, mut guest_rx) = testing::connect(&engine, &seal).await;
    let features: Vec<String> = test_support::CAPTURE_ONLY
        .iter()
        .map(|feature| feature.to_string())
        .collect();
    assert!(guest.features.set(&features));

    let updated = json!({"input.event_type": {"$eq": "configuration:updated"}});
    let other = json!({"input.id": {"$eq": "billing-billing"}});
    let either = json!({"$or": [
        {"input.id": {"$eq": "billing-billing"}},
        {"input.id": {"$eq": "orders-orders"}},
    ]});
    // (filters, the events of the own entry it gets)
    let cases = [
        (None, 2),
        (Some(updated), 1),
        (Some(other), 0),
        (Some(either), 2),
    ];
    for (n, (filters, _)) in cases.iter().enumerate() {
        let target = format!("orders::on-config-{n}");
        register(&engine, &guest, &target).await;
        let mut request = test_support::request(
            &format!("config-{n}"),
            CONFIGURATION_ON_UPDATED,
            &target,
            filters.clone(),
        );
        request.target.namespace = Some("orders".into());
        test_support::observe_request(&engine, &guest, request).await;
    }

    let before = engine.observers.evaluated();
    let events = [
        configuration_event("billing-billing", "configuration:registered"),
        configuration_event("orders-orders", "configuration:registered"),
        configuration_event("billing-billing", "configuration:updated"),
        configuration_event("orders-orders", "configuration:updated"),
    ];
    for event in &events {
        let event = event.clone();
        engine.observers.emit(
            crate::protocol::DEFAULT_NAMESPACE,
            CONFIGURATION_ON_UPDATED,
            || Some(event),
        );
    }
    tokio::time::timeout(Duration::from_secs(5), async {
        while engine.observers.evaluated() < before + events.len() as u64 {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .expect("every event evaluated");

    let mut expected = 0;
    for (n, (_, own)) in cases.iter().enumerate() {
        let fires = engine
            .observers
            .get(&format!("config-{n}"))
            .unwrap()
            .fires();
        assert_eq!(fires, *own as u64, "observer {n}");
        expected += own;
    }
    for (function_id, data) in delivered_to(&mut guest_rx, expected).await {
        assert!(data.contains("orders-orders"), "{function_id}: {data}");
        assert!(!data.contains("billing-billing"), "{function_id}: {data}");
    }
}

/// The own-entry opening is `configuration::on-updated` in `default` as the engine hosts it,
/// and only as an observed source: no other engine source, no other namespace, and no
/// worker's function of that name.
#[tokio::test]
async fn a_sealed_worker_observes_no_other_source() {
    use crate::observer::events::{CONFIGURATION_ON_UPDATED, ON_WORKERS_CHANGED, test_support};
    use crate::protocol::ObserverState;
    let engine = Arc::new(engine());
    crate::observer::events::register_engine_event_sources(&engine);
    let seal = testing::arm(&engine, "orders", "orders", None);
    let (guest, guest_rx) = testing::connect(&engine, &seal).await;
    let features: Vec<String> = test_support::CAPTURE_ONLY
        .iter()
        .map(|feature| feature.to_string())
        .collect();
    assert!(guest.features.set(&features));
    register(&engine, &guest, "orders::sink").await;
    let (host, host_rx) = plain(&engine, "default").await;
    register(&engine, &host, CONFIGURATION_ON_UPDATED).await;

    let refused = |id: &str| {
        let state = engine.observers.get(id).map(|observer| observer.state());
        matches!(
            state,
            None | Some(ObserverState::Error | ObserverState::Disposed)
        )
    };
    // A run without an entry of its own observes no configuration events.
    let mut unnamed = testing::new_seal("orders", "unnamed", None);
    unnamed.config_name = None;
    testing::rearm(&engine, &unnamed).expect("arm");
    let (nameless, nameless_rx) = testing::connect(&engine, &unnamed).await;
    assert!(nameless.features.set(&features));
    register(&engine, &nameless, "orders::nameless-sink").await;
    let mut request = test_support::request(
        "nameless",
        CONFIGURATION_ON_UPDATED,
        "orders::nameless-sink",
        None,
    );
    request.target.namespace = Some("orders".into());
    engine.observers.observe(&engine, &nameless, request).await;
    assert!(refused("nameless"));

    for (id, namespace, source) in [
        ("workers", None, ON_WORKERS_CHANGED),
        ("elsewhere", Some("orders"), CONFIGURATION_ON_UPDATED),
        ("hosted", None, CONFIGURATION_ON_UPDATED),
    ] {
        let mut request = test_support::request(id, source, "orders::sink", None);
        request.source.namespace = namespace.map(str::to_owned);
        request.target.namespace = Some("orders".into());
        engine.observers.observe(&engine, &guest, request).await;
        assert!(refused(id), "{id}");
    }
    drop((guest_rx, host_rx, nameless_rx));
}

/// iii fx: two namespaces give one default configuration name (`a-b` + `c`, `a` + `b-c`). A
/// sealed run's write claims its entry, and is refused while the other worker is connected.
/// Once claimed, each call of the entry by the other worker is refused, a raw read too, also
/// after the sealed run ends; other callers keep it, and the operator removes the claim.
#[tokio::test]
async fn a_sealed_run_never_writes_an_entry_that_another_namespace_reads_by_default() {
    use crate::workers::configuration::SEALED_ENTRIES;
    use crate::workers::configuration::structs::{
        ConfigurationEnsureInput, ConfigurationGetInput, ConfigurationMigrateInput,
        ConfigurationSetInput,
    };
    ensure_default_meter();
    let engine = Engine::new();
    testing::enable(&engine);
    let seal = testing::new_seal("a-b", "c", None);
    testing::rearm(&engine, &seal).expect("arm");
    let (guest, _rx) = testing::connect(&engine, &seal).await;
    let (worker, _dir) = configuration_worker(&engine).await;
    worker
        .store
        .register(
            "a-b-c".into(),
            "a-b-c".into(),
            String::new(),
            json!({"type": "object"}),
            Some(json!({"port": 1})),
            None,
        )
        .await
        .expect("register");
    let plain = |namespace: &str, name: &str| {
        let (tx, rx) = tokio::sync::mpsc::channel(8);
        let mut connection = crate::worker_connections::WorkerConnection::new(tx);
        connection.name = Some(name.into());
        connection.namespace = Some(namespace.into());
        engine.worker_registry.register_worker(connection.clone());
        (connection.id, rx)
    };
    let set = |id: &str, value: Value, caller: Option<Uuid>| {
        worker.set_fn(ConfigurationSetInput {
            id: id.into(),
            value,
            flush: true,
            caller_worker_id: caller.map(|id| id.to_string()),
        })
    };
    let get = |caller: Option<Uuid>| {
        worker.get_fn(ConfigurationGetInput {
            id: "a-b-c".into(),
            raw: true,
            caller_worker_id: caller.map(|id| id.to_string()),
        })
    };
    let refusal = |answer: Option<ErrorBody>| answer.expect("a refusal");

    // The other worker is connected: the sealed write is refused, and nothing is claimed.
    let (other, _other_rx) = plain("a", "b-c");
    let FunctionResult::Failure(error) = set("a-b-c", json!({"port": 2}), Some(guest.id)).await
    else {
        panic!("a write of a name that another connected worker has by default");
    };
    assert_eq!(error.code, crate::protocol::FORBIDDEN);
    assert!(error.message.contains("b-c in a has"), "{}", error.message);
    assert!(worker.store.get_active(SEALED_ENTRIES).await.is_none());
    assert!(matches!(get(Some(other)).await, FunctionResult::Success(_)));
    // The operator writes the claims before any claim registered their schema.
    assert!(matches!(
        set(SEALED_ENTRIES, json!({}), None).await,
        FunctionResult::Success(_)
    ));
    engine.worker_registry.unregister_worker(&other);

    // Gone: the sealed write claims the entry, and the claim is stored.
    assert!(matches!(
        set("a-b-c", json!({"port": 2}), Some(guest.id)).await,
        FunctionResult::Success(_)
    ));
    let claims = worker
        .store
        .get_active(SEALED_ENTRIES)
        .await
        .expect("stored");
    assert_eq!(
        claims.value,
        json!({"a-b-c": {"namespace": "a-b", "worker": "c"}})
    );

    // The other worker comes back, after the sealed run too: each of its calls is refused.
    engine.worker_registry.unregister_worker(&guest.id);
    let (other, _other_rx) = plain("a", "b-c");
    let FunctionResult::Failure(error) = get(Some(other)).await else {
        panic!("a raw read of what the guest wrote");
    };
    assert_eq!(error.code, crate::protocol::FORBIDDEN);
    assert!(
        error.message.contains("the sealed run of c in a-b wrote")
            && error
                .message
                .contains("default configuration name of b-c in a"),
        "{}",
        error.message
    );
    assert!(!error.message.contains("port"), "{}", error.message);
    // A worker whose name comes after its first call: the call waits for the name.
    let (tx, _late_rx) = tokio::sync::mpsc::channel(8);
    let mut connection = crate::worker_connections::WorkerConnection::new(tx);
    connection.namespace = Some("a".into());
    let late = connection.id;
    engine.worker_registry.register_worker(connection);
    let naming = {
        let engine = engine.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(200)).await;
            engine.worker_registry.update_worker_metadata(
                &late,
                "node".into(),
                None,
                Some("b-c".into()),
                None,
                None,
                None,
                None,
                None,
                Some("a".into()),
            );
        })
    };
    let FunctionResult::Failure(error) = get(Some(late)).await else {
        panic!("a read before the name came");
    };
    assert!(error.message.contains("b-c in a"), "{}", error.message);
    naming.await.unwrap();
    engine.worker_registry.unregister_worker(&late);
    let caller = Some(other.to_string());
    for (function_id, ids) in [
        ("configuration::set", vec!["a-b-c"]),
        ("configuration::ensure", vec!["a-b-c"]),
        ("configuration::migrate", vec!["legacy", "a-b-c"]),
    ] {
        let error = refusal(
            worker
                .sealed_entry_refusal(caller.as_deref(), function_id, &ids, true)
                .await,
        );
        assert!(error.message.contains(function_id), "{}", error.message);
    }
    let FunctionResult::Failure(_) = worker
        .ensure_fn(ConfigurationEnsureInput {
            id: "a-b-c".into(),
            name: "a-b-c".into(),
            description: String::new(),
            schema: json!({"type": "object"}),
            initial_value: None,
            metadata: None,
            caller_worker_id: caller.clone(),
        })
        .await
    else {
        panic!("an ensure of the claimed entry");
    };
    let FunctionResult::Failure(_) = worker
        .migrate_fn(ConfigurationMigrateInput {
            from_id: "a-b-c".into(),
            to_id: "elsewhere".into(),
            caller_worker_id: caller.clone(),
        })
        .await
    else {
        panic!("a migration of the claimed entry");
    };

    // A claimed entry moves nowhere, whoever migrates it; another entry moves into it.
    for caller in [None, Some(guest.id.to_string())] {
        let error = refusal(
            worker
                .sealed_entry_refusal(
                    caller.as_deref(),
                    "configuration::migrate",
                    &["a-b-c", "default-a-b-c"],
                    true,
                )
                .await,
        );
        assert!(
            error.message.contains("remove the claim"),
            "{}",
            error.message
        );
    }
    assert!(
        worker
            .sealed_entry_refusal(None, "configuration::migrate", &["legacy", "a-b-c"], true)
            .await
            .is_none()
    );
    let error = refusal(
        worker
            .sealed_entry_refusal(None, "configuration::migrate", &[SEALED_ENTRIES, "x"], true)
            .await,
    );
    assert!(error.message.contains("and stays"), "{}", error.message);

    // Callers whose default name is another keep the entry: the operator, the owner unsealed.
    let (operator, _operator_rx) = plain("a", "ops");
    let (owner, _owner_rx) = plain("a-b", "c");
    for caller in [None, Some(operator), Some(owner)] {
        assert!(matches!(get(caller).await, FunctionResult::Success(_)));
    }

    // A sealed run of the other worker with the same name cannot claim it.
    let mut taken = testing::new_seal("a", "b-c", None);
    taken.config_name = Some("a-b-c".into());
    testing::revoke(&engine, &seal, SealRevokeReason::Stop);
    testing::rearm(&engine, &taken).expect("the first run ended");
    let (second, _second_rx) = testing::connect(&engine, &taken).await;
    engine.worker_registry.unregister_worker(&other);
    let FunctionResult::Failure(error) = set("a-b-c", json!({"port": 3}), Some(second.id)).await
    else {
        panic!("a claim of another sealed run");
    };
    assert!(
        error.message.contains("the sealed run of c in a-b did"),
        "{}",
        error.message
    );

    // The operator removes the claim: the other worker reads its entry again.
    assert!(matches!(
        set(SEALED_ENTRIES, json!({}), None).await,
        FunctionResult::Success(_)
    ));
    let (other, _other_rx) = plain("a", "b-c");
    assert!(matches!(get(Some(other)).await, FunctionResult::Success(_)));

    // A write whose caller is gone, of a name that two runs hold, is refused.
    let FunctionResult::Failure(error) = set("a-b-c", json!({"port": 4}), Some(guest.id)).await
    else {
        panic!("a write of a gone caller, two runs with the name");
    };
    assert!(
        error.message.contains("no longer connected"),
        "{}",
        error.message
    );
    // With one run holding it, the write claims the entry for that run.
    testing::revoke(&engine, &taken, SealRevokeReason::Stop);
    let mut renamed = testing::new_seal("a", "b-c", None);
    renamed.config_name = Some("a-renamed".into());
    testing::rearm(&engine, &renamed).expect("a run with another name replaces it");
    engine.worker_registry.unregister_worker(&other);
    engine.worker_registry.unregister_worker(&second.id);
    assert!(matches!(
        set("a-b-c", json!({"port": 4}), Some(guest.id)).await,
        FunctionResult::Success(_)
    ));
    let claims = worker
        .store
        .get_active(SEALED_ENTRIES)
        .await
        .expect("stored");
    assert_eq!(
        claims.value,
        json!({"a-b-c": {"namespace": "a-b", "worker": "c"}})
    );
}

/// A configuration worker on `engine`, on files in a new folder.
async fn configuration_worker(
    engine: &Engine,
) -> (
    crate::workers::configuration::ConfigurationWorker,
    tempfile::TempDir,
) {
    use crate::workers::configuration::adapters::{ConfigurationAdapter, fs::FsAdapter};
    let dir = tempfile::tempdir().expect("tempdir");
    let adapter = Arc::new(
        FsAdapter::new(Some(json!({ "directory": dir.path().to_str().unwrap() })))
            .await
            .expect("fs adapter"),
    ) as Arc<dyn ConfigurationAdapter>;
    let worker = crate::workers::configuration::ConfigurationWorker::for_test(
        Arc::new(engine.clone()),
        adapter,
    );
    (worker, dir)
}

/// `configuration::get` of `id` (not raw) by the connection `caller`, or by the engine.
async fn read(
    worker: &crate::workers::configuration::ConfigurationWorker,
    id: &str,
    caller: Option<Uuid>,
) -> Result<Value, ErrorBody> {
    use crate::workers::configuration::structs::ConfigurationGetInput;
    match worker
        .get_fn(ConfigurationGetInput {
            id: id.into(),
            raw: false,
            caller_worker_id: caller.map(|id| id.to_string()),
        })
        .await
    {
        FunctionResult::Success(read) => Ok(read.value),
        FunctionResult::Failure(error) => Err(error),
        _ => panic!("get answers"),
    }
}

async fn write(
    worker: &crate::workers::configuration::ConfigurationWorker,
    id: &str,
    value: Value,
    flush: bool,
) {
    use crate::workers::configuration::structs::ConfigurationSetInput;
    let written = worker
        .set_fn(ConfigurationSetInput {
            id: id.into(),
            value,
            flush,
            caller_worker_id: None,
        })
        .await;
    if let FunctionResult::Failure(error) = written {
        panic!("set: {error:?}");
    }
}

fn refused_reference(read: Result<Value, ErrorBody>, home: &str, path: &str) {
    let error = read.expect_err("a reference the operator did not write must not expand");
    assert_eq!(error.code, "FORBIDDEN");
    assert!(error.message.contains("fx seal"), "{}", error.message);
    assert!(
        error
            .message
            .contains(&format!("{path} references ${{HOME}}")),
        "{}",
        error.message
    );
    assert!(!error.message.contains(home), "{}", error.message);
}

/// iii fx: a sealed run's read of its entry expands only the references that its operator
/// writes in `config_override`, whatever value is active when it reads: a seed of an earlier
/// unsealed run that surfaces when the start's injection drops, or a write after the start.
/// Any other caller still reads the value expanded.
#[tokio::test]
async fn a_sealed_read_expands_only_the_operators_references() {
    use crate::workers::configuration::{adapters::ExternalChange, structs::ConfigurationEntry};
    ensure_default_meter();
    let home = std::env::var("HOME").expect("HOME is set");
    assert!(home.len() > 1, "a HOME to look for: {home:?}");
    let engine = Engine::new();
    testing::enable(&engine);
    let mut seal = testing::new_seal("shop", "api", None);
    seal.config_references = vec![iii_sandbox_contract::ConfigReference {
        path: vec![iii_sandbox_contract::ConfigPathStep::Key("token".into())],
        value: "Bearer ${HOME}".into(),
    }];
    testing::rearm(&engine, &seal).expect("arm");
    let (guest, _rx) = testing::connect(&engine, &seal).await;
    let (worker, _dir) = configuration_worker(&engine).await;
    let id = "shop-api";

    // An earlier unsealed run seeded the base with a reference; Compose's injection holds
    // only the operator's.
    let seed = ConfigurationEntry {
        id: id.into(),
        name: "api".into(),
        description: String::new(),
        schema: json!({"type": "object"}),
        value: json!({"key": "${HOME}"}),
        metadata: None,
    };
    worker.store.adapter().register(seed.clone()).await.unwrap();
    worker
        .store
        .apply_external(&ExternalChange::Registered(seed))
        .await;
    write(&worker, id, json!({"token": "Bearer ${HOME}"}), false).await;
    assert_eq!(
        read(&worker, id, Some(guest.id)).await.unwrap(),
        json!({"token": format!("Bearer {home}")}),
        "the operator's reference expands"
    );

    // An edit of the stored base drops the injection: the seed surfaces.
    let edited = ConfigurationEntry {
        id: id.into(),
        name: "api".into(),
        description: String::new(),
        schema: json!({"type": "object"}),
        value: json!({"key": "${HOME}", "port": 1}),
        metadata: None,
    };
    worker
        .store
        .adapter()
        .register(edited.clone())
        .await
        .unwrap();
    worker
        .store
        .apply_external(&ExternalChange::Updated { entry: edited })
        .await;
    refused_reference(read(&worker, id, Some(guest.id)).await, &home, "key");
    // No sealed caller: unchanged.
    assert_eq!(
        read(&worker, id, None).await.unwrap(),
        json!({"key": home, "port": 1})
    );

    // A write after the start: a saved value, and another container's injection under the
    // same name.
    write(
        &worker,
        id,
        json!({"token": "Bearer ${HOME}", "extra": "${HOME}"}),
        true,
    )
    .await;
    refused_reference(read(&worker, id, Some(guest.id)).await, &home, "extra");
    write(&worker, id, json!({"token": "${HOME}"}), false).await;
    refused_reference(read(&worker, id, Some(guest.id)).await, &home, "token");
    write(
        &worker,
        id,
        json!({"token": "Bearer ${HOME}", "port": 2}),
        false,
    )
    .await;
    assert_eq!(
        read(&worker, id, Some(guest.id)).await.unwrap(),
        json!({"token": format!("Bearer {home}"), "port": 2})
    );
}

/// iii fx: a run armed with no `config_references` expands no reference in a read.
#[tokio::test]
async fn a_sealed_run_with_no_listed_references_expands_none() {
    ensure_default_meter();
    let home = std::env::var("HOME").expect("HOME is set");
    let engine = Engine::new();
    testing::enable(&engine);
    let seal = testing::arm(&engine, "shop", "api", None);
    let (guest, _rx) = testing::connect(&engine, &seal).await;
    let (worker, _dir) = configuration_worker(&engine).await;
    write(
        &worker,
        "shop-api",
        json!({"servers": [{"url": "x"}, {"url": "a ${HOME}"}]}),
        false,
    )
    .await;
    refused_reference(
        read(&worker, "shop-api", Some(guest.id)).await,
        &home,
        "servers[1].url",
    );
    write(
        &worker,
        "shop-api",
        json!({"port": 1, "name": "$HOME"}),
        false,
    )
    .await;
    assert_eq!(
        read(&worker, "shop-api", Some(guest.id)).await.unwrap(),
        json!({"port": 1, "name": "$HOME"}),
        "no reference, nothing refused"
    );
}

/// iii fx: a read whose stamped caller is no longer connected expands nothing: that caller
/// may have been sealed, and the answer reaches no one.
#[tokio::test]
async fn a_read_by_a_gone_connection_expands_nothing() {
    ensure_default_meter();
    let engine = Engine::new();
    let (worker, _dir) = configuration_worker(&engine).await;
    write(&worker, "shop-api", json!({"port": 1}), false).await;
    let gone = read(&worker, "shop-api", Some(Uuid::new_v4()))
        .await
        .expect_err("a gone caller");
    assert_eq!(gone.code, "FORBIDDEN");
    assert_eq!(
        read(&worker, "shop-api", None).await.unwrap(),
        json!({"port": 1})
    );
}

/// iii fx: the arm of a run takes a bounded list of references.
#[test]
fn an_arm_with_too_many_references_is_refused() {
    ensure_default_meter();
    let engine = Engine::new();
    testing::enable(&engine);
    let reference = iii_sandbox_contract::ConfigReference {
        path: vec![iii_sandbox_contract::ConfigPathStep::Key("k".into())],
        value: "${X}".into(),
    };
    let mut seal = testing::new_seal("shop", "api", None);
    seal.config_references =
        vec![reference.clone(); iii_sandbox_contract::MAX_CONFIG_REFERENCES + 1];
    let refused = testing::rearm(&engine, &seal).expect_err("too many");
    assert_eq!(refused.code, FX_SEAL_INVALID);
    let mut deep = reference;
    deep.path = vec![
        iii_sandbox_contract::ConfigPathStep::Index(0);
        iii_sandbox_contract::MAX_CONFIG_PATH + 1
    ];
    seal.config_references = vec![deep];
    assert_eq!(
        testing::rearm(&engine, &seal).expect_err("too deep").code,
        FX_SEAL_INVALID
    );
}

/// iii fx: the event of `configuration::on-updated` that a sealed observer of its own entry
/// gets never holds the value, so no reference in it is filled for the observer.
#[tokio::test]
async fn a_sealed_observer_gets_no_configuration_value() {
    use crate::observer::events::{CONFIGURATION_ON_UPDATED, test_support};
    let home = std::env::var("HOME").expect("HOME is set");
    assert!(home.len() > 1, "a HOME to look for: {home:?}");
    let engine = Arc::new(engine());
    crate::observer::events::register_configuration_event_source(&engine);
    let seal = testing::arm(&engine, "shop", "api", None);
    let (guest, mut guest_rx) = testing::connect(&engine, &seal).await;
    let features: Vec<String> = test_support::CAPTURE_ONLY
        .iter()
        .map(|feature| feature.to_string())
        .collect();
    assert!(guest.features.set(&features));
    register(&engine, &guest, "shop::on-config").await;
    let mut request =
        test_support::request("config", CONFIGURATION_ON_UPDATED, "shop::on-config", None);
    request.target.namespace = Some("shop".into());
    test_support::observe_request(&engine, &guest, request).await;

    let (worker, _dir) = configuration_worker(&engine).await;
    write(
        &worker,
        "shop-api",
        json!({"token": "${HOME}", "plain": "kept"}),
        false,
    )
    .await;
    let delivered = delivered_to(&mut guest_rx, 1).await;
    let (_, data) = &delivered[0];
    assert!(data.contains("shop-api"), "{data}");
    for absent in [home.as_str(), "${HOME}", "kept", "\"value\""] {
        assert!(!data.contains(absent), "{absent} in {data}");
    }
}

const LIST_OBSERVERS: &str = "engine::observers::list";

/// An engine that hosts its own functions (`engine::observers::*` among them).
fn hosting(engine: Engine) -> Arc<Engine> {
    use crate::workers::traits::Worker;
    let engine = Arc::new(engine);
    crate::workers::engine_fn::EngineFunctionsWorker::new(engine.clone())
        .register_functions(engine.clone());
    engine
}

/// Sends an `InvokeFunction` of `engine::observers::list` with `data`, and `more` on the frame.
fn list_message(invocation_id: Uuid, data: Value, more: Value) -> Message {
    let mut message = json!({
        "type": "invokefunction",
        "invocation_id": invocation_id,
        "function_id": LIST_OBSERVERS,
        "data": data,
    });
    for (key, value) in more.as_object().expect("an object") {
        message[key] = value.clone();
    }
    serde_json::from_value(message).unwrap()
}

/// The ids of the rows that `invocation_id` answers, or its refusal.
async fn listed(
    rx: &mut mpsc::Receiver<crate::engine::Outbound>,
    invocation_id: Uuid,
) -> Result<Vec<String>, ErrorBody> {
    loop {
        let outbound = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("an answer")
            .expect("open");
        if let crate::engine::Outbound::Protocol(Message::InvocationResult {
            invocation_id: id,
            result,
            error,
            ..
        }) = outbound
            && id == invocation_id
        {
            if let Some(error) = error {
                assert_eq!(result, None, "a refusal has no rows");
                return Err(error);
            }
            let rows = result.expect("a result")["observers"].clone();
            return Ok(rows
                .as_array()
                .expect("rows")
                .iter()
                .map(|row| row["id"].as_str().expect("an id").to_owned())
                .collect());
        }
    }
}

async fn list_observers(
    engine: &Engine,
    worker: &WorkerConnectionHandle,
    rx: &mut mpsc::Receiver<crate::engine::Outbound>,
    data: Value,
    more: Value,
) -> Result<Vec<String>, ErrorBody> {
    let id = Uuid::new_v4();
    let message = list_message(id, data, more);
    engine.router_msg(worker, &message).await.unwrap();
    listed(rx, id).await
}

/// The refusal that every function closed by the seal gets.
fn assert_closed(answer: Result<Vec<String>, ErrorBody>, case: &str) {
    let refusal = answer.expect_err(case);
    assert_eq!(refusal.code, crate::protocol::FORBIDDEN, "{case}");
    assert_eq!(
        refusal.message,
        "function 'engine::observers::list' not allowed (the fx seal of this sealed run does \
         not open it)",
        "{case}"
    );
}

/// A sealed `cron` in `shop` that hosts the private `cron::on-tick`, and observers that a worker
/// of `watch` made:
///
/// ```text
/// mine       cron::on-tick   @shop   the sealed run's
/// elsewhere  cron::on-tick   @other  a worker of the same id in another namespace
/// neighbour  billing::event  @shop   another worker of the namespace
/// ```
struct Observed {
    engine: Arc<Engine>,
    seal: TestSeal,
    cron: WorkerConnectionHandle,
    cron_rx: mpsc::Receiver<crate::engine::Outbound>,
    host: WorkerConnectionHandle,
    _sockets: Vec<mpsc::Receiver<crate::engine::Outbound>>,
}

/// An observer `id` of `source` in `namespace`, made by `observing`, whose filters quote a
/// private value.
async fn observed_by(
    engine: &Arc<Engine>,
    observing: &WorkerConnectionHandle,
    id: &str,
    source: &str,
    namespace: &str,
) {
    use crate::observer::events::test_support;
    let filters = json!({"input.token": {"$eq": "private"}});
    let mut request = test_support::request(id, source, "watch::sink", Some(filters));
    request.source.namespace = Some(namespace.into());
    request.target.namespace = Some("watch".into());
    test_support::observe_request(engine, observing, request).await;
}

async fn observed(engine: Engine) -> Observed {
    use crate::observer::events::test_support;
    let engine = hosting(engine);
    let (host, host_rx) = plain(&engine, "shop").await;
    register(&engine, &host, "billing::event").await;
    let (elsewhere, elsewhere_rx) = plain(&engine, "other").await;
    register(&engine, &elsewhere, "cron::on-tick").await;
    let seal = testing::arm(&engine, "shop", "cron", None);
    let (cron, cron_rx) = testing::connect(&engine, &seal).await;
    // As `cron` registers its event: only its host calls it, anyone observes it.
    let on_tick: Message = serde_json::from_value(
        json!({"type": "registerfunction", "id": "cron::on-tick", "private": true}),
    )
    .unwrap();
    engine.router_msg(&cron, &on_tick).await.unwrap();

    let (watch, watch_rx) = plain(&engine, "watch").await;
    let features: Vec<String> = test_support::CAPTURE_ONLY
        .iter()
        .map(|feature| feature.to_string())
        .collect();
    assert!(watch.features.set(&features));
    register(&engine, &watch, "watch::sink").await;
    for (id, source, namespace) in [
        ("mine", "cron::on-tick", "shop"),
        ("elsewhere", "cron::on-tick", "other"),
        ("neighbour", "billing::event", "shop"),
    ] {
        observed_by(&engine, &watch, id, source, namespace).await;
    }
    Observed {
        engine,
        seal,
        cron,
        cron_rx,
        host,
        _sockets: vec![host_rx, elsewhere_rx, watch_rx],
    }
}

/// iii fx: a sealed worker lists the observers of a function that its run registered, and of
/// no other one: neither the same id in another namespace, nor another worker's function in
/// its own.
#[tokio::test]
async fn a_sealed_call_lists_the_observers_of_its_own_function_only() {
    let mut on = observed(engine()).await;
    let own = "cron::on-tick";
    for (data, more) in [
        // As `cron` asks: no namespace.
        (json!({"function_id": own}), json!({})),
        // As `state` asks: the namespace of its SDK.
        (
            json!({"function_id": own, "namespace": "shop"}),
            json!({"namespace": "default"}),
        ),
        (
            json!({"function_id": own, "namespace": null, "worker": null}),
            json!({"namespace": null}),
        ),
        // The engine knows no such key: it widens nothing.
        (
            json!({"function_id": own, "functions": ["billing::event"], "all": true}),
            json!({}),
        ),
    ] {
        let rows = list_observers(&on.engine, &on.cron, &mut on.cron_rx, data.clone(), more).await;
        assert_eq!(rows.expect("open"), ["mine"], "{data}");
    }
    // The `worker` filter only narrows.
    let none = json!({"function_id": own, "worker": "nobody"});
    let rows = list_observers(&on.engine, &on.cron, &mut on.cron_rx, none, json!({})).await;
    assert_eq!(rows.expect("open"), Vec::<String>::new());

    for data in [
        json!({}),
        json!(null),
        json!("cron::on-tick"),
        // serde reads a struct from a list too.
        json!([own]),
        json!({"namespace": "shop"}),
        json!({"worker": "cron"}),
        json!({"function_id": null}),
        json!({"function_id": null, "namespace": "shop"}),
        json!({"function_id": 1}),
        json!({"function_id": [own]}),
        json!({"function_id": {"$eq": own}}),
        json!({"function_id": ""}),
        json!({"function_id": "*"}),
        json!({"function_id": "cron::*"}),
        json!({"function_id": " cron::on-tick"}),
        json!({"functionId": own}),
        // Another worker's, nobody's, and one of the engine.
        json!({"function_id": "billing::event"}),
        json!({"function_id": "billing::event", "namespace": "shop"}),
        json!({"function_id": "cron::missing"}),
        json!({"function_id": "engine::log::info"}),
        // Another namespace, or none that a filter can name.
        json!({"function_id": own, "namespace": "other"}),
        json!({"function_id": own, "namespace": "default"}),
        json!({"function_id": own, "namespace": ""}),
        json!({"function_id": own, "namespace": "*"}),
        json!({"function_id": own, "namespace": 1}),
        json!({"function_id": own, "namespace": ["shop"]}),
    ] {
        let answer = list_observers(
            &on.engine,
            &on.cron,
            &mut on.cron_rx,
            data.clone(),
            json!({}),
        )
        .await;
        assert_closed(answer, &data.to_string());
    }
    // The engine hosts it in `default` only.
    for namespace in ["shop", "other"] {
        let answer = list_observers(
            &on.engine,
            &on.cron,
            &mut on.cron_rx,
            json!({"function_id": own}),
            json!({"namespace": namespace}),
        )
        .await;
        assert_closed(answer, namespace);
    }
}

/// `state::watchers` asks once for `state::on-changed` and once for each function that
/// writes, each with the namespace of its SDK: `default` for a worker that named none.
#[tokio::test]
async fn a_sealed_state_lists_the_observers_of_its_five_functions() {
    let functions = [
        "state::on-changed",
        "state::set",
        "state::update",
        "state::delete",
        "state::compare-and-set",
    ];
    for namespace in ["default", "shop"] {
        let engine = hosting(engine());
        let seal = testing::arm(&engine, namespace, "state", None);
        let (state, mut state_rx) = testing::connect(&engine, &seal).await;
        let (watch, _watch_rx) = plain(&engine, "watch").await;
        assert!(watch.features.set(&["observe.capture".to_owned()]));
        register(&engine, &watch, "watch::sink").await;
        for function in functions {
            register(&engine, &state, function).await;
            observed_by(&engine, &watch, function, function, namespace).await;
        }
        for function in functions {
            let asked = json!({"function_id": function, "namespace": namespace});
            let rows = list_observers(&engine, &state, &mut state_rx, asked, json!({})).await;
            assert_eq!(rows.expect("open"), [function], "{namespace}");
        }
    }
}

/// One live worker of a namespace owns an id: the one whose registration was refused does not
/// list its observers. Every connection of one run is that run, and another sealed run of the
/// namespace is not.
#[tokio::test]
async fn the_owner_of_a_function_id_lists_its_observers_and_no_other_run_does() {
    let mut on = observed(engine()).await;
    let own = json!({"function_id": "cron::on-tick"});
    let taken = json!({"function_id": "billing::event"});
    register(&on.engine, &on.cron, "billing::event").await;
    let answer = list_observers(&on.engine, &on.cron, &mut on.cron_rx, taken, json!({})).await;
    assert_closed(answer, "the id is another live worker's");

    register(&on.engine, &on.host, "cron::on-tick").await;
    let answer = list_observers(
        &on.engine,
        &on.cron,
        &mut on.cron_rx,
        own.clone(),
        json!({}),
    )
    .await;
    assert_eq!(answer.expect("still the run's"), ["mine"]);

    let (again, mut again_rx) = testing::connect(&on.engine, &on.seal).await;
    let answer = list_observers(&on.engine, &again, &mut again_rx, own.clone(), json!({})).await;
    assert_eq!(answer.expect("the same run"), ["mine"]);

    let other = testing::arm(&on.engine, "shop", "other", None);
    let (other, mut other_rx) = testing::connect(&on.engine, &other).await;
    let answer = list_observers(&on.engine, &other, &mut other_rx, own, json!({})).await;
    assert_closed(answer, "another sealed run");
}

/// The rows are chosen when the engine answers, not when it lets the call in: a function that
/// leaves the run in between, and that another worker then registers, shows no row.
#[tokio::test]
async fn a_function_that_leaves_the_run_after_the_check_shows_no_row() {
    let pause = Arc::new(crate::engine::AdmittedCallPause {
        function_id: LIST_OBSERVERS.to_owned(),
        used: false.into(),
        admitted: tokio::sync::Notify::new(),
        release: tokio::sync::Notify::new(),
    });
    let mut paused = engine();
    paused.pause_admitted_call = Some(pause.clone());
    let mut on = observed(paused).await;
    let id = Uuid::new_v4();
    let call = {
        let (engine, cron) = (on.engine.clone(), on.cron.clone());
        let message = list_message(id, json!({"function_id": "cron::on-tick"}), json!({}));
        tokio::spawn(async move { engine.router_msg(&cron, &message).await.unwrap() })
    };
    tokio::time::timeout(Duration::from_secs(5), pause.admitted.notified())
        .await
        .expect("the check let the call in");
    let gone: Message =
        serde_json::from_value(json!({"type": "unregisterfunction", "id": "cron::on-tick"}))
            .unwrap();
    on.engine.router_msg(&on.cron, &gone).await.unwrap();
    register(&on.engine, &on.host, "cron::on-tick").await;
    assert_eq!(
        on.engine.function_owner("shop", "cron::on-tick"),
        Some(on.host.id)
    );
    pause.release.notify_one();
    call.await.unwrap();
    let rows = listed(&mut on.cron_rx, id).await;
    assert_eq!(rows.expect("let in"), Vec::<String>::new());

    let own = json!({"function_id": "cron::on-tick"});
    let answer = list_observers(&on.engine, &on.cron, &mut on.cron_rx, own, json!({})).await;
    assert_closed(answer, "no longer the run's");
}

/// The rows of a sealed session, whatever the call check let in, and the other readers of
/// one observer.
#[tokio::test]
async fn a_sealed_session_never_reads_a_row_of_another_worker() {
    let on = observed(engine()).await;
    let session = on.cron.session.clone().expect("a sealed session");
    let input = Default::default();
    let rows = on
        .engine
        .observers
        .list_infos(&on.engine, Some(&session), &input);
    let ids: Vec<&str> = rows.observers.iter().map(|row| row.id.as_str()).collect();
    assert_eq!(ids, ["mine"], "no filter");
    for id in ["elsewhere", "neighbour"] {
        assert!(
            on.engine
                .observers
                .get_info(&on.engine, Some(&session), id)
                .is_err(),
            "{id}"
        );
    }
    // A caller with no seal sees what it saw.
    let all = on.engine.observers.list_infos(&on.engine, None, &input);
    assert_eq!(all.observers.len(), 3);
}

/// The other ways to the same rows stay closed: by id, a dispose, through a queue (its
/// consumer runs the call later, with no sealed session), and as the target of an observer.
#[tokio::test]
async fn a_sealed_worker_reaches_the_observers_by_no_other_way() {
    use crate::observer::events::test_support;
    use crate::protocol::ObserverState;
    let mut on = observed(engine()).await;
    for function in ["engine::observers::get", "engine::observers::dispose"] {
        for id in ["mine", "neighbour"] {
            let data = json!({"id": id, "function_id": "cron::on-tick"});
            let refused = call_error(&on.engine, &on.cron, &mut on.cron_rx, function, data).await;
            assert_eq!(
                refused,
                Some(crate::protocol::FORBIDDEN.to_owned()),
                "{function} {id}"
            );
            assert!(on.engine.observers.get(id).is_some(), "{function} {id}");
        }
    }
    let answer = list_observers(
        &on.engine,
        &on.cron,
        &mut on.cron_rx,
        json!({"function_id": "cron::on-tick"}),
        json!({"action": {"type": "enqueue", "queue": "default"}}),
    )
    .await;
    assert_closed(answer, "through a queue");

    assert!(on.cron.features.set(&["observe.capture".to_owned()]));
    let mut request = test_support::request("to-list", "cron::on-tick", LIST_OBSERVERS, None);
    request.source.namespace = Some("shop".into());
    on.engine
        .observers
        .observe(&on.engine, &on.cron, request)
        .await;
    let state = on
        .engine
        .observers
        .get("to-list")
        .map(|observer| observer.state());
    assert!(
        matches!(
            state,
            None | Some(ObserverState::Error | ObserverState::Disposed)
        ),
        "{state:?}"
    );
}

/// A `void` call gets no rows and no answer: it follows the same check.
#[tokio::test(flavor = "current_thread")]
async fn a_void_listing_follows_the_same_check_and_answers_nothing() {
    let _other_dispatch = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::new());
    let (_guard, logs) = crate::deprecation::test_support::capture();
    let mut on = observed(engine()).await;
    for (function, refused) in [("cron::on-tick", 0), ("billing::event", 1)] {
        let message: Message = serde_json::from_value(json!({
            "type": "invokefunction",
            "function_id": LIST_OBSERVERS,
            "data": {"function_id": function},
            "action": {"type": "void"},
        }))
        .unwrap();
        on.engine.router_msg(&on.cron, &message).await.unwrap();
        assert_eq!(refusals(&logs).len(), refused, "{function}");
    }
    while let Ok(outbound) = on.cron_rx.try_recv() {
        if let crate::engine::Outbound::Protocol(Message::InvocationResult { result, .. }) =
            outbound
        {
            assert_eq!(result, None, "no rows");
        }
    }
}

/// Only the function that the engine hosts: a worker's function of that name in `default`
/// would get the call instead.
#[tokio::test]
async fn a_sealed_listing_never_reaches_a_worker_function() {
    let engine = engine();
    let (host, _host_rx) = plain(&engine, "default").await;
    register(&engine, &host, LIST_OBSERVERS).await;
    let seal = testing::arm(&engine, "shop", "cron", None);
    let (cron, mut cron_rx) = testing::connect(&engine, &seal).await;
    register(&engine, &cron, "cron::on-tick").await;
    let own = json!({"function_id": "cron::on-tick"});
    let answer = list_observers(&engine, &cron, &mut cron_rx, own, json!({})).await;
    assert_closed(answer, "a worker's function");
}

const PROVIDER: &str = crate::engine::ENQUEUE_PROVIDER_FUNCTION_ID;

/// A sealed guest of `orders`. In `orders` a plain worker has the queue provider and `x::foo`, and
/// in `default` one has `billing::pay`.
struct Queued {
    engine: Arc<Engine>,
    guest: WorkerConnectionHandle,
    answers: mpsc::Receiver<crate::engine::Outbound>,
    jobs: mpsc::Receiver<crate::engine::Outbound>,
    host: WorkerConnectionHandle,
    _others: mpsc::Receiver<crate::engine::Outbound>,
}

async fn queued() -> Queued {
    let engine = Arc::new(engine());
    let (host, jobs) = plain(&engine, "orders").await;
    for id in [PROVIDER, "x::foo", "x::source"] {
        register(&engine, &host, id).await;
    }
    let (other, _others) = plain(&engine, "default").await;
    register(&engine, &other, "billing::pay").await;
    let seal = testing::arm(&engine, "orders", "orders", None);
    let (guest, answers) = testing::connect(&engine, &seal).await;
    Queued {
        engine,
        guest,
        answers,
        jobs,
        host,
        _others,
    }
}

/// The function of the next job that arrives at the provider, if one does.
async fn job_of(jobs: &mut mpsc::Receiver<crate::engine::Outbound>) -> Option<Value> {
    loop {
        let outbound = tokio::time::timeout(Duration::from_millis(100), jobs.recv());
        let message = outbound.await.ok()??.into_message();
        if let Some(Message::InvokeFunction { data, .. }) = message {
            return Some(data["function_id"].clone());
        }
    }
}

fn job(namespace: Value, function_id: &str, data: Value) -> Value {
    json!({"queue": "default", "function_id": function_id, "namespace": namespace, "data": data,
        "messageReceiptId": "r-1"})
}

/// The jobs that a sealed worker cannot queue, and the ones that it can.
fn jobs_of_a_seal() -> ([(Value, &'static str); 7], [Value; 3]) {
    let own = json!({"id": "orders-orders", "value": {"port": 2}});
    let refused = [
        (job(json!(null), "billing::pay", json!({})), "billing::pay"),
        (
            job(json!("default"), "configuration::set", own),
            "configuration::set",
        ),
        (
            job(
                json!("default"),
                "configuration::get",
                json!({"id": "billing-billing"}),
            ),
            "configuration::get",
        ),
        (
            job(
                json!("orders"),
                PROVIDER,
                job(json!(null), "billing::pay", json!({})),
            ),
            "billing::pay",
        ),
        (json!({"queue": "default"}), PROVIDER),
        // They act on the connection that calls them: the one of the queue worker.
        (
            job(
                json!(null),
                "engine::workers::register",
                json!({"name": "q"}),
            ),
            "engine::workers::register",
        ),
        (
            job(json!("default"), "engine::channels::create", json!({})),
            "engine::channels::create",
        ),
    ];
    let open = [
        job(json!("orders"), "x::foo", json!({})),
        job(json!(null), "engine::workers::list", json!({})),
        job(
            json!("orders"),
            PROVIDER,
            job(json!("orders"), "x::foo", json!({})),
        ),
    ];
    (refused, open)
}

/// The queue calls the function of a job from its own connection, which has no seal.
#[tokio::test]
async fn a_sealed_worker_queues_only_what_its_seal_opens() {
    let mut on = queued().await;
    let (refused, open) = jobs_of_a_seal();
    let send = async |on: &mut Queued, function_id: &str, namespace: Value, data: Value, more| {
        let invocation_id = Uuid::new_v4();
        let mut message = json!({"type": "invokefunction", "invocation_id": invocation_id,
            "function_id": function_id, "namespace": namespace, "data": data});
        if let Value::Object(more) = more {
            message.as_object_mut().unwrap().extend(more);
        }
        let message: Message = serde_json::from_value(message).unwrap();
        on.engine.router_msg(&on.guest, &message).await.unwrap();
    };
    let answer = async |on: &mut Queued| loop {
        let outbound = tokio::time::timeout(Duration::from_secs(1), on.answers.recv());
        let message = outbound
            .await
            .expect("an answer")
            .expect("open")
            .into_message();
        if let Some(Message::InvocationResult { error, .. }) = message {
            break error;
        }
    };
    let session = on.guest.session.clone().expect("a sealed session");
    let preview = |on: &Queued, input: &Value| {
        let guest = on.guest.id;
        on.engine
            .preview_fx_route(
                Some((guest, &session)),
                Some(guest),
                Some("orders"),
                PROVIDER,
                None,
                input.clone(),
            )
            .map_err(|error| error.message)
    };
    for (input, named) in refused {
        send(
            &mut on,
            PROVIDER,
            json!("orders"),
            input.clone(),
            json!(null),
        )
        .await;
        assert_eq!(job_of(&mut on.jobs).await, None, "{input}");
        let error = answer(&mut on).await.expect("refused");
        assert_eq!(error.code, crate::protocol::FORBIDDEN, "{input}");
        assert!(error.message.contains(named), "{}", error.message);
        assert_eq!(preview(&on, &input), Err(error.message.clone()));
        // Only the worker of `billing::pay` can run in the namespace of the seal.
        let hint = "run the worker of that function in namespace 'orders', and name that \
                    namespace in the call";
        assert_eq!(error.message.contains(hint), named == "billing::pay");
        if input["function_id"].is_null() || input["function_id"] == PROVIDER {
            continue;
        }
        // The action gets the same error.
        let (id, namespace) = (
            input["function_id"].as_str().unwrap(),
            input["namespace"].clone(),
        );
        let action = json!({"action": {"type": "enqueue", "queue": "default"}});
        send(&mut on, id, namespace, input["data"].clone(), action).await;
        let queued = answer(&mut on).await.expect("refused");
        assert_eq!(queued.message, error.message);
    }
    for input in open {
        let named = input["function_id"].clone();
        send(
            &mut on,
            PROVIDER,
            json!("orders"),
            input.clone(),
            json!(null),
        )
        .await;
        assert_eq!(job_of(&mut on.jobs).await, Some(named), "{input}");
    }
}

/// A worker calls its own private functions: the queue worker would do so for a job.
#[tokio::test]
async fn a_sealed_worker_queues_no_private_function() {
    let mut on = queued().await;
    let private = json!({"type": "registerfunction", "id": "x::on-message", "private": true});
    let private: Message = serde_json::from_value(private).unwrap();
    on.engine.router_msg(&on.host, &private).await.unwrap();
    let enqueue = json!({"type": "enqueue", "queue": "default"});
    for (function_id, data, action) in [
        (
            PROVIDER,
            job(json!("orders"), "x::on-message", json!({})),
            json!(null),
        ),
        ("x::on-message", json!({}), enqueue),
    ] {
        let call = json!({"type": "invokefunction", "invocation_id": Uuid::new_v4(),
            "function_id": function_id, "namespace": "orders", "data": data, "action": action});
        let call: Message = serde_json::from_value(call).unwrap();
        on.engine.router_msg(&on.guest, &call).await.unwrap();
        assert_eq!(job_of(&mut on.jobs).await, None, "{function_id}");
    }
}

/// An observer of a sealed worker calls the provider with the input of its source.
#[tokio::test]
async fn an_observer_of_a_sealed_worker_queues_only_what_its_seal_opens() {
    use crate::observer::events::test_support;
    let mut on = queued().await;
    let features = test_support::CAPTURE_ONLY.iter().map(|f| f.to_string());
    assert!(on.guest.features.set(&features.collect::<Vec<_>>()));
    let mut request = observe_request("watch", "x::source", PROVIDER);
    request.source.raw_input = true;
    // Only an open job takes a fire: three events, and three calls of the host.
    request.max_fires = Some(6);
    test_support::observe_request(&on.engine, &on.guest, request).await;
    let (refused, open) = jobs_of_a_seal();
    let refused = refused.map(|(input, _)| (input, false));
    let open = open.map(|input| (input, true));
    for (input, opened) in refused.into_iter().chain(open) {
        let report = json!({"type": "invocationsobserved", "items": [{
            "function_id": "x::source", "invocation_id": Uuid::new_v4(), "matched": ["watch"],
            "status": "success", "started_at_ms": 1, "duration_ms": 0, "input": input
        }]});
        let report = Message::from_frame(&report.to_string()).unwrap();
        on.engine.router_msg(&on.host, &report).await.unwrap();
        let named = opened.then(|| input["function_id"].clone());
        assert_eq!(job_of(&mut on.jobs).await, named, "{input}");

        let call: Message = serde_json::from_value(json!({
            "type": "invokefunction", "function_id": PROVIDER, "data": input,
            "activation": {"observer_id": "watch"}
        }))
        .unwrap();
        on.engine.router_msg(&on.host, &call).await.unwrap();
        assert_eq!(job_of(&mut on.jobs).await, named, "{input}");
    }
}

/// The seal opens no function of an adapter, in no namespace.
#[tokio::test]
async fn a_refusal_gives_no_hint_for_a_function_of_an_adapter() {
    let engine = Arc::new(engine());
    let observed = sealed_observer(&engine).await;
    let bond = observed.guest.fx_seal.as_ref().unwrap();
    let hint = || engine.sealed_refusal_hint(bond, None, "x::other");
    assert!(hint().contains("in namespace 'orders'"));
    register(&engine, &observed.host, "x::adapter::info").await;
    assert_eq!(hint(), "");
}

/// Put a new function here only when it uses nothing of the connection that calls it.
#[test]
fn a_job_has_only_the_open_engine_functions_that_use_no_connection() {
    let open = SEALED_ENGINE_FUNCTIONS.iter().copied();
    let jobs: Vec<_> = open.filter(|id| !queues_own_connection(id, true)).collect();
    assert_eq!(
        jobs,
        [
            "engine::workers::list",
            "engine::functions::list",
            "engine::functions::info",
            "engine::fx::check",
            "engine::log::info",
            "engine::log::warn",
            "engine::log::error",
            "engine::log::debug",
            "engine::log::trace",
            "engine::baggage::get",
            "engine::baggage::set",
            "engine::baggage::get_all",
        ]
    );
}

/// The host of a source calls the functions that the args of an observer give, from a connection
/// with no seal.
#[tokio::test]
async fn an_observer_of_a_sealed_worker_gives_only_functions_that_its_seal_opens() {
    use crate::observer::events::test_support;
    let mut on = queued().await;
    let features = test_support::CAPTURE_ONLY.iter().map(|f| f.to_string());
    assert!(on.guest.features.set(&features.collect::<Vec<_>>()));
    let source = json!({"type": "registerfunction", "id": "x::source", "args_format": {
        "type": "object", "properties": {"before": {"type": "array", "items": {
            "type": "string", "x-iii-function-ref": true
        }}}
    }});
    let source = serde_json::from_value(source).unwrap();
    on.engine.router_msg(&on.host, &source).await.unwrap();
    register(&on.engine, &on.host, "y::foo").await;
    for (id, open) in [
        ("x::foo", true),
        ("y::foo", true),
        ("engine::workers::list", true),
        ("billing::pay", false),
        ("engine::fx::seal::arm", false),
        ("configuration::set", false),
        // The host makes the call: these two would act on its connection.
        ("engine::workers::register", false),
        ("engine::channels::create", false),
    ] {
        let mut request = observe_request(id, "x::source", "x::foo");
        request.source.args = Some(json!({"before": [id]}));
        on.engine
            .observers
            .observe(&on.engine, &on.guest, request)
            .await;
        let error = loop {
            let answer = tokio::time::timeout(Duration::from_secs(1), on.answers.recv());
            let message = answer.await.expect("an answer").expect("open");
            if let Some(Message::ObserveResult { error, .. }) = message.into_message() {
                break error;
            }
        };
        assert_eq!(error.is_none(), open, "{id}: {error:?}");
        if let Some(error) = error {
            assert_eq!(error.code, crate::protocol::FORBIDDEN);
            let text = format!("give {id} in before");
            assert!(error.message.contains(&text), "{}", error.message);
        }
    }

    // `y` is an adapter now: the seal opens none of its functions.
    register(&on.engine, &on.host, "y::adapter::info").await;
    let active = |id| {
        let observer = on.engine.observers.get(id);
        observer.is_some_and(|o| o.state() == crate::protocol::ObserverState::Active)
    };
    assert!(active("x::foo"));
    assert!(!active("y::foo"));
}
