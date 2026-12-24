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
/// How long call `seen` of a name takes; the bool says whether `worker::stop` was called.
type Delay = Box<dyn Fn(&str, usize, bool) -> Duration + Send + Sync>;

/// Answers every call as a working adapter and engine would, unless `answer` overrides it;
/// records each call as `"<suffix or function>"` with its payload. A call slower than its
/// budget ends as a transient timeout, as on the daemon's connection.
pub(crate) struct Fake {
    calls: StdMutex<Vec<(String, Value)>>,
    answer: Answer,
    delay: Delay,
    stopped: AtomicBool,
}

impl Fake {
    pub(crate) fn new() -> Arc<Self> {
        Self::with(|_, _, _| None)
    }

    pub(crate) fn with(
        answer: impl Fn(&str, &Value, usize) -> Option<Result<Value, CallError>> + Send + Sync + 'static,
    ) -> Arc<Self> {
        Self::timed(answer, |_, _, _| Duration::ZERO)
    }

    fn timed(
        answer: impl Fn(&str, &Value, usize) -> Option<Result<Value, CallError>> + Send + Sync + 'static,
        delay: impl Fn(&str, usize, bool) -> Duration + Send + Sync + 'static,
    ) -> Arc<Self> {
        Arc::new(Self {
            calls: StdMutex::new(Vec::new()),
            answer: Box::new(answer),
            delay: Box::new(delay),
            stopped: AtomicBool::new(false),
        })
    }

    fn call(
        &self,
        name: &str,
        payload: Value,
        timeout: Duration,
    ) -> BoxFuture<'_, Result<Value, CallError>> {
        let delay = (self.delay)(name, self.count(name), self.stopped.load(Ordering::SeqCst));
        let answer = self.reply(name, &payload);
        Box::pin(async move {
            if delay.is_zero() {
                return answer;
            }
            if delay > timeout {
                tokio::time::sleep(timeout).await;
                return Err(CallError {
                    code: None,
                    message: "timed out".into(),
                    transient: true,
                });
            }
            tokio::time::sleep(delay).await;
            answer
        })
    }

    pub(crate) fn names(&self) -> Vec<String> {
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

    pub(crate) fn count(&self, name: &str) -> usize {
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
        timeout: Duration,
    ) -> BoxFuture<'_, Result<Value, CallError>> {
        self.call(suffix, payload, timeout)
    }

    fn engine(
        &self,
        function: &'static str,
        payload: Value,
        timeout: Duration,
    ) -> BoxFuture<'_, Result<Value, CallError>> {
        self.call(function, payload, timeout)
    }

    fn follow_logs(&self, _: String, _: String) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            while !self.stopped.load(Ordering::SeqCst) {
                tokio::time::sleep(TICK).await;
            }
        })
    }
}

pub(crate) fn refused(code: &str, transient: bool) -> Option<Result<Value, CallError>> {
    Some(Err(CallError {
        code: Some(code.to_string()),
        message: format!("{code} said no"),
        transient,
    }))
}

const PACKAGE: &str = "sha256:1111111111111111111111111111111111111111111111111111111111111111";
const OTHER: &str = "sha256:2222222222222222222222222222222222222222222222222222222222222222";

pub(crate) fn sealed_start() -> SealedStart {
    let engine = sealed_engine_destination(NonZeroU16::new(50_001).unwrap());
    let empty = BTreeMap::new();
    let seal = compile(&SealInput {
        interface: InterfaceSource::Absent,
        provenance: Provenance::PathCurrent,
        ceiling: Ceiling::Confirmed,
        env: &empty,
        config: &Value::Null,
        grant_config: &Value::Null,
        operator_config: &Value::Null,
        paths: PathBase {
            compose_dir: "/srv/app",
            home: None,
        },
        engine: &engine,
        listener_ports: &[],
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
        config_references: vec![iii_sandbox_contract::ConfigReference {
            path: vec![iii_sandbox_contract::ConfigPathStep::Key("token".into())],
            value: "${GH_TOKEN}".into(),
        }],
        config_override: None,
        host_runs_vms: false,
    }
}

fn same_package() -> Result<ContentDigest, String> {
    Ok(ContentDigest::try_from(PACKAGE.to_string()).unwrap())
}

pub(crate) async fn started(fake: &Arc<Fake>) -> SealedRun {
    SealedRun::start(fake.clone(), sealed_start(), same_package)
        .await
        .unwrap()
}

async fn until(what: impl Fn() -> bool) {
    until_within(Duration::from_secs(5), what).await;
}

/// [`until`] with a budget: a test on paused time waits out the calls' own budgets.
async fn until_within(budget: Duration, what: impl Fn() -> bool) {
    tokio::time::timeout(budget, async {
        while !what() {
            tokio::time::sleep(TICK / 2).await;
        }
    })
    .await
    .expect("condition not reached");
}

pub(crate) fn revoke_reasons(fake: &Fake) -> Vec<Value> {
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
    assert!(super::super::checks::PERMANENT.contains(&refusal.code));
    // It answers, but not as an adapter that seals: no retry changes that.
    let unreadable =
        Fake::with(|name, _, _| (name == "adapter::info").then(|| Ok(json!({"adapter": 1}))));
    let refusal = check_adapter(unreadable.as_ref()).await.unwrap_err();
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

/// An adapter that cannot seal on its host gives its reasons in `seal_unavailable`; the refusal
/// carries them as plain text, at most [`MAX_UNAVAILABLE_REASONS`], each one cut short.
#[tokio::test]
async fn an_unsupported_refusal_lists_the_adapters_reasons() {
    let info = |reasons: Option<Value>| {
        let mut info = json!({
            "adapter": "sandbox-libkrun", "adapter_version": "0.6.0",
            "contract": {"major": 1, "minor": 8}, "features": [],
        });
        if let Some(reasons) = reasons {
            info["seal_unavailable"] = reasons;
        }
        Fake::with(move |name, _, _| (name == "adapter::info").then(|| Ok(info.clone())))
    };
    let refuse = |fake: Arc<Fake>| async move { check_adapter(fake.as_ref()).await.unwrap_err() };

    let cgroup = "cgroup: no delegated cgroup v2 parent with cpu memory pids";
    let refusal = refuse(info(Some(json!([cgroup, "kvm: /dev/kvm is absent"])))).await;
    assert_eq!(refusal.code, ADAPTER_UNSUPPORTED);
    assert!(
        refusal.reason.ends_with(&format!(
            "; the adapter says: {cgroup}; kvm: /dev/kvm is absent"
        )),
        "{refusal:?}"
    );

    // No reasons, or none listed: the refusal as before. It names both hosts that seal.
    let bare = refuse(info(None)).await;
    assert!(!bare.reason.contains("the adapter says"), "{bare:?}");
    assert!(
        bare.reason
            .contains("a Linux host with a VM or jail boundary")
            && bare
                .reason
                .contains("an Apple Silicon Mac with Hypervisor.framework"),
        "{bare:?}"
    );
    assert_eq!(refuse(info(Some(json!([])))).await.reason, bare.reason);
    // Blank reasons are none.
    assert_eq!(
        refuse(info(Some(json!(["", " \n"])))).await.reason,
        bare.reason
    );

    // A flood stays bounded and on one line.
    let split = refuse(info(Some(json!(["one\ntwo\r"])))).await;
    assert!(split.reason.ends_with("says: one two "), "{split:?}");
    let long = format!("{}\nhidden", "x".repeat(1_000));
    let flood = refuse(info(Some(json!(vec![long; 20])))).await;
    let said = flood.reason.split_once("; the adapter says: ").unwrap().1;
    assert!(!flood.reason.contains('\n'), "{flood:?}");
    assert!(!flood.reason.contains("hidden"), "{flood:?}");
    assert_eq!(said.matches(&"x".repeat(MAX_REASON_CHARS)).count(), 8);
    assert!(said.ends_with("; and 12 more"), "{said}");
    assert!(flood.reason.len() < bare.reason.len() + 8 * (MAX_REASON_CHARS + 8) + 64);
}

/// Smoke case a69: on an Apple Silicon Mac whose `~/.iii` fails the folder rule, the adapter says
/// so. The refusal does not claim the host is the wrong kind; it gives the adapter's remedy and the
/// docs link after it, whole, also for a long reason.
#[tokio::test]
async fn an_unsupported_refusal_for_a_host_folder_rule_names_the_rule_not_the_host() {
    let link = "(https://iii.dev/docs/creating-workers/sandboxes#S300)";
    let rule = format!(
        "vm: `~/.iii` is writable by a group that other users share; run `chmod g-w ~/.iii` {link}"
    );
    let acl = format!(
        "vm: adapter state folder refused: the adapter state folder: `~/.iii/sandbox` has an access \
         control list (ACL) that lets another user write it; check its contents, then remove the \
         entry (`ls -led` shows it, `chmod -N` removes all) {link}"
    );
    for said in [rule, acl] {
        let info = json!({
            "adapter": "sandbox-libkrun", "adapter_version": "0.5.4",
            "contract": {"major": 1, "minor": 8}, "features": ["worker.build"],
            "boundaries": ["vm"], "seal_unavailable": [said.clone(), "jail: needs Linux"],
        });
        let fake =
            Fake::with(move |name, _, _| (name == "adapter::info").then(|| Ok(info.clone())));
        let refusal = check_adapter(fake.as_ref()).await.unwrap_err();
        assert_eq!(refusal.code, ADAPTER_UNSUPPORTED);
        assert!(!refusal.reason.contains("Apple Silicon Mac"), "{refusal:?}");
        assert!(!refusal.reason.contains("a Linux host"), "{refusal:?}");
        assert_eq!(
            refusal.reason,
            format!(
                "sandbox adapter sandbox-libkrun 0.5.4 cannot seal a worker here; the adapter \
                 says: {said}; jail: needs Linux"
            )
        );
    }

    // An adapter of another contract still hears what a sealed worker needs, then its reasons.
    let older = Fake::with(|name, _, _| {
        (name == "adapter::info").then(|| {
            Ok(json!({
                "adapter": "sandbox-libkrun", "adapter_version": "0.5.0",
                "contract": {"major": 1, "minor": 7}, "features": [],
                "seal_unavailable": ["vm: some reason"],
            }))
        })
    });
    let refusal = check_adapter(older.as_ref()).await.unwrap_err();
    assert!(
        refusal
            .reason
            .contains("needs contract 1.8 with worker.seal")
            && refusal
                .reason
                .ends_with("; the adapter says: vm: some reason"),
        "{refusal:?}"
    );
}

/// An adapter that does not answer `adapter::info` (absent, down, or restarting) is unavailable:
/// a later attempt can find it, so the refusal is not permanent.
#[tokio::test]
async fn an_adapter_that_does_not_answer_is_unavailable_not_unsupported() {
    for (code, transient) in [("function_not_found", false), ("timeout", true)] {
        let silent = Fake::with(move |_, _, _| refused(code, transient));
        let refusal = check_adapter(silent.as_ref()).await.unwrap_err();
        assert_eq!(refusal.code, ADAPTER_UNAVAILABLE, "{code}");
        assert!(!super::super::checks::PERMANENT.contains(&refusal.code));
    }
}

/// A sealed start can ask an adapter that is up but has not registered `adapter::info` yet: the
/// engine answers `function_not_found` until it does. The start waits for that registration.
#[tokio::test]
async fn a_sealed_start_waits_for_an_adapter_that_registers_adapter_info_late() {
    let late = || {
        Fake::with(|name, _, seen| {
            if name == "adapter::info" && seen < 3 {
                refused("function_not_found", false)
            } else {
                None
            }
        })
    };
    let fake = late();
    let (limits, adapter) = check_adapter_registered(fake.as_ref(), Duration::from_secs(1))
        .await
        .unwrap();
    assert_eq!(
        (limits, adapter.as_str()),
        (SealLimits::FIRST_RELEASE, "sandbox-libkrun")
    );
    assert_eq!(fake.count("adapter::info"), 4);
    // No wait: the first answer is final.
    let refusal = check_adapter_named(late().as_ref()).await.unwrap_err();
    assert_eq!(refusal.code, ADAPTER_UNAVAILABLE);
}

/// The wait is bounded: an adapter that never registers `adapter::info` is refused as one that
/// does not answer. No other answer is asked again.
#[tokio::test]
async fn a_sealed_start_waits_only_a_bounded_time_and_only_for_function_not_found() {
    let absent = Fake::with(|_, _, _| refused("function_not_found", false));
    let refusal = check_adapter_registered(absent.as_ref(), Duration::from_millis(100))
        .await
        .unwrap_err();
    assert_eq!(
        refusal,
        check_adapter_named(Fake::with(|_, _, _| refused("function_not_found", false)).as_ref())
            .await
            .unwrap_err()
    );
    assert!(absent.count("adapter::info") > 1);

    let unsupported = Ok(json!({
        "adapter": "sandbox-libkrun", "adapter_version": "0.5.0",
        "contract": {"major": 1, "minor": 7}, "features": [],
    }));
    for (answer, code) in [
        (refused("timeout", true), ADAPTER_UNAVAILABLE),
        (refused("invocation_failed", false), ADAPTER_UNAVAILABLE),
        (Some(unsupported), ADAPTER_UNSUPPORTED),
    ] {
        let fake = Fake::with(move |name, _, _| {
            (name == "adapter::info").then(|| answer.clone()).flatten()
        });
        let refusal = check_adapter_registered(fake.as_ref(), Duration::from_secs(1))
            .await
            .unwrap_err();
        assert_eq!(refusal.code, code, "{refusal:?}");
        assert_eq!(fake.count("adapter::info"), 1, "{refusal:?}");
    }
}

/// The adapter can register `worker::start-sealed` after `adapter::info`. The engine answers
/// `function_not_found` to the start until it does, and runs nothing: the start asks again, under
/// the one seal it armed, then goes on.
#[tokio::test]
async fn a_sealed_start_waits_for_an_adapter_that_registers_start_sealed_late() {
    let fake = Fake::with(|name, _, seen| {
        (name == WORKER_START_SEALED && seen < 3)
            .then(|| refused("function_not_found", false).unwrap())
    });
    let run = started(&fake).await;
    assert_eq!(fake.count(WORKER_START_SEALED), 4);
    assert_eq!(fake.count(SEAL_ARM), 1);
    assert_eq!(fake.count(SEAL_REVOKE), 0);
    assert!(matches!(run.poll(), Outcome::Running));
    run.stop(SealRevokeReason::Stop, Duration::ZERO).await;
}

/// The wait for `worker::start-sealed` is bounded: an adapter that never registers it refuses
/// the start, which revokes the seal and is never retried unsealed.
#[tokio::test]
async fn a_start_sealed_that_never_registers_is_refused_after_the_wait() {
    let fake = Fake::with(|name, _, _| {
        (name == WORKER_START_SEALED).then(|| refused("function_not_found", false).unwrap())
    });
    let refusal = SealedRun::start(fake.clone(), sealed_start(), same_package)
        .await
        .err()
        .unwrap();
    assert_eq!(refusal.code, START_REFUSED);
    assert!(refusal.reason.contains("function_not_found"), "{refusal:?}");
    assert!(fake.count(WORKER_START_SEALED) > 1);
    assert_eq!(fake.count(SEAL_ARM), 1);
    assert_eq!(fake.names().last().map(String::as_str), Some(SEAL_REVOKE));
    assert_eq!(fake.count("worker::start"), 0);
}

/// A shutdown ends the wait for a late `worker::start-sealed`: the engine ran nothing, so the
/// start ends interrupted, its seal revoked, and no boot is stopped.
#[tokio::test]
async fn a_shutdown_ends_the_wait_for_a_late_start_sealed() {
    let control = crate::shutdown::ShutdownController::default();
    let interrupt = interrupt_at(WORKER_START_SEALED, &control);
    let fake = Fake::with(move |name, payload, seen| {
        interrupt(name, payload, seen);
        (name == WORKER_START_SEALED).then(|| refused("function_not_found", false).unwrap())
    });
    let error = start_until(&fake, &control).await.err().unwrap();
    assert!(matches!(error, StartError::Interrupted), "{error:?}");
    assert_eq!(fake.names(), [SEAL_ARM, WORKER_START_SEALED, SEAL_REVOKE]);
}

/// A start that fails after the boot started stops it. A `worker::stop` that the adapter has not
/// registered yet is asked again, so the stop is confirmed and the start keeps its own code.
#[tokio::test]
async fn a_failed_start_waits_for_a_late_worker_stop() {
    let fake = Fake::with(|name, _, seen| {
        (name == WORKER_STOP && seen < 3).then(|| refused("function_not_found", false).unwrap())
    });
    let refusal = SealedRun::start(fake.clone(), sealed_start(), || {
        Ok(ContentDigest::try_from(OTHER.to_string()).unwrap())
    })
    .await
    .err()
    .unwrap();
    assert_eq!(refusal.code, PACKAGE_CHANGED, "{refusal:?}");
    assert_eq!(fake.count(WORKER_STOP), 4);

    // One never registered: the stop stays unconfirmed, and the refusal names it.
    let fake = Fake::with(|name, _, _| {
        (name == WORKER_STOP).then(|| refused("function_not_found", false).unwrap())
    });
    let refusal = SealedRun::start(fake.clone(), sealed_start(), || {
        Ok(ContentDigest::try_from(OTHER.to_string()).unwrap())
    })
    .await
    .err()
    .unwrap();
    assert_eq!(refusal.code, STOP_UNCONFIRMED, "{refusal:?}");
    assert!(
        refusal
            .reason
            .contains("the engine had no worker::stop of the adapter"),
        "{refusal:?}"
    );
    assert!(fake.count(WORKER_STOP) > 1);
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
    assert_eq!(
        arm["config_references"],
        json!([{"path": ["token"], "value": "${GH_TOKEN}"}])
    );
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

/// At `ready`, one line names the receipt's boundary and the seal's digest, and no value of the
/// seal: no address, no path. A start that fails before `ready` prints no such line.
#[tokio::test]
async fn ready_logs_the_boundary_and_the_seal_digest_only() {
    for boundary in [SealBoundary::Vm, SealBoundary::Jail] {
        let fake = Fake::with(move |name, payload, _| {
            (name == WORKER_START_SEALED).then(|| {
                Ok(json!({
                    "run": {"vm_id": "vm-1", "instance": 1, "seal_id": payload["seal"]["seal_id"]},
                    "boundary": boundary,
                }))
            })
        });
        let mut start = sealed_start();
        start
            .seal
            .network
            .push(serde_json::from_value(json!({"host": "203.0.113.7", "port": 6543})).unwrap());
        start.seal.mounts.push(
            serde_json::from_value(json!({
                "host_path": "/srv/app/private", "guest_path": "/srv/app/private",
                "kind": "directory", "read_only": true,
            }))
            .unwrap(),
        );
        let digest = start.seal.digest.clone();
        assert!(ContentDigest::try_from(digest.clone()).is_ok(), "{digest}");
        let (run, lines) = crate::report::capture_daemon_lines(SealedRun::start(
            fake.clone(),
            start,
            same_package,
        ))
        .await;
        let run = run.unwrap();
        let name = serde_json::to_value(boundary).unwrap();
        let name = name.as_str().unwrap();
        assert_eq!(
            lines,
            [format!(
                "api: sealed run ready: boundary {name}, seal {digest}"
            )]
        );
        for value in ["203.0.113.7", "100.96.0.1", "/srv/app", "project-token"] {
            assert!(!lines[0].contains(value), "{value} in {lines:?}");
        }
        assert_eq!(run.boundary(), boundary);
        run.stop(SealRevokeReason::Stop, Duration::ZERO).await;
    }

    let fake = Fake::with(|name, _, _| {
        (name == SEAL_READY).then(|| refused("FX_SEAL_BUSY", false).unwrap())
    });
    let (run, lines) = crate::report::capture_daemon_lines(SealedRun::start(
        fake.clone(),
        sealed_start(),
        same_package,
    ))
    .await;
    assert!(run.is_err());
    assert!(
        lines.iter().all(|line| !line.contains("ready")),
        "{lines:?}"
    );
}

/// [`sealed_start`] of a worker whose seal leaves out `redis://localhost:6379`.
fn start_with_a_place_left_out() -> SealedStart {
    let mut start = sealed_start();
    start.seal.left_out = vec![LeftOut {
        effect: "api:Cache".into(),
        functions: vec!["api::f".into()],
        key: Some(crate::fx::seal::KeyRef::Config("adapter.redis_url".into())),
        host: Some("localhost".into()),
        port: Some(6379),
        path: None,
        reason: "why".into(),
        to_open: Some("set it".into()),
    }];
    start
}

pub(crate) async fn started_with_a_place_left_out(fake: &Arc<Fake>) -> SealedRun {
    // The fake answers as an adapter whose earlier run stopped, until a new one starts.
    fake.stopped.store(false, Ordering::SeqCst);
    SealedRun::start(fake.clone(), start_with_a_place_left_out(), same_package)
        .await
        .unwrap()
}

/// The operator sees at the start which places the seal leaves out, and the run gives them
/// while its seal holds. A run with none prints no such line. The adapter gets no word of them.
#[tokio::test]
async fn the_start_names_each_place_that_the_seal_leaves_out() {
    let fake = Fake::new();
    let mut start = start_with_a_place_left_out();
    start.seal.left_out_more = 3;
    start.seal.notes.push(SealNote::NoJournal {
        places: vec!["api:Db".into()],
        more: 0,
    });
    let left_out = start.seal.left_out.clone();
    let (run, lines) =
        crate::report::capture_daemon_lines(SealedRun::start(fake.clone(), start, same_package))
            .await;
    let run = run.unwrap();
    assert_eq!(lines.len(), 4, "{lines:?}");
    assert!(lines[0].starts_with("api: sealed run ready: "), "{lines:?}");
    assert_eq!(
        lines[1],
        "api: left out of the seal: api:Cache (api::f): why. To open it, set it"
    );
    assert_eq!(
        lines[2],
        "api: left out of the seal: 3 more; compose::status lists 1 and counts the others"
    );
    let of_database = "api: the seal lets the worker write an SQLite database, ";
    assert!(lines[3].starts_with(of_database), "{lines:?}");
    assert_eq!((run.left_out(), run.left_out_more()), (left_out, 3));
    let sent = fake.payloads(WORKER_START_SEALED)[0].to_string();
    assert!(!sent.contains("6379"), "{sent}");
    run.stop(SealRevokeReason::Stop, Duration::ZERO).await;
    assert_eq!((run.left_out(), run.left_out_more()), (vec![], 0));

    let (run, lines) = crate::report::capture_daemon_lines(started(&Fake::new())).await;
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert_eq!(run.left_out(), []);
    run.stop(SealRevokeReason::Stop, Duration::ZERO).await;
}

/// A worker that uses an address its seal leaves out: the refused connection still reaches the
/// engine as a breach, and Compose says once which place it is. A refusal of another address gets
/// no such line.
#[tokio::test]
async fn a_refused_connection_to_a_place_left_out_names_it_once() {
    let event = |sequence: u64, host: &str, port: u16| json!({"sequence": sequence, "at_ms": 5, "host": host, "port": port});
    for (events, named) in [
        (
            vec![event(1, "100.96.0.1", 6379), event(2, "127.0.0.1", 6379)],
            true,
        ),
        (
            vec![event(1, "100.96.0.1", 6380), event(2, "10.0.0.2", 6379)],
            false,
        ),
    ] {
        let page = events.clone();
        let paged = Arc::new(AtomicBool::new(false));
        let paging = paged.clone();
        // One event a page.
        let fake = Fake::with(move |name, payload, _| match name {
            WORKER_SEAL_EVENTS if paging.load(Ordering::SeqCst) => {
                let after = payload["after"].as_u64().unwrap() as usize;
                Some(Ok(json!({
                    "run": payload["run"], "events": page.iter().skip(after).take(1)
                        .collect::<Vec<_>>(),
                    "next": (after + 1).min(2), "dropped": 0,
                })))
            }
            _ => None,
        });
        let run = SealedRun::start(fake.clone(), start_with_a_place_left_out(), same_package)
            .await
            .unwrap();
        // On this task, under the lock: no tick of the supervisor relays them first.
        let ((), lines) = crate::report::capture_daemon_lines(async {
            let mut live = run.inner.live.lock().await;
            paged.store(true, Ordering::SeqCst);
            run.inner.relay(&mut live, false).await.unwrap();
            run.inner.relay(&mut live, false).await.unwrap();
        })
        .await;
        let relayed: Vec<Value> = fake
            .payloads(SEAL_EVENTS)
            .iter()
            .flat_map(|page| page["page"]["events"].as_array().unwrap().clone())
            .collect();
        assert_eq!(relayed, events);
        let said: Vec<_> = lines
            .iter()
            .filter(|line| line.contains("the sandbox refused a connection to"))
            .collect();
        if named {
            assert_eq!(
                said,
                [
                    "api: the sandbox refused a connection to a place left out of the seal: \
                  api:Cache (api::f): why. To open it, set it. The engine keeps the breach after \
                  that change: end it with engine::fx::clear-breach"
                ]
            );
        } else {
            assert_eq!(said, [""; 0]);
        }
        run.stop(SealRevokeReason::Stop, Duration::ZERO).await;
    }
}

/// A worker that ends because it cannot reach an address its seal leaves out: its failure, which
/// the operation and `compose::status` show, names the key. One that never tried it does not.
#[tokio::test]
async fn a_workload_that_ends_after_a_refused_place_names_it() {
    for tried in [true, false] {
        let fake = Fake::with(move |name, payload, seen| match name {
            WORKER_SEAL_EVENTS if tried && payload["after"] == json!(0) => Some(Ok(json!({
                "run": payload["run"], "next": 1, "dropped": 0,
                "events": [{"sequence": 1, "at_ms": 5, "host": "100.96.0.1", "port": 6379}],
            }))),
            WORKER_STATUS if seen >= 1 => Some(Ok(json!({
                "vm_id": payload["vm_id"], "instance": payload["instance"], "state": "exited",
                "exit_code": 1, "signal": null, "started_at_ms": 1, "ended_at_ms": 2,
            }))),
            _ => None,
        });
        let run = SealedRun::start(fake.clone(), start_with_a_place_left_out(), same_package)
            .await
            .unwrap();
        until(|| matches!(run.poll(), Outcome::Exited(_))).await;
        let failure = run.failure().expect("a failure");
        assert_eq!(failure.code, WORKLOAD_EXITED);
        let exited = "the sealed workload exited with code 1";
        if tried {
            assert_eq!(
                failure.reason,
                format!(
                    "{exited}; before that, the sandbox refused a connection to a place left out \
                     of the seal: api:Cache (api::f): why. To open it, set it"
                )
            );
        } else {
            assert_eq!(failure.reason, exited);
        }
    }
}

/// The signed door's reason for role `vmm`, as `seal_vm_unavailable` gives it.
const DOOR_REASON: &str = "root step needed again: the door does not trust this adapter's key: \
                           sudo /opt/iii/iii-door install";

/// An adapter whose sealed start gives `boundary`, and whose `adapter::info` says why not a VM
/// with `reason`, when there is one.
fn with_boundary(boundary: SealBoundary, reason: Option<&'static str>) -> Arc<Fake> {
    Fake::with(move |name, payload, _| match name {
        WORKER_START_SEALED => Some(Ok(json!({
            "run": {"vm_id": "vm-1", "instance": 1, "seal_id": payload["seal"]["seal_id"]},
            "boundary": boundary,
        }))),
        "adapter::info" => {
            let mut info = json!({
                "adapter": "sandbox-libkrun", "adapter_version": "0.6.0",
                "contract": {"major": 1, "minor": 8}, "features": [FEATURE_WORKER_SEAL],
            });
            if let Some(reason) = reason {
                info["seal_vm_unavailable"] = json!(reason);
            }
            Some(Ok(info))
        }
        _ => None,
    })
}

/// Starts a sealed run on a host that runs VMs or not; for a run in a jail, waits until it knows
/// why it is not in a VM.
async fn start_on(fake: &Arc<Fake>, host_runs_vms: bool) -> SealedRun {
    let mut start = sealed_start();
    start.host_runs_vms = host_runs_vms;
    let run = SealedRun::start(fake.clone(), start, same_package)
        .await
        .unwrap();
    if run.boundary() == SealBoundary::Jail {
        until(|| run.vm_unavailable().is_some()).await;
    }
    run
}

/// The fallback is visible (owner decision B): a sealed run that the adapter put in a jail asks
/// the adapter why it is not in a VM once the run is ready, beside the run, and keeps that reason
/// while the seal holds. A run in a VM asks nothing more.
#[tokio::test]
async fn a_run_in_a_jail_keeps_the_adapters_reason_while_the_seal_holds() {
    let fake = with_boundary(SealBoundary::Jail, Some(DOOR_REASON));
    let run = start_on(&fake, true).await;
    let names = fake.names();
    let ready = names.iter().position(|name| name == SEAL_READY).unwrap();
    assert_eq!(names[..3], [SEAL_ARM, WORKER_START_SEALED, SEAL_READY]);
    assert_eq!(
        names.iter().filter(|name| *name == "adapter::info").count(),
        1,
        "{names:?}"
    );
    let info = names
        .iter()
        .position(|name| name == "adapter::info")
        .unwrap();
    assert!(info > ready, "{names:?}");
    assert_eq!(run.sealed_boundary(), Some(SealBoundary::Jail));
    assert_eq!(run.vm_unavailable().as_deref(), Some(DOOR_REASON));
    let ((), lines) =
        crate::report::capture_daemon_lines(run.stop(SealRevokeReason::Stop, Duration::ZERO)).await;
    assert!(
        !lines
            .iter()
            .any(|line| line.contains("sealed run in a jail")),
        "the answer gave the warning already: {lines:?}"
    );
    assert_eq!(run.vm_unavailable(), None);

    let fake = with_boundary(SealBoundary::Vm, Some(DOOR_REASON));
    let run = start_on(&fake, true).await;
    tokio::time::sleep(TICK * 2).await;
    assert_eq!(fake.count("adapter::info"), 0);
    assert_eq!(run.vm_unavailable(), None);
    run.stop(SealRevokeReason::Stop, Duration::ZERO).await;
}

/// A slow `adapter::info` does not hold the start: the run is ready and its evidence flows while
/// Compose waits for the reason, and the reason comes after.
#[tokio::test]
async fn a_slow_adapter_info_does_not_hold_the_run() {
    let fake = Fake::timed(
        |name, payload, _| match name {
            WORKER_START_SEALED => Some(Ok(json!({
                "run": {"vm_id": "vm-1", "instance": 1, "seal_id": payload["seal"]["seal_id"]},
                "boundary": "jail",
            }))),
            "adapter::info" => Some(Ok(json!({
                "adapter": "sandbox-libkrun", "adapter_version": "0.6.0",
                "contract": {"major": 1, "minor": 8}, "features": [FEATURE_WORKER_SEAL],
                "seal_vm_unavailable": "missing KVM device",
            }))),
            _ => None,
        },
        |name, _, _| {
            if name == "adapter::info" {
                TICK * 4
            } else {
                Duration::ZERO
            }
        },
    );
    let run = SealedRun::start(fake.clone(), sealed_start(), same_package)
        .await
        .unwrap();
    assert_eq!(
        run.vm_unavailable(),
        None,
        "the start waited for the reason"
    );
    until(|| fake.count(SEAL_EVENTS) >= 1).await;
    until(|| run.vm_unavailable().is_some()).await;
    assert_eq!(run.vm_unavailable().as_deref(), Some("missing KVM device"));
    run.stop(SealRevokeReason::Stop, Duration::ZERO).await;
}

/// A stop before the adapter answered ends the ask without waiting on it, and still gives the
/// warning, once, with no reason from the adapter: a run in a jail on a host that runs VMs always
/// has its warning.
#[tokio::test]
async fn a_stop_before_the_answer_still_warns_once() {
    let fake = Fake::timed(
        |name, payload, _| match name {
            WORKER_START_SEALED => Some(Ok(json!({
                "run": {"vm_id": "vm-1", "instance": 1, "seal_id": payload["seal"]["seal_id"]},
                "boundary": "jail",
            }))),
            _ => None,
        },
        |name, _, _| {
            if name == "adapter::info" {
                Duration::from_secs(600)
            } else {
                Duration::ZERO
            }
        },
    );
    let mut start = sealed_start();
    start.host_runs_vms = true;
    let ((), lines) = crate::report::capture_daemon_lines(async {
        let run = SealedRun::start(fake.clone(), start, same_package)
            .await
            .unwrap();
        tokio::time::timeout(
            Duration::from_secs(5),
            run.stop(SealRevokeReason::Stop, Duration::ZERO),
        )
        .await
        .expect("the stop does not wait on the ask");
        run.stop(SealRevokeReason::Stop, Duration::ZERO).await;
        assert_eq!(run.vm_unavailable(), None);
    })
    .await;
    let warnings: Vec<_> = lines
        .iter()
        .filter(|line| line.contains("sealed run in a jail"))
        .collect();
    assert_eq!(
        warnings,
        [&format!(
            "api: sealed run in a jail, not in a VM, on a host that runs VMs: \
             {STOPPED_BEFORE_THE_REASON}; a jail shares the host's kernel, a weaker boundary \
             than a VM"
        )]
    );
}

/// An adapter that has not registered `adapter::info` yet when the run is ready gives its reason
/// once it registers it.
#[tokio::test]
async fn the_reason_waits_for_a_late_adapter_info() {
    let fake = Fake::with(|name, _, seen| match name {
        "adapter::info" if seen < 3 => Some(refused("function_not_found", false).unwrap()),
        "adapter::info" => Some(Ok(json!({
            "adapter": "sandbox-libkrun", "adapter_version": "0.6.0",
            "contract": {"major": 1, "minor": 8}, "features": [FEATURE_WORKER_SEAL],
            "seal_vm_unavailable": DOOR_REASON,
        }))),
        _ => None,
    });
    let (why, _) =
        crate::report::capture_daemon_lines(why_not_vm(fake.as_ref(), "api", false)).await;
    assert_eq!(why, DOOR_REASON);
    assert_eq!(fake.count("adapter::info"), 4);
}

/// On a host that runs VMs, the reason comes with a warning in the daemon's log; on a host with no
/// KVM the jail is the boundary a sealed run is meant to have: the reason, no warning.
#[tokio::test]
async fn the_reason_warns_only_on_a_host_that_runs_vms() {
    let fake = with_boundary(SealBoundary::Jail, Some(DOOR_REASON));
    let (why, lines) =
        crate::report::capture_daemon_lines(why_not_vm(fake.as_ref(), "api", true)).await;
    assert_eq!(why, DOOR_REASON);
    assert_eq!(
        lines,
        [format!(
            "api: sealed run in a jail, not in a VM, on a host that runs VMs: {DOOR_REASON}; a \
             jail shares the host's kernel, a weaker boundary than a VM"
        )]
    );
    let fake = with_boundary(SealBoundary::Jail, Some("missing KVM device"));
    let (why, lines) =
        crate::report::capture_daemon_lines(why_not_vm(fake.as_ref(), "api", false)).await;
    assert_eq!(why, "missing KVM device");
    assert!(lines.is_empty(), "{lines:?}");
}

/// An adapter that gives no reason (one before the field), or does not answer, still gets the
/// warning, which says so; every reason is bounded and on one line, as a refusal's reasons are.
#[tokio::test]
async fn a_silent_adapter_still_warns_and_every_reason_is_bounded() {
    let older = with_boundary(SealBoundary::Jail, None);
    let (why, lines) =
        crate::report::capture_daemon_lines(why_not_vm(older.as_ref(), "api", true)).await;
    assert_eq!(
        why,
        "the sandbox adapter sandbox-libkrun 0.6.0 gave no reason"
    );
    assert!(lines[0].contains(&why), "{lines:?}");

    let silent = Fake::with(|name, _, _| {
        (name == "adapter::info").then(|| refused("timeout", true).unwrap())
    });
    let (why, lines) =
        crate::report::capture_daemon_lines(why_not_vm(silent.as_ref(), "api", true)).await;
    assert!(
        why.starts_with("the adapter did not say: adapter::info failed"),
        "{why}"
    );
    assert!(lines[0].contains(&why), "{lines:?}");

    let long: &'static str =
        Box::leak(format!("door\nsays {}", "x".repeat(2 * MAX_REASON_CHARS)).into_boxed_str());
    let fake = with_boundary(SealBoundary::Jail, Some(long));
    let why = why_not_vm(fake.as_ref(), "api", false).await;
    assert!(!why.contains('\n'), "{why}");
    assert_eq!(why.chars().count(), MAX_REASON_CHARS + 1, "{why}");
    assert!(why.ends_with('…'), "{why}");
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

/// No answer to `arm` does not say the seal is not armed: its exact seal id is revoked, so the
/// next start is not `FX_SEAL_BUSY` until the arm expires.
#[tokio::test]
async fn an_arm_without_an_answer_revokes_its_seal_id() {
    let fake = Fake::with(|name, _, _| {
        (name == SEAL_ARM).then(|| refused("not connected", true).unwrap())
    });
    let refusal = SealedRun::start(fake.clone(), sealed_start(), same_package)
        .await
        .err()
        .unwrap();
    assert_eq!(refusal.code, CONTROL, "{refusal:?}");
    assert_eq!(fake.names(), [SEAL_ARM, SEAL_REVOKE]);
    let armed = &fake.payloads(SEAL_ARM)[0]["seal_id"];
    assert!(armed.is_string(), "{armed:?}");
    assert_eq!(&fake.payloads(SEAL_REVOKE)[0]["seal_id"], armed);
    assert_eq!(revoke_reasons(&fake), [json!("failed")]);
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

/// A receipt for another seal names no boot of this one: the boot is unknown, so no `post_run`
/// runs. The run it names may be another worker's, so nothing is stopped.
#[tokio::test]
async fn a_receipt_for_another_seal_id_is_an_unknown_boot() {
    let fake = Fake::with(|name, _, _| {
        (name == WORKER_START_SEALED).then(|| {
            Ok(json!({"run": {"vm_id": "vm-1", "instance": 1, "seal_id": "f".repeat(32)}, "boundary": "vm"}))
        })
    });
    let control = crate::shutdown::ShutdownController::default();
    let Err(StartError::BootUnknown(refusal)) = start_until(&fake, &control).await else {
        panic!("an unknown boot");
    };
    assert_eq!(refusal.code, RECEIPT, "{refusal:?}");
    assert_eq!(fake.names(), [SEAL_ARM, WORKER_START_SEALED, SEAL_REVOKE]);
}

#[tokio::test]
async fn a_receipt_for_another_seal_id_stops_nothing_and_revokes_failed() {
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
    assert_eq!(fake.names(), [SEAL_ARM, WORKER_START_SEALED, SEAL_REVOKE]);
    assert_eq!(revoke_reasons(&fake), [json!("failed")]);
}

#[tokio::test]
async fn a_failed_start_whose_stop_is_not_confirmed_is_stop_unconfirmed() {
    let fake = Fake::with(|name, _, _| match name {
        SEAL_READY => refused("FX_SEAL_INVALID", false),
        WORKER_STOP => refused("S500", false),
        _ => None,
    });
    let refusal = SealedRun::start(fake.clone(), sealed_start(), same_package)
        .await
        .err()
        .unwrap();
    // A run that may still run is never started again by a restart policy.
    assert_eq!(refusal.code, STOP_UNCONFIRMED);
    assert!(refusal.reason.contains("FX_SEAL_INVALID"), "{refusal:?}");
    assert!(super::super::checks::PERMANENT.contains(&refusal.code));
    assert_eq!(
        fake.names(),
        [
            SEAL_ARM,
            WORKER_START_SEALED,
            SEAL_READY,
            SEAL_REVOKE,
            WORKER_STOP
        ]
    );
}

/// No answer to `worker::start-sealed` says nothing of the boot: the seal is revoked, and the
/// adapter's lease stops a boot that did start. The boot is unknown, so no `post_run` runs.
#[tokio::test]
async fn a_sealed_start_without_an_answer_revokes_and_does_not_say_no_code_ran() {
    let fake = Fake::with(|name, _, _| {
        (name == WORKER_START_SEALED).then(|| refused("not connected", true).unwrap())
    });
    let control = crate::shutdown::ShutdownController::default();
    let Err(StartError::BootUnknown(refusal)) = start_until(&fake, &control).await else {
        panic!("an unknown boot");
    };
    assert_eq!(refusal.code, START_REFUSED);
    assert!(!super::super::checks::PERMANENT.contains(&refusal.code));
    assert!(
        !refusal.reason.contains("no worker code ran"),
        "{refusal:?}"
    );
    assert!(refusal.reason.contains("lease"), "{refusal:?}");
    assert_eq!(fake.names(), [SEAL_ARM, WORKER_START_SEALED, SEAL_REVOKE]);
    assert_eq!(revoke_reasons(&fake), [json!("failed")]);
}

/// The start and then `ready` end inside the engine's arm deadline, so a slow boot fails at the
/// start, never at `ready` after the engine dropped the armed seal.
#[test]
fn the_start_budget_and_ready_end_before_the_arm_deadline() {
    let deadline = Duration::from_millis(iii_sandbox_contract::SEAL_ARM_DEADLINE_MS);
    assert!(START_TIMEOUT + CALL_TIMEOUT < deadline);
}

/// A package change stops the run before the engine binds it. The adapter's events of the boot
/// hold no refusal: the start keeps its code and is retried.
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
    assert!(!super::super::checks::PERMANENT.contains(&refusal.code));
    assert_eq!(
        fake.names(),
        [
            SEAL_ARM,
            WORKER_START_SEALED,
            SEAL_REVOKE,
            WORKER_STOP,
            WORKER_SEAL_EVENTS
        ]
    );
    assert_eq!(fake.payloads(WORKER_SEAL_EVENTS)[0]["after"], 0);
    assert_eq!(fake.count(SEAL_READY), 0);
}

/// The events of a boot the engine never bound: two seen, one dropped.
fn refusals_before_bind(payload: &Value) -> Option<Result<Value, CallError>> {
    Some(Ok(json!({
        "run": payload["run"],
        "events": [
            {"sequence": 1, "at_ms": 5, "host": "203.0.113.9", "port": 443},
            {"sequence": 2, "at_ms": 6, "host": "198.51.100.7", "port": 5432},
        ],
        "next": 3,
        "dropped": 1,
    })))
}

/// A refusal of a boot the engine never bound has no breach to go to: the start fails for good
/// with EVIDENCE_UNDELIVERED, and its reason keeps the count, the first refusal and the code
/// the start had.
#[tokio::test]
async fn a_refusal_before_the_run_was_bound_is_evidence_undelivered() {
    let fake = Fake::with(|name, payload, _| {
        (name == WORKER_SEAL_EVENTS)
            .then(|| refusals_before_bind(payload))
            .flatten()
    });
    let refusal = SealedRun::start(fake.clone(), sealed_start(), || {
        Ok(ContentDigest::try_from(OTHER.to_string()).unwrap())
    })
    .await
    .err()
    .unwrap();
    assert_eq!(refusal.code, EVIDENCE_UNDELIVERED, "{refusal:?}");
    assert!(super::super::checks::PERMANENT.contains(&refusal.code));
    for part in [
        "3 refusals before the run was bound",
        "203.0.113.9:443",
        PACKAGE_CHANGED,
    ] {
        assert!(refusal.reason.contains(part), "{part} in {refusal:?}");
    }
    assert_eq!(
        fake.count(SEAL_EVENTS),
        0,
        "the engine has no run for a page"
    );
}

/// Before `ready`, a read of the boot's events that fails keeps the start's own failure, and an
/// interrupted start whose boot saw a refusal stays on record, not as an interrupt.
#[tokio::test]
async fn the_boot_events_before_bind_keep_or_record_the_failure() {
    let fake = Fake::with(|name, _, _| {
        (name == WORKER_SEAL_EVENTS).then(|| refused("S504", false).unwrap())
    });
    let refusal = SealedRun::start(fake.clone(), sealed_start(), || {
        Ok(ContentDigest::try_from(OTHER.to_string()).unwrap())
    })
    .await
    .err()
    .unwrap();
    assert_eq!(refusal.code, PACKAGE_CHANGED, "{refusal:?}");

    let control = crate::shutdown::ShutdownController::default();
    let interrupt = interrupt_at(WORKER_START_SEALED, &control);
    let fake = Fake::with(move |name, payload, seen| {
        if name == WORKER_SEAL_EVENTS {
            return refusals_before_bind(payload);
        }
        interrupt(name, payload, seen)
    });
    let Err(StartError::Refused(refusal)) = start_until(&fake, &control).await else {
        panic!("a refused start");
    };
    assert_eq!(refusal.code, EVIDENCE_UNDELIVERED, "{refusal:?}");
    assert!(refusal.reason.contains("interrupted"), "{refusal:?}");
}

/// `ready` without an answer: the engine may hold the run. After the confirmed stop the final
/// page goes to the engine; taken, the start keeps the ready error.
#[tokio::test]
async fn a_ready_without_an_answer_sends_the_final_page_after_the_stop() {
    let fake = Fake::with(|name, _, _| (name == SEAL_READY).then(|| refused("S0", true).unwrap()));
    let refusal = SealedRun::start(fake.clone(), sealed_start(), same_package)
        .await
        .err()
        .unwrap();
    assert_eq!(refusal.code, CONTROL, "{refusal:?}");
    assert_eq!(
        fake.names(),
        [
            SEAL_ARM,
            WORKER_START_SEALED,
            SEAL_READY,
            SEAL_REVOKE,
            WORKER_STOP,
            WORKER_SEAL_EVENTS,
            SEAL_EVENTS
        ]
    );
    let page = &fake.payloads(SEAL_EVENTS)[0];
    assert_eq!(
        (page["after"].clone(), page["final"].clone()),
        (json!(0), json!(true))
    );
}

/// A final page the engine does not take, after a `ready` that failed: EVIDENCE_UNDELIVERED with
/// the ready error as its cause, or FX_BREACH_NOT_PERSISTED as at the end of a run.
#[tokio::test]
async fn a_final_page_not_taken_after_a_failed_ready_is_a_failure_for_good() {
    for (answer, code) in [
        ("FX_SEAL_UNBOUND", EVIDENCE_UNDELIVERED),
        ("FX_BREACH_NOT_PERSISTED", BREACH_NOT_PERSISTED),
    ] {
        let fake = Fake::with(move |name, _, _| match name {
            SEAL_READY => refused("FX_SEAL_INVALID", false),
            SEAL_EVENTS => refused(answer, false),
            _ => None,
        });
        let refusal = SealedRun::start(fake.clone(), sealed_start(), same_package)
            .await
            .err()
            .unwrap();
        assert_eq!(refusal.code, code, "{refusal:?}");
        assert!(refusal.reason.contains("FX_SEAL_INVALID"), "{refusal:?}");
        assert!(super::super::checks::PERMANENT.contains(&refusal.code));
        // The engine answers FX_BREACH_NOT_PERSISTED for a page it refused too: the reason does
        // not say that it took the page.
        assert!(!refusal.reason.contains("took"), "{refusal:?}");
    }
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
    assert_eq!(
        run.failure().map(|failure| failure.code),
        Some(WORKLOAD_EXITED)
    );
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

/// What a run whose guest reports `state` with `exit_code` and `signal` from its second status
/// on ends with, once its pages reached the engine.
async fn own_end(state: &'static str, exit_code: Value, signal: Value) -> (SealedRun, Arc<Fake>) {
    let fake = Fake::with(move |name, payload, seen| {
        (name == WORKER_STATUS && seen >= 1).then(|| {
            Ok(json!({
                "vm_id": payload["vm_id"], "instance": payload["instance"], "state": state,
                "exit_code": exit_code, "signal": signal, "started_at_ms": 1, "ended_at_ms": 2,
            }))
        })
    });
    let run = started(&fake).await;
    until(|| matches!(run.poll(), Outcome::Exited(_))).await;
    (run, fake)
}

/// Smoke case 46: a workload that ends by itself with a code that is not 0, once the adapter
/// gave its final page and the engine took every page, fails with its own code, never
/// `FX_SEAL_LOST`. `restart` applies to it. Exit 0, and a run the adapter stopped, have none.
#[tokio::test]
async fn a_workload_that_ends_by_itself_fails_with_its_own_code() {
    let code = |code: i64| (json!(code), json!(null));
    let signal = |signal: i64| (json!(null), json!(signal));
    for ((exit_code, signal), reason) in [
        (code(3), "the sealed workload exited with code 3"),
        (code(1), "the sealed workload exited with code 1"),
        (
            code(137),
            "the sealed workload exited with code 137 (128 + signal 9)",
        ),
        (
            code(134),
            "the sealed workload exited with code 134 (128 + signal 6)",
        ),
        (code(255), "the sealed workload exited with code 255"),
        // The code of its exit status, as `vm_exit` keeps it.
        #[cfg(unix)]
        (code(-1), "the sealed workload exited with code 255"),
        #[cfg(unix)]
        (code(259), "the sealed workload exited with code 3"),
        (signal(9), "the sealed run was ended by signal 9"),
        (signal(200), "the sealed run ended with no exit code"),
        (
            (json!(null), json!(null)),
            "the sealed run ended with no exit code",
        ),
    ] {
        let (run, fake) = own_end("exited", exit_code.clone(), signal).await;
        let failure = run
            .failure()
            .unwrap_or_else(|| panic!("{exit_code}: no failure"));
        assert_eq!(
            (failure.code, failure.reason.as_str()),
            (WORKLOAD_EXITED, reason)
        );
        assert!(!super::super::checks::PERMANENT.contains(&failure.code));
        let Outcome::Exited(status) = run.poll() else {
            unreachable!()
        };
        assert!(!status.success(), "{exit_code}");
        // Every page first: the code comes after the final page.
        assert_eq!(revoke_reasons(&fake), [json!("stop")]);
        assert!(is_final(fake.payloads(SEAL_EVENTS).last().unwrap()));
    }
    #[cfg(unix)]
    let success = [json!(0), json!(256)];
    #[cfg(not(unix))]
    let success = [json!(0)];
    for exit_code in success {
        let (run, _) = own_end("exited", exit_code, json!(null)).await;
        assert_eq!(run.failure(), None);
        let Outcome::Exited(status) = run.poll() else {
            unreachable!()
        };
        assert!(status.success());
    }
    // Stopped by the adapter, not the workload's own end: no code of its own.
    let (run, _) = own_end("stopped", json!(1), json!(null)).await;
    assert_eq!(run.failure(), None);
}

/// What a run whose adapter reports an exit with `end_reason` from its second status on ends
/// with, once its pages reached the engine.
async fn typed_end(exit_code: Value, end_reason: Value) -> (SealedRun, Arc<Fake>) {
    let fake = Fake::with(move |name, payload, seen| {
        (name == WORKER_STATUS && seen >= 1).then(|| {
            Ok(json!({
                "vm_id": payload["vm_id"], "instance": payload["instance"], "state": "exited",
                "exit_code": exit_code, "signal": null, "started_at_ms": 1, "ended_at_ms": 2,
                "end_reason": end_reason,
            }))
        })
    });
    let run = started(&fake).await;
    until(|| matches!(run.poll(), Outcome::Exited(_))).await;
    (run, fake)
}

/// Smoke case a41: the macOS memory watchdog ends the run, and the adapter's status says so.
/// The run fails with the watchdog's code and text, not a plain `code 1`. `restart` applies.
#[tokio::test]
async fn an_end_the_adapter_names_fails_with_its_code() {
    let text = "the sealed VM used 800 MiB of host memory, over its limit of 768 MiB \
                (memory_mb + 256 MiB): the macOS memory watchdog ended it";
    let (run, fake) = typed_end(
        json!(1),
        json!({"code": "FX_SEAL_MEMORY_LIMIT", "message": text}),
    )
    .await;
    let failure = run.failure().expect("a failure");
    assert_eq!(
        (failure.code, failure.reason.as_str()),
        ("FX_SEAL_MEMORY_LIMIT", text)
    );
    assert!(!super::super::checks::PERMANENT.contains(&failure.code));
    let Outcome::Exited(status) = run.poll() else {
        unreachable!()
    };
    assert_eq!(status.code(), Some(1));
    assert!(is_final(fake.payloads(SEAL_EVENTS).last().unwrap()));

    // A code this Compose does not know keeps the exit's own code, and adds the adapter's.
    let (run, _) = typed_end(
        json!(1),
        json!({"code": "FX_SEAL_SOMETHING_NEW", "message": "a later end"}),
    )
    .await;
    let failure = run.failure().expect("a failure");
    assert_eq!(
        (failure.code, failure.reason.as_str()),
        (
            WORKLOAD_EXITED,
            "the sealed workload exited with code 1; the adapter ended it: \
             FX_SEAL_SOMETHING_NEW: a later end"
        )
    );

    // The adapter's text is one line, with no control character, and bounded.
    let (run, _) = typed_end(
        json!(1),
        json!({"code": "FX_SEAL_MEMORY_LIMIT", "message": format!("a\x1b[31m{}\nb", "x".repeat(400))}),
    )
    .await;
    let failure = run.failure().expect("a failure");
    assert_eq!(failure.code, "FX_SEAL_MEMORY_LIMIT");
    assert_eq!(
        failure.reason,
        format!("a [31m{}...", "x".repeat(super::END_TEXT_MAX - 9))
    );
    assert_eq!(failure.reason.chars().count(), super::END_TEXT_MAX);

    // An unknown code with no text names the code alone.
    let (run, _) = typed_end(
        json!(1),
        json!({"code": "FX_SEAL_SOMETHING_NEW", "message": ""}),
    )
    .await;
    assert_eq!(
        run.failure().expect("a failure").reason,
        "the sealed workload exited with code 1; the adapter ended it: FX_SEAL_SOMETHING_NEW"
    );

    // An older adapter sends no end reason: the exit's code, as before.
    let (run, _) = typed_end(json!(1), json!(null)).await;
    let failure = run.failure().expect("a failure");
    assert_eq!(
        (failure.code, failure.reason.as_str()),
        (WORKLOAD_EXITED, "the sealed workload exited with code 1")
    );
}

/// Smoke case 46 on an adapter that cannot prove the run's last events (no end record, an
/// expired page, a restart): the page call fails, and the run is `FX_SEAL_LOST`, whatever its
/// exit code.
#[tokio::test]
async fn a_workload_end_without_its_final_page_is_lost() {
    let ended = Arc::new(AtomicBool::new(false));
    let fake = Fake::with(move |name, payload, seen| match name {
        WORKER_SEAL_EVENTS if seen >= 1 => {
            ended.store(true, Ordering::SeqCst);
            refused("S300", false)
        }
        WORKER_STATUS | WORKER_STOP if ended.load(Ordering::SeqCst) => Some(Ok(json!({
            "vm_id": payload["vm_id"], "instance": payload["instance"], "state": "exited",
            "exit_code": 3, "signal": null, "started_at_ms": 1, "ended_at_ms": 2,
        }))),
        _ => None,
    });
    let run = started(&fake).await;
    until(|| matches!(run.poll(), Outcome::Exited(_))).await;
    let failure = run.failure().expect("a failure");
    assert_eq!(failure.code, LOST, "{failure:?}");
    assert!(failure.reason.contains("S300"), "{failure:?}");
    assert_eq!(revoke_reasons(&fake), [json!("lost")]);
}

/// A refusal in the last pages of a workload that ends by itself reaches the engine before the
/// run ends: on the catch-up page read after its end, or on the final page after the revoke.
/// The code of the workload never hides the engine's answer: a breach it did not persist wins.
#[tokio::test]
async fn a_breach_in_the_last_pages_of_a_workload_end_is_relayed_first() {
    let event = |sequence: u64| SealEvent {
        sequence: std::num::NonZeroU64::new(sequence).unwrap(),
        at_ms: 5,
        host: SealHost::try_from("blocked.example".to_string()).unwrap(),
        port: NonZeroU16::new(443).unwrap(),
    };
    for (on_final, persisted) in [(false, true), (false, false), (true, true), (true, false)] {
        let exited = Arc::new(AtomicBool::new(false));
        let revoked = Arc::new(AtomicBool::new(false));
        let (status_seen, revoke_seen) = (exited.clone(), revoked.clone());
        let fake = Fake::with(move |name, payload, seen| match name {
            // The refusal is on the catch-up page, or only on the final page.
            WORKER_SEAL_EVENTS
                if payload["after"] == json!(0)
                    && status_seen.load(Ordering::SeqCst)
                    && on_final == revoke_seen.load(Ordering::SeqCst) =>
            {
                Some(Ok(json!({
                    "run": payload["run"], "events": [event(1)], "next": 1, "dropped": 0,
                })))
            }
            WORKER_STATUS if seen >= 1 => {
                exited.store(true, Ordering::SeqCst);
                Some(Ok(json!({
                    "vm_id": payload["vm_id"], "instance": payload["instance"], "state": "exited",
                    "exit_code": 3, "signal": null, "started_at_ms": 1, "ended_at_ms": 2,
                })))
            }
            SEAL_REVOKE => {
                revoked.store(true, Ordering::SeqCst);
                None
            }
            SEAL_EVENTS if !persisted && payload["page"]["events"] != json!([]) => {
                refused(BREACH_NOT_PERSISTED, false)
            }
            _ => None,
        });
        let run = started(&fake).await;
        until(|| matches!(run.poll(), Outcome::Exited(_))).await;
        let case = format!("final {on_final}, persisted {persisted}");
        let pages = fake.payloads(SEAL_EVENTS);
        let carried: Vec<_> = pages
            .iter()
            .filter(|page| page["page"]["events"] != json!([]))
            .collect();
        assert_eq!(carried.len(), 1, "{case}: {pages:?}");
        assert_eq!(
            carried[0]["page"]["events"][0]["host"],
            json!("blocked.example")
        );
        assert_eq!(is_final(carried[0]), on_final, "{case}");
        // The run's own end: nothing stopped it, and its revoke is a stop.
        assert_eq!(fake.count(WORKER_STOP), 0, "{case}");
        assert_eq!(revoke_reasons(&fake), [json!("stop")], "{case}");
        let failure = run.failure().expect("a failure");
        let want = if persisted {
            WORKLOAD_EXITED
        } else {
            BREACH_NOT_PERSISTED
        };
        assert_eq!(failure.code, want, "{case}: {failure:?}");
    }
}

/// A run whose guest exits with `exit_code` and whose catch-up page gets no answer in time: the
/// final page holds the run's `dropped` lost events.
async fn final_page_end(exit_code: i64, dropped: u64) -> (SealedRun, Arc<Fake>) {
    let exited = Arc::new(AtomicBool::new(false));
    let revoked = Arc::new(AtomicBool::new(false));
    let (status_seen, revoke_seen) = (exited.clone(), revoked.clone());
    let fake = Fake::with(move |name, payload, seen| match name {
        // The catch-up page gets no answer; the final page holds the loss.
        WORKER_SEAL_EVENTS if status_seen.load(Ordering::SeqCst) => {
            Some(if revoke_seen.load(Ordering::SeqCst) {
                Ok(
                    json!({"run": payload["run"], "events": [], "next": dropped, "dropped": dropped}),
                )
            } else {
                Err(CallError {
                    code: None,
                    message: "timed out".into(),
                    transient: true,
                })
            })
        }
        WORKER_STATUS if seen >= 1 => {
            exited.store(true, Ordering::SeqCst);
            Some(Ok(json!({
                "vm_id": payload["vm_id"], "instance": payload["instance"], "state": "exited",
                "exit_code": exit_code, "signal": null, "started_at_ms": 1, "ended_at_ms": 2,
            })))
        }
        SEAL_REVOKE => {
            revoked.store(true, Ordering::SeqCst);
            None
        }
        _ => None,
    });
    let run = started(&fake).await;
    until(|| matches!(run.poll(), Outcome::Exited(_))).await;
    let pages = fake.payloads(SEAL_EVENTS);
    assert!(
        pages
            .iter()
            .any(|page| is_final(page) && page["page"]["dropped"] == json!(dropped)),
        "{pages:?}"
    );
    (run, fake)
}

/// A last page that says the adapter lost events of the run (`dropped`), here the final page
/// after a catch-up page with no answer in time, leaves its evidence incomplete: the run is
/// `FX_SEAL_INVALID`, with the workload's code in its reason, never `FX_SEAL_WORKLOAD_EXITED`.
#[tokio::test]
async fn a_workload_end_with_lost_events_is_invalid() {
    let (run, _) = final_page_end(3, 1).await;
    let failure = run.failure().expect("a failure");
    assert_eq!(failure.code, "FX_SEAL_INVALID", "{failure:?}");
    assert!(
        failure
            .reason
            .ends_with("the sealed workload exited with code 3"),
        "{failure:?}"
    );
}

/// Exit 0 does not hide lost events: a drop seen only on the final page still makes the run
/// `FX_SEAL_INVALID`. With no drop, exit 0 stays clean.
#[tokio::test]
async fn an_exit_0_with_lost_events_on_the_final_page_is_invalid() {
    let (run, _) = final_page_end(0, 1).await;
    let failure = run.failure().expect("a failure");
    assert_eq!(failure.code, "FX_SEAL_INVALID", "{failure:?}");
    let Outcome::Exited(status) = run.poll() else {
        unreachable!()
    };
    assert!(status.success());

    let (run, _) = final_page_end(0, 0).await;
    assert_eq!(run.failure(), None);
}

/// A stop whose final page holds lost events is `FX_SEAL_INVALID` too: its evidence is not whole.
#[tokio::test]
async fn a_stop_with_lost_events_on_the_final_page_is_invalid() {
    let stopped = Arc::new(AtomicBool::new(false));
    let stop_seen = stopped.clone();
    let fake = Fake::with(move |name, payload, _| match name {
        WORKER_STOP => {
            stopped.store(true, Ordering::SeqCst);
            None
        }
        WORKER_SEAL_EVENTS if stop_seen.load(Ordering::SeqCst) => {
            let next = payload["after"].as_u64().unwrap() + 1;
            Some(Ok(
                json!({"run": payload["run"], "events": [], "next": next, "dropped": 1}),
            ))
        }
        _ => None,
    });
    let run = started(&fake).await;
    run.stop(SealRevokeReason::Stop, Duration::ZERO).await;
    let last = fake.payloads(SEAL_EVENTS).pop().unwrap();
    assert!(
        is_final(&last) && last["page"]["dropped"] == json!(1),
        "{last:?}"
    );
    let failure = run.failure().expect("a failure");
    assert_eq!(failure.code, "FX_SEAL_INVALID", "{failure:?}");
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

/// The engine took a page and moved its cursor before the breach table write failed: the next
/// page starts at that cursor, so the one after the revoke is not refused as a gap.
#[tokio::test]
async fn a_page_the_engine_took_but_did_not_persist_moves_the_cursor() {
    let event = |sequence: u64| SealEvent {
        sequence: std::num::NonZeroU64::new(sequence).unwrap(),
        at_ms: 5,
        host: SealHost::try_from("blocked.example".to_string()).unwrap(),
        port: NonZeroU16::new(443).unwrap(),
    };
    let fake = Fake::with(move |name, payload, seen| match name {
        WORKER_SEAL_EVENTS if seen == 0 => Some(Ok(json!({
            "run": payload["run"], "events": [event(1), event(2)], "next": 2, "dropped": 0,
        }))),
        SEAL_EVENTS if seen == 0 => refused(BREACH_NOT_PERSISTED, false),
        _ => None,
    });
    let run = started(&fake).await;
    until(|| matches!(run.poll(), Outcome::Exited(_))).await;
    assert_eq!(run.failure().unwrap().code, BREACH_NOT_PERSISTED);
    let relayed = fake.payloads(SEAL_EVENTS);
    assert!(relayed.len() >= 3, "{relayed:?}");
    assert_eq!(relayed[0]["after"], json!(0));
    for page in &relayed[1..] {
        assert_eq!(page["after"], json!(2), "{relayed:?}");
    }
    assert_eq!(relayed.last().unwrap()["final"], json!(true));
}

/// A sealed `worker::stop` takes the adapter's own bound (revoke, reap, drain), whatever the
/// grace: a stop with grace 0 that takes 14 s is confirmed.
#[tokio::test(start_paused = true)]
async fn a_sealed_stop_waits_for_the_adapter_bound_whatever_the_grace() {
    let fake = Fake::timed(
        |_, _, _| None,
        |name, _, _| {
            if name == WORKER_STOP {
                Duration::from_secs(14)
            } else {
                Duration::ZERO
            }
        },
    );
    let run = started(&fake).await;
    run.stop(SealRevokeReason::Stop, Duration::ZERO).await;
    assert!(!run.stop_unconfirmed(), "{:?}", run.failure());
    assert_eq!(fake.payloads(WORKER_STOP)[0]["grace_ms"], json!(0));
    let pages = fake.payloads(SEAL_EVENTS);
    assert_eq!(pages.last().unwrap()["final"], json!(true));
}

/// A page call that runs out of its budget says nothing of the run: the next poll asks again
/// from the same cursor, and the run goes on.
#[tokio::test(start_paused = true)]
async fn a_page_call_that_times_out_is_asked_again_and_never_loses_the_run() {
    let fake = Fake::timed(
        |_, _, _| None,
        |name, seen, _| {
            if name == WORKER_SEAL_EVENTS && seen == 1 {
                Duration::from_secs(11)
            } else {
                Duration::ZERO
            }
        },
    );
    let run = started(&fake).await;
    until_within(Duration::from_secs(60), || {
        fake.count(WORKER_SEAL_EVENTS) >= 3
    })
    .await;
    let asked = fake.payloads(WORKER_SEAL_EVENTS);
    assert_eq!(asked[2]["after"], asked[1]["after"]);
    assert!(matches!(run.poll(), Outcome::Running));
    assert!(revoke_reasons(&fake).is_empty());
    assert!(run.failure().is_none());
    run.stop(SealRevokeReason::Stop, Duration::ZERO).await;
}

/// After a confirmed stop the adapter answers the final page only after the reap, up to 30 s:
/// the final page waits for it.
#[tokio::test(start_paused = true)]
async fn the_final_page_waits_for_the_adapter_reap() {
    let fake = Fake::timed(
        |_, _, _| None,
        |name, _, stopped| {
            if name == WORKER_SEAL_EVENTS && stopped {
                Duration::from_secs(29)
            } else {
                Duration::ZERO
            }
        },
    );
    let run = started(&fake).await;
    run.stop(SealRevokeReason::Stop, Duration::ZERO).await;
    let pages = fake.payloads(SEAL_EVENTS);
    assert_eq!(pages.last().unwrap()["final"], json!(true), "{pages:?}");
}

/// What a refused or ended run reports, and the daemon logs, never holds the run token or the
/// seal JSON.
#[tokio::test]
async fn refusals_never_hold_the_run_token_or_the_seal_json() {
    let token = "ab".repeat(32);
    let receipt = || {
        Some(Ok(
            json!({"run": {"vm_id": "vm-1", "instance": 1, "seal_id": "f".repeat(32)}, "boundary": "vm"}),
        ))
    };
    let fakes = [
        Fake::with(|name, _, _| {
            (name == WORKER_START_SEALED).then(|| refused("S305", false).unwrap())
        }),
        Fake::with(|name, _, _| {
            (name == WORKER_START_SEALED).then(|| refused("S0", true).unwrap())
        }),
        Fake::with(move |name, _, _| {
            if name == WORKER_START_SEALED {
                receipt()
            } else {
                None
            }
        }),
        Fake::with(|name, _, _| {
            (name == SEAL_READY).then(|| refused("FX_SEAL_INVALID", false).unwrap())
        }),
    ];
    let mut reasons = Vec::new();
    for fake in fakes {
        let refusal = SealedRun::start(fake.clone(), sealed_start(), same_package)
            .await
            .err()
            .unwrap();
        reasons.push(refusal.reason);
    }
    let lost = Fake::with(|name, _, _| {
        (name == WORKER_SEAL_EVENTS).then(|| refused("S504", false).unwrap())
    });
    let run = started(&lost).await;
    until(|| matches!(run.poll(), Outcome::Exited(_))).await;
    reasons.push(run.failure().unwrap().reason);
    for reason in reasons {
        assert!(!reason.contains(&token), "{reason}");
        for json in [
            "host_path",
            "guest_path",
            "\"network\"",
            "\"mounts\"",
            "/srv/app",
        ] {
            assert!(!reason.contains(json), "{reason}");
        }
    }
}

/// A reply to `worker::start-sealed` that does not read is no refusal: the boot may run. The run
/// it names, when that run is ours, is stopped; the refusal never says no worker code ran.
#[tokio::test]
async fn an_unreadable_receipt_is_not_a_refused_start() {
    let named = Fake::with(|name, payload, _| {
        (name == WORKER_START_SEALED).then(|| {
            Ok(json!({
                "run": {"vm_id": "vm-1", "instance": 1, "seal_id": payload["seal"]["seal_id"]},
                "boundary": "moon",
            }))
        })
    });
    let refusal = SealedRun::start(named.clone(), sealed_start(), same_package)
        .await
        .err()
        .unwrap();
    assert_eq!(refusal.code, RECEIPT, "{refusal:?}");
    assert!(
        !refusal.reason.contains("no worker code ran"),
        "{refusal:?}"
    );
    assert_eq!(
        named.names(),
        [
            SEAL_ARM,
            WORKER_START_SEALED,
            SEAL_REVOKE,
            WORKER_STOP,
            WORKER_SEAL_EVENTS
        ]
    );
    assert_eq!(named.payloads(WORKER_STOP)[0]["vm_id"], json!("vm-1"));

    // No run of this seal to stop: the boot is unknown, and the adapter's lease stops it.
    for reply in [
        json!({"boundary": "vm"}),
        json!({"run": {"vm_id": "vm-9", "instance": 1, "seal_id": "f".repeat(32)}, "boundary": 7}),
    ] {
        let unnamed =
            Fake::with(move |name, _, _| (name == WORKER_START_SEALED).then(|| Ok(reply.clone())));
        let control = crate::shutdown::ShutdownController::default();
        let Err(StartError::BootUnknown(refusal)) = start_until(&unnamed, &control).await else {
            panic!("an unknown boot");
        };
        assert_eq!(refusal.code, RECEIPT, "{refusal:?}");
        assert!(
            !refusal.reason.contains("no worker code ran"),
            "{refusal:?}"
        );
        assert!(refusal.reason.contains("lease"), "{refusal:?}");
        assert_eq!(
            unnamed.names(),
            [SEAL_ARM, WORKER_START_SEALED, SEAL_REVOKE]
        );
    }
}

pub(crate) fn is_final(payload: &Value) -> bool {
    payload.get("final") == Some(&json!(true))
}

/// The fake of a run whose final page fails: `adapter` with no answer to the page after the
/// stop, else the engine refusing that page with `code` (transient for "not connected").
pub(crate) fn final_page_fails(adapter: bool, code: &'static str) -> Arc<Fake> {
    let stopped = Arc::new(AtomicBool::new(false));
    Fake::with(move |name, payload, _| match name {
        WORKER_STOP => {
            stopped.store(true, Ordering::SeqCst);
            None
        }
        WORKER_SEAL_EVENTS if adapter && stopped.load(Ordering::SeqCst) => refused("timeout", true),
        SEAL_EVENTS if !adapter && is_final(payload) => refused(code, code == "not connected"),
        _ => None,
    })
}

/// The failure of a final page the engine did not take: it may hold a breach, so no restart
/// follows on its own, and the reason tells the operator what to do.
fn assert_undelivered(failure: &Refusal, cause: &str) {
    assert_eq!(failure.code, EVIDENCE_UNDELIVERED, "{failure:?}");
    assert!(
        super::super::checks::PERMANENT.contains(&failure.code),
        "{failure:?}"
    );
    assert!(failure.reason.contains("final evidence"), "{failure:?}");
    assert!(failure.reason.contains(cause), "{failure:?}");
    assert!(failure.reason.contains("compose::restart"), "{failure:?}");
}

/// After a confirmed stop, a final page that does not reach the engine is a failure of the run,
/// kept apart from the stop: the stop stays confirmed.
#[tokio::test]
async fn a_final_page_the_engine_did_not_take_is_a_failure_not_a_clean_stop() {
    for (fake, cause) in [
        (final_page_fails(true, ""), "no answer"),
        (final_page_fails(false, "not connected"), "no answer"),
        (final_page_fails(false, "FX_SEAL_GAP"), "FX_SEAL_GAP"),
    ] {
        let run = started(&fake).await;
        run.stop(SealRevokeReason::Stop, Duration::ZERO).await;
        assert!(matches!(run.poll(), Outcome::Exited(_)), "{cause}");
        assert!(!run.stop_unconfirmed(), "{cause}");
        let failure = run
            .failure()
            .unwrap_or_else(|| panic!("{cause}: no failure"));
        assert_undelivered(&failure, cause);
    }
    // The engine took the page and holds its breach in memory: its own code stands.
    let fake = final_page_fails(false, BREACH_NOT_PERSISTED);
    let run = started(&fake).await;
    run.stop(SealRevokeReason::Stop, Duration::ZERO).await;
    let failure = run.failure().expect("a failure");
    assert_eq!(failure.code, BREACH_NOT_PERSISTED, "{failure:?}");
    assert!(failure.reason.contains("final evidence"), "{failure:?}");
}

/// A stop that is not confirmed holds the worker, and keeps the earlier failure that no retry
/// changes (a breach the engine did not persist) in its reason, so the record still names it.
#[tokio::test]
async fn an_unconfirmed_stop_keeps_the_earlier_permanent_failure_in_its_reason() {
    let fake = Fake::with(|name, payload, _| match name {
        SEAL_EVENTS if !is_final(payload) => refused(BREACH_NOT_PERSISTED, false),
        WORKER_STOP => refused("S500", false),
        _ => None,
    });
    let run = started(&fake).await;
    run.stop(SealRevokeReason::Stop, Duration::ZERO).await;
    assert!(run.stop_unconfirmed());
    let failure = run.failure().expect("a failure");
    assert_eq!(failure.code, STOP_UNCONFIRMED, "{failure:?}");
    assert!(failure.reason.contains(BREACH_NOT_PERSISTED), "{failure:?}");
}

/// Undelivered final evidence wins over the failure that ended the run: that one can be
/// retried, and this one must not be.
#[tokio::test(start_paused = true)]
async fn undelivered_final_evidence_wins_over_an_earlier_failure() {
    let fake = Fake::with(|name, payload, _| match name {
        SEAL_EVENTS if is_final(payload) => refused("not connected", true),
        SEAL_EVENTS => refused(BREACH_NOT_PERSISTED, false),
        _ => None,
    });
    let run = started(&fake).await;
    until_within(Duration::from_secs(60), || {
        matches!(run.poll(), Outcome::Exited(_))
    })
    .await;
    let failure = run.failure().expect("a failure");
    assert_undelivered(&failure, BREACH_NOT_PERSISTED);
}

/// A final page that runs out of its budget is not delivered either.
#[tokio::test(start_paused = true)]
async fn a_final_page_that_times_out_is_a_failure() {
    let fake = Fake::timed(
        |_, _, _| None,
        |name, _, stopped| {
            if name == WORKER_SEAL_EVENTS && stopped {
                FINAL_PAGE_TIMEOUT + Duration::from_secs(1)
            } else {
                Duration::ZERO
            }
        },
    );
    let run = started(&fake).await;
    run.stop(SealRevokeReason::Stop, Duration::ZERO).await;
    assert!(!run.stop_unconfirmed());
    assert_undelivered(&run.failure().expect("a failure"), "no answer");
    assert!(
        fake.payloads(SEAL_EVENTS)
            .iter()
            .all(|page| !is_final(page))
    );
}

/// The guest's own exit with a final page the engine did not take is not a clean exit: the run
/// keeps the guest's status and reports the failure.
#[tokio::test(start_paused = true)]
async fn a_guest_exit_without_its_final_evidence_is_a_failure() {
    let fake = Fake::with(|name, payload, seen| match name {
        WORKER_STATUS if seen >= 1 => Some(Ok(json!({
            "vm_id": payload["vm_id"], "instance": payload["instance"], "state": "exited",
            "exit_code": 0, "signal": null, "started_at_ms": 1, "ended_at_ms": 2,
        }))),
        SEAL_EVENTS if is_final(payload) => refused("not connected", true),
        _ => None,
    });
    let run = started(&fake).await;
    until_within(Duration::from_secs(60), || {
        matches!(run.poll(), Outcome::Exited(_))
    })
    .await;
    let Outcome::Exited(status) = run.poll() else {
        unreachable!()
    };
    assert!(status.success());
    let failure = run.failure().expect("a failure");
    assert_undelivered(&failure, "no answer");
}

/// A page the engine takes but whose lost events make the run invalid ends the run, even when
/// the adapter's next pages do not answer.
#[tokio::test(start_paused = true)]
async fn a_page_that_makes_the_run_invalid_ends_it() {
    let fake = Fake::with(|name, payload, seen| match name {
        WORKER_SEAL_EVENTS if seen == 1 => Some(Ok(json!({
            "run": payload["run"], "events": [], "next": 2, "dropped": 2,
        }))),
        WORKER_SEAL_EVENTS if seen > 1 => refused("timeout", true),
        SEAL_EVENTS if payload["page"]["dropped"] == json!(2) => Some(Ok(json!({
            "state": "invalid", "cursor": 2, "breached": true,
        }))),
        _ => None,
    });
    let run = started(&fake).await;
    until_within(Duration::from_secs(60), || {
        matches!(run.poll(), Outcome::Exited(_))
    })
    .await;
    assert_eq!(run.failure().unwrap().code, "FX_SEAL_INVALID");
    assert_eq!(revoke_reasons(&fake), [json!("lost")]);
    assert_eq!(fake.count(WORKER_STOP), 1);
}

/// A start that `control` interrupts when `name` is called.
fn interrupt_at(
    name: &'static str,
    control: &crate::shutdown::ShutdownController,
) -> impl Fn(&str, &Value, usize) -> Option<Result<Value, CallError>> + Send + Sync + 'static {
    let control = control.clone();
    move |called, _, _| {
        if called == name {
            control.cancel();
        }
        None
    }
}

async fn start_until(
    fake: &Arc<Fake>,
    control: &crate::shutdown::ShutdownController,
) -> Result<SealedRun, StartError> {
    SealedRun::start_until(
        fake.clone(),
        sealed_start(),
        same_package,
        Some(control.signal()),
    )
    .await
}

#[tokio::test]
async fn an_interrupt_before_the_arm_arms_nothing() {
    let fake = Fake::new();
    let control = crate::shutdown::ShutdownController::default();
    control.cancel();
    let error = start_until(&fake, &control).await.err().unwrap();
    assert!(matches!(error, StartError::Interrupted), "{error:?}");
    assert!(fake.names().is_empty(), "{:?}", fake.names());
}

#[tokio::test]
async fn an_interrupt_after_the_arm_revokes_before_the_start() {
    let control = crate::shutdown::ShutdownController::default();
    let fake = Fake::with(interrupt_at(SEAL_ARM, &control));
    let error = start_until(&fake, &control).await.err().unwrap();
    assert!(matches!(error, StartError::Interrupted), "{error:?}");
    assert_eq!(fake.names(), [SEAL_ARM, SEAL_REVOKE]);
}

/// The start call in flight runs to its end; then the seal is revoked and its boot stopped.
#[tokio::test(start_paused = true)]
async fn an_interrupt_during_the_start_waits_for_it_then_stops_the_boot() {
    let control = crate::shutdown::ShutdownController::default();
    let fake = Fake::timed(interrupt_at(WORKER_START_SEALED, &control), |name, _, _| {
        if name == WORKER_START_SEALED {
            Duration::from_secs(5)
        } else {
            Duration::ZERO
        }
    });
    let error = start_until(&fake, &control).await.err().unwrap();
    assert!(matches!(error, StartError::Interrupted), "{error:?}");
    assert_eq!(
        fake.names(),
        [
            SEAL_ARM,
            WORKER_START_SEALED,
            SEAL_REVOKE,
            WORKER_STOP,
            WORKER_SEAL_EVENTS
        ]
    );
    assert_eq!(fake.payloads(WORKER_STOP)[0]["vm_id"], json!("vm-1"));
}

/// No answer to the start call in flight says nothing of the boot: its stop stays unconfirmed.
#[tokio::test(start_paused = true)]
async fn an_interrupt_during_a_start_that_gets_no_answer_leaves_the_stop_unconfirmed() {
    let control = crate::shutdown::ShutdownController::default();
    let fake = Fake::timed(interrupt_at(WORKER_START_SEALED, &control), |name, _, _| {
        if name == WORKER_START_SEALED {
            Duration::from_secs(3_600)
        } else {
            Duration::ZERO
        }
    });
    let Err(StartError::Refused(refusal)) = start_until(&fake, &control).await else {
        panic!("an unconfirmed stop");
    };
    assert_eq!(refusal.code, STOP_UNCONFIRMED, "{refusal:?}");
    assert_eq!(fake.names(), [SEAL_ARM, WORKER_START_SEALED, SEAL_REVOKE]);
}

/// The adapter refused the start call in flight: no boot started, and the start is interrupted.
#[tokio::test]
async fn an_interrupt_during_a_start_the_adapter_refuses_is_an_interrupt() {
    let control = crate::shutdown::ShutdownController::default();
    let cancel = interrupt_at(WORKER_START_SEALED, &control);
    let fake = Fake::with(move |name, payload, seen| {
        cancel(name, payload, seen);
        (name == WORKER_START_SEALED).then(|| refused("S500", false).unwrap())
    });
    let error = start_until(&fake, &control).await.err().unwrap();
    assert!(matches!(error, StartError::Interrupted), "{error:?}");
    assert_eq!(fake.names(), [SEAL_ARM, WORKER_START_SEALED, SEAL_REVOKE]);
}

#[tokio::test]
async fn an_interrupted_start_whose_stop_is_not_confirmed_is_unconfirmed() {
    let control = crate::shutdown::ShutdownController::default();
    let cancel = interrupt_at(WORKER_START_SEALED, &control);
    let fake = Fake::with(move |name, payload, seen| match name {
        WORKER_STOP => refused("S500", false),
        _ => cancel(name, payload, seen),
    });
    let Err(StartError::Refused(refusal)) = start_until(&fake, &control).await else {
        panic!("an unconfirmed stop");
    };
    assert_eq!(refusal.code, STOP_UNCONFIRMED, "{refusal:?}");
}

#[tokio::test(start_paused = true)]
async fn a_run_has_no_boundary_once_its_seal_is_revoked() {
    let run = started(&Fake::new()).await;
    assert_eq!(run.sealed_boundary(), Some(run.boundary()));
    run.stop(SealRevokeReason::Stop, Duration::ZERO).await;
    assert_eq!(run.sealed_boundary(), None);

    // The guest's own end.
    let fake = Fake::with(|name, payload, seen| match name {
        WORKER_STATUS if seen >= 1 => Some(Ok(json!({
            "vm_id": payload["vm_id"], "instance": payload["instance"], "state": "exited",
            "exit_code": 0, "signal": null, "started_at_ms": 1, "ended_at_ms": 2,
        }))),
        _ => None,
    });
    let run = started(&fake).await;
    until_within(Duration::from_secs(60), || {
        matches!(run.poll(), Outcome::Exited(_))
    })
    .await;
    assert_eq!(run.sealed_boundary(), None);

    // A revoke the engine did not take leaves the seal, and so its boundary.
    let fake = Fake::with(|name, _, _| {
        (name == SEAL_REVOKE).then(|| refused("FX_SEAL_FORBIDDEN", false).unwrap())
    });
    let run = started(&fake).await;
    run.stop(SealRevokeReason::Stop, Duration::ZERO).await;
    assert_eq!(run.sealed_boundary(), Some(run.boundary()));
}

/// A breach the engine could not persist is never followed by a restart: on a page, taken or
/// refused, and on the final page.
#[tokio::test(start_paused = true)]
async fn a_breach_the_engine_did_not_persist_is_permanent() {
    assert!(super::super::checks::PERMANENT.contains(&BREACH_NOT_PERSISTED));
    let fake = Fake::with(|name, _, _| {
        (name == SEAL_EVENTS).then(|| refused(BREACH_NOT_PERSISTED, false).unwrap())
    });
    let run = started(&fake).await;
    until_within(Duration::from_secs(60), || {
        matches!(run.poll(), Outcome::Exited(_))
    })
    .await;
    let failure = run.failure().expect("a failure");
    assert_eq!(failure.code, BREACH_NOT_PERSISTED, "{failure:?}");

    let fake = final_page_fails(false, BREACH_NOT_PERSISTED);
    let run = started(&fake).await;
    run.stop(SealRevokeReason::Stop, Duration::ZERO).await;
    let failure = run.failure().expect("a failure");
    assert_eq!(failure.code, BREACH_NOT_PERSISTED, "{failure:?}");
}

/// The catch-up page after the guest's own exit is refused by the engine: the exit is a failure.
#[tokio::test(start_paused = true)]
async fn a_catch_up_page_the_engine_cannot_persist_fails_the_exit() {
    let exited = Arc::new(AtomicBool::new(false));
    let fake = Fake::with(move |name, payload, seen| match name {
        WORKER_STATUS if seen >= 1 => {
            exited.store(true, Ordering::SeqCst);
            Some(Ok(json!({
                "vm_id": payload["vm_id"], "instance": payload["instance"], "state": "exited",
                "exit_code": 0, "signal": null, "started_at_ms": 1, "ended_at_ms": 2,
            })))
        }
        SEAL_EVENTS if !is_final(payload) && exited.load(Ordering::SeqCst) => {
            refused(BREACH_NOT_PERSISTED, false)
        }
        _ => None,
    });
    let run = started(&fake).await;
    until_within(Duration::from_secs(60), || {
        matches!(run.poll(), Outcome::Exited(_))
    })
    .await;
    assert_eq!(run.failure().expect("a failure").code, BREACH_NOT_PERSISTED);
}

/// The catch-up page before a stop is refused by the engine: the stop reports it.
#[tokio::test(start_paused = true)]
async fn a_catch_up_page_the_engine_cannot_persist_fails_the_stop() {
    let fake = Fake::with(|name, payload, _| {
        (name == SEAL_EVENTS && !is_final(payload))
            .then(|| refused(BREACH_NOT_PERSISTED, false).unwrap())
    });
    let run = started(&fake).await;
    run.stop(SealRevokeReason::Stop, Duration::from_secs(3))
        .await;
    assert_eq!(run.failure().expect("a failure").code, BREACH_NOT_PERSISTED);
    // The stop's own catch-up page, not a poll before it, ended the run.
    assert_eq!(revoke_reasons(&fake), [json!("stop")]);
}

/// A poll that the engine refuses while a stop waits for it: the stop reports the refusal.
#[tokio::test(start_paused = true)]
async fn a_stop_that_waits_for_a_refused_poll_reports_its_refusal() {
    let fake = Fake::timed(
        |name, payload, seen| {
            (name == SEAL_EVENTS && !is_final(payload) && seen == 0)
                .then(|| refused(BREACH_NOT_PERSISTED, false).unwrap())
        },
        |name, count, _| {
            if name == SEAL_EVENTS && count == 0 {
                Duration::from_secs(1)
            } else {
                Duration::ZERO
            }
        },
    );
    let run = started(&fake).await;
    until(|| fake.count(SEAL_EVENTS) == 1).await;
    run.stop(SealRevokeReason::Stop, Duration::from_secs(3))
        .await;
    assert_eq!(run.failure().expect("a failure").code, BREACH_NOT_PERSISTED);
    assert_eq!(
        revoke_reasons(&fake),
        [json!("stop")],
        "the stop ended the run"
    );
}

/// A final page the engine took but could not persist outranks a retryable catch-up refusal.
#[tokio::test(start_paused = true)]
async fn a_breach_not_persisted_on_the_final_page_outranks_a_retryable_catch_up() {
    let fake = Fake::with(|name, payload, _| match name {
        SEAL_EVENTS if is_final(payload) => refused(BREACH_NOT_PERSISTED, false),
        SEAL_EVENTS => refused("FX_SEAL_GAP", false),
        _ => None,
    });
    let run = started(&fake).await;
    run.stop(SealRevokeReason::Stop, Duration::from_secs(3))
        .await;
    let failure = run.failure().expect("a failure");
    assert_eq!(failure.code, BREACH_NOT_PERSISTED, "{failure:?}");
    assert!(failure.reason.contains("FX_SEAL_GAP"), "{failure:?}");
}

/// A binary that `fx::prove` made on this machine: Compose vouches for its programs once the run is
/// live, for the package and the seal of the run. It sends no proof: the worker offers its own.
#[tokio::test]
async fn a_binary_with_a_record_is_vouched_for_after_the_receipt() {
    let folder = tempfile::tempdir().unwrap();
    // The state folder is one for all tests, so the binary is one that no other test has.
    let binary = format!("the state worker {}", folder.path().display());
    std::fs::write(folder.path().join("state"), &binary).unwrap();
    let start = || SealedStart {
        source: WorkerSource::Binary {
            package: "state".into(),
            host_path: folder.path().display().to_string(),
            executable: "state".into(),
        },
        ..sealed_start()
    };

    // Nobody proved it: the worker runs all the same.
    let fake = Fake::new();
    let run = SealedRun::start(fake.clone(), start(), same_package)
        .await
        .unwrap();
    assert_eq!(fake.count(PROOF_VOUCH), 0);
    drop(run);

    let program = ContentDigest::of(b"its lean");
    let programs = BTreeMap::from([("state::compare-and-set".to_owned(), program.clone())]);
    let digest = ContentDigest::of(binary.as_bytes());
    let known = move |ran: crate::fx::prove::Ran<'_>| match ran {
        crate::fx::prove::Ran::Binary(of) if *of == digest => programs.clone(),
        _ => BTreeMap::new(),
    };
    for engine_takes_it in [true, false] {
        let fake = Fake::with(move |name, _, _| {
            (name == PROOF_VOUCH && !engine_takes_it)
                .then(|| refused("FX_PROOF_PACKAGE", false))
                .flatten()
        });
        let run = crate::fx::prove::KNOWN
            .scope(
                Box::new(known.clone()),
                SealedRun::start(fake.clone(), start(), same_package),
            )
            .await
            .unwrap();
        let sent = &fake.payloads(PROOF_VOUCH)[0];
        assert_eq!(sent["seal_id"], fake.payloads(SEAL_ARM)[0]["seal_id"]);
        assert_eq!(sent["package"], PACKAGE);
        assert_eq!(sent["programs"]["state::compare-and-set"], program.as_str());
        let names = fake.names();
        let at = |name: &str| names.iter().position(|called| called == name).unwrap();
        assert!(at(SEAL_READY) < at(PROOF_VOUCH));
        assert_eq!(fake.count(SEAL_REVOKE), 0, "a refusal ends nothing");
        drop(run);
    }
}
