// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The sealed run driver against a recording fake of the adapter and the engine.

use std::collections::BTreeMap;
use std::num::NonZeroU16;
use std::sync::Mutex as StdMutex;

use iii_sandbox_contract::{FEATURE_WORKER_SEAL, SealEvent, SealHost, sealed_engine_destination};
use serde_json::json;

use super::*;
use crate::fx::seal::{InterfaceSource, PathBase, Provenance, SealInput, compile};
use crate::fx::trust::Ceiling;

type Answer = Box<dyn Fn(&str, &Value, usize) -> Option<Result<Value, CallError>> + Send + Sync>;

/// Answers every call as a working adapter and engine would, unless `answer` overrides it;
/// records each call as `"<suffix or function>"` with its payload.
struct Fake {
    calls: StdMutex<Vec<(String, Value)>>,
    answer: Answer,
    stopped: AtomicBool,
}

impl Fake {
    fn new() -> Arc<Self> {
        Self::with(|_, _, _| None)
    }

    fn with(
        answer: impl Fn(&str, &Value, usize) -> Option<Result<Value, CallError>> + Send + Sync + 'static,
    ) -> Arc<Self> {
        Arc::new(Self {
            calls: StdMutex::new(Vec::new()),
            answer: Box::new(answer),
            stopped: AtomicBool::new(false),
        })
    }

    fn names(&self) -> Vec<String> {
        lock(&self.calls)
            .iter()
            .map(|(name, _)| name.clone())
            .collect()
    }

    fn payloads(&self, name: &str) -> Vec<Value> {
        lock(&self.calls)
            .iter()
            .filter(|(called, _)| called == name)
            .map(|(_, payload)| payload.clone())
            .collect()
    }

    fn count(&self, name: &str) -> usize {
        self.payloads(name).len()
    }

    fn reply(&self, name: &str, payload: &Value) -> Result<Value, CallError> {
        let seen = self.count(name);
        lock(&self.calls).push((name.to_string(), payload.clone()));
        if let Some(answer) = (self.answer)(name, payload, seen) {
            return answer;
        }
        let run = || json!({"vm_id": "vm-1", "instance": 1, "seal_id": payload["seal"]["seal_id"]});
        Ok(match name {
            "adapter::info" => json!({
                "adapter": "sandbox-libkrun", "adapter_version": "0.6.0",
                "contract": {"major": 1, "minor": 8}, "features": [FEATURE_WORKER_SEAL],
            }),
            "worker::start-sealed" => json!({"run": run(), "boundary": "jail"}),
            "worker::seal-events" => json!({
                "run": payload["run"], "events": [], "next": payload["after"], "dropped": 0,
            }),
            "worker::status" | "worker::stop" => {
                let stop = name == "worker::stop";
                if stop {
                    self.stopped.store(true, Ordering::SeqCst);
                }
                let state = if self.stopped.load(Ordering::SeqCst) {
                    "stopped"
                } else {
                    "running"
                };
                json!({
                    "vm_id": payload["vm_id"], "instance": payload["instance"], "state": state,
                    "exit_code": null, "signal": null, "started_at_ms": 1, "ended_at_ms": null,
                })
            }
            "engine::fx::seal::events" => json!({
                "state": "live", "cursor": payload["page"]["next"], "breached": false,
            }),
            _ => json!({"state": "live", "breached": false}),
        })
    }
}

impl SealTransport for Fake {
    fn adapter(
        &self,
        suffix: &'static str,
        payload: Value,
        _: Duration,
    ) -> BoxFuture<'_, Result<Value, CallError>> {
        Box::pin(async move { self.reply(suffix, &payload) })
    }

    fn engine(
        &self,
        function: &'static str,
        payload: Value,
        _: Duration,
    ) -> BoxFuture<'_, Result<Value, CallError>> {
        Box::pin(async move { self.reply(function, &payload) })
    }

    fn follow_logs(&self, _: String, _: String) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            while !self.stopped.load(Ordering::SeqCst) {
                tokio::time::sleep(TICK).await;
            }
        })
    }
}

fn refused(code: &str, transient: bool) -> Option<Result<Value, CallError>> {
    Some(Err(CallError {
        code: Some(code.to_string()),
        message: format!("{code} said no"),
        transient,
    }))
}

const PACKAGE: &str = "sha256:1111111111111111111111111111111111111111111111111111111111111111";
const OTHER: &str = "sha256:2222222222222222222222222222222222222222222222222222222222222222";

fn sealed_start() -> SealedStart {
    let engine = sealed_engine_destination(NonZeroU16::new(50_001).unwrap());
    let empty = BTreeMap::new();
    let seal = compile(&SealInput {
        interface: InterfaceSource::Absent,
        provenance: Provenance::PathCurrent,
        ceiling: Ceiling::Confirmed,
        env: &empty,
        config: &Value::Null,
        operator_config: &Value::Null,
        paths: PathBase {
            compose_dir: "/srv/app",
            home: None,
        },
        engine: &engine,
        library: &[],
        protected: &[],
    })
    .unwrap();
    let token = "ab".repeat(32);
    SealedStart {
        control: ControlSecret::from_bytes([7; 32]),
        namespace: "shop".into(),
        worker: "api".into(),
        auth: "project-token".into(),
        state_key: "state".into(),
        source: WorkerSource::Local {
            host_path: "/srv/app/api".into(),
            run_override: None,
        },
        env: BTreeMap::from([("III_TOKEN".to_string(), token.clone())]),
        token,
        engine_url: "ws://127.0.0.1:50001".into(),
        build: Some(WorkerBuildRef {
            build_id: "b1".into(),
            build_dir: "/srv/app/.iii/build/api".into(),
        }),
        seal,
        package: ContentDigest::try_from(PACKAGE.to_string()).unwrap(),
        fx: Some(json!({"ceiling": "confirmed"})),
        config_name: Some("shop.api".into()),
    }
}

fn same_package() -> Result<ContentDigest, String> {
    Ok(ContentDigest::try_from(PACKAGE.to_string()).unwrap())
}

async fn started(fake: &Arc<Fake>) -> SealedRun {
    SealedRun::start(fake.clone(), sealed_start(), same_package)
        .await
        .unwrap()
}

async fn until(what: impl Fn() -> bool) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while !what() {
            tokio::time::sleep(TICK / 2).await;
        }
    })
    .await
    .expect("condition not reached");
}

fn revoke_reasons(fake: &Fake) -> Vec<Value> {
    fake.payloads(SEAL_REVOKE)
        .into_iter()
        .map(|payload| payload["reason"].clone())
        .collect()
}

#[tokio::test]
async fn an_adapter_without_worker_seal_refuses_before_any_launch() {
    let fake = Fake::with(|name, _, _| {
        (name == "adapter::info").then(|| {
            Ok(json!({
                "adapter": "sandbox-libkrun", "adapter_version": "0.5.0",
                "contract": {"major": 1, "minor": 7}, "features": [],
            }))
        })
    });
    let refusal = check_adapter(fake.as_ref()).await.unwrap_err();
    assert_eq!(refusal.code, ADAPTER_UNSUPPORTED);
    let silent = Fake::with(|_, _, _| refused("function_not_found", false));
    let refusal = check_adapter(silent.as_ref()).await.unwrap_err();
    assert_eq!(refusal.code, ADAPTER_UNSUPPORTED);
    assert_eq!(
        check_adapter(Fake::new().as_ref()).await.unwrap(),
        SealLimits::FIRST_RELEASE
    );
    let caps = Fake::with(|name, _, _| {
        (name == "adapter::info").then(|| {
            Ok(json!({
                "adapter": "sandbox-libkrun", "adapter_version": "0.6.0",
                "contract": {"major": 1, "minor": 8}, "features": [FEATURE_WORKER_SEAL],
                "seal_limits": {"files": null, "folders": null, "mixed": true, "writable_folders": true},
            }))
        })
    });
    let limits = check_adapter(caps.as_ref()).await.unwrap();
    assert_eq!(
        (
            limits.files,
            limits.folders,
            limits.mixed,
            limits.writable_folders
        ),
        (None, None, true, true)
    );
    assert_eq!(fake.names(), ["adapter::info"]);
}

#[tokio::test]
async fn order_is_arm_then_start_sealed_then_ready() {
    let fake = Fake::new();
    let run = started(&fake).await;
    assert_eq!(
        fake.names()[..3],
        [SEAL_ARM, WORKER_START_SEALED, SEAL_READY]
    );
    let arm = &fake.payloads(SEAL_ARM)[0];
    let start = &fake.payloads(WORKER_START_SEALED)[0];
    // One seal id for the arm and the start; the token reaches only the guest env.
    assert_eq!(arm["seal_id"], start["seal"]["seal_id"]);
    assert_eq!(
        arm["token_hash"],
        json!(TokenHash::of(&"ab".repeat(32)).as_str())
    );
    assert_eq!(arm["package"], json!(PACKAGE));
    assert_eq!(arm["fx"], json!({"ceiling": "confirmed"}));
    assert_eq!(arm["config_name"], json!("shop.api"));
    assert!(!arm.to_string().contains(&"ab".repeat(32)));
    assert_eq!(start["env"]["III_TOKEN"], json!("ab".repeat(32)));
    assert_eq!(start["engine_url"], json!("ws://127.0.0.1:50001"));
    assert_eq!(
        start["seal"]["network"],
        json!([{"host": "100.96.0.1", "port": 50001}])
    );
    let ready = &fake.payloads(SEAL_READY)[0];
    assert_eq!(ready["receipt"]["run"]["vm_id"], json!("vm-1"));
    assert_eq!(ready["package"], json!(PACKAGE));
    assert!(matches!(run.poll(), Outcome::Running));
    run.stop(SealRevokeReason::Stop, Duration::ZERO).await;
}

#[tokio::test]
async fn a_refused_arm_starts_nothing() {
    let fake = Fake::with(|name, _, _| {
        (name == SEAL_ARM).then(|| refused("FX_SEAL_BUSY", false).unwrap())
    });
    let refusal = SealedRun::start(fake.clone(), sealed_start(), same_package)
        .await
        .err()
        .unwrap();
    assert_eq!(refusal.code, "FX_SEAL_BUSY");
    assert_eq!(fake.names(), [SEAL_ARM]);
}

#[tokio::test]
async fn a_refused_sealed_start_is_never_retried_as_worker_start() {
    let fake = Fake::with(|name, _, _| {
        (name == WORKER_START_SEALED).then(|| refused("S305", false).unwrap())
    });
    let refusal = SealedRun::start(fake.clone(), sealed_start(), same_package)
        .await
        .err()
        .unwrap();
    assert_eq!(refusal.code, START_REFUSED);
    assert!(refusal.reason.contains("S305"), "{refusal:?}");
    assert_eq!(fake.names(), [SEAL_ARM, WORKER_START_SEALED, SEAL_REVOKE]);
    assert_eq!(revoke_reasons(&fake), [json!("failed")]);
    assert_eq!(fake.count("worker::start"), 0);
}

#[tokio::test]
async fn a_receipt_for_another_seal_id_stops_and_revokes_failed() {
    let fake = Fake::with(|name, _, _| {
        (name == WORKER_START_SEALED).then(|| {
            Ok(json!({"run": {"vm_id": "vm-1", "instance": 1, "seal_id": "f".repeat(32)}, "boundary": "vm"}))
        })
    });
    let refusal = SealedRun::start(fake.clone(), sealed_start(), same_package)
        .await
        .err()
        .unwrap();
    assert_eq!(refusal.code, RECEIPT);
    assert_eq!(
        fake.names(),
        [SEAL_ARM, WORKER_START_SEALED, WORKER_STOP, SEAL_REVOKE]
    );
    assert_eq!(revoke_reasons(&fake), [json!("failed")]);
}

#[tokio::test]
async fn a_package_change_during_start_stops_the_run() {
    let fake = Fake::new();
    let refusal = SealedRun::start(fake.clone(), sealed_start(), || {
        Ok(ContentDigest::try_from(OTHER.to_string()).unwrap())
    })
    .await
    .err()
    .unwrap();
    assert_eq!(refusal.code, PACKAGE_CHANGED);
    assert_eq!(
        fake.names(),
        [SEAL_ARM, WORKER_START_SEALED, WORKER_STOP, SEAL_REVOKE]
    );
    assert_eq!(fake.count(SEAL_READY), 0);
}

#[tokio::test]
async fn pages_are_relayed_every_tick_and_the_cursor_advances() {
    let event = |sequence: u64| SealEvent {
        sequence: std::num::NonZeroU64::new(sequence).unwrap(),
        at_ms: 5,
        host: SealHost::try_from("blocked.example".to_string()).unwrap(),
        port: NonZeroU16::new(443).unwrap(),
    };
    let fake = Fake::with(move |name, payload, seen| {
        (name == WORKER_SEAL_EVENTS && seen == 1).then(|| {
            Ok(json!({
                "run": payload["run"], "events": [event(1), event(2)], "next": 2, "dropped": 0,
            }))
        })
    });
    let run = started(&fake).await;
    until(|| fake.count(SEAL_EVENTS) >= 3).await;
    let relayed = fake.payloads(SEAL_EVENTS);
    assert_eq!(relayed[0]["after"], json!(0));
    assert_eq!(relayed[1]["after"], json!(0));
    assert_eq!(relayed[1]["page"]["events"].as_array().unwrap().len(), 2);
    assert_eq!(relayed[2]["after"], json!(2));
    let asked = fake.payloads(WORKER_SEAL_EVENTS);
    assert_eq!(asked[2]["after"], json!(2));
    run.stop(SealRevokeReason::Stop, Duration::ZERO).await;
}

#[tokio::test]
async fn a_lost_page_stream_revokes_lost_and_stops() {
    for lost in ["S504", "bad page", "FX_SEAL_GAP"] {
        let fake = Fake::with(move |name, payload, _| match (lost, name) {
            ("S504", WORKER_SEAL_EVENTS) => refused("S504", false),
            ("bad page", WORKER_SEAL_EVENTS) => Some(Ok(json!({
                "run": payload["run"], "events": [], "next": 5, "dropped": 0,
            }))),
            ("FX_SEAL_GAP", SEAL_EVENTS) => refused("FX_SEAL_GAP", false),
            _ => None,
        });
        let run = started(&fake).await;
        until(|| matches!(run.poll(), Outcome::Exited(_))).await;
        assert_eq!(revoke_reasons(&fake), [json!("lost")], "{lost}");
        assert_eq!(fake.count(WORKER_STOP), 1, "{lost}");
        let failure = run.failure().unwrap();
        let want = if lost == "FX_SEAL_GAP" {
            "FX_SEAL_GAP"
        } else {
            LOST
        };
        assert_eq!(failure.code, want, "{lost}");
    }
}

#[tokio::test]
async fn breach_not_persisted_stops_the_run() {
    let fake = Fake::with(|name, _, _| {
        (name == SEAL_EVENTS).then(|| refused(BREACH_NOT_PERSISTED, false).unwrap())
    });
    let run = started(&fake).await;
    until(|| matches!(run.poll(), Outcome::Exited(_))).await;
    assert_eq!(run.failure().unwrap().code, BREACH_NOT_PERSISTED);
    assert_eq!(revoke_reasons(&fake), [json!("failed")]);
    assert_eq!(fake.count(WORKER_STOP), 1);
}

#[tokio::test]
async fn stop_is_revoke_then_stop_then_final_page() {
    let fake = Fake::new();
    let run = started(&fake).await;
    let before = fake.names().len();
    run.stop(SealRevokeReason::Reconfigure, Duration::from_secs(3))
        .await;
    let names = fake.names();
    assert_eq!(
        names[before..],
        [
            WORKER_SEAL_EVENTS,
            SEAL_EVENTS,
            SEAL_REVOKE,
            WORKER_STOP,
            WORKER_SEAL_EVENTS,
            SEAL_EVENTS
        ]
    );
    assert_eq!(revoke_reasons(&fake), [json!("reconfigure")]);
    assert_eq!(fake.payloads(WORKER_STOP)[0]["grace_ms"], json!(3000));
    // The catch-up page is a normal one; the page after the reap is the one final page.
    let pages = fake.payloads(SEAL_EVENTS);
    let finals: Vec<_> = pages
        .iter()
        .map(|page| page.get("final").cloned())
        .collect();
    assert_eq!(finals[finals.len() - 2..], [None, Some(json!(true))]);
    assert!(matches!(run.poll(), Outcome::Exited(_)));
    assert!(!run.stop_unconfirmed());
    // Idempotent.
    run.stop(SealRevokeReason::Stop, Duration::ZERO).await;
    assert_eq!(fake.count(WORKER_STOP), 1);
}

#[tokio::test]
async fn an_unconfirmed_stop_is_reported() {
    let fake =
        Fake::with(|name, _, _| (name == WORKER_STOP).then(|| refused("S500", false).unwrap()));
    let run = started(&fake).await;
    run.stop(SealRevokeReason::Stop, Duration::ZERO).await;
    assert!(run.stop_unconfirmed());
    assert_eq!(run.failure().unwrap().code, STOP_UNCONFIRMED);
    assert!(matches!(run.poll(), Outcome::Exited(_)));
}

#[tokio::test]
async fn the_guest_exit_relays_the_final_page_and_revokes_stop() {
    let fake = Fake::with(|name, payload, seen| {
        (name == WORKER_STATUS && seen >= 1).then(|| {
            Ok(json!({
                "vm_id": payload["vm_id"], "instance": payload["instance"], "state": "exited",
                "exit_code": 3, "signal": null, "started_at_ms": 1, "ended_at_ms": 2,
            }))
        })
    });
    let run = started(&fake).await;
    until(|| matches!(run.poll(), Outcome::Exited(_))).await;
    let Outcome::Exited(status) = run.poll() else {
        unreachable!()
    };
    assert_eq!(status.code(), Some(3));
    assert_eq!(revoke_reasons(&fake), [json!("stop")]);
    assert_eq!(fake.count(WORKER_STOP), 0);
    // Catch-up page, revoke, then the one final page.
    let names = fake.names();
    let revoke = names.iter().position(|name| name == SEAL_REVOKE).unwrap();
    assert_eq!(names[revoke - 1], SEAL_EVENTS, "{names:?}");
    assert_eq!(names[revoke + 2], SEAL_EVENTS, "{names:?}");
    let pages = fake.payloads(SEAL_EVENTS);
    assert_eq!(pages.last().unwrap()["final"], json!(true));
    assert_eq!(
        pages
            .iter()
            .filter(|page| page.get("final").is_some())
            .count(),
        1
    );
}

#[tokio::test]
async fn engine_reconnect_re_establishes_with_the_same_arm_and_receipt() {
    let fake = Fake::with(|name, _, seen| {
        (name == SEAL_EVENTS && seen == 1).then(|| refused("not connected", true).unwrap())
    });
    let run = started(&fake).await;
    until(|| {
        fake.count(SEAL_ARM) == 2 && fake.count(SEAL_READY) == 2 && fake.count(SEAL_EVENTS) >= 3
    })
    .await;
    let arms = fake.payloads(SEAL_ARM);
    assert_eq!(arms[0], arms[1]);
    let readies = fake.payloads(SEAL_READY);
    assert_eq!(readies[0], readies[1]);
    assert!(matches!(run.poll(), Outcome::Running));
    run.stop(SealRevokeReason::Stop, Duration::ZERO).await;
}

#[tokio::test]
async fn the_final_page_reaches_the_engine_before_the_next_arm() {
    let fake = Fake::new();
    let first = started(&fake).await;
    first
        .stop(SealRevokeReason::Reconfigure, Duration::ZERO)
        .await;
    let second = started(&fake).await;
    let calls = lock(&fake.calls).clone();
    let final_page = calls
        .iter()
        .position(|(name, payload)| {
            name == SEAL_EVENTS && payload.get("final") == Some(&json!(true))
        })
        .expect("a final page");
    let second_arm = calls
        .iter()
        .enumerate()
        .filter(|(_, (name, _))| name == SEAL_ARM)
        .nth(1)
        .map(|(index, _)| index)
        .unwrap();
    assert!(final_page < second_arm, "{:?}", fake.names());
    // Every start arms a new seal id.
    let arms = fake.payloads(SEAL_ARM);
    assert_ne!(arms[0]["seal_id"], arms[1]["seal_id"]);
    second.stop(SealRevokeReason::Stop, Duration::ZERO).await;
}
