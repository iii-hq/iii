// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! iii fx: a worker with `fx.allowed_effects` whose SDK does not read `III_FX` registers without
//! them. Compose stops it with `FX_ALLOWED_EFFECTS_NOT_APPLIED` and starts it again for no `restart:`
//! policy. The engine here is a fake: it lists the worker while its process runs, and its
//! `engine::workers::info` shows the `fx` that the SDK of the worker would send.

#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use serde_json::{Value, json};

use super::*;
use crate::fx::trust::EFFECT_SETS_NOT_APPLIED;
use crate::sandbox::tests::{answered, fake_engine_url, not_found};

/// What the SDK of the worker does with `III_FX`.
#[derive(Clone, Copy, PartialEq)]
enum Sdk {
    /// An SDK before iii fx: it ignores `III_FX` and registers with no `fx`.
    Old,
    /// An SDK with iii fx: it registers with the `fx` of `III_FX`.
    Fx,
}

struct Fixture {
    /// First, so it drops first: it reads the pid file before `dir` deletes it.
    _cleanup: crate::daemon::findings_lifecycle_tests::ProcessCleanup,
    dir: tempfile::TempDir,
    project: Arc<Project>,
    called: tokio::sync::mpsc::UnboundedReceiver<(String, Value)>,
    pid: PathBuf,
    starts: PathBuf,
    /// Whether the worker's SDK is [`Sdk::Fx`]: a test can change it between two starts.
    fx_sdk: Arc<AtomicBool>,
}

impl Fixture {
    /// A project of one `path://` worker `api` in namespace `shop`, with `fx` as its `fx:`
    /// group (empty: none), `required: true` and `restart: always`. Its process waits `delay`
    /// before it registers. `gone_once`: the first `engine::workers::info` finds no worker, as
    /// when the worker reconnects between the list and the info.
    async fn new(sdk: Sdk, fx: &str, delay: &str, gone_once: bool) -> Self {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("api")).unwrap();
        let pid = dir.path().join("pid");
        let starts = dir.path().join("starts");
        let fx_file = dir.path().join("fx.json");
        let path = write_file(dir.path(), fx, delay, &pid, &starts, &fx_file);

        let (pid_file, infos) = (pid.clone(), Arc::new(AtomicUsize::new(0)));
        let fx_sdk = Arc::new(AtomicBool::new(sdk == Sdk::Fx));
        let sdk_now = fx_sdk.clone();
        let (url, called) = fake_engine_url(move |function, _| {
            let alive = alive(&pid_file).is_some();
            match function {
                "engine::workers::list" => {
                    let workers: Vec<Value> = alive
                        .then(|| json!({ "name": "api", "namespace": "shop" }))
                        .into_iter()
                        .collect();
                    answered(json!({ "workers": workers }))
                }
                "engine::workers::info" => {
                    let first = infos.fetch_add(1, Ordering::SeqCst) == 0;
                    if !alive || (gone_once && first) {
                        return json!({ "error": { "code": "NOT_FOUND", "message": "gone" } });
                    }
                    let mut worker = json!({ "name": "api", "namespace": "shop" });
                    if sdk_now.load(Ordering::SeqCst)
                        && let Ok(text) = std::fs::read_to_string(&fx_file)
                        && let Ok(fx) = serde_json::from_str::<Value>(&text)
                    {
                        worker["fx"] = fx;
                    }
                    answered(json!({ "worker": worker, "functions": [], "observers": [] }))
                }
                "engine::functions::list" => answered(json!({ "functions": [] })),
                "configuration::get" => {
                    json!({ "error": { "code": "NOT_FOUND", "message": "none" } })
                }
                "configuration::migration-capabilities" => {
                    answered(json!({ "source_priority_archive_revision": 1 }))
                }
                "configuration::migrate" => answered(json!({ "action": "missing" })),
                _ => not_found(),
            }
        })
        .await;
        let engine = Arc::new(EngineClient::connect(&url, "t", "shop"));
        while !engine.is_connected() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let project = Project::open(
            &format!("allowed_effects-{}", uuid::Uuid::new_v4()),
            "shop".into(),
            ComposeFile::load(&path).unwrap(),
            engine,
            url,
        )
        .await
        .unwrap();
        Self {
            dir,
            project,
            called,
            _cleanup: crate::daemon::findings_lifecycle_tests::ProcessCleanup(vec![pid.clone()]),
            pid,
            starts,
            fx_sdk,
        }
    }

    /// The SDK of the worker's next start.
    fn set_sdk(&self, sdk: Sdk) {
        self.fx_sdk.store(sdk == Sdk::Fx, Ordering::SeqCst);
    }

    /// Rewrites the compose file with `fx` as the `fx:` group of `api`.
    fn edit(&self, fx: &str) -> ComposeFile {
        let path = write_file(
            self.dir.path(),
            fx,
            "",
            &self.pid,
            &self.starts,
            &self.dir.path().join("fx.json"),
        );
        ComposeFile::load(&path).unwrap()
    }

    /// How many times the process of `api` started.
    fn starts(&self) -> usize {
        std::fs::read_to_string(&self.starts)
            .unwrap_or_default()
            .lines()
            .count()
    }

    /// The pid of the process of `api`, while it runs.
    fn alive(&self) -> Option<u32> {
        alive(&self.pid)
    }

    async fn status(&self) -> crate::project::ContainerStatus {
        self.project
            .status()
            .await
            .unwrap()
            .into_iter()
            .find(|status| status.container == "api")
            .unwrap()
    }

    /// How many `engine::workers::info` calls the daemon made.
    fn infos(&mut self) -> usize {
        let mut count = 0;
        while let Ok((function, _)) = self.called.try_recv() {
            count += usize::from(function == "engine::workers::info");
        }
        count
    }
}

fn write_file(
    dir: &Path,
    fx: &str,
    delay: &str,
    pid: &Path,
    starts: &Path,
    fx_file: &Path,
) -> PathBuf {
    let path = dir.join("worker-compose.yaml");
    std::fs::write(
        &path,
        format!(
            "startup_timeout: 5s\nstop_timeout: 500ms\ncontainers:\n  api:\n    worker: path://./api\n    \
             required: true\n    restart: {{condition: always, max_attempts: 3, delay: 50ms}}\n    {fx}\n    scripts:\n      \
             run: '{delay}printf %s \"$$III_FX\" > {fx_file}; echo x >> {starts}; echo $$$$ > {pid}; exec sleep 60'\n",
            fx_file = fx_file.display(),
            starts = starts.display(),
            pid = pid.display(),
        ),
    )
    .unwrap();
    path
}

fn alive(pid: &Path) -> Option<u32> {
    std::fs::read_to_string(pid)
        .ok()
        .and_then(|pid| pid.trim().parse::<u32>().ok())
        .filter(|pid| crate::process::is_running(*pid))
}

/// The rule of a sealed exit for `api`, as `compose::status` showed it: no clean `stopped` on
/// the way, and one final `failed` with `FX_ALLOWED_EFFECTS_NOT_APPLIED`.
fn assert_fails_once_with_the_code(seen: &super::sealed_tests::Seen) {
    let states = &seen["api"];
    assert!(
        states
            .iter()
            .all(|(state, _)| *state != ChildStatus::Stopped),
        "{seen:?}"
    );
    assert!(super::sealed_tests::settles_once(states), "{seen:?}");
    assert!(
        matches!(
            states.last(),
            Some((ChildStatus::Failed, Some(error))) if error.contains(EFFECT_SETS_NOT_APPLIED)
        ),
        "{seen:?}"
    );
}

fn error_of(result: &OpResult) -> &crate::lifecycle::OpError {
    result
        .containers
        .iter()
        .find(|result| result.container == "api")
        .and_then(|result| result.error.as_ref())
        .unwrap_or_else(|| panic!("no error for api: {result:?}"))
}

/// An SDK before iii fx registers without the effect sets of `III_FX`: the start fails with
/// `FX_ALLOWED_EFFECTS_NOT_APPLIED`, the process is stopped, no `restart: always` attempt follows, and
/// `compose::status` keeps the error. `compose::restart` checks again, and shows `failed` once,
/// never a clean `stopped` first.
#[tokio::test(flavor = "multi_thread")]
async fn an_old_sdk_worker_with_effect_sets_is_stopped_and_not_started_again() {
    let mut fixture = Fixture::new(
        Sdk::Old,
        "fx: {allowed_effects: [read-only, enforced]}",
        "",
        false,
    )
    .await;

    let up = fixture.project.up(None, "up".into()).await;
    assert_eq!(up.status, OpStatus::Failed, "{up:?}");
    let error = error_of(&up);
    assert_eq!(error.code, EFFECT_SETS_NOT_APPLIED, "{up:?}");
    assert!(
        error.message.contains(
            "worker api has fx.allowed_effects [read-only, enforced] but did not apply them: its iii SDK is \
             too old. Update the worker to an iii SDK with iii fx, or remove fx.allowed_effects."
        ),
        "{}",
        error.message
    );
    assert_eq!(fixture.alive(), None, "the worker still runs");
    assert_eq!(fixture.starts(), 1, "a restart policy started it again");
    let status = fixture.status().await;
    assert_eq!(status.state, ChildStatus::Failed);
    assert!(
        status
            .last_error
            .as_deref()
            .is_some_and(|error| error.contains(EFFECT_SETS_NOT_APPLIED)),
        "{status:?}"
    );
    assert!(fixture.infos() >= 1);

    let mut restart = None;
    let (project, slot) = (&fixture.project, &mut restart);
    let seen = super::sealed_tests::states_seen_during(project, &["api"], async move {
        *slot = Some(project.restart_one("api", "restart".into()).await);
    })
    .await;
    assert_fails_once_with_the_code(&seen);
    let restart = restart.unwrap();
    assert_eq!(restart.status, OpStatus::Failed, "{restart:?}");
    assert_eq!(
        error_of(&restart).code,
        EFFECT_SETS_NOT_APPLIED,
        "{restart:?}"
    );
    assert_eq!(fixture.alive(), None, "the worker still runs");
    assert_eq!(fixture.starts(), 2);
    fixture.project.shutdown().await;
}

/// An SDK with iii fx registers with the effect sets: the worker keeps running, also when it takes a
/// moment to register, and after `compose::restart`.
#[tokio::test(flavor = "multi_thread")]
async fn an_fx_sdk_worker_with_effect_sets_keeps_running() {
    let mut fixture = Fixture::new(
        Sdk::Fx,
        "fx: {allowed_effects: [read-only]}",
        "sleep 1; ",
        false,
    )
    .await;

    let up = fixture.project.up(None, "up".into()).await;
    assert_eq!(up.status, OpStatus::Ok, "{up:?}");
    let first = fixture.alive().expect("the worker stopped");
    assert_eq!(fixture.status().await.state, ChildStatus::Ready);
    assert!(fixture.infos() >= 1, "the effect sets were not checked");

    let restart = fixture.project.restart_one("api", "restart".into()).await;
    assert_eq!(restart.status, OpStatus::Ok, "{restart:?}");
    let second = fixture.alive().expect("the worker stopped");
    assert_ne!(first, second);
    assert!(
        fixture.infos() >= 1,
        "the restart did not check the effect sets"
    );
    assert_eq!(fixture.status().await.last_error, None);
    fixture.project.shutdown().await;
}

/// A worker gone between the list and the info, as on a reconnect, is asked again, not stopped.
#[tokio::test(flavor = "multi_thread")]
async fn a_worker_gone_between_the_list_and_the_info_is_asked_again() {
    let mut fixture = Fixture::new(Sdk::Fx, "fx: {allowed_effects: [read-only]}", "", true).await;

    let up = fixture.project.up(None, "up".into()).await;
    assert_eq!(up.status, OpStatus::Ok, "{up:?}");
    assert!(fixture.alive().is_some(), "the worker stopped");
    assert_eq!(
        fixture.starts(),
        1,
        "a retry started the worker, not the next poll"
    );
    assert!(fixture.infos() >= 2, "the info was not asked again");
    fixture.project.shutdown().await;
}

/// A worker without `fx.allowed_effects` is not checked: an old SDK runs as before.
#[tokio::test(flavor = "multi_thread")]
async fn a_worker_without_effect_sets_is_not_checked() {
    let mut fixture = Fixture::new(Sdk::Old, "", "", false).await;

    let up = fixture.project.up(None, "up".into()).await;
    assert_eq!(up.status, OpStatus::Ok, "{up:?}");
    assert!(fixture.alive().is_some(), "the worker stopped");
    assert_eq!(fixture.infos(), 0);
    fixture.project.shutdown().await;
}

/// `compose::up` of an edit that gives effect sets to a running worker on an old SDK restarts it, and
/// the check stops it: `compose::status` shows `failed` once, never a clean `stopped` first.
#[tokio::test(flavor = "multi_thread")]
async fn an_up_that_gives_effect_sets_to_an_old_sdk_worker_stops_it() {
    let fixture = Fixture::new(Sdk::Old, "", "", false).await;
    let up = fixture.project.up(None, "up".into()).await;
    assert_eq!(up.status, OpStatus::Ok, "{up:?}");
    assert!(fixture.alive().is_some());

    let declared = fixture.edit("fx: {allowed_effects: [read-only]}");
    let mut up = None;
    let (project, slot) = (&fixture.project, &mut up);
    let seen = super::sealed_tests::states_seen_during(project, &["api"], async move {
        *slot = project
            .up_declared_until_shutdown(
                declared,
                None,
                &Default::default(),
                Vec::new(),
                "up-edit".into(),
                project.shutdown.signal(),
            )
            .await;
    })
    .await;
    assert_fails_once_with_the_code(&seen);
    let up = up.unwrap();
    assert_eq!(up.status, OpStatus::Failed, "{up:?}");
    assert_eq!(error_of(&up).code, EFFECT_SETS_NOT_APPLIED, "{up:?}");
    assert_eq!(fixture.alive(), None, "the worker still runs");
    assert_eq!(fixture.starts(), 2);
    assert!(
        fixture
            .status()
            .await
            .last_error
            .is_some_and(|error| error.contains(EFFECT_SETS_NOT_APPLIED))
    );
    fixture.project.shutdown().await;
}

/// An edit that gives effect sets to a running worker, then a `compose::add` of another one: the add
/// leaves the worker alone, and the next `compose::up` starts it with the effect sets.
#[tokio::test(flavor = "multi_thread")]
async fn an_up_gives_the_effect_sets_of_an_edit_made_before_an_add() {
    let fixture = Fixture::new(Sdk::Fx, "", "", false).await;
    let up = fixture.project.up(None, "up".into()).await;
    assert_eq!(up.status, OpStatus::Ok, "{up:?}");

    let declared = fixture.edit("fx: {allowed_effects: [read-only]}");
    let add = fixture
        .project
        .reconcile_file(declared.clone(), &[], "add".into());
    let (_, up, _) = add.await;
    assert_eq!(up.status, OpStatus::Ok, "{up:?}");
    assert_eq!(fixture.starts(), 1, "the add restarted api");
    let up = fixture
        .project
        .up_declared_until_shutdown(
            declared,
            None,
            &Default::default(),
            Vec::new(),
            "up-edit".into(),
            fixture.project.shutdown.signal(),
        )
        .await
        .unwrap();
    assert_eq!(up.status, OpStatus::Ok, "{up:?}");
    assert_eq!(fixture.starts(), 2, "the edit was lost");
    let fx = std::fs::read_to_string(fixture.dir.path().join("fx.json")).unwrap();
    assert!(fx.contains("read-only"), "{fx}");
    fixture.project.shutdown().await;
}

/// Effect sets that an edit gives to a running worker, then two calls that change another worker, the
/// second one while the entry is out of the file: the next `compose::up` of the entry as edited
/// starts the worker with its effect sets.
#[tokio::test(flavor = "multi_thread")]
async fn an_up_gives_the_effect_sets_of_an_entry_taken_out_and_put_back() {
    let fixture = Fixture::new(Sdk::Fx, "", "", false).await;
    let up = fixture.project.up(None, "up".into()).await;
    assert_eq!(up.status, OpStatus::Ok, "{up:?}");
    let declared = fixture.edit("fx: {allowed_effects: [read-only]}");
    let mut without = declared.clone();
    without.containers.shift_remove("api");
    for (file, id) in [(declared.clone(), "add-1"), (without, "add-2")] {
        let (_, up, _) = fixture.project.reconcile_file(file, &[], id.into()).await;
        assert_eq!(up.status, OpStatus::Ok, "{up:?}");
    }
    let up = fixture
        .project
        .up_declared_until_shutdown(
            declared,
            None,
            &Default::default(),
            Vec::new(),
            "up-edit".into(),
            fixture.project.shutdown.signal(),
        )
        .await
        .unwrap();
    let starts = fixture.starts();
    fixture.project.shutdown().await;
    assert_eq!(up.status, OpStatus::Ok, "{up:?}");
    assert_eq!(starts, 2, "api runs without its allowed_effects: {up:?}");
}

/// A supervisor restart checks too: a worker that ran with its effect sets, crashed, and starts again
/// on an SDK before iii fx is stopped, and no further `restart: always` attempt follows.
/// `compose::status` shows `failed` once, never a clean `stopped` first.
#[tokio::test(flavor = "multi_thread")]
async fn a_supervisor_restart_on_an_old_sdk_stops_the_worker_for_good() {
    let fixture = Fixture::new(Sdk::Fx, "fx: {allowed_effects: [read-only]}", "", false).await;
    let up = fixture.project.up(None, "up".into()).await;
    assert_eq!(up.status, OpStatus::Ok, "{up:?}");
    let pid = fixture.alive().expect("the worker stopped");

    fixture.set_sdk(Sdk::Old);
    tokio::time::sleep(Duration::from_millis(1300)).await;
    nix::sys::signal::kill(
        nix::unistd::Pid::from_raw(pid as i32),
        nix::sys::signal::Signal::SIGKILL,
    )
    .unwrap();
    while crate::process::is_running(pid) {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let project = &fixture.project;
    let seen = super::sealed_tests::states_seen_during(project, &["api"], async move {
        project.reap_unexpected_exits().await;
        for _ in 0..5 {
            tokio::time::sleep(Duration::from_millis(100)).await;
            project.drive_restarts().await;
        }
    })
    .await;
    assert_fails_once_with_the_code(&seen);

    assert_eq!(fixture.starts(), 2, "a restart policy started it again");
    assert_eq!(fixture.alive(), None, "the worker still runs");
    let status = fixture.status().await;
    assert_eq!(status.state, ChildStatus::Failed);
    assert!(
        status
            .last_error
            .as_deref()
            .is_some_and(|error| error.contains(EFFECT_SETS_NOT_APPLIED)),
        "{status:?}"
    );
    fixture.project.shutdown().await;
}
