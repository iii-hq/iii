// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! `compose::add` of workers the file already declares, run as the registered function runs it
//! with `workers`: one operation, its mutation spawned by `spawn_operation`.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use sha2::{Digest, Sha256};
use wiremock::{Mock, MockServer, ResponseTemplate, matchers};

use super::*;

/// A binary `kanban` that exits 3 while `<root>/crash` exists, else registers (its pid in
/// `<root>/kanban/pid`) and stays up.
fn kanban_archive(root: &Path) -> Vec<u8> {
    let body = format!(
        "#!/bin/sh\nif [ -e {root}/crash ]; then exit 3; fi\necho $$ > {root}/kanban/pid\nexec sleep 60\n",
        root = root.display()
    );
    let mut archive = tar::Builder::new(flate2::write::GzEncoder::new(
        Vec::new(),
        flate2::Compression::default(),
    ));
    let mut header = tar::Header::new_gnu();
    header.set_size(body.len() as u64);
    header.set_mode(0o755);
    header.set_cksum();
    archive
        .append_data(&mut header, "worker", body.as_bytes())
        .unwrap();
    archive.into_inner().unwrap().finish().unwrap()
}

/// As `daemon::tests::pid_engine`: a worker is registered while `<root>/<worker>/pid` lives.
async fn pid_engine(root: &Path) -> String {
    use crate::sandbox::tests::{answered, fake_engine_url, not_found};
    let root = root.to_path_buf();
    let alive = |pid: Option<String>| {
        pid.and_then(|pid| pid.lines().last().and_then(|pid| pid.trim().parse().ok()))
            .is_some_and(crate::process::is_running)
    };
    let (url, _called) = fake_engine_url(move |function, _| match function {
        "engine::workers::list" => {
            let mut workers = Vec::new();
            for entry in std::fs::read_dir(&root).unwrap().flatten() {
                if alive(std::fs::read_to_string(entry.path().join("pid")).ok()) {
                    workers.push(entry.file_name().to_string_lossy().into_owned());
                }
            }
            let workers: Vec<_> = workers
                .iter()
                .map(|worker| serde_json::json!({ "name": worker, "namespace": "default" }))
                .collect();
            answered(serde_json::json!({ "workers": workers }))
        }
        "engine::functions::list" => answered(serde_json::json!({ "functions": [] })),
        "configuration::get" => {
            serde_json::json!({ "error": { "code": "NOT_FOUND", "message": "none" } })
        }
        "configuration::migration-capabilities" => {
            answered(serde_json::json!({ "source_priority_archive_revision": 1 }))
        }
        "configuration::migrate" => answered(serde_json::json!({ "action": "missing" })),
        _ => not_found(),
    })
    .await;
    url
}

/// `compose::add` of `specs` as `compose::add` runs it with `workers`, under way: its operation,
/// and the task that ends with its outcome.
fn spawn_add(
    daemon: &Arc<Daemon>,
    path: &Path,
    cache: &Path,
    registry: &str,
    specs: &[&str],
    operation: &Arc<crate::operation::Operation>,
) -> tokio::task::JoinHandle<Result<MutationOutcome, ComposeError>> {
    let (task_daemon, task_path, task_operation) = (
        Arc::clone(daemon),
        path.to_path_buf(),
        Arc::clone(operation),
    );
    let workers: Vec<_> = specs
        .iter()
        .map(|spec| crate::edit::WorkerInput::Spec((*spec).to_string()))
        .collect();
    let id = operation.id().to_string();
    let mutation = crate::state::TEST_PACKAGE_CACHE.scope(
        cache.to_path_buf(),
        crate::registry::TEST_REGISTRY.scope(registry.to_string(), async move {
            task_operation
                .emit(None, "resolving", "resolving dependency trees")
                .await;
            task_daemon
                .add_configured(Some(&task_path), &workers, id)
                .await
        }),
    );
    spawn_operation(Arc::clone(operation), mutation, ADD_DETAILS, false)
}

/// `compose::add` of `specs`, to its end. Returns the outcome and the operation's terminal
/// snapshot.
async fn add(
    daemon: &Arc<Daemon>,
    path: &Path,
    cache: &Path,
    registry: &str,
    specs: &[&str],
) -> (
    Result<MutationOutcome, ComposeError>,
    crate::operation::OperationSnapshot,
) {
    let operation = daemon.operations.create(specs.len()).await;
    let outcome = spawn_add(daemon, path, cache, registry, specs, &operation)
        .await
        .unwrap();
    (outcome, operation.snapshot().await)
}

/// `compose::add kanban@latest`, which succeeds.
async fn add_kanban(
    daemon: &Arc<Daemon>,
    path: &Path,
    cache: &Path,
    registry: &str,
) -> (MutationOutcome, crate::operation::OperationSnapshot) {
    let (outcome, snapshot) = add(daemon, path, cache, registry, &["kanban@latest"]).await;
    (outcome.unwrap(), snapshot)
}

/// A daemon on an engine where a worker is registered while `<root>/<worker>/pid` lives.
async fn daemon_on_pid_engine(root: &Path, name: &str) -> Arc<Daemon> {
    let daemon = Daemon::start(
        pid_engine(root).await,
        format!("{name}-{}", uuid::Uuid::new_v4()),
        None,
        crate::daemon::EnginePolicy::External,
    );
    while !daemon.engine().is_connected() {
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    daemon
}

/// Whether the process whose pid `file` holds runs.
fn runs(file: &Path) -> bool {
    std::fs::read_to_string(file)
        .ok()
        .and_then(|pid| pid.trim().parse().ok())
        .is_some_and(crate::process::is_running)
}

/// Waits up to five seconds for `file` to exist.
async fn wait_for(file: &Path) {
    for _ in 0..500 {
        if file.exists() {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    panic!("{} never appeared", file.display());
}

async fn artifact_downloads(server: &MockServer) -> usize {
    server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|request| request.method == wiremock::http::Method::GET)
        .filter(|request| request.url.path() == "/artifact")
        .count()
}

async fn state(
    daemon: &Arc<Daemon>,
    path: &Path,
    container: &str,
) -> Option<crate::state::ChildStatus> {
    let project = daemon.status(Some(path)).await.unwrap();
    project
        .status()
        .await
        .unwrap()
        .into_iter()
        .find(|status| status.container == container)
        .map(|status| status.state)
}

async fn kanban_state(daemon: &Arc<Daemon>, path: &Path) -> Option<crate::state::ChildStatus> {
    state(daemon, path, "kanban").await
}

fn cache_entries(cache: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(cache)
        .map(|entries| {
            entries
                .flatten()
                .map(|entry| entry.path())
                .filter(|path| path.is_dir())
                .collect()
        })
        .unwrap_or_default()
}

fn terminal_detail(snapshot: &crate::operation::OperationSnapshot) -> Option<&str> {
    snapshot
        .last_event
        .as_ref()
        .map(|event| event.detail.as_str())
}

/// An add of a worker the file already declares starts it when it does not run, whether its
/// start failed or it was stopped, and says so; an add of one that runs says nothing changed.
/// With the package cache emptied in between, the add downloads the package again and starts
/// the worker on it. A declared worker the add does not name stays as it is, stopped included.
#[tokio::test]
async fn adding_a_declared_worker_that_does_not_run_starts_it() {
    use crate::operation::OperationStatus;
    use crate::state::ChildStatus;

    for empty_the_cache in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let cache = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.join("kanban")).unwrap();
        let archive = kanban_archive(&root);
        let server = MockServer::start().await;
        Mock::given(matchers::method("POST"))
            .and(matchers::path("/resolve"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "graph": [{
                    "name": "kanban", "version": "0.4.2", "type": "binary",
                    "binaries": { (crate::registry::host_targets()[0]): {
                        "url": format!("{}/artifact", server.uri()),
                        "sha256": hex::encode(Sha256::digest(&archive)),
                    }},
                }],
                "edges": [],
            })))
            .mount(&server)
            .await;
        Mock::given(matchers::method("GET"))
            .and(matchers::path("/artifact"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(archive))
            .mount(&server)
            .await;
        let path = root.join("worker-compose.yaml");
        std::fs::create_dir(root.join("local")).unwrap();
        std::fs::write(
            &path,
            format!(
                "startup_timeout: 3s\nstop_timeout: 100ms\ncontainers:\n  local:\n    worker: path://.\n    scripts:\n      run: echo $$$$ > {}/local/pid; exec sleep 60\n",
                root.display()
            ),
        )
        .unwrap();
        let daemon = daemon_on_pid_engine(&root, "add-declared").await;
        let case = format!("empty_the_cache: {empty_the_cache}");

        // The first add declares kanban, and its container fails: it exits at once.
        std::fs::write(root.join("crash"), "").unwrap();
        let (first, first_end) = add_kanban(&daemon, &path, cache.path(), &server.uri()).await;
        assert!(first.changed(), "{case}");
        assert_eq!(first.not_required_failures(), ["kanban"], "{case}");
        assert_eq!(
            kanban_state(&daemon, &path).await,
            Some(ChildStatus::Failed),
            "{case}"
        );
        assert_eq!(first_end.status, OperationStatus::Succeeded, "{case}");
        assert_eq!(artifact_downloads(&server).await, 1, "{case}");

        // Its cause gone, the same add starts it, as `compose::up container=kanban` would.
        std::fs::remove_file(root.join("crash")).unwrap();
        if empty_the_cache {
            for entry in cache_entries(cache.path()) {
                std::fs::remove_dir_all(entry).unwrap();
            }
        }
        let (second, second_end) = add_kanban(&daemon, &path, cache.path(), &server.uri()).await;
        assert!(second.changed(), "{case}");
        assert!(!second.is_failed(), "{case}");
        assert!(second.not_required_failures().is_empty(), "{case}");
        assert_eq!(
            kanban_state(&daemon, &path).await,
            Some(ChildStatus::Ready),
            "{case}"
        );
        assert!(root.join("kanban/pid").exists(), "{case}");
        assert_eq!(second_end.status, OperationStatus::Succeeded, "{case}");
        assert_eq!(
            terminal_detail(&second_end),
            Some(ADD_DETAILS.success),
            "{case}"
        );
        assert_eq!(
            artifact_downloads(&server).await,
            if empty_the_cache { 2 } else { 1 },
            "{case}: only a package gone from the cache is downloaded again"
        );

        // Running, the same add changes nothing and says so.
        let (third, third_end) = add_kanban(&daemon, &path, cache.path(), &server.uri()).await;
        assert!(!third.changed(), "{case}");
        assert_eq!(third_end.status, OperationStatus::Succeeded, "{case}");
        assert_eq!(
            terminal_detail(&third_end),
            Some(ADD_DETAILS.unchanged),
            "{case}"
        );

        // Stopped, it starts again, and `local`, stopped beside it but not named, stays stopped.
        assert_eq!(
            state(&daemon, &path, "local").await,
            Some(ChildStatus::Ready),
            "{case}"
        );
        for container in ["kanban", "local"] {
            let down = daemon
                .down(Some(&path), Some(container), format!("stop-{container}"))
                .await
                .unwrap();
            assert_eq!(down.status, crate::lifecycle::OpStatus::Ok, "{case}");
            assert_ne!(
                state(&daemon, &path, container).await,
                Some(ChildStatus::Ready),
                "{case}"
            );
        }
        let (fourth, fourth_end) = add_kanban(&daemon, &path, cache.path(), &server.uri()).await;
        assert!(fourth.changed(), "{case}");
        assert_eq!(
            kanban_state(&daemon, &path).await,
            Some(ChildStatus::Ready),
            "{case}"
        );
        assert_eq!(
            terminal_detail(&fourth_end),
            Some(ADD_DETAILS.success),
            "{case}"
        );
        assert_eq!(
            state(&daemon, &path, "local").await,
            Some(ChildStatus::Stopped),
            "{case}"
        );
        assert!(!runs(&root.join("local/pid")), "{case}");

        daemon.shutdown().await;
    }
}

/// A file declaring `a`, required, which exits at once while `<root>/crash` exists, and `b`, which
/// registers unless `<root>/hold` exists; each writes its pid to `<root>/<key>/pid`, and `b` to
/// `<root>/b/spawned` as well. `b` waits for `a` when `b_waits` says so. Both started once, then
/// stopped: the add that follows changes neither the file nor its lock.
async fn two_stopped_workers(
    daemon: &Arc<Daemon>,
    root: &Path,
    cache: &Path,
    b_waits: bool,
) -> PathBuf {
    for key in ["a", "b"] {
        std::fs::create_dir(root.join(key)).unwrap();
    }
    let path = root.join("worker-compose.yaml");
    let after = if b_waits {
        "    start_after: [a]\n"
    } else {
        ""
    };
    let dir = root.display();
    std::fs::write(
        &path,
        format!(
            "startup_timeout: 30s\nstop_timeout: 100ms\ncontainers:\n  a:\n    worker: path://./a\n    required: true\n    scripts:\n      run: if [ -e {dir}/crash ]; then exit 3; fi; echo $$$$ > {dir}/a/pid; exec sleep 60\n  b:\n    worker: path://./b\n{after}    scripts:\n      run: echo $$$$ > {dir}/b/spawned; if [ ! -e {dir}/hold ]; then cp {dir}/b/spawned {dir}/b/pid; fi; exec sleep 60\n"
        ),
    )
    .unwrap();
    let up = crate::state::TEST_PACKAGE_CACHE
        .scope(
            cache.to_path_buf(),
            daemon.up(Some(&path), None, "first-up".into()),
        )
        .await
        .unwrap();
    assert_eq!(up.status, crate::lifecycle::OpStatus::Ok);
    let down = daemon
        .down(Some(&path), None, "first-down".into())
        .await
        .unwrap();
    assert_eq!(down.status, crate::lifecycle::OpStatus::Ok);
    std::fs::remove_file(root.join("b/spawned")).unwrap();
    path
}

/// `add a b` of two declared workers that were stopped starts both in one plan: its progress
/// counts each once.
#[tokio::test]
async fn adding_two_stopped_workers_starts_them_in_one_plan() {
    use crate::operation::OperationStatus;
    use crate::state::ChildStatus;

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_path_buf();
    let cache = tempfile::tempdir().unwrap();
    let registry = MockServer::start().await;
    let daemon = daemon_on_pid_engine(&root, "add-two").await;
    let path = two_stopped_workers(&daemon, &root, cache.path(), false).await;

    let (outcome, end) = add(
        &daemon,
        &path,
        cache.path(),
        &registry.uri(),
        &["./a", "./b"],
    )
    .await;
    let outcome = outcome.unwrap();
    assert!(outcome.changed());
    assert!(!outcome.is_failed());
    assert_eq!(end.status, OperationStatus::Succeeded);
    assert_eq!(terminal_detail(&end), Some(ADD_DETAILS.success));
    assert_eq!((end.completed, end.total), (2, 2));
    for container in ["a", "b"] {
        assert_eq!(
            state(&daemon, &path, container).await,
            Some(ChildStatus::Ready),
            "{container}"
        );
    }

    daemon.shutdown().await;
}

/// `add a b` of two declared workers that were stopped, `a` required: when `a` fails, the add
/// fails and `b`, which started beside it, is rolled back, as one `compose::up` of both rolls
/// back what it started.
#[tokio::test]
async fn a_required_worker_that_fails_to_start_rolls_back_the_workers_its_add_started() {
    use crate::operation::OperationStatus;
    use crate::state::ChildStatus;

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_path_buf();
    let cache = tempfile::tempdir().unwrap();
    let registry = MockServer::start().await;
    let daemon = daemon_on_pid_engine(&root, "add-required").await;
    let path = two_stopped_workers(&daemon, &root, cache.path(), false).await;
    let declared = std::fs::read_to_string(&path).unwrap();
    std::fs::write(root.join("crash"), "").unwrap();

    let (outcome, end) = add(
        &daemon,
        &path,
        cache.path(),
        &registry.uri(),
        &["./a", "./b"],
    )
    .await;
    let outcome = outcome.unwrap();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), declared);
    assert!(outcome.is_failed());
    assert!(outcome.changed(), "a start was made, then rolled back");
    assert_eq!(end.status, OperationStatus::Failed);
    assert_eq!(terminal_detail(&end), Some(ADD_DETAILS.failed));
    assert_eq!(state(&daemon, &path, "a").await, Some(ChildStatus::Failed));
    assert!(root.join("b/spawned").exists(), "b started beside a");
    assert!(!runs(&root.join("b/spawned")), "b was rolled back");
    assert_ne!(state(&daemon, &path, "b").await, Some(ChildStatus::Ready));

    daemon.shutdown().await;
}

/// A cancel of `add a b` of two declared workers that were stopped, `b` waiting for `a`, while
/// `b` starts: the add ends cancelled, and `a`, which it started, is rolled back with `b`.
#[tokio::test]
async fn a_cancelled_add_rolls_back_the_workers_it_started() {
    use crate::operation::OperationStatus;
    use crate::state::ChildStatus;

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_path_buf();
    let cache = tempfile::tempdir().unwrap();
    let registry = MockServer::start().await;
    let daemon = daemon_on_pid_engine(&root, "add-cancelled").await;
    let path = two_stopped_workers(&daemon, &root, cache.path(), true).await;
    let declared = std::fs::read_to_string(&path).unwrap();
    // `b` no longer registers: its start runs until the add is cancelled.
    std::fs::write(root.join("hold"), "").unwrap();

    let operation = daemon.operations.create(2).await;
    let finished = spawn_add(
        &daemon,
        &path,
        cache.path(),
        &registry.uri(),
        &["./a", "./b"],
        &operation,
    );
    // `a` is ready, and `b`, started after it, waits to register.
    wait_for(&root.join("b/spawned")).await;
    assert!(runs(&root.join("a/pid")));
    operation.cancel();
    let error = finished.await.unwrap().unwrap_err();
    assert!(
        matches!(error, ComposeError::OperationCancelled { .. }),
        "{error}"
    );
    assert_eq!(
        operation.snapshot().await.status,
        OperationStatus::Cancelled
    );
    assert_eq!(std::fs::read_to_string(&path).unwrap(), declared);
    assert!(!runs(&root.join("a/pid")), "a was rolled back");
    assert!(!runs(&root.join("b/spawned")), "b was stopped");
    for container in ["a", "b"] {
        assert_ne!(
            state(&daemon, &path, container).await,
            Some(ChildStatus::Ready),
            "{container}"
        );
    }

    daemon.shutdown().await;
}

/// `add b c` where both wait for `a`, which runs, and `c`, required, fails beside `b`: the add
/// fails and rolls back `b`, which it started, but not `a`, which ran before it.
#[tokio::test]
async fn a_rollback_leaves_running_the_dependencies_the_add_did_not_start() {
    use crate::operation::OperationStatus;
    use crate::state::ChildStatus;

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_path_buf();
    let cache = tempfile::tempdir().unwrap();
    let registry = MockServer::start().await;
    let daemon = daemon_on_pid_engine(&root, "add-rollback-dependency").await;
    for key in ["a", "b", "c"] {
        std::fs::create_dir(root.join(key)).unwrap();
    }
    let path = root.join("worker-compose.yaml");
    let dir_name = root.display();
    std::fs::write(
        &path,
        format!(
            "startup_timeout: 30s\nstop_timeout: 100ms\ncontainers:\n  a:\n    worker: path://./a\n    scripts:\n      run: echo $$$$ > {dir_name}/a/pid; exec sleep 60\n  b:\n    worker: path://./b\n    start_after: [a]\n    scripts:\n      run: echo $$$$ > {dir_name}/b/spawned; cp {dir_name}/b/spawned {dir_name}/b/pid; exec sleep 60\n  c:\n    worker: path://./c\n    required: true\n    start_after: [a]\n    scripts:\n      run: if [ -e {dir_name}/crash ]; then exit 3; fi; echo $$$$ > {dir_name}/c/pid; exec sleep 60\n"
        ),
    )
    .unwrap();
    let up = crate::state::TEST_PACKAGE_CACHE
        .scope(
            cache.path().to_path_buf(),
            daemon.up(Some(&path), None, "first-up".into()),
        )
        .await
        .unwrap();
    assert_eq!(up.status, crate::lifecycle::OpStatus::Ok);
    for container in ["b", "c"] {
        let down = daemon
            .down(Some(&path), Some(container), format!("stop-{container}"))
            .await
            .unwrap();
        assert_eq!(down.status, crate::lifecycle::OpStatus::Ok);
    }
    std::fs::remove_file(root.join("b/spawned")).unwrap();
    let a_pid = std::fs::read_to_string(root.join("a/pid")).unwrap();
    assert!(runs(&root.join("a/pid")));
    let declared = std::fs::read_to_string(&path).unwrap();
    std::fs::write(root.join("crash"), "").unwrap();

    let (outcome, end) = add(
        &daemon,
        &path,
        cache.path(),
        &registry.uri(),
        &["./b", "./c"],
    )
    .await;
    let outcome = outcome.unwrap();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), declared);
    assert!(outcome.is_failed());
    assert_eq!(end.status, OperationStatus::Failed);
    assert_eq!(state(&daemon, &path, "c").await, Some(ChildStatus::Failed));
    assert!(root.join("b/spawned").exists(), "b started beside c");
    assert!(!runs(&root.join("b/spawned")), "b was rolled back");
    assert_ne!(state(&daemon, &path, "b").await, Some(ChildStatus::Ready));
    assert_eq!(
        std::fs::read_to_string(root.join("a/pid")).unwrap(),
        a_pid,
        "a was not restarted"
    );
    assert!(runs(&root.join("a/pid")), "a still runs");
    assert_eq!(state(&daemon, &path, "a").await, Some(ChildStatus::Ready));

    daemon.shutdown().await;
}
