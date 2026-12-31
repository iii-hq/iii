use super::*;

fn progress(workers: usize) -> Console {
    let mut startup = StartupRows::new(true);
    startup.engine.state = RowState::Ready {
        what: "Ready".to_string(),
        elapsed: Duration::from_secs(2),
    };
    startup.downloads.state = RowState::Skipped("No downloads".to_string());
    startup.containers.state = RowState::Starting {
        what: "Starting".to_string(),
        began: Instant::now(),
    };
    Console {
        startup: Some(startup),
        rows: (0..workers)
            .map(|index| Row {
                key: format!("worker-{index:02}"),
                depth: index % 3,
                state: RowState::Starting {
                    what: "waiting for engine registration".to_string(),
                    began: Instant::now(),
                },
            })
            .collect(),
        ..Console::default()
    }
}

#[tokio::test]
#[ignore = "subprocess fixture for real update producer and owner isolation"]
async fn update_producer_fixture() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("worker-compose.yaml");
    std::fs::write(
        &path,
        "containers:\n  api:\n    worker: package://fixture.invalid/api\n    version: '1.0.0'\n",
    )
    .unwrap();
    let lock = serde_json::json!({"version": 1, "containers": {"api": {
        "worker": "package://fixture.invalid/api", "requested": "1.0.0", "resolved": {
            "name": "api", "registry": "https://fixture.invalid", "version": "1.0.0", "type": "binary",
            "artifacts": {(crate::registry::host_target()): {"url": "https://fixture.invalid/api.tar.gz", "sha256": "a".repeat(64)}}
        }
    }}});
    std::fs::write(
        crate::lockfile::lock_path(&path),
        serde_yaml::to_string(&lock).unwrap(),
    )
    .unwrap();
    let mut startup = StartupProgress::start(true, &path);
    startup.engine_ready();
    in_project_scope(&path, async {
        plan(&[("api".into(), 0), ("unaffected".into(), 1)]);
        ready("api", Duration::ZERO);
        ready("unaffected", Duration::ZERO);
    })
    .await;
    startup.finish(true, "Ready");
    let daemon = crate::daemon::Daemon::start(
        "ws://127.0.0.1:1/ws".into(),
        "update-fixture".into(),
        None,
        crate::daemon::EnginePolicy::External,
    );
    std::fs::write(crate::lockfile::lock_path(&path), "invalid: lock").unwrap();
    let no_op = daemon
        .operations
        .create_with_id("producer-one".into(), 1)
        .await
        .unwrap();
    let result = daemon
        .update(Some(&path), &["api@1.0.0".into()], "producer-one".into())
        .await
        .unwrap();
    assert_eq!(serde_json::to_value(result).unwrap()["changed"], false);
    let event = no_op.snapshot().await.last_event.unwrap();
    assert_eq!(event.phase, "unchanged");
    assert_eq!(event.detail, "Everything already up to date.");
    assert_eq!(event.container.as_deref(), Some("api"));
    assert_eq!(
        std::fs::read_to_string(crate::lockfile::lock_path(&path)).unwrap(),
        "invalid: lock"
    );
    std::fs::write(
        crate::lockfile::lock_path(&path),
        serde_yaml::to_string(&lock).unwrap(),
    )
    .unwrap();
    {
        let state = console().lock().unwrap();
        assert_eq!(state.rows.len(), 2);
        let owner = UpdateOwner {
            project: canonical_project(&path),
            operation: "producer-one".into(),
        };
        assert!(matches!(
            state.updates[&owner]["api"].state,
            UpdateState::Unchanged(_)
        ));
    }
    {
        use wiremock::{Mock, MockServer, ResponseTemplate, matchers};
        let server = MockServer::start().await;
        let arrived = std::sync::Arc::new(tokio::sync::Notify::new());
        let notify = arrived.clone();
        Mock::given(matchers::method("POST"))
            .and(matchers::path("/resolve"))
            .respond_with(move |_: &wiremock::Request| {
                notify.notify_one();
                ResponseTemplate::new(400).set_delay(Duration::from_secs(30))
            })
            .mount(&server)
            .await;
        let operation = daemon
            .operations
            .create_with_id("slow-update".into(), 1)
            .await
            .unwrap();
        let selected = ["api@latest".into()];
        let future = crate::registry::TEST_REGISTRY.scope(
            server.uri(),
            daemon.update(Some(&path), &selected, "slow-update".into()),
        );
        tokio::pin!(future);
        tokio::select! {
            result = &mut future => panic!("update ended before registry delay: {result:?}"),
            _ = tokio::time::timeout(Duration::from_secs(5), arrived.notified()) => {}
        }
        {
            let state = console().lock().unwrap();
            let owner = UpdateOwner {
                project: canonical_project(&path),
                operation: "slow-update".into(),
            };
            assert!(
                matches!(&state.updates[&owner]["api"].state, UpdateState::Active(text) if text == "Resolving dependencies")
            );
            assert_eq!(state.rows.len(), 2);
        }
        let snapshot = operation.snapshot().await;
        let event = snapshot.last_event.unwrap();
        assert_eq!(event.operation_id, "slow-update");
        assert_eq!(event.container.as_deref(), Some("api"));
        assert_eq!(event.phase, "resolving");
        operation.cancel();
        let result = tokio::time::timeout(Duration::from_secs(2), &mut future)
            .await
            .unwrap();
        assert!(result.is_err());
        let state = console().lock().unwrap();
        let owner = UpdateOwner {
            project: canonical_project(&path),
            operation: "slow-update".into(),
        };
        assert!(matches!(
            state.updates[&owner]["api"].state,
            UpdateState::Error(_)
        ));
    }
    update_begin(&path, "producer-two", &["api".into()]);
    update_status(&path, "producer-one", "api", "stale event", true);
    update_finish(&path, "producer-one");
    {
        let state = console().lock().unwrap();
        let owner = UpdateOwner {
            project: canonical_project(&path),
            operation: "producer-two".into(),
        };
        assert!(matches!(
            state.updates[&owner]["api"].state,
            UpdateState::Active(_)
        ));
    }
    let other = dir.path().join("other.yaml");
    std::fs::write(&other, "containers: {}\n").unwrap();
    update_begin(&other, "other-op", &["api".into()]);
    in_project_scope(&other, async {
        plan(&[("api".into(), 0)]);
        failed("api", "FIXTURE", "other project failure");
    })
    .await;
    assert!(matches!(
        console().lock().unwrap().rows[0].state,
        RowState::Ready { .. }
    ));
    update_finish(&other, "other-op");
    update_finish(&path, "producer-two");
    update_begin(&path, "producer-three", &["api".into()]);
    update_status(
        &path,
        "producer-three",
        "api",
        "Updating 1.0.0 → 2.0.0",
        false,
    );
    update_status(
        &path,
        "producer-three",
        "api",
        "Updated 1.0.0 → 2.0.0",
        true,
    );
    update_finish(&path, "producer-three");
    let owner = UpdateOwner {
        project: canonical_project(&path),
        operation: "producer-three".into(),
    };
    assert!(matches!(
        console().lock().unwrap().updates[&owner]["api"].state,
        UpdateState::Updated(_)
    ));
    let requested: Vec<String> = vec![
        "api".into(),
        "dependency".into(),
        "steady".into(),
        "broken".into(),
    ];
    update_begin(&path, "partial-result", &requested);
    let operation = daemon
        .operations
        .create_with_id("partial-result".into(), 2)
        .await
        .unwrap();
    let versions = BTreeMap::from([
        ("api".into(), (Some("1.0.0".into()), "2.0.0".into())),
        ("dependency".into(), (None, "3.0.0".into())),
    ]);
    let up = crate::lifecycle::OpResult {
        operation_id: "partial-result-up".into(),
        status: crate::lifecycle::OpStatus::Failed,
        changed: true,
        containers: vec![
            crate::lifecycle::ContainerResult {
                container: "api".into(),
                state: crate::state::ChildStatus::Ready,
                changed: true,
                error: None,
            },
            crate::lifecycle::ContainerResult {
                container: "steady".into(),
                state: crate::state::ChildStatus::Ready,
                changed: true,
                error: None,
            },
            crate::lifecycle::ContainerResult {
                container: "broken".into(),
                state: crate::state::ChildStatus::Failed,
                changed: true,
                error: None,
            },
        ],
        primary_error: None,
    };
    crate::daemon::finish_updated_workers(&path, "partial-result", &requested, &versions, &up)
        .await;
    update_finish(&path, "partial-result");
    let event = operation.snapshot().await.last_event.unwrap();
    assert_eq!(event.operation_id, "partial-result");
    assert_eq!(event.container.as_deref(), Some("broken"));
    assert_eq!(event.phase, "failed");
    assert_eq!(
        event.detail,
        "Package unchanged, but not ready after restart"
    );
    {
        let state = console().lock().unwrap();
        let owner = UpdateOwner {
            project: canonical_project(&path),
            operation: "partial-result".into(),
        };
        assert!(
            matches!(&state.updates[&owner]["api"].state, UpdateState::Updated(text) if text == "Updated 1.0.0 → 2.0.0")
        );
        assert!(
            matches!(&state.updates[&owner]["dependency"].state, UpdateState::Error(text) if text == "Update failed to 3.0.0")
        );
        assert!(
            matches!(&state.updates[&owner]["steady"].state, UpdateState::Unchanged(text) if text == "Package unchanged")
        );
        assert!(
            matches!(&state.updates[&owner]["broken"].state, UpdateState::Error(text) if text == "Package unchanged, but not ready after restart")
        );
    }
    daemon.shutdown().await;
}

#[test]
fn real_update_producer_preserves_panel_and_isolates_old_events() {
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--ignored",
            "--exact",
            "report::terminal_tests::update_producer_fixture",
            "--nocapture",
        ])
        .env_remove("CLICOLOR_FORCE")
        .env("NO_COLOR", "1")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
    let text = String::from_utf8(output.stderr).unwrap();
    assert!(text.contains("Starting update"), "{text}");
    assert!(text.contains("Everything already up to date."), "{text}");
    assert!(text.contains("Updated 1.0.0 → 2.0.0"), "{text}");
    assert!(!text.contains("stale event"), "{text}");
    assert!(!text.contains('\u{1b}'), "{text}");
}

/// The observer `artifact_update_fixture`'s engine announces on the progress
/// source.
const FIXTURE_OBSERVER: &str = "fixture-progress";

/// The daemon called its progress source with an event `matches` accepts, and
/// the host's answer to that call leaves it to the engine's evaluation of the
/// observers' `on` and filters (decision 55): the progress source has no
/// match hook and no deliver hook, so the answer carries neither `matched`
/// nor `delivered`, and an engine evaluates the fixture's observer against
/// the event.
fn progress_delivered(
    frames: &[serde_json::Value],
    matches: impl Fn(&serde_json::Value) -> bool,
) -> bool {
    let progress = crate::operation::PROGRESS_FUNCTION_ID;
    frames.iter().any(|frame| {
        frame["type"] == "invokefunction"
            && frame["function_id"] == progress
            && matches(&frame["data"])
    }) && frames.iter().any(|frame| {
        frame["type"] == "invocationresult"
            && frame["function_id"] == progress
            && frame.get("matched").is_none()
            && frame.get("delivered").is_none()
            && matches(&frame["result"])
    })
}

#[tokio::test]
#[ignore = "subprocess fixture for metadata-before-download and wire delivery"]
async fn artifact_update_fixture() {
    let state_root = tempfile::tempdir().unwrap();
    // SAFETY: this fixture runs alone in its subprocess, before daemon tasks.
    unsafe {
        std::env::set_var("III_COMPOSE_STATE_DIR", state_root.path());
    }
    use futures::{SinkExt, StreamExt};
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let messages = std::sync::Arc::new(std::sync::Mutex::new(Vec::<serde_json::Value>::new()));
    let received = messages.clone();
    let ready_marker = state_root.path().join("ready");
    let marker_for_engine = ready_marker.clone();
    let transport = tokio::spawn(async move {
        use tokio_tungstenite::tungstenite::Message as Frame;
        let (stream, _) = listener.accept().await.unwrap();
        let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
        // Progress calls the engine routed to their host: the id it sent the
        // host -> the caller's invocation id.
        let mut routed = std::collections::HashMap::<String, serde_json::Value>::new();
        while let Some(Ok(frame)) = socket.next().await {
            if let Ok(text) = frame.to_text() {
                let Ok(value) = serde_json::from_str::<serde_json::Value>(text) else {
                    continue;
                };
                received.lock().unwrap().push(value.clone());
                let reply = |frame: serde_json::Value| Frame::Text(frame.to_string().into());
                if value["type"] == "invokefunction"
                    && value["function_id"] == "engine::workers::register"
                {
                    // An observe.v2 engine: the daemon registers its private
                    // progress source and delivers its own calls.
                    socket
                        .send(reply(serde_json::json!({
                            "type": "workerregistered", "worker_id": "artifact-fixture-worker",
                            "features": ["observe.v1", "observe.v2"]
                        })))
                        .await
                        .unwrap();
                } else if value["type"] == "registerfunction"
                    && value["id"] == crate::operation::PROGRESS_FUNCTION_ID
                {
                    assert_eq!(value["private"], true, "{value}");
                    // A client already observes the progress source.
                    socket.send(reply(serde_json::json!({
                        "type": "functionregistered", "id": crate::operation::PROGRESS_FUNCTION_ID,
                        "namespace": "artifact-fixture", "revision": 1, "local_dispatch": false,
                        "observers": [{ "id": FIXTURE_OBSERVER, "target": "fixture::progress" }]
                    }))).await.unwrap();
                } else if value["type"] == "invokefunction"
                    && value["function_id"] == crate::operation::PROGRESS_FUNCTION_ID
                {
                    // Route the call to its host through the registered SDK
                    // handler, the normal span path.
                    let host_invocation = uuid::Uuid::new_v4().to_string();
                    routed.insert(host_invocation.clone(), value["invocation_id"].clone());
                    socket.send(reply(serde_json::json!({
                        "type": "invokefunction", "invocation_id": host_invocation,
                        "function_id": crate::operation::PROGRESS_FUNCTION_ID, "data": value["data"]
                    }))).await.unwrap();
                } else if value["type"] == "invokefunction" && value["invocation_id"].is_string() {
                    let function = value["function_id"].as_str().unwrap();
                    let result = match function {
                        "engine::workers::list" => {
                            if marker_for_engine.exists() {
                                serde_json::json!({"workers": [{"name": "api", "namespace": "default"}]})
                            } else {
                                serde_json::json!({"workers": []})
                            }
                        }
                        "engine::functions::list" => serde_json::json!({"functions": []}),
                        "configuration::migration-capabilities" => {
                            serde_json::json!({"source_priority_archive_revision": 1})
                        }
                        "configuration::migrate" => serde_json::json!({"action": "missing"}),
                        _ => serde_json::json!({"value": {}}),
                    };
                    socket.send(reply(serde_json::json!({
                        "type": "invocationresult", "invocation_id": value["invocation_id"], "function_id": function, "result": result
                    }))).await.unwrap();
                } else if value["type"] == "invocationresult"
                    && let Some(caller) = value["invocation_id"]
                        .as_str()
                        .and_then(|id| routed.remove(id))
                        .filter(serde_json::Value::is_string)
                {
                    // Answer a caller that waits; the engine strips `matched`
                    // and `delivered`.
                    socket.send(reply(serde_json::json!({
                        "type": "invocationresult", "invocation_id": caller,
                        "function_id": crate::operation::PROGRESS_FUNCTION_ID, "result": value["result"]
                    }))).await.unwrap();
                }
            }
        }
    });
    let server = MockServer::start().await;
    let downloading = std::sync::Arc::new(tokio::sync::Notify::new());
    let signal = downloading.clone();
    Mock::given(matchers::method("GET"))
        .and(matchers::path("/artifact"))
        .respond_with(move |_: &wiremock::Request| {
            signal.notify_one();
            ResponseTemplate::new(200).set_delay(Duration::from_secs(30))
        })
        .mount(&server)
        .await;
    let url = format!("{}/artifact", server.uri());
    Mock::given(matchers::method("POST")).and(matchers::path("/resolve"))
        .respond_with(move |request: &wiremock::Request| {
            let input: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
            let worker = input["worker"].as_str().unwrap();
            let names = if worker == "api" { vec!["api", "dependency"] } else { vec![worker] };
            let graph = names.into_iter().map(|name| serde_json::json!({"name": name, "version": "2.0.0", "type": "binary", "binaries": {(crate::registry::host_target()): {"url": url, "sha256": "a".repeat(64)}}})).collect::<Vec<_>>();
            ResponseTemplate::new(200).set_body_json(serde_json::json!({"graph": graph, "edges": if worker == "api" { serde_json::json!([{"from": "api", "to": "dependency"}]) } else { serde_json::json!([]) }}))
        }).mount(&server).await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("worker-compose.yaml");
    std::fs::write(
        &path,
        "containers:\n  api:\n    worker: package://fixture.invalid/api\n    version: next\n",
    )
    .unwrap();
    let lock = serde_json::json!({"version": 1, "containers": {"api": {"worker": "package://fixture.invalid/api", "requested": "next", "resolved": {"name": "api", "registry": "https://fixture.invalid", "version": "1.0.0", "type": "binary", "artifacts": {(crate::registry::host_target()): {"url": "https://fixture.invalid/old", "sha256": "b".repeat(64)}}}}}});
    std::fs::write(
        crate::lockfile::lock_path(&path),
        serde_yaml::to_string(&lock).unwrap(),
    )
    .unwrap();
    let mut startup = StartupProgress::start(true, &path);
    in_project_scope(&path, async {
        plan(&[("api".into(), 0)]);
        ready("api", Duration::ZERO);
    })
    .await;
    startup.finish(true, "Ready");
    let daemon = crate::daemon::Daemon::start(
        format!("ws://{address}"),
        "artifact-fixture".into(),
        None,
        crate::daemon::EnginePolicy::External,
    );
    tokio::time::sleep(Duration::from_millis(150)).await;
    let other_dir = tempfile::tempdir().unwrap();
    let other = other_dir.path().join("worker-compose.yaml");
    std::fs::create_dir_all(other_dir.path().join("api")).unwrap();
    std::fs::write(
        &other,
        "containers:\n  api:\n    worker: path://./api\n    scripts:\n      run: exit 1\n",
    )
    .unwrap();
    let foreground_before = {
        let state = console().lock().unwrap();
        (
            state.rows.clone(),
            state.downloads.clone(),
            state.startup.as_ref().unwrap().downloads.state.clone(),
            state.startup.as_ref().unwrap().containers.state.clone(),
        )
    };
    daemon
        .up(Some(&other), None, "foreign-up".into())
        .await
        .unwrap();
    let up_isolated = {
        let state = console().lock().unwrap();
        foreground_before
            == (
                state.rows.clone(),
                state.downloads.clone(),
                state.startup.as_ref().unwrap().downloads.state.clone(),
                state.startup.as_ref().unwrap().containers.state.clone(),
            )
    };
    std::fs::write(
        &other,
        "containers:\n  api:\n    worker: package://fixture.invalid/api\n    version: next\n",
    )
    .unwrap();
    let add_operation = daemon
        .operations
        .create_with_id("foreign-add".into(), 1)
        .await
        .unwrap();
    let foreign_selected = ["package://fixture.invalid/api@latest".into()];
    let add = crate::registry::TEST_REGISTRY.scope(
        server.uri(),
        daemon.add(Some(&other), &foreign_selected, "foreign-add".into()),
    );
    tokio::pin!(add);
    tokio::select! {
        result = &mut add => panic!("add ended before artifact: {result:?}"),
        result = tokio::time::timeout(Duration::from_secs(5), downloading.notified()) => { result.unwrap(); }
    }
    let add_isolated = {
        let state = console().lock().unwrap();
        foreground_before
            == (
                state.rows.clone(),
                state.downloads.clone(),
                state.startup.as_ref().unwrap().downloads.state.clone(),
                state.startup.as_ref().unwrap().containers.state.clone(),
            )
    };
    add_operation.cancel();
    assert!(
        tokio::time::timeout(Duration::from_secs(2), &mut add)
            .await
            .unwrap()
            .is_err()
    );
    assert!(
        up_isolated && add_isolated,
        "real entrypoint isolation: up={up_isolated}; add={add_isolated}"
    );
    while tokio::time::timeout(Duration::from_millis(20), downloading.notified())
        .await
        .is_ok()
    {}
    let operation = daemon
        .operations
        .create_with_id("artifact-update".into(), 1)
        .await
        .unwrap();
    let selected = ["api@latest".into()];
    let future = crate::registry::TEST_REGISTRY.scope(
        server.uri(),
        daemon.update(Some(&path), &selected, "artifact-update".into()),
    );
    tokio::pin!(future);
    tokio::select! {
        result = &mut future => panic!("ended before artifact: {result:?}"),
        result = tokio::time::timeout(Duration::from_secs(5), downloading.notified()) => { result.unwrap(); }
    }
    {
        let state = console().lock().unwrap();
        let owner = UpdateOwner {
            project: canonical_project(&path),
            operation: "artifact-update".into(),
        };
        assert!(
            matches!(&state.updates[&owner]["api"].state, UpdateState::Active(text) if text == "Updating 1.0.0 → 2.0.0")
        );
        assert!(
            matches!(&state.updates[&owner]["dependency"].state, UpdateState::Active(text) if text == "Updating to 2.0.0")
        );
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
    {
        let frames = messages.lock().unwrap();
        assert!(
            progress_delivered(&frames, |event| event["operation_id"] == "artifact-update"
                && event["container"] == "api"
                && event["detail"] == "Updating 1.0.0 → 2.0.0"),
            "missing progress delivery: {frames:?}"
        );
        assert!(progress_delivered(&frames, |event| event["container"]
            == "dependency"
            && event["detail"] == "Updating to 2.0.0"));
    }
    operation.cancel();
    assert!(
        tokio::time::timeout(Duration::from_secs(2), &mut future)
            .await
            .unwrap()
            .is_err()
    );
    {
        let state = console().lock().unwrap();
        let owner = UpdateOwner {
            project: canonical_project(&path),
            operation: "artifact-update".into(),
        };
        assert!(
            state.updates[&owner]
                .values()
                .all(|row| matches!(row.state, UpdateState::Error(_) | UpdateState::Cancelled(_)))
        );
    }
    Mock::given(matchers::method("GET"))
        .and(matchers::path("/artifact"))
        .respond_with(ResponseTemplate::new(400))
        .with_priority(1)
        .mount(&server)
        .await;
    let _failure = daemon
        .operations
        .create_with_id("artifact-failure".into(), 1)
        .await
        .unwrap();
    let result = crate::registry::TEST_REGISTRY
        .scope(
            server.uri(),
            daemon.update(Some(&path), &selected, "artifact-failure".into()),
        )
        .await;
    assert!(result.is_err());
    {
        let state = console().lock().unwrap();
        let owner = UpdateOwner {
            project: canonical_project(&path),
            operation: "artifact-failure".into(),
        };
        assert!(
            state.updates[&owner].values().all(
                |row| matches!(&row.state, UpdateState::Error(text) if text.contains("2.0.0"))
            )
        );
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(progress_delivered(&messages.lock().unwrap(), |event| {
        event["operation_id"] == "artifact-failure"
            && event["container"] == "api"
            && event["phase"] == "failed"
            && event["detail"]
                .as_str()
                .is_some_and(|text| text.contains("1.0.0 → 2.0.0"))
    }));
    // POSIX shell archives exercise real process restart and readiness on Unix;
    // metadata, cancellation, download failures, and wire delivery above run everywhere.
    #[cfg(unix)]
    {
        // A verified archive gets past acquisition and through the real restart;
        // the executable then fails readiness, not a synthetic OpResult.
        let mut archive = tar::Builder::new(Vec::new());
        let script = b"#!/bin/sh\nexit 1\n";
        let mut header = tar::Header::new_gnu();
        header.set_size(script.len() as u64);
        header.set_mode(0o755);
        header.set_cksum();
        archive
            .append_data(&mut header, "worker", &script[..])
            .unwrap();
        let archive = archive.into_inner().unwrap();
        let mut gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        std::io::Write::write_all(&mut gzip, &archive).unwrap();
        let archive = gzip.finish().unwrap();
        use sha2::{Digest, Sha256};
        let digest = format!("{:x}", Sha256::digest(&archive));
        server.reset().await;
        Mock::given(matchers::method("GET"))
            .and(matchers::path("/artifact"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(archive))
            .mount(&server)
            .await;
        Mock::given(matchers::method("POST")).and(matchers::path("/resolve"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"graph": [{"name": "api", "version": "2.0.0", "type": "binary", "binaries": {(crate::registry::host_target()): {"url": format!("{}/artifact", server.uri()), "sha256": digest}}}], "edges": []}))).mount(&server).await;
        let _restart = daemon
            .operations
            .create_with_id("real-restart-failure".into(), 1)
            .await
            .unwrap();
        let result = tokio::time::timeout(
            Duration::from_secs(10),
            crate::registry::TEST_REGISTRY.scope(
                server.uri(),
                daemon.update(Some(&path), &selected, "real-restart-failure".into()),
            ),
        )
        .await
        .unwrap()
        .unwrap();
        let outcome = serde_json::to_value(result).unwrap();
        assert_eq!(
            outcome["not_required_failures"],
            serde_json::json!(["api"]),
            "{outcome}"
        );
        assert_eq!(outcome["changed"], true);
        assert_eq!(outcome["version"], "2.0.0");
        {
            let state = console().lock().unwrap();
            let owner = UpdateOwner {
                project: canonical_project(&path),
                operation: "real-restart-failure".into(),
            };
            assert!(
                matches!(&state.updates[&owner]["api"].state, UpdateState::Error(text) if text.contains("1.0.0 → 2.0.0"))
            );
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(progress_delivered(&messages.lock().unwrap(), |event| {
            event["operation_id"] == "real-restart-failure"
                && event["phase"] == "failed"
                && event["detail"]
                    .as_str()
                    .is_some_and(|text| text.contains("1.0.0 → 2.0.0"))
        }));
        server.reset().await;
        let script = format!(
            "#!/bin/sh\ntouch '{}'\nexec sleep 30\n",
            ready_marker.display()
        );
        let mut archive = tar::Builder::new(Vec::new());
        let mut header = tar::Header::new_gnu();
        header.set_size(script.len() as u64);
        header.set_mode(0o755);
        header.set_cksum();
        archive
            .append_data(&mut header, "worker", script.as_bytes())
            .unwrap();
        let mut gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        std::io::Write::write_all(&mut gzip, &archive.into_inner().unwrap()).unwrap();
        let archive = gzip.finish().unwrap();
        let digest = format!("{:x}", Sha256::digest(&archive));
        Mock::given(matchers::method("GET"))
            .and(matchers::path("/artifact"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(archive))
            .mount(&server)
            .await;
        Mock::given(matchers::method("POST")).and(matchers::path("/resolve"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"graph": [{"name": "api", "version": "3.0.0", "type": "binary", "binaries": {(crate::registry::host_target()): {"url": format!("{}/artifact", server.uri()), "sha256": digest}}}], "edges": []}))).mount(&server).await;
        let _success = daemon
            .operations
            .create_with_id("real-restart-success".into(), 1)
            .await
            .unwrap();
        let result = tokio::time::timeout(
            Duration::from_secs(10),
            crate::registry::TEST_REGISTRY.scope(
                server.uri(),
                daemon.update(Some(&path), &selected, "real-restart-success".into()),
            ),
        )
        .await
        .unwrap()
        .unwrap();
        let outcome = serde_json::to_value(result).unwrap();
        assert_eq!(outcome["changed"], true);
        assert_eq!(outcome["version"], "3.0.0");
        assert!(outcome.get("not_required_failures").is_none(), "{outcome}");
        {
            let state = console().lock().unwrap();
            let owner = UpdateOwner {
                project: canonical_project(&path),
                operation: "real-restart-success".into(),
            };
            assert!(
                matches!(&state.updates[&owner]["api"].state, UpdateState::Updated(text) if text == "Updated 2.0.0 → 3.0.0")
            );
            assert!(
                state
                    .rows
                    .iter()
                    .any(|row| row.key == "api" && matches!(row.state, RowState::Ready { .. }))
            );
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(progress_delivered(&messages.lock().unwrap(), |event| {
            event["operation_id"] == "real-restart-success"
                && event["container"] == "api"
                && event["phase"] == "updated"
                && event["detail"] == "Updated 2.0.0 → 3.0.0"
        }));
        daemon
            .up(Some(&path), None, "after-update-up".into())
            .await
            .unwrap();
        {
            let mut state = console().lock().unwrap();
            assert!(
                state
                    .updates
                    .keys()
                    .all(|owner| owner.project != canonical_project(&path)),
                "old update badge survived independent up"
            );
            assert!(
                !state
                    .render(Some((40, 160)))
                    .contains("Updated 2.0.0 → 3.0.0")
            );
        }
    }
    daemon.shutdown().await;
    transport.abort();
}

#[test]
fn metadata_versions_precede_artifact_and_are_delivered_on_wire() {
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--ignored",
            "--exact",
            "report::terminal_tests::artifact_update_fixture",
            "--nocapture",
        ])
        .env("NO_COLOR", "1")
        .env_remove("CLICOLOR_FORCE")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn write_terminal(terminal: &mut vt100::Parser, output: &str) {
    // Match the newline conversion performed by a normal PTY (ONLCR).
    terminal.process(output.replace('\n', "\r\n").as_bytes());
}

fn screen_and_history(terminal: &mut vt100::Parser) -> String {
    let screen = terminal.screen_mut();
    let (_, width) = screen.size();
    screen.set_scrollback(usize::MAX);
    let history = screen.scrollback();
    let mut text = String::new();
    for offset in (1..=history).rev() {
        screen.set_scrollback(offset);
        text.push_str(&screen.rows(0, width).next().unwrap());
        text.push('\n');
    }
    screen.set_scrollback(0);
    text.push_str(&screen.contents());
    text
}

#[test]
fn update_overlay_preserves_tree_health_and_frozen_completion() {
    let mut state = progress(2);
    state.foreground_project = Some("foreground".into());
    state.foreground_active = true;
    state.startup.as_mut().unwrap().finish(true, "Ready");
    for row in &mut state.rows {
        row.state = RowState::Ready {
            what: "Running".into(),
            elapsed: Duration::ZERO,
        };
    }
    let owner = UpdateOwner {
        project: "foreground".into(),
        operation: "update-one".into(),
    };
    state.updates.insert(
        owner.clone(),
        BTreeMap::from([(
            "worker-00".into(),
            UpdateRow {
                state: UpdateState::Active("Updating 1.0.0 → 2.0.0".into()),
                began: Instant::now(),
                finished: None,
            },
        )]),
    );
    let mut terminal = vt100::Parser::new(24, 100, 1000);
    write_terminal(&mut terminal, &state.render(Some((24, 100))));
    let text = screen_and_history(&mut terminal);
    assert!(text.contains("Updating 1.0.0 → 2.0.0"), "{text}");
    assert!(text.contains("Running (2/2)"), "{text}");
    assert!(text.contains("worker-01 Running"), "{text}");
    state.rows[0].state = RowState::Failed;
    write_terminal(&mut terminal, &state.render(Some((24, 100))));
    let text = screen_and_history(&mut terminal);
    assert!(text.contains("Running (1/2)"), "{text}");
    assert!(text.contains("Failed · Updating"), "{text}");
    state.rows[0].state = RowState::Ready {
        what: "Running".into(),
        elapsed: Duration::ZERO,
    };
    let update = state
        .updates
        .get_mut(&owner)
        .unwrap()
        .get_mut("worker-00")
        .unwrap();
    update.state = UpdateState::Updated("Updated 1.0.0 → 2.0.0".into());
    update.finished = Some(Duration::from_secs(3));
    write_terminal(&mut terminal, &state.render(Some((24, 100))));
    let first = terminal.screen().contents();
    state.frame += 1;
    write_terminal(&mut terminal, &state.render(Some((24, 100))));
    assert_eq!(terminal.screen().contents(), first);
    assert_eq!(
        screen_and_history(&mut terminal)
            .matches("worker-00")
            .count(),
        1
    );
}

#[test]
fn update_static_output_has_no_frame_spam_and_qualifies_other_projects() {
    let mut state = progress(1);
    state.foreground_project = Some("foreground".into());
    state.rows[0].state = RowState::Ready {
        what: "Running".into(),
        elapsed: Duration::ZERO,
    };
    state.updates.insert(
        UpdateOwner {
            project: "other".into(),
            operation: "op-other".into(),
        },
        BTreeMap::from([(
            "worker-00".into(),
            UpdateRow {
                state: UpdateState::Active("Starting update".into()),
                began: Instant::now(),
                finished: None,
            },
        )]),
    );
    let first = state.render(None);
    assert!(first.contains("worker-00 Running"), "{first}");
    assert!(
        first.contains("worker-00 (other / op-other) Starting update"),
        "{first}"
    );
    assert!(!first.contains('\u{1b}'));
    for _ in 0..10 {
        state.frame += 1;
        assert!(state.render(None).is_empty());
    }
}

const DOWNLOAD_WORKERS: [(&str, usize); 13] = [
    ("llm-router", 0),
    ("provider-openai", 1),
    ("provider-anthropic", 1),
    ("context-manager", 1),
    ("cron", 0),
    ("harness", 2),
    ("iii-directory", 0),
    ("console", 0),
    ("session-manager", 0),
    ("queue", 0),
    ("web", 0),
    ("state", 0),
    ("shell", 0),
];

#[test]
fn downloaded_workers_keep_one_row_through_every_startup_phase() {
    for (height, width) in [(24, 80), (18, 120)] {
        let mut state = progress(0);
        state.startup.as_mut().unwrap().downloads.state = RowState::Starting {
            what: "Downloading (0/13)".to_string(),
            began: Instant::now(),
        };
        state.startup.as_mut().unwrap().containers.state = RowState::Waiting;
        let mut terminal = vt100::Parser::new(height, width, 1000);
        // Downloads register dynamically, and transfer amounts/rates grow wider
        // as chunks arrive. Real names must fit throughout, not only at 0%.
        for (key, _) in DOWNLOAD_WORKERS {
            state.downloads.push(Row {
                key: key.to_string(),
                depth: 1,
                state: RowState::Downloading {
                    downloaded: 0,
                    total: Some(8 * 1024 * 1024),
                    began: Instant::now() - Duration::from_millis(10),
                },
            });
            write_terminal(&mut terminal, &state.render(Some((height, width))));
        }
        for step in 1..=64 {
            for row in &mut state.downloads {
                if let RowState::Downloading { downloaded, .. } = &mut row.state {
                    *downloaded = step * 16 * 1024;
                }
            }
            write_terminal(&mut terminal, &state.render(Some((height, width))));
            assert!(!state.static_output, "{width}x{height}, chunk {step}");
        }
        for index in 0..13 {
            state.downloads[index].state = RowState::Downloaded {
                downloaded: 1024 * 1024,
                total: Some(1024 * 1024),
                elapsed: Duration::from_secs(1),
            };
            write_terminal(&mut terminal, &state.render(Some((height, width))));
        }
        state.startup.as_mut().unwrap().downloads.state = RowState::Ready {
            what: "Complete (13)".to_string(),
            elapsed: Duration::from_secs(1),
        };
        state.startup.as_mut().unwrap().containers.state = RowState::Starting {
            what: "Starting (0/13)".to_string(),
            began: Instant::now(),
        };
        state.rows = DOWNLOAD_WORKERS
            .iter()
            .map(|(key, depth)| Row {
                key: (*key).to_string(),
                depth: *depth,
                state: RowState::Waiting,
            })
            .collect();
        write_terminal(&mut terminal, &state.render(Some((height, width))));
        let text = screen_and_history(&mut terminal);
        assert!(!state.static_output, "{width}x{height}: {text}");
        assert_eq!(text.matches("100%").count(), 13, "{text}");
        for (index, (key, _)) in DOWNLOAD_WORKERS.iter().enumerate() {
            for phase in [
                "starting",
                "installing package",
                "configuring",
                "waiting for engine registration",
                "ready",
            ] {
                state.rows[index].state = if phase == "ready" {
                    RowState::Ready {
                        what: phase.to_string(),
                        elapsed: Duration::from_secs(1),
                    }
                } else {
                    RowState::Starting {
                        what: phase.to_string(),
                        began: Instant::now(),
                    }
                };
                write_terminal(&mut terminal, &state.render(Some((height, width))));
                let text = screen_and_history(&mut terminal);
                assert_eq!(text.matches(key).count(), 1, "{text}");
                assert!(text.contains(&format!("{key} {phase}")), "{text}");
            }
        }
        write_terminal(
            &mut terminal,
            &state.line("compose diagnostic", Some((height, width))),
        );
        state.startup.as_mut().unwrap().finish(true, "Ready");
        write_terminal(&mut terminal, &state.render(Some((height, width))));
        let text = screen_and_history(&mut terminal);
        for (key, _) in DOWNLOAD_WORKERS {
            assert_eq!(text.matches(key).count(), 1, "{text}");
            assert!(text.contains(&format!("✓ {key} ready")), "{text}");
        }
        assert!(!text.contains("100%"), "{text}");
        assert_eq!(text.matches("Engine Ready").count(), 1, "{text}");
        assert_eq!(text.matches("compose diagnostic").count(), 1, "{text}");
    }
}

#[test]
fn nested_warnings_settle_from_active_panel_at_normal_narrow_and_resized_sizes() {
    use crate::config::{EmptyEnvDiagnostic, EmptyValueSource};
    for (height, width, resize) in [(24, 100, false), (24, 28, false), (24, 100, true)] {
        let mut state = progress(0);
        state.startup = None;
        state.rows = vec![
            Row {
                key: "alpha".into(),
                depth: 0,
                state: RowState::Starting {
                    what: "waiting".into(),
                    began: Instant::now(),
                },
            },
            Row {
                key: "beta".into(),
                depth: 1,
                state: RowState::Starting {
                    what: "waiting".into(),
                    began: Instant::now(),
                },
            },
        ];
        let mut terminal = vt100::Parser::new(height, width, 1000);
        let active = state.render(Some((height, width)));
        write_terminal(&mut terminal, &active);
        state.rows[0].state = RowState::Ready {
            what: "ready".into(),
            elapsed: Duration::ZERO,
        };
        state.rows[1].state = RowState::Ready {
            what: "ready".into(),
            elapsed: Duration::ZERO,
        };
        if resize {
            terminal.screen_mut().set_size(height, 18);
            state.observe_size(Some((height, 18)));
        }
        let diagnostics = [
            EmptyEnvDiagnostic {
                worker: "alpha".into(),
                path: "alpha.env".into(),
                name: "SAFE_NAME".into(),
                source: EmptyValueSource::SystemUnset,
            },
            EmptyEnvDiagnostic {
                worker: "beta".into(),
                path: "beta.env".into(),
                name: "OTHER_NAME".into(),
                source: EmptyValueSource::SystemNonEmpty,
            },
        ];
        state.settled_env_warnings = diagnostics.to_vec();
        let output =
            settled_warning_output(&mut state, Some((height, if resize { 18 } else { width })));
        write_terminal(&mut terminal, &output);
        let text = screen_and_history(&mut terminal);
        for token in [
            "alpha ready",
            "⚠ alpha",
            "SAFE_NAME",
            "beta ready",
            "⚠ beta",
            "OTHER_NAME",
        ] {
            assert!(
                text.contains(token),
                "{height}x{width} resize={resize}, missing {token}: {text:?}"
            );
        }
        let ar = text.find("alpha ready").unwrap();
        let aw = text.find("⚠ alpha").unwrap();
        let br = text.find("beta ready").unwrap();
        let bw = text.find("⚠ beta").unwrap();
        assert!(
            ar < aw && aw < br && br < bw,
            "{height}x{width} resize={resize}: {text:?}"
        );
        if !resize && width == 100 {
            assert!(
                !text.contains("Starting") && !text.contains("waiting"),
                "stale rows: {text:?}"
            );
        }
        if !resize && width == 100 {
            assert!(
                output.contains("\x1b["),
                "fitting animated region should be cleared"
            );
        }
    }
}

#[test]
fn static_downloads_report_transitions_not_chunks_or_indentation_changes() {
    for size in [None, Some((3, 80)), Some((24, 20))] {
        let began = Instant::now();
        let mut state = Console {
            downloads: vec![Row {
                key: "provider-anthropic".to_string(),
                depth: 1,
                state: RowState::Downloading {
                    downloaded: 0,
                    total: None,
                    began,
                },
            }],
            ..Console::default()
        };
        let mut output = if size == Some((3, 80)) {
            // A previously animated panel becomes unsafe after a resize.
            state.render(Some((24, 80)));
            state.render(size)
        } else {
            state.render(size)
        };
        for chunk in 1..=512 {
            state.downloads[0].state = RowState::Downloading {
                downloaded: chunk * 16 * 1024,
                total: Some(8 * 1024 * 1024),
                began,
            };
            let update = state.render(size);
            assert!(update.is_empty(), "{size:?}, chunk {chunk}: {update}");
        }
        state.downloads[0].state = RowState::Downloaded {
            downloaded: 8 * 1024 * 1024,
            total: Some(8 * 1024 * 1024),
            elapsed: Duration::from_secs(1),
        };
        output.push_str(&state.render(size));
        state.rows = vec![Row {
            key: "provider-anthropic".to_string(),
            depth: 3,
            state: RowState::Waiting,
        }];
        assert!(
            state.render(size).is_empty(),
            "planning reprinted a download"
        );
        state.rows[0].state = RowState::Starting {
            what: "configuring".to_string(),
            began: Instant::now(),
        };
        output.push_str(&state.render(size));
        state.rows[0].state = RowState::Ready {
            what: "ready".to_string(),
            elapsed: Duration::from_secs(1),
        };
        output.push_str(&state.render(size));
        assert_eq!(output.matches("100%").count(), 1, "{output}");
        assert_eq!(output.matches("configuring").count(), 1, "{output}");
        assert_eq!(
            output.matches("✓ provider-anthropic ready").count(),
            1,
            "{output}"
        );
        assert!(!output.contains('\x1b'), "{output:?}");
    }
}

#[test]
fn completed_download_does_not_claim_worker_readiness() {
    let row = Row {
        key: "api".to_string(),
        depth: 1,
        state: RowState::Downloaded {
            downloaded: 1024,
            total: Some(1024),
            elapsed: Duration::from_secs(1),
        },
    };
    let text = render_row(&row, 0, false);
    assert!(text.contains("100%"), "{text}");
    assert!(!text.contains(OK), "{text}");
}

#[test]
fn startup_preserves_one_ready_line_per_worker_and_engine_at_small_terminal_sizes() {
    for (height, width) in [
        (24, 120),
        (16, 120),
        (15, 120),
        (14, 120),
        (40, 40),
        (24, 40),
    ] {
        let mut state = progress(13);
        let mut terminal = vt100::Parser::new(height, width, 1000);
        for frame in 0..20 {
            state.frame = frame;
            write_terminal(&mut terminal, &state.render(Some((height, width))));
        }
        for index in 0..state.rows.len() {
            state.rows[index].state = RowState::Ready {
                what: "ready".to_string(),
                elapsed: Duration::from_millis(612),
            };
            write_terminal(&mut terminal, &state.render(Some((height, width))));
        }
        state.startup.as_mut().unwrap().finish(true, "Ready");
        write_terminal(&mut terminal, &state.render(Some((height, width))));

        let text = screen_and_history(&mut terminal);
        for name in std::iter::once("Engine Ready".to_string())
            .chain((0..13).map(|index| format!("worker-{index:02} ready")))
        {
            assert_eq!(text.matches(&name).count(), 1, "{width}x{height}: {text}");
        }
    }
}

#[test]
fn adding_workers_beyond_the_screen_keeps_the_confirmed_engine_line_once() {
    let mut state = progress(0);
    let mut terminal = vt100::Parser::new(15, 80, 1000);
    write_terminal(&mut terminal, &state.render(Some((15, 80))));
    state.rows = progress(13).rows;
    for frame in 0..20 {
        state.frame = frame;
        write_terminal(&mut terminal, &state.render(Some((15, 80))));
    }

    let text = screen_and_history(&mut terminal);
    assert_eq!(text.matches("Engine Ready").count(), 1, "{text}");
}

#[test]
fn a_wrapping_status_switches_to_static_output_without_overwriting_prior_lines() {
    let mut state = progress(1);
    let mut terminal = vt100::Parser::new(20, 80, 1000);
    write_terminal(&mut terminal, "keep this log\n");
    write_terminal(&mut terminal, &state.render(Some((20, 80))));
    state.rows[0].state = RowState::Starting {
        what: "waiting for a worker in a very long directory ".repeat(3),
        began: Instant::now(),
    };
    for frame in 0..10 {
        state.frame = frame;
        write_terminal(&mut terminal, &state.render(Some((20, 80))));
    }
    state.rows[0].state = RowState::Ready {
        what: "ready".to_string(),
        elapsed: Duration::from_secs(1),
    };
    write_terminal(&mut terminal, &state.render(Some((20, 80))));

    let text = screen_and_history(&mut terminal);
    assert!(text.starts_with("keep this log\n"), "{text}");
    assert_eq!(text.matches("Engine Ready").count(), 1, "{text}");
    assert_eq!(text.matches("worker-00 ready").count(), 1, "{text}");
}

#[test]
fn smaller_panels_erase_removed_rows() {
    let mut state = progress(3);
    let mut terminal = vt100::Parser::new(24, 80, 1000);
    write_terminal(&mut terminal, &state.render(Some((24, 80))));
    state.rows.truncate(1);
    write_terminal(&mut terminal, &state.render(Some((24, 80))));

    let text = screen_and_history(&mut terminal);
    assert!(text.contains("worker-00"), "{text}");
    assert!(
        !text.contains("worker-01") && !text.contains("worker-02"),
        "{text}"
    );
}

#[test]
fn logs_remain_above_the_panel_even_when_they_wrap_or_span_lines() {
    let mut state = progress(2);
    let mut terminal = vt100::Parser::new(10, 80, 1000);
    write_terminal(&mut terminal, &state.render(Some((10, 80))));
    let message = format!("error: {}\nsecond diagnostic", "long path/".repeat(15));
    write_terminal(&mut terminal, &state.line(&message, Some((10, 80))));
    write_terminal(&mut terminal, &state.render(Some((10, 80))));

    let text = screen_and_history(&mut terminal);
    assert_eq!(text.matches("error:").count(), 1, "{text}");
    assert_eq!(text.matches("second diagnostic").count(), 1, "{text}");
    assert_eq!(text.matches("Engine Ready").count(), 1, "{text}");
}

#[test]
fn logging_during_static_fallback_restores_rows_erased_with_the_previous_panel() {
    let mut state = progress(1);
    let mut terminal = vt100::Parser::new(20, 80, 1000);
    write_terminal(&mut terminal, &state.render(Some((20, 80))));
    state.rows[0].state = RowState::Starting {
        what: "a status that now wraps onto multiple terminal lines ".repeat(3),
        began: Instant::now(),
    };
    write_terminal(&mut terminal, &state.line("new diagnostic", Some((20, 80))));

    let text = screen_and_history(&mut terminal);
    assert_eq!(text.matches("Engine Ready").count(), 1, "{text}");
}

#[test]
fn resizing_stops_cursor_updates_even_when_a_log_arrives_before_the_next_frame() {
    for size in [(3, 80), (24, 25), (40, 120)] {
        let mut state = progress(2);
        let mut terminal = vt100::Parser::new(24, 80, 1000);
        write_terminal(&mut terminal, &state.render(Some((24, 80))));
        terminal.screen_mut().set_size(size.0, size.1);

        let output = state.line("new diagnostic", Some(size));
        assert_eq!(output, "new diagnostic\n");
        write_terminal(&mut terminal, &output);
        assert!(state.render(Some(size)).is_empty());
        // Growing the terminal again must not repaint already committed rows.
        assert!(state.render(Some((40, 120))).is_empty());
    }
}

#[test]
fn missing_dimensions_use_static_state_changes_without_spinner_ticks() {
    let mut state = progress(1);
    let first = state.render(None);
    assert!(first.contains("Engine Ready"), "{first}");
    assert!(!FRAMES.iter().any(|frame| first.contains(frame)), "{first}");
    state.frame += 1;
    assert!(state.render(None).is_empty());
    state.rows[0].state = RowState::Ready {
        what: "ready".to_string(),
        elapsed: Duration::from_millis(25),
    };
    let output = state.render(None);
    assert!(output.contains("worker-00 ready"), "{output}");
    assert!(!output.contains("Engine"), "{output}");
}

#[test]
fn colored_unicode_rows_fit_by_display_width_and_not_ansi_byte_length() {
    let mut state = Console {
        rows: vec![Row {
            key: "\x1b[32m日本語\x1b[0m".to_string(),
            depth: 0,
            state: RowState::Waiting,
        }],
        ..Console::default()
    };
    let mut terminal = vt100::Parser::new(4, 20, 1000);
    write_terminal(&mut terminal, "saved log\n");
    for frame in 0..10 {
        state.frame = frame;
        write_terminal(&mut terminal, &state.render(Some((4, 20))));
    }
    let text = screen_and_history(&mut terminal);
    assert_eq!(text, "saved log\n· 日本語 Pending");
}

#[test]
fn wide_characters_that_would_wrap_do_not_move_the_cursor_into_earlier_logs() {
    let mut state = Console {
        rows: vec![Row {
            key: "a日本語日本語".to_string(),
            depth: 0,
            state: RowState::Waiting,
        }],
        ..Console::default()
    };
    let first = state.render(Some((10, 10)));
    assert!(!first.contains('\x1b'), "{first:?}");
    assert!(state.render(Some((10, 10))).is_empty());
}

fn cancelled_retry_output() -> String {
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--ignored",
            "--exact",
            "report::terminal_tests::cancelled_retry_fixture",
            "--nocapture",
        ])
        .env_remove("CLICOLOR_FORCE")
        .env("NO_COLOR", "1")
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    String::from_utf8(output.stderr).unwrap()
}

#[test]
fn cancelled_retries_report_the_final_state() {
    let text = cancelled_retry_output();
    let cancelled = text.find("Containers Cancelled").unwrap();
    assert!(text[cancelled..].contains("api Cancelled"), "{text}");
    assert!(!text[cancelled..].contains("Retrying"), "{text}");
}

#[test]
fn zero_change_summaries_do_not_claim_workers_are_already_running() {
    let text = cancelled_retry_output();
    assert!(text.contains("up: 0 of 2 changed"), "{text}");
    assert!(!text.contains("already in place"), "{text}");
}

#[tokio::test]
#[ignore = "subprocess fixture for cancellation and zero-change summaries"]
async fn cancelled_retry_fixture() {
    let mut progress = StartupProgress::start(true, Path::new("/tmp/startup-fixture"));
    progress.engine_ready();
    progress.downloads_starting();
    containers_starting();
    plan(&[("api".to_string(), 0)]);
    retry_waiting("api", 1, 3, Duration::from_secs(10));
    progress.finish(false, "Cancelled");
    summary_ok("up", 0, 2, Duration::from_millis(100));
}

#[tokio::test]
#[ignore = "subprocess fixture for independent persistent-panel regression checks"]
async fn coordinator_persistent_panel_regressions_fixture() {
    let dir = tempfile::tempdir().unwrap();
    let foreground = dir.path().join("foreground.yaml");
    let other = dir.path().join("other.yaml");
    std::fs::write(&foreground, "containers: {}\n").unwrap();
    std::fs::write(&other, "containers: {}\n").unwrap();
    let mut startup = StartupProgress::start(true, &foreground);
    startup.engine_ready();
    in_project_scope(&foreground, async {
        plan(&[("api".into(), 0)]);
        ready("api", Duration::ZERO);
    })
    .await;
    startup.finish(true, "Ready");

    let original_header = console()
        .lock()
        .unwrap()
        .startup
        .as_ref()
        .unwrap()
        .containers
        .state
        .clone();
    in_project_scope(&other, async {
        containers_starting();
    })
    .await;
    let foreign_changed_header = console()
        .lock()
        .unwrap()
        .startup
        .as_ref()
        .unwrap()
        .containers
        .state
        != original_header;

    in_project_scope(&foreground, async {
        starting("api", "stopping");
        stopped("api");
    })
    .await;
    let stopped_still_spins = matches!(
        console().lock().unwrap().rows[0].state,
        RowState::Starting { .. } | RowState::Retrying { .. }
    );
    assert!(
        !foreign_changed_header && !stopped_still_spins,
        "persistent panel regressions: foreign_project_changed_foreground_header={foreign_changed_header}; stopped_worker_still_spins={stopped_still_spins}"
    );
}

#[test]
fn coordinator_persistent_panel_regressions() {
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--ignored",
            "--exact",
            "report::terminal_tests::coordinator_persistent_panel_regressions_fixture",
            "--nocapture",
        ])
        .env_remove("CLICOLOR_FORCE")
        .env("NO_COLOR", "1")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[tokio::test]
#[ignore = "subprocess fixture for update without package workers"]
async fn coordinator_empty_update_fixture() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("worker-compose.yaml");
    std::fs::write(&path, "containers:\n  api:\n    worker: path://.\n").unwrap();
    let mut startup = StartupProgress::start(true, &path);
    startup.engine_ready();
    startup.finish(true, "Ready");
    let daemon = crate::daemon::Daemon::start(
        "ws://127.0.0.1:1/ws".into(),
        "empty-update-fixture".into(),
        None,
        crate::daemon::EnginePolicy::External,
    );
    in_project_scope(&path, async {
        plan(&[("api".into(), 0)]);
        ready("api", Duration::ZERO);
    })
    .await;
    let rows_before = console().lock().unwrap().rows.clone();
    let operation = daemon
        .operations
        .create_with_id("empty-update".into(), 0)
        .await
        .unwrap();
    let result = daemon
        .update(Some(&path), &[], "empty-update".into())
        .await
        .unwrap();
    assert_eq!(serde_json::to_value(result).unwrap()["changed"], false);
    assert!(
        console().lock().unwrap().rows == rows_before,
        "no-op changed lifecycle rows"
    );
    let event = operation.snapshot().await.last_event.unwrap();
    assert_eq!(event.operation_id, "empty-update");
    assert_eq!(event.container, None);
    assert_eq!(event.phase, "unchanged");
    assert_eq!(event.detail, "Everything already up to date.");
    daemon.shutdown().await;
}

#[test]
fn coordinator_empty_update_reports_no_changes() {
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--ignored",
            "--exact",
            "report::terminal_tests::coordinator_empty_update_fixture",
            "--nocapture",
        ])
        .env_remove("CLICOLOR_FORCE")
        .env("NO_COLOR", "1")
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(
        stderr.contains("Everything already up to date."),
        "missing no-op feedback: {stderr}"
    );
}

#[tokio::test]
#[ignore = "isolated subprocess for bare daemon lifecycle ownership"]
async fn bare_daemon_panel_fixture() {
    let root = tempfile::tempdir().unwrap();
    // SAFETY: isolated fixture, before daemon tasks.
    unsafe {
        std::env::set_var("III_COMPOSE_STATE_DIR", root.path());
    }
    let path = root.path().join("worker-compose.yaml");
    std::fs::write(
        &path,
        "containers:\n  api:\n    worker: path://.\n    scripts:\n      run: exit 1\n",
    )
    .unwrap();
    let daemon = crate::daemon::Daemon::start(
        "ws://127.0.0.1:1/ws".into(),
        "bare-fixture".into(),
        None,
        crate::daemon::EnginePolicy::External,
    );
    let up = daemon.up(Some(&path), None, "bare-up".into());
    tokio::pin!(up);
    tokio::select! {
        result = &mut up => panic!("up ended before observation: {result:?}"),
        _ = tokio::time::sleep(Duration::from_millis(150)) => {}
    }
    {
        let mut state = console().lock().unwrap();
        assert!(state.startup.is_none());
        assert!(
            state
                .rows
                .iter()
                .any(|row| row.key == "api" && matches!(row.state, RowState::Starting { .. })),
            "bare up has no active panel"
        );
        let before = state.rows.clone();
        state.static_output = false;
        state.size = None;
        state.drawn = 0;
        let frame = state.render(Some((40, 120)));
        let mut terminal = vt100::Parser::new(40, 120, 0);
        write_terminal(&mut terminal, &frame);
        assert!(terminal.screen().contents().contains("api"));
        state.rows = before;
    }
    let other = root.path().join("other.yaml");
    std::fs::write(
        &other,
        "containers:\n  api:\n    worker: path://.\n    scripts:\n      run: exit 1\n",
    )
    .unwrap();
    let before = console().lock().unwrap().rows.clone();
    in_project_scope(&other, async {
        plan(&[("api".into(), 0)]);
        ready("api", Duration::ZERO);
        plan_done();
    })
    .await;
    assert!(
        console().lock().unwrap().rows == before,
        "foreign operation replaced bare active panel"
    );
    let outcome = tokio::time::timeout(Duration::from_secs(15), &mut up)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(outcome.status, crate::lifecycle::OpStatus::Ok);
    assert!(
        console().lock().unwrap().rows.is_empty(),
        "completed ephemeral plan retained rows"
    );
    let restart = daemon.restart(Some(&path), Some("api"), "bare-restart".into());
    tokio::pin!(restart);
    tokio::select! {
        result = &mut restart => panic!("restart ended before observation: {result:?}"),
        _ = tokio::time::sleep(Duration::from_millis(150)) => {}
    }
    assert!(
        console()
            .lock()
            .unwrap()
            .rows
            .iter()
            .any(|row| row.key == "api")
    );
    tokio::time::timeout(Duration::from_secs(15), &mut restart)
        .await
        .unwrap()
        .unwrap();
    assert!(console().lock().unwrap().rows.is_empty());
    let declarations = [crate::edit::WorkerInput::Definition(
        serde_json::json!({"worker": "path://./extra", "scripts": {"run": "/bin/false"}})
            .as_object()
            .unwrap()
            .clone(),
    )];
    std::fs::create_dir(root.path().join("extra")).unwrap();
    let add = daemon.add_configured(Some(&path), &declarations, "bare-add".into());
    tokio::pin!(add);
    tokio::select! {
        result = &mut add => panic!("add ended before observation: {result:?}"),
        _ = tokio::time::sleep(Duration::from_millis(150)) => {}
    }
    assert!(
        console()
            .lock()
            .unwrap()
            .rows
            .iter()
            .any(|row| row.key == "extra")
    );
    tokio::time::timeout(Duration::from_secs(30), &mut add)
        .await
        .unwrap()
        .unwrap();
    assert!(console().lock().unwrap().rows.is_empty());
    // Path-only update uses the real no-op entrypoint and must not invent a panel.
    let result = daemon
        .update(Some(&path), &[], "bare-update".into())
        .await
        .unwrap();
    assert_eq!(serde_json::to_value(result).unwrap()["changed"], false);
    assert!(console().lock().unwrap().rows.is_empty());
    daemon.shutdown().await;
}

#[test]
fn bare_daemon_up_owns_an_active_panel() {
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--ignored",
            "--exact",
            "report::terminal_tests::bare_daemon_panel_fixture",
            "--nocapture",
        ])
        .env("NO_COLOR", "1")
        .env_remove("CLICOLOR_FORCE")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[tokio::test]
#[ignore = "isolated subprocess for foreign lifecycle output"]
async fn foreign_lifecycle_output_fixture() {
    let root = tempfile::tempdir().unwrap();
    let a = root.path().join("a.yaml");
    let b = root.path().join("b.yaml");
    std::fs::write(&a, "containers: {}\n").unwrap();
    std::fs::write(&b, "containers: {}\n").unwrap();
    let mut startup = StartupProgress::start(false, &a);
    in_project_scope(&a, async {
        plan(&[("api".into(), 0)]);
        ready("api", Duration::ZERO);
    })
    .await;
    startup.finish(true, "Ready");
    let before = console().lock().unwrap().rows.clone();
    in_project_scope(&b, async {
        plan_full(&[("api".into(), 0)]);
        starting("api", "foreign-start");
        completed("api", "foreign-complete", Duration::ZERO);
        ready("api", Duration::ZERO);
        failed("api", "FOREIGN_ERROR", "foreign-failure");
        unchanged("api", "foreign-unchanged");
        stopped("api");
        rolled_back("api");
        restarting("api");
        retry_waiting("api", 1, 2, Duration::from_secs(1));
        retry_starting("api", 1, 2);
        retry_recovered("api", 1, 2, Duration::ZERO);
        not_required_failed(&["api".into()]);
        summary_ok("foreign-up", 1, 1, Duration::ZERO);
        summary_failed("foreign-up", "FOREIGN_ERROR", Duration::ZERO);
        plan_done();
    })
    .await;
    assert!(console().lock().unwrap().rows == before);
    in_project_scope(&a, async {
        restarting("api");
        summary_ok("foreground-up", 0, 1, Duration::ZERO);
    })
    .await;
}

#[test]
fn foreign_lifecycle_lines_identify_project_without_relabeling_foreground() {
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--ignored",
            "--exact",
            "report::terminal_tests::foreign_lifecycle_output_fixture",
            "--nocapture",
        ])
        .env("NO_COLOR", "1")
        .env_remove("CLICOLOR_FORCE")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    for token in [
        "foreign-start",
        "foreign-complete",
        "ready",
        "FOREIGN_ERROR",
        "foreign-unchanged",
        "stopped",
        "rolled back",
        "restarting",
        "Retry",
        "foreign-up",
        "is not required",
    ] {
        let lines: Vec<_> = stderr
            .lines()
            .filter(|line| line.contains(token) && !line.contains("Pending"))
            .collect();
        assert!(!lines.is_empty(), "missing {token}: {stderr}");
        for line in lines {
            // The foreground ready transition precedes the foreign callbacks.
            if token == "ready" && !line.contains("b.yaml") {
                continue;
            }
            if token == "restarting" && !line.contains("b.yaml") {
                continue;
            }
            assert!(
                line.contains(&format!("{}b.yaml: ", std::path::MAIN_SEPARATOR)),
                "unqualified {token}: {line}"
            );
        }
    }
    assert!(
        stderr
            .lines()
            .any(|line| line.contains("foreground-up") && !line.contains("a.yaml"))
    );
}

#[tokio::test]
#[ignore = "isolated subprocess for retry-only ownership"]
async fn retry_only_ownership_fixture() {
    let root = tempfile::tempdir().unwrap();
    let a = root.path().join("a.yaml");
    let b = root.path().join("b.yaml");
    std::fs::write(&a, "containers: {}\n").unwrap();
    std::fs::write(&b, "containers: {}\n").unwrap();
    in_project_scope(&b, async {
        retry_waiting("api", 2, 3, Duration::from_secs(6));
    })
    .await;
    in_project_scope(&a, async {
        plan(&[("web".into(), 0)]);
    })
    .await;
    assert_eq!(
        console().lock().unwrap().panel_project,
        Some(canonical_project(&a)),
        "retry-only feedback blocked new plan"
    );
    in_project_scope(&a, async {
        starting("web", "starting");
    })
    .await;
    let before = console().lock().unwrap().rows.clone();
    in_project_scope(&b, async {
        plan(&[("api".into(), 0)]);
        plan_done();
    })
    .await;
    assert!(
        console().lock().unwrap().rows == before,
        "active planned owner was stolen"
    );
    in_project_scope(&a, async {
        plan_done();
    })
    .await;
    in_project_scope(&b, async {
        retry_waiting("api", 2, 3, Duration::from_secs(6));
        unchanged("api", "not running");
    })
    .await;
    in_project_scope(&a, async {
        plan_full(&[("web".into(), 0)]);
    })
    .await;
    assert_eq!(
        console().lock().unwrap().panel_project,
        Some(canonical_project(&a)),
        "settled retry retained exclusive ownership"
    );
    in_project_scope(&a, async {
        plan_done();
    })
    .await;
    in_project_scope(&b, async {
        retry_waiting("api", 2, 3, Duration::from_secs(6));
        retries_cancelled(&["api".into()]);
    })
    .await;
    {
        let state = console().lock().unwrap();
        assert!(
            state.rows.is_empty(),
            "cancelled retry persists without a next operation"
        );
        assert!(state.panel_project.is_none());
    }
}

#[test]
fn retry_only_feedback_yields_to_a_new_plan() {
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--ignored",
            "--exact",
            "report::terminal_tests::retry_only_ownership_fixture",
            "--nocapture",
        ])
        .env("NO_COLOR", "1")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

// This fixture launches POSIX shell commands to drive the real supervisor.
#[cfg(unix)]
#[tokio::test]
#[ignore = "isolated subprocess for real supervisor cancellation"]
async fn supervisor_down_releases_retry_fixture() {
    use crate::daemon::{Daemon, EnginePolicy};
    use futures::{SinkExt, StreamExt};
    let state = tempfile::tempdir().unwrap();
    // SAFETY: setup before any daemon task exists.
    unsafe { std::env::set_var("III_COMPOSE_STATE_DIR", state.path()) };
    let marker = state.path().join("b-ready");
    let marker_engine = marker.clone();

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                return;
            };
            let marker = marker_engine.clone();
            tokio::spawn(async move {
                let Ok(mut socket) = tokio_tungstenite::accept_async(stream).await else {
                    return;
                };
                let hello = crate::sandbox::tests::engine_hello();
                if socket.send(hello).await.is_err() {
                    return;
                }
                while let Some(Ok(frame)) = socket.next().await {
                    let Ok(text) = frame.to_text() else { continue };
                    let Ok(value) = serde_json::from_str::<serde_json::Value>(text) else {
                        continue;
                    };
                    if value["type"] == "invokefunction" && value["invocation_id"].is_string() {
                        let function = value["function_id"]
                            .as_str()
                            .unwrap_or_default()
                            .to_string();
                        let result = match function.as_str() {
                            "engine::workers::list" => {
                                if marker.exists() {
                                    serde_json::json!({"workers": [{"name": "api", "namespace": "default"}]})
                                } else {
                                    serde_json::json!({"workers": []})
                                }
                            }
                            "engine::functions::list" => serde_json::json!({"functions": []}),
                            "configuration::migration-capabilities" => {
                                serde_json::json!({"source_priority_archive_revision": 1})
                            }
                            "configuration::migrate" => serde_json::json!({"action": "missing"}),
                            _ => serde_json::json!({"value": {}}),
                        };
                        let reply = serde_json::json!({"type": "invocationresult", "invocation_id": value["invocation_id"], "function_id": function, "result": result});
                        if socket
                            .send(tokio_tungstenite::tungstenite::Message::Text(
                                reply.to_string().into(),
                            ))
                            .await
                            .is_err()
                        {
                            return;
                        }
                    }
                }
            });
        }
    });

    let root = tempfile::tempdir().unwrap();
    let b_dir = root.path().join("b");
    let a_dir = root.path().join("a");
    std::fs::create_dir_all(b_dir.join("api")).unwrap();
    std::fs::create_dir_all(a_dir.join("web")).unwrap();
    let b = b_dir.join("worker-compose.yaml");
    let a = a_dir.join("worker-compose.yaml");
    std::fs::write(
        &b,
        format!(
            "startup_timeout: 5s\nstop_timeout: 100ms\ncontainers:\n  api:\n    worker: path://./api\n    scripts:\n      run: \"touch '{}'; sleep 2; exit 1\"\n    restart:\n      condition: on-failure\n      delay: 6s\n      max_delay: 6s\n      max_attempts: 3\n      window: 2m\n",
            marker.display()
        ),
    )
    .unwrap();
    std::fs::write(
        &a,
        "startup_timeout: 2s\nstop_timeout: 100ms\ncontainers:\n  web:\n    worker: path://./web\n    scripts:\n      run: \"sleep 30\"\n",
    )
    .unwrap();

    let daemon = Daemon::start(
        format!("ws://{address}"),
        format!("repro-stuck-{}", std::process::id()),
        None,
        EnginePolicy::External,
    );
    tokio::time::sleep(Duration::from_millis(300)).await;

    {
        eprintln!("=== B up ===");
        let up = daemon.up(Some(&b), None, "b-up".into()).await;
        eprintln!(
            "=== B up ok={} ===",
            matches!(up, Ok(ref r) if r.containers.iter().all(|c| c.error.is_none()))
        );
        // Child exits at ~2s; supervisor schedules a retry with a 6s backoff.
        tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                if console().lock().unwrap().rows.iter().any(|row| {
                    matches!(
                        row.state,
                        RowState::Retrying {
                            phase: RetryPhase::Waiting(_),
                            ..
                        }
                    )
                }) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .unwrap();
        eprintln!("=== B down during backoff ===");
        let _ = daemon.down(Some(&b), None, "b-down".into()).await;
        assert!(
            console()
                .lock()
                .unwrap()
                .rows
                .iter()
                .all(|row| !matches!(row.state, RowState::Retrying { .. })),
            "down left active retry feedback"
        );
        tokio::time::sleep(Duration::from_millis(7000)).await;
        assert!(
            console()
                .lock()
                .unwrap()
                .rows
                .iter()
                .all(|row| !matches!(row.state, RowState::Retrying { .. })),
            "late supervisor announcement revived cancelled retry"
        );
    }
    eprintln!("=== A up ===");
    let up = daemon.up(Some(&a), None, "a-up".into());
    tokio::pin!(up);
    tokio::select! {
        result = &mut up => panic!("A finished before panel observation: {result:?}"),
        _ = tokio::time::sleep(Duration::from_millis(150)) => {}
    }
    {
        let state = console().lock().unwrap();
        assert_eq!(state.panel_project, Some(canonical_project(&a)));
        assert!(state.rows.iter().any(|row| row.key == "web"));
        assert!(state.rows.iter().all(|row| row.key != "api"));
    }
    tokio::time::timeout(Duration::from_secs(20), &mut up)
        .await
        .unwrap()
        .unwrap();
    daemon.shutdown().await;
}

#[cfg(unix)]
#[test]
fn supervisor_down_clears_retry_and_releases_bare_panel() {
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--ignored",
            "--exact",
            "report::terminal_tests::supervisor_down_releases_retry_fixture",
            "--nocapture",
        ])
        .env("NO_COLOR", "1")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

const FOREGROUND_PROJECT: &str = "/projects/foreground/worker-compose.yaml";

fn update_owner(project: &str) -> UpdateOwner {
    UpdateOwner {
        project: project.to_string(),
        operation: "update-all".to_string(),
    }
}

fn resolving() -> UpdateState {
    UpdateState::Active("Resolving dependencies".to_string())
}

fn update_console(owner: &UpdateOwner, rows: &[(&str, UpdateState)]) -> Console {
    let mut console = Console {
        foreground_project: Some(FOREGROUND_PROJECT.to_string()),
        ..Console::default()
    };
    console.updates.insert(
        owner.clone(),
        rows.iter()
            .map(|(key, state)| {
                (
                    (*key).to_string(),
                    UpdateRow {
                        state: state.clone(),
                        began: Instant::now(),
                        finished: None,
                    },
                )
            })
            .collect(),
    );
    console
}

#[test]
fn shared_update_failure_prints_its_cause_once() {
    let owner = update_owner(FOREGROUND_PROJECT);
    let mut console = update_console(
        &owner,
        &[
            ("state", resolving()),
            ("queue", resolving()),
            ("harness", resolving()),
        ],
    );

    let cause = console
        .fail_update_operation(&owner, "version conflict")
        .unwrap();
    let frame = console.line(&cause, Some((40, 160)));

    assert_eq!(frame.matches("version conflict").count(), 1, "{frame}");
}

#[test]
fn update_settled_after_its_failure_prints_the_rows_once_as_failed() {
    let owner = update_owner(FOREGROUND_PROJECT);
    let mut console = update_console(&owner, &[("ade", resolving()), ("harness", resolving())]);
    let mut output = console.render(None);

    let cause = console
        .fail_update_operation(&owner, "dependency cycle: ade -> harness -> ade")
        .unwrap();
    output.push_str(&console.line(&cause, None));
    // The update's guard settles what is left once the failure is reported.
    assert!(console.cancel_unfinished_update(&owner));
    output.push_str(&console.render(None));

    assert!(!output.contains("did not complete"), "{output}");
    assert_eq!(output.matches("Update failed").count(), 3, "{output}");
}

#[test]
fn shared_update_failure_leaves_a_short_status_on_each_row() {
    let owner = update_owner(FOREGROUND_PROJECT);
    let mut console = update_console(&owner, &[("state", resolving()), ("queue", resolving())]);

    console.fail_update_operation(&owner, "version conflict");

    assert!(
        console.updates[&owner]
            .values()
            .all(|row| matches!(&row.state, UpdateState::Error(text) if text == "Update failed"))
    );
}

#[test]
fn single_worker_update_failure_keeps_its_cause_on_the_row() {
    let owner = update_owner(FOREGROUND_PROJECT);
    let mut console = update_console(&owner, &[("api", resolving())]);

    let cause = console.fail_update_operation(&owner, "version conflict");

    assert!(
        cause.is_none()
            && matches!(
                &console.updates[&owner]["api"].state,
                UpdateState::Error(text) if text == "Update failed: version conflict"
            )
    );
}

#[test]
fn shared_update_failure_preserves_worker_specific_errors() {
    let owner = update_owner(FOREGROUND_PROJECT);
    let specific = "Update failed 1.0.0 → 2.0.0: download failed";
    let mut console = update_console(
        &owner,
        &[
            ("api", UpdateState::Error(specific.to_string())),
            ("state", resolving()),
            ("queue", resolving()),
        ],
    );

    console.fail_update_operation(&owner, "version conflict");

    assert!(matches!(
        &console.updates[&owner]["api"].state,
        UpdateState::Error(text) if text == specific
    ));
}

#[test]
fn shared_update_failure_names_a_foreign_project() {
    let owner = update_owner("/projects/other/worker-compose.yaml");
    let mut console = update_console(&owner, &[("state", resolving()), ("queue", resolving())]);

    let cause = console
        .fail_update_operation(&owner, "version conflict")
        .unwrap();

    assert!(
        cause.starts_with("/projects/other/worker-compose.yaml: "),
        "{cause}"
    );
}

#[test]
fn shared_update_failure_names_the_project_when_nothing_owns_the_panel() {
    let owner = update_owner(FOREGROUND_PROJECT);
    let mut console = update_console(&owner, &[("state", resolving()), ("queue", resolving())]);
    console.foreground_project = None;

    let cause = console
        .fail_update_operation(&owner, "version conflict")
        .unwrap();

    assert!(
        cause.starts_with(&format!("{FOREGROUND_PROJECT}: ")),
        "{cause}"
    );
}

#[test]
fn shared_update_failure_in_the_foreground_has_no_project_prefix() {
    let owner = update_owner(FOREGROUND_PROJECT);
    let mut console = update_console(&owner, &[("state", resolving()), ("queue", resolving())]);

    let cause = console
        .fail_update_operation(&owner, "version conflict")
        .unwrap();

    assert!(!cause.contains(FOREGROUND_PROJECT), "{cause}");
}

fn versioned_console() -> Console {
    let mut console = progress(0);
    console.rows = vec![
        Row {
            key: "state".to_string(),
            depth: 1,
            state: RowState::Ready {
                what: "ready".to_string(),
                elapsed: Duration::from_millis(338),
            },
        },
        Row {
            key: "api".to_string(),
            depth: 1,
            state: RowState::Ready {
                what: "ready".to_string(),
                elapsed: Duration::from_millis(230),
            },
        },
    ];
    console.versions = BTreeMap::from([
        ("state".to_string(), "0.22.16".to_string()),
        ("api".to_string(), "local".to_string()),
    ]);
    console
}

#[test]
fn worker_rows_show_the_version_they_run() {
    let frame = versioned_console().render(Some((40, 160)));
    let text = console::strip_ansi_codes(&frame);

    assert!(
        text.contains("state 0.22.16 ready") && text.contains("api local ready"),
        "{text}"
    );
}

#[test]
fn static_output_shows_the_version_each_worker_runs() {
    let frame = versioned_console().render(None);
    let text = console::strip_ansi_codes(&frame);

    assert!(
        text.contains("state 0.22.16 ready") && text.contains("api local ready"),
        "{text}"
    );
}

#[test]
fn startup_headers_never_take_a_worker_version() {
    let mut console = versioned_console();
    console
        .versions
        .insert("Containers".to_string(), "9.9.9".to_string());

    let frame = console.render(Some((40, 160)));

    assert!(
        !console::strip_ansi_codes(&frame).contains("Containers 9.9.9"),
        "{frame}"
    );
}

#[test]
fn a_managed_engine_shows_the_version_compose_runs() {
    assert_eq!(
        engine_ready_label(true, Some("0.24.6")),
        "Ready · iii 0.24.6"
    );
}

#[test]
fn a_managed_engine_without_a_known_version_is_just_ready() {
    assert_eq!(engine_ready_label(true, None), "Ready");
}

#[test]
fn an_external_engine_is_labeled_external() {
    assert_eq!(
        engine_ready_label(false, Some("0.24.6")),
        "Ready · external"
    );
}

#[tokio::test]
#[ignore = "isolated subprocess for version label ownership"]
async fn version_label_ownership_fixture() {
    let root = tempfile::tempdir().unwrap();
    let a = root.path().join("a.yaml");
    let b = root.path().join("b.yaml");
    std::fs::write(&a, "containers: {}\n").unwrap();
    std::fs::write(&b, "containers: {}\n").unwrap();
    // Project B labels its `state` and keeps an update overlay after
    // releasing the bare panel.
    in_project_scope(&b, async {
        plan_labeled(
            &[("state".into(), 0)],
            &[("state".into(), Some("0.22.18".into()))],
        );
    })
    .await;
    update_begin(&b, "b-update", &["state".into()]);
    in_project_scope(&b, async {
        plan_done();
    })
    .await;
    // Project A's own `state` retries on the idle panel. Without a terminal
    // the panel is static, so the parent checks the line printed here.
    in_project_scope(&a, async {
        retry_waiting("state", 1, 2, Duration::from_secs(1));
    })
    .await;
}

#[test]
fn a_retry_on_an_idle_panel_never_shows_a_previous_owners_version() {
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--ignored",
            "--exact",
            "report::terminal_tests::version_label_ownership_fixture",
            "--nocapture",
        ])
        .env("NO_COLOR", "1")
        .env_remove("CLICOLOR_FORCE")
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success() && stderr.contains("state Retrying"),
        "{}\n{stderr}",
        String::from_utf8_lossy(&output.stdout)
    );
    assert!(!stderr.contains("state 0.22.18 Retrying"), "{stderr}");
}

#[test]
fn static_output_prints_a_version_change_without_a_state_change() {
    let mut console = versioned_console();
    console.render(None);
    console
        .versions
        .insert("state".to_string(), "0.22.18".to_string());

    let frame = console.render(None);

    assert!(
        console::strip_ansi_codes(&frame).contains("state 0.22.18 ready"),
        "{frame}"
    );
}

#[test]
fn mutation_begin_detaches_owned_warning_snapshot_without_erasing_scrollback() {
    use crate::config::{EmptyEnvDiagnostic, EmptyValueSource};
    let project = "/tmp/r1-warning-owner".to_string();
    let mut state = Console {
        foreground_project: Some(project.clone()),
        foreground_active: true,
        panel_project: Some(project.clone()),
        startup: Some(StartupRows::new(true)),
        rows: vec![
            Row {
                key: "alpha".into(),
                depth: 0,
                state: RowState::Ready {
                    what: "ready".into(),
                    elapsed: Duration::ZERO,
                },
            },
            Row {
                key: "beta".into(),
                depth: 0,
                state: RowState::Ready {
                    what: "ready".into(),
                    elapsed: Duration::ZERO,
                },
            },
        ],
        settled_env_warnings: vec![
            EmptyEnvDiagnostic {
                worker: "alpha".into(),
                path: "alpha.env".into(),
                name: "ALPHA_KEY".into(),
                source: EmptyValueSource::SystemUnset,
            },
            EmptyEnvDiagnostic {
                worker: "beta".into(),
                path: "beta.env".into(),
                name: "BETA_KEY".into(),
                source: EmptyValueSource::SystemNonEmpty,
            },
        ],
        versions: BTreeMap::from([
            ("alpha".into(), "1.0.0".into()),
            ("beta".into(), "2.0.0".into()),
        ]),
        ..Console::default()
    };
    state.startup.as_mut().unwrap().finish(true, "Ready");
    let mut terminal = vt100::Parser::new(60, 120, 500);
    let active = state.render(Some((60, 120)));
    write_terminal(&mut terminal, &active);
    let settled = settled_warning_output(&mut state, Some((60, 120)));
    assert!(
        state.drawn > 0 && !state.static_output,
        "fixture must have fitting tracked snapshot"
    );
    write_terminal(&mut terminal, &settled);
    let initial = screen_and_history(&mut terminal);
    assert!(
        initial.contains("⚠ alpha") && initial.contains("⚠ beta"),
        "{initial}"
    );

    let foreign = mutation_begin_output(&mut state, "/tmp/r1-other-project", Some((60, 120)));
    assert!(foreign.is_empty(), "foreign owner should not redraw");
    write_terminal(&mut terminal, &foreign);
    assert_eq!(state.settled_env_warnings.len(), 2);

    let begin = mutation_begin_output(&mut state, &project, Some((60, 120)));
    assert!(state.settled_env_warnings.is_empty());
    write_terminal(&mut terminal, &begin);
    state.rows = vec![Row {
        key: "beta".into(),
        depth: 0,
        state: RowState::Starting {
            what: "restarting".into(),
            began: Instant::now(),
        },
    }];
    let next = state.render(Some((60, 120)));
    assert!(next.contains("beta 2.0.0 restarting"), "{next:?}");
    write_terminal(&mut terminal, &next);
    let after = screen_and_history(&mut terminal);
    for warning in [
        "⚠ alpha — empty values in alpha.env",
        "⚠ beta — empty values in beta.env",
    ] {
        assert!(
            after.contains(warning),
            "warning vanished from screen/scrollback: {warning}\n{after}"
        );
        assert_eq!(
            after.matches(warning).count(),
            1,
            "warning replayed: {warning}\n{after}"
        );
    }
    assert!(after.find("alpha 1.0.0 ready").unwrap() < after.find("⚠ alpha").unwrap());
    assert!(after.find("beta 2.0.0 ready").unwrap() < after.find("⚠ beta").unwrap());
    assert!(
        after.contains("beta 2.0.0 restarting"),
        "new panel missing: {after}"
    );
}

#[test]
fn mutation_begin_preserves_static_warning_dedupe_without_cursor_controls() {
    use crate::config::{EmptyEnvDiagnostic, EmptyValueSource};
    // None exercises redirected/static output; short height and short width each
    // independently force untracked rendering on a real VT parser.
    for size in [None, Some((8, 120)), Some((60, 24))] {
        let project = "/tmp/r1-static-warning-owner".to_string();
        let mut state = Console {
            foreground_project: Some(project.clone()),
            foreground_active: true,
            panel_project: Some(project.clone()),
            startup: Some(StartupRows::new(true)),
            rows: vec![Row {
                key: "alpha".into(),
                depth: 0,
                state: RowState::Ready {
                    what: "ready".into(),
                    elapsed: Duration::ZERO,
                },
            }],
            settled_env_warnings: vec![EmptyEnvDiagnostic {
                worker: "alpha".into(),
                path: "alpha.env".into(),
                name: "SAFE_NAME".into(),
                source: EmptyValueSource::SystemUnset,
            }],
            ..Console::default()
        };
        state.startup.as_mut().unwrap().finish(true, "Ready");
        let settled = settled_warning_output(&mut state, size);
        assert!(
            state.drawn == 0 || state.static_output,
            "snapshot unexpectedly tracked: {size:?}"
        );
        let (height, width) = size.unwrap_or((8, 120));
        let mut terminal = vt100::Parser::new(height, width, 500);
        write_terminal(&mut terminal, &settled);
        let begin = mutation_begin_output(&mut state, &project, size);
        assert!(
            begin.is_empty(),
            "unchanged static rows should dedupe: {begin:?}"
        );
        assert!(state.settled_env_warnings.is_empty());
        let after_begin = screen_and_history(&mut terminal);
        assert_eq!(
            after_begin.matches("alpha ready").count(),
            1,
            "{after_begin}"
        );
        assert_eq!(
            after_begin
                .matches("⚠ alpha — empty values in alpha.env")
                .count(),
            1,
            "{after_begin}"
        );
        state.rows = vec![Row {
            key: "alpha".into(),
            depth: 0,
            state: RowState::Starting {
                what: "again".into(),
                began: Instant::now(),
            },
        }];
        let next = state.render(size);
        assert!(
            !next.contains("\x1b["),
            "static transition emitted cursor controls: {next:?}"
        );
        assert!(
            next.contains("alpha"),
            "new static panel not emitted: {next:?}"
        );
        write_terminal(&mut terminal, &next);
        let history = screen_and_history(&mut terminal);
        assert_eq!(
            history
                .matches("⚠ alpha — empty values in alpha.env")
                .count(),
            1,
            "{history}"
        );
        assert!(history.contains("alpha"), "new panel missing: {history}");
    }
}

#[test]
fn settled_warnings_preserve_versions_updates_and_container_counts() {
    use crate::config::{EmptyEnvDiagnostic, EmptyValueSource};
    let project = "warning-owner".to_string();
    let mut state = progress(0);
    state.foreground_project = Some(project.clone());
    state.foreground_active = true;
    state.rows = vec![Row {
        key: "alpha".into(),
        depth: 0,
        state: RowState::Ready {
            what: "ready".into(),
            elapsed: Duration::ZERO,
        },
    }];
    state.versions.insert("alpha".into(), "1.2.3".into());
    state.settled_env_warnings = vec![EmptyEnvDiagnostic {
        worker: "alpha".into(),
        path: "alpha.env".into(),
        name: "SAFE_KEY".into(),
        source: EmptyValueSource::SystemUnset,
    }];
    state.updates.insert(
        UpdateOwner {
            project,
            operation: "test-update".into(),
        },
        BTreeMap::from([(
            "alpha".into(),
            UpdateRow {
                state: UpdateState::Updated("Updated".into()),
                began: Instant::now(),
                finished: Some(Duration::ZERO),
            },
        )]),
    );
    let output = settled_warning_output(&mut state, None);
    let text = console::strip_ansi_codes(&output);
    assert!(text.contains("Containers Running (1/1)"), "{text}");
    assert!(text.contains("alpha 1.2.3 Updated"), "{text}");
    assert!(text.find("alpha 1.2.3").unwrap() < text.find("⚠ alpha").unwrap());
    assert!(
        state.render(None).is_empty(),
        "settled warnings must not replay in static output"
    );
    assert_eq!(
        state.rows.len(),
        1,
        "diagnostics must not become lifecycle rows"
    );
}

#[test]
fn finishing_without_warnings_keeps_existing_settlement_semantics() {
    let mut state = progress(0);
    let before = state.render(Some((24, 80)));
    state.startup.as_mut().unwrap().finish(true, "Ready");
    let after = state.render(Some((24, 80)));
    assert!(!before.is_empty());
    assert!(
        after.contains("Engine Ready") || after.is_empty(),
        "{after:?}"
    );
    assert!(state.pending_env_warnings.is_empty());
}

#[test]
fn queued_warnings_flush_once_after_settled_panel_in_every_finish_path() {
    for mode in ["ready", "failed", "cancelled", "drop"] {
        let text = queued_warning_output(mode);
        assert_final_snapshot(&text, mode);
    }
}

fn assert_final_snapshot(text: &str, mode: &str) {
    assert!(text.contains("⚠ post_startup — empty values in post.env"));
    assert_eq!(text.matches("POST_KEY").count(), 1);
    let marker = text
        .find("after finish")
        .unwrap_or_else(|| panic!("finish marker missing: {text}"));
    let before_followup = &text[..marker];
    let final_start = before_followup
        .rfind("✓ Engine Ready")
        .unwrap_or_else(|| panic!("header missing: {text}"));
    let final_text = &before_followup[final_start..];
    for header in ["✓ Engine Ready", "Downloads No downloads", "Containers "] {
        assert!(
            final_text.contains(header),
            "{mode}, missing {header}: {text}"
        );
    }
    let alpha = final_text
        .find("alpha ready")
        .or_else(|| final_text.find("alpha Cancelled"))
        .unwrap_or_else(|| panic!("alpha final row missing: {text}"));
    let aw = final_text
        .find("⚠ alpha — empty values in alpha.env")
        .unwrap();
    let ax = final_text
        .find("⚠ alpha — empty values in alpha.extra.env")
        .unwrap();
    let beta = final_text
        .find("beta ready")
        .or_else(|| final_text.find("✗ beta"))
        .or_else(|| final_text.find("beta Failed"))
        .or_else(|| final_text.find("beta Cancelled"))
        .unwrap_or_else(|| panic!("beta final row missing: {text}"));
    let bw = final_text
        .find("⚠ beta — empty values in beta.env")
        .unwrap();
    assert!(
        alpha < aw && aw < ax && ax < beta && beta < bw,
        "{mode}: {final_text}"
    );
    assert!(
        !final_text.contains("FOREIGN_KEY"),
        "foreign warning leaked: {final_text}"
    );
    if mode == "ready" {
        assert!(
            final_text.contains("Containers Running (2/2)"),
            "{final_text}"
        );
    }
    assert!(final_text.contains("    ⚠ alpha"), "indent: {final_text}");
    assert!(
        final_text.contains("  ⚠ orphan"),
        "orphan must be a sibling: {final_text}"
    );
    assert!(
        !final_text.contains("    ⚠ orphan"),
        "orphan must not look owned: {final_text}"
    );
    assert!(
        !text.contains('\x1b'),
        "NO_COLOR output contains ANSI: {text:?}"
    );
    assert_eq!(
        final_text
            .matches("⚠ alpha — empty values in alpha.env")
            .count(),
        1,
        "{mode}: {text}"
    );
    assert_eq!(final_text.matches("ALPHA_KEY").count(), 1, "dedup: {text}");
    assert!(
        final_text.contains("⚠ orphan — empty values in orphan.env"),
        "unmatched fallback missing: {text}"
    );
    assert!(
        final_text.contains("TOKEN_SENTINEL"),
        "fixture sentinel missing: {text}"
    );
    assert_eq!(
        text.matches("⚠ alpha — empty values in alpha.env").count(),
        1,
        "replay: {text}"
    );
    assert!(
        !text[marker..].contains("⚠ alpha"),
        "next operation replay: {text}"
    );
}

fn queued_warning_output(mode: &str) -> String {
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--ignored",
            "--exact",
            if mode == "standalone" {
                "report::terminal_tests::standalone_warning_fixture"
            } else {
                "report::terminal_tests::queued_warning_finish_fixture"
            },
            "--nocapture",
        ])
        .env("III_COMPOSE_WARNING_MODE", mode)
        .env_remove("CLICOLOR_FORCE")
        .env("NO_COLOR", "1")
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    String::from_utf8(output.stderr).unwrap()
}

#[test]
fn standalone_warnings_keep_source_indentation_and_worker_grouping_under_no_color() {
    let text = queued_warning_output("standalone");
    let lines: Vec<_> = text
        .lines()
        .filter(|line| {
            line.contains("⚠")
                || line.contains("FIRST_NAME")
                || line.contains("SECOND_NAME")
                || line.contains("-> ")
                || line.contains("Set values")
        })
        .collect();
    assert_eq!(
        lines,
        [
            "⚠ alpha — empty values in alpha.env",
            "  FIRST_NAME",
            "    -> Not set in the system environment; variable left unset.",
            "  SECOND_NAME",
            "    -> Using values from the system environment.",
            "  Set values in the env file or comment out unused entries.",
            "⚠ beta — empty values in beta.env",
            "    -> Using a value from the Compose environment section.",
            "  Set values in the env file or comment out unused entries.",
        ]
    );
    assert!(
        !text.contains('\x1b'),
        "NO_COLOR output contains ANSI: {text:?}"
    );
}

#[tokio::test]
#[ignore = "subprocess fixture for standalone environment warning output"]
async fn standalone_warning_fixture() {
    use crate::config::{EmptyEnvDiagnostic, EmptyValueSource};
    empty_env_warnings(&[
        EmptyEnvDiagnostic {
            worker: "alpha".into(),
            path: "alpha.env".into(),
            name: "FIRST_NAME".into(),
            source: EmptyValueSource::SystemUnset,
        },
        EmptyEnvDiagnostic {
            worker: "alpha".into(),
            path: "alpha.env".into(),
            name: "SECOND_NAME".into(),
            source: EmptyValueSource::SystemNonEmpty,
        },
        EmptyEnvDiagnostic {
            worker: "beta".into(),
            path: "beta.env".into(),
            name: "BETA_NAME".into(),
            source: EmptyValueSource::ComposeEnvironmentNonEmpty,
        },
    ]);
}

#[test]
fn foreign_env_warning_lines_identify_project_without_relabeling_panel() {
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--ignored",
            "--exact",
            "report::terminal_tests::foreign_env_warning_fixture",
            "--nocapture",
        ])
        .env("NO_COLOR", "1")
        .env_remove("CLICOLOR_FORCE")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stderr = String::from_utf8(output.stderr).unwrap();
    let foreign_lines: Vec<_> = stderr
        .lines()
        .filter(|line| line.contains("FOREIGN_SENTINEL") || line.contains("Not set in the system"))
        .collect();
    assert_eq!(foreign_lines.len(), 2, "{stderr}");
    assert!(
        foreign_lines
            .iter()
            .all(|line| line.contains("/tmp/other-warning-project: ")),
        "{foreign_lines:#?}"
    );
    let foreground_lines: Vec<_> = stderr
        .lines()
        .filter(|line| {
            line.contains("FOREGROUND_SENTINEL") || line.contains("Using values from the system")
        })
        .collect();
    assert_eq!(foreground_lines.len(), 2, "{stderr}");
    assert!(
        foreground_lines
            .iter()
            .all(|line| !line.contains("/tmp/other-warning-project: ")),
        "{foreground_lines:#?}"
    );
    assert!(
        !stderr.contains('\x1b'),
        "NO_COLOR emitted ANSI: {stderr:?}"
    );
}

#[tokio::test]
#[ignore = "subprocess fixture for foreign environment warning attribution"]
async fn foreign_env_warning_fixture() {
    use crate::config::{EmptyEnvDiagnostic, EmptyValueSource};
    let project_a = Path::new("/tmp/foreground-warning-project");
    let mut startup = StartupProgress::start(true, project_a);
    startup.engine_ready();
    plan(&[("api".into(), 0)]);
    starting("api", "waiting");
    in_project_scope(project_a, async {
        empty_env_warnings(&[EmptyEnvDiagnostic {
            worker: "api".into(),
            path: "worker.env".into(),
            name: "FOREGROUND_SENTINEL".into(),
            source: EmptyValueSource::SystemNonEmpty,
        }]);
    })
    .await;
    in_project_scope(Path::new("/tmp/other-warning-project"), async {
        empty_env_warnings(&[EmptyEnvDiagnostic {
            worker: "api".into(),
            path: "worker.env".into(),
            name: "FOREIGN_SENTINEL".into(),
            source: EmptyValueSource::SystemUnset,
        }]);
    })
    .await;
    {
        let state = console().lock().unwrap();
        assert!(
            !state
                .pending_env_warnings
                .iter()
                .any(|warning| warning.name == "FOREIGN_SENTINEL")
        );
        assert!(
            !state
                .settled_env_warnings
                .iter()
                .any(|warning| warning.name == "FOREIGN_SENTINEL")
        );
        assert!(!compose_rows(&state).iter().any(
            |row| matches!(&row.state, RowState::Warning(text) if text.contains("FOREIGN_SENTINEL"))
        ));
    }
    ready("api", Duration::ZERO);
    startup.finish(true, "Ready");
    let state = console().lock().unwrap();
    assert!(
        !state
            .pending_env_warnings
            .iter()
            .any(|warning| warning.name == "FOREIGN_SENTINEL")
    );
    assert!(
        !state
            .settled_env_warnings
            .iter()
            .any(|warning| warning.name == "FOREIGN_SENTINEL")
    );
    assert!(!compose_rows(&state).iter().any(
        |row| matches!(&row.state, RowState::Warning(text) if text.contains("FOREIGN_SENTINEL"))
    ));
}

#[tokio::test]
#[ignore = "subprocess fixture for queued environment warning finish paths"]
async fn queued_warning_finish_fixture() {
    use crate::config::{EmptyEnvDiagnostic, EmptyValueSource};
    let mut progress = StartupProgress::start(true, Path::new("/tmp/warning-fixture"));
    progress.engine_ready();
    containers_starting();
    plan(&[("alpha".to_string(), 0), ("beta".to_string(), 0)]);
    ready("alpha", Duration::from_millis(5));
    starting("beta", "waiting");
    in_project_scope(Path::new("/tmp/other-warning-project"), async {
        empty_env_warnings(&[EmptyEnvDiagnostic {
            worker: "foreign".into(),
            path: "foreign.env".into(),
            name: "FOREIGN_KEY".into(),
            source: EmptyValueSource::SystemUnset,
        }]);
    })
    .await;
    assert!(console().lock().unwrap().pending_env_warnings.is_empty());
    empty_env_warnings(&[
        EmptyEnvDiagnostic {
            worker: "alpha".into(),
            path: "alpha.env".into(),
            name: "ALPHA_KEY".into(),
            source: EmptyValueSource::SystemUnset,
        },
        EmptyEnvDiagnostic {
            worker: "alpha".into(),
            path: "alpha.env".into(),
            name: "ALPHA_KEY".into(),
            source: EmptyValueSource::SystemUnset,
        },
        EmptyEnvDiagnostic {
            worker: "alpha".into(),
            path: "alpha.extra.env".into(),
            name: "ALPHA_OTHER".into(),
            source: EmptyValueSource::SystemNonEmpty,
        },
        EmptyEnvDiagnostic {
            worker: "orphan".into(),
            path: "orphan.env".into(),
            name: "TOKEN_SENTINEL".into(),
            source: EmptyValueSource::SystemUnset,
        },
        EmptyEnvDiagnostic {
            worker: "beta".into(),
            path: "beta.env".into(),
            name: "BETA_KEY".into(),
            source: EmptyValueSource::SystemUnset,
        },
    ]);
    std::thread::sleep(Duration::from_millis(30));
    match std::env::var("III_COMPOSE_WARNING_MODE").as_deref() {
        Ok("ready") => {
            ready("beta", Duration::from_millis(5));
            progress.finish(true, "Ready");
        }
        Ok("failed") => {
            failed("beta", "TEST_FAILED", "intentional test failure");
            progress.finish(false, "Failed");
        }
        Ok("cancelled") => {
            progress.finish(false, "Cancelled");
        }
        Ok("drop") => drop(progress),
        other => panic!("unknown fixture mode: {other:?}"),
    }
    line("after finish");
    empty_env_warnings(&[EmptyEnvDiagnostic {
        worker: "post_startup".into(),
        path: "post.env".into(),
        name: "POST_KEY".into(),
        source: EmptyValueSource::SystemUnset,
    }]);
    {
        let state = console().lock().unwrap();
        assert!(
            state.startup.is_some(),
            "upstream persistent panel was lost"
        );
        assert!(
            state.pending_env_warnings.is_empty(),
            "post-startup warning was stranded"
        );
        assert!(!state.settled_env_warnings.is_empty());
    }
    mutation_begin(Path::new("/tmp/warning-fixture"));
    assert!(console().lock().unwrap().settled_env_warnings.is_empty());
    let mut next = StartupProgress::start(true, Path::new("/tmp/warning-fixture"));
    next.finish(true, "Ready");
    std::thread::sleep(Duration::from_millis(50));
}

/// A project whose `ade` starts after `harness`, and a registry whose
/// `harness@1.11.6` depends on `ade`: updating harness closes a cycle.
async fn cycle_project() -> (tempfile::TempDir, std::path::PathBuf, wiremock::MockServer) {
    use serde_json::json;
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers};

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("worker-compose.yaml");
    std::fs::write(
        &path,
        "containers:\n  ade:\n    worker: package://ade\n    version: latest\n    start_after: [harness]\n  harness:\n    worker: package://harness\n    version: latest\n",
    )
    .unwrap();
    let server = MockServer::start().await;
    Mock::given(matchers::method("POST"))
        .and(matchers::path("/resolve"))
        .respond_with(|request: &wiremock::Request| {
            let request: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
            let node = |name: &str, version: &str| {
                json!({"name": name, "version": version, "type": "bundle",
                    "archive_url": "https://example.test/a.tar.gz", "sha256": "a".repeat(64)})
            };
            let body = if request["worker"] == "harness" {
                json!({"graph": [node("harness", "1.11.6"), node("ade", "1.16.0")],
                    "edges": [{"from": "harness", "to": "ade"}]})
            } else {
                json!({"graph": [node("ade", "1.16.0")], "edges": []})
            };
            ResponseTemplate::new(200).set_body_json(body)
        })
        .mount(&server)
        .await;
    (dir, path, server)
}

fn update_row_state(path: &Path, operation: &str, worker: &str) -> UpdateState {
    let owner = UpdateOwner {
        project: canonical_project(path),
        operation: operation.into(),
    };
    console().lock().unwrap().updates[&owner][worker]
        .state
        .clone()
}

#[tokio::test]
#[ignore = "subprocess fixture: reads the process-wide console"]
async fn a_failed_update_settles_its_row_as_failed_with_the_cycle_origins() {
    let (_dir, path, server) = cycle_project().await;
    let daemon = crate::daemon::Daemon::start(
        "ws://127.0.0.1:1/ws".into(),
        format!("cycle-update-{}", uuid::Uuid::new_v4()),
        None,
        crate::daemon::EnginePolicy::External,
    );
    let cache = tempfile::tempdir().unwrap();
    let result = crate::state::TEST_PACKAGE_CACHE
        .scope(
            cache.path().to_path_buf(),
            crate::registry::TEST_REGISTRY.scope(
                server.uri(),
                daemon.update(
                    Some(&path),
                    &["harness@latest".into()],
                    "cycle-update".into(),
                ),
            ),
        )
        .await;
    daemon.shutdown().await;

    let error = result.unwrap_err().to_string();
    assert_eq!(
        error,
        "dependency cycle: ade -> harness -> ade (ade -> harness: start_after in \
         worker-compose.yaml, not required by ade@1.16.0; harness -> ade: required by \
         harness@1.11.6). To break it, remove harness from ade's start_after in \
         worker-compose.yaml"
    );
    // Settled as failed before the overlay guard could cancel it: a row
    // cancelled first would stay cancelled.
    assert!(
        matches!(
            update_row_state(&path, "cycle-update", "harness"),
            UpdateState::Error(status) if status == format!("Update failed: {error}")
        ),
        "{:?}",
        update_row_state(&path, "cycle-update", "harness")
    );
}

#[tokio::test]
#[ignore = "subprocess fixture: reads the process-wide console"]
async fn a_failed_staged_update_settles_its_row_as_failed_without_the_cause() {
    let (_dir, path, server) = cycle_project().await;
    let daemon = crate::daemon::Daemon::start(
        "ws://127.0.0.1:1/ws".into(),
        format!("cycle-stage-{}", uuid::Uuid::new_v4()),
        None,
        crate::daemon::EnginePolicy::External,
    );
    let cache = tempfile::tempdir().unwrap();
    let result = crate::state::TEST_PACKAGE_CACHE
        .scope(
            cache.path().to_path_buf(),
            crate::registry::TEST_REGISTRY.scope(
                server.uri(),
                daemon.stage_update(&path, &["harness@latest".into()], "cycle-stage".into()),
            ),
        )
        .await;
    daemon.shutdown().await;

    let Err(error) = result else {
        panic!("the staged update must fail on the cycle");
    };
    assert_eq!(error.code(), "DEPENDENCY_CYCLE");
    assert!(
        matches!(
            update_row_state(&path, "cycle-stage", "harness"),
            UpdateState::Error(status) if status == "Update failed"
        ),
        "{:?}",
        update_row_state(&path, "cycle-stage", "harness")
    );
}

/// A gzipped host binary a registry may serve.
#[cfg(unix)]
fn binary_archive() -> Vec<u8> {
    let encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    let mut archive = tar::Builder::new(encoder);
    let body = b"#!/bin/sh\nexit 0\n";
    let mut header = tar::Header::new_gnu();
    header.set_size(body.len() as u64);
    header.set_mode(0o755);
    header.set_cksum();
    archive
        .append_data(&mut header, "worker", &body[..])
        .unwrap();
    archive.into_inner().unwrap().finish().unwrap()
}

#[cfg(unix)]
#[tokio::test]
#[ignore = "subprocess fixture: reads the process-wide console"]
async fn a_staged_update_settles_every_row_it_opened_as_prepared() {
    use serde_json::json;
    use sha2::Digest;
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers};

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("worker-compose.yaml");
    std::fs::write(
        &path,
        "containers:\n  harness:\n    worker: package://harness\n    version: latest\n",
    )
    .unwrap();
    let server = MockServer::start().await;
    let mut nodes = Vec::new();
    for (name, version) in [("harness", "1.11.6"), ("ade", "1.16.0")] {
        let archive = binary_archive();
        nodes.push(json!({"name": name, "version": version, "type": "binary",
            "binaries": {(crate::registry::host_target()): {
                "url": format!("{}/{name}.tar.gz", server.uri()),
                "sha256": hex::encode(sha2::Sha256::digest(&archive))}}}));
        Mock::given(matchers::method("GET"))
            .and(matchers::path(format!("/{name}.tar.gz")))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(archive))
            .mount(&server)
            .await;
    }
    Mock::given(matchers::method("POST"))
        .and(matchers::path("/resolve"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(
                json!({"graph": nodes, "edges": [{"from": "harness", "to": "ade"}]}),
            ),
        )
        .mount(&server)
        .await;
    let daemon = crate::daemon::Daemon::start(
        "ws://127.0.0.1:1/ws".into(),
        format!("staged-{}", uuid::Uuid::new_v4()),
        None,
        crate::daemon::EnginePolicy::External,
    );
    let cache = tempfile::tempdir().unwrap();
    let result = crate::state::TEST_PACKAGE_CACHE
        .scope(
            cache.path().to_path_buf(),
            crate::registry::TEST_REGISTRY.scope(
                server.uri(),
                daemon.stage_update(&path, &["harness@latest".into()], "staged".into()),
            ),
        )
        .await;
    daemon.shutdown().await;

    let Ok(Some(_)) = result else {
        panic!("the update must stage: {:?}", result.err());
    };
    // The dependency it brings has a row too, and none is left cancelled.
    for (worker, status) in [
        ("harness", "Prepared to 1.11.6"),
        ("ade", "Prepared to 1.16.0"),
    ] {
        let state = update_row_state(&path, "staged", worker);
        assert!(
            matches!(&state, UpdateState::Updated(text) if text == status),
            "{worker}: {state:?}"
        );
    }
}

#[test]
fn a_stdout_line_prints_above_the_live_panel() {
    let size = Some((24, 100));
    let mut state = progress(2);
    let mut terminal = vt100::Parser::new(24, 100, 1000);
    write_terminal(&mut terminal, &state.render(size));
    // What `stdout_line` does on a shared terminal: clear, line, redraw.
    let mut out = String::new();
    state.clear_block(&mut out);
    out.push_str("[ns/api] hello\n");
    out.push_str(&state.render(size));
    write_terminal(&mut terminal, &out);
    let text = screen_and_history(&mut terminal);
    assert_eq!(text.matches("worker-01").count(), 1, "{text}");
    let line = text.find("[ns/api] hello").expect("line printed");
    assert!(line < text.find("worker-00").unwrap(), "{text}");
}

#[test]
fn a_static_panel_after_startup_never_erases_what_another_process_wrote() {
    let size = Some((24, 100));
    let mut state = progress(2);
    let mut terminal = vt100::Parser::new(24, 100, 1000);
    write_terminal(&mut terminal, &state.render(size));
    settle_static(&mut state);
    // The `--learn-iii` parent prints the console URL below the panel.
    write_terminal(&mut terminal, "Console: http://localhost:3113\n");
    state.rows[0].state = RowState::Failed;
    let mut out = String::new();
    state.clear_block(&mut out);
    out.push_str("[ns/api] later\n");
    out.push_str(&state.render(size));
    write_terminal(&mut terminal, &out);
    let text = screen_and_history(&mut terminal);
    assert!(text.contains("Console: http://localhost:3113"), "{text}");
    assert!(text.contains("[ns/api] later"), "{text}");
}

#[tokio::test]
#[ignore = "subprocess fixture: reads the process-wide console"]
async fn a_cancelled_staged_update_leaves_its_row_cancelled() {
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers};

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("worker-compose.yaml");
    std::fs::write(
        &path,
        "containers:\n  harness:\n    worker: package://harness\n    version: latest\n",
    )
    .unwrap();
    let server = MockServer::start().await;
    let arrived = std::sync::Arc::new(tokio::sync::Notify::new());
    let notify = arrived.clone();
    Mock::given(matchers::method("POST"))
        .and(matchers::path("/resolve"))
        .respond_with(move |_: &wiremock::Request| {
            notify.notify_one();
            ResponseTemplate::new(400).set_delay(Duration::from_secs(30))
        })
        .mount(&server)
        .await;
    let daemon = crate::daemon::Daemon::start(
        "ws://127.0.0.1:1/ws".into(),
        format!("cancel-stage-{}", uuid::Uuid::new_v4()),
        None,
        crate::daemon::EnginePolicy::External,
    );
    let operation = daemon
        .operations
        .create_with_id("cancel-stage".into(), 1)
        .await
        .unwrap();
    let workers = ["harness@latest".to_string()];
    let future = crate::registry::TEST_REGISTRY.scope(
        server.uri(),
        daemon.stage_update(&path, &workers, "cancel-stage".into()),
    );
    tokio::pin!(future);
    tokio::select! {
        _ = &mut future => panic!("the staging ended before the registry answered"),
        arrived = tokio::time::timeout(Duration::from_secs(5), arrived.notified()) => arrived.unwrap(),
    }

    operation.cancel();
    let result = tokio::time::timeout(Duration::from_secs(2), &mut future)
        .await
        .unwrap();
    daemon.shutdown().await;

    let Err(error) = result else {
        panic!("a cancelled staging must not stage");
    };
    assert_eq!(error.code(), "OPERATION_CANCELLED");
    // The engine update ends cancelled, so the row reads cancelled, not failed.
    let state = update_row_state(&path, "cancel-stage", "harness");
    assert!(matches!(state, UpdateState::Cancelled(_)), "{state:?}");
}

#[test]
#[ignore = "subprocess fixture: reads the process-wide console"]
fn an_update_that_never_opened_rows_leaves_another_calls_rows_alone() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("worker-compose.yaml");
    std::fs::write(&path, "containers: {}\n").unwrap();
    update_begin(&path, "shared-operation", &["api".into()]);

    // A second call with the same operation id, dropped while it still
    // waited for the project's mutation lock.
    drop(crate::daemon::UpdateOverlayGuard::new(
        &path,
        "shared-operation",
    ));

    let state = update_row_state(&path, "shared-operation", "api");
    assert!(matches!(state, UpdateState::Active(_)), "{state:?}");
}

/// Fixtures that assert on update rows of the process-wide console. In process,
/// another test's startup panel can reset the console between a fixture's
/// update and its assertion, so each runs alone in a subprocess.
const UPDATE_ROW_FIXTURES: [&str; 4] = [
    "a_failed_update_settles_its_row_as_failed_with_the_cycle_origins",
    "a_failed_staged_update_settles_its_row_as_failed_without_the_cause",
    "a_cancelled_staged_update_leaves_its_row_cancelled",
    "an_update_that_never_opened_rows_leaves_another_calls_rows_alone",
];

/// Fixtures that only exist on Unix: their registry serves a Unix binary.
#[cfg(unix)]
const UNIX_UPDATE_ROW_FIXTURES: [&str; 2] = [
    "a_staged_update_settles_every_row_it_opened_as_prepared",
    "a_staged_update_whose_download_fails_leaves_the_cause_to_the_engine_update",
];
#[cfg(not(unix))]
const UNIX_UPDATE_ROW_FIXTURES: [&str; 0] = [];

#[test]
fn update_row_fixtures_pass_each_in_its_own_process() {
    for fixture in UPDATE_ROW_FIXTURES
        .into_iter()
        .chain(UNIX_UPDATE_ROW_FIXTURES)
    {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--ignored",
                "--exact",
                &format!("report::terminal_tests::{fixture}"),
            ])
            .env_remove("CLICOLOR_FORCE")
            .env("NO_COLOR", "1")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        // `1 passed` also proves the filter found the fixture.
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "{fixture}:\n{stdout}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

#[cfg(unix)]
#[tokio::test]
#[ignore = "subprocess fixture: reads the process-wide console"]
async fn a_staged_update_whose_download_fails_leaves_the_cause_to_the_engine_update() {
    use serde_json::json;
    use sha2::Digest;
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers};

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("worker-compose.yaml");
    std::fs::write(
        &path,
        "containers:\n  harness:\n    worker: package://harness\n    version: latest\n",
    )
    .unwrap();
    let server = MockServer::start().await;
    let archive = binary_archive();
    let nodes: Vec<_> = [("harness", "1.11.6"), ("ade", "1.16.0")]
        .into_iter()
        .map(|(name, version)| {
            json!({"name": name, "version": version, "type": "binary",
                "binaries": {(crate::registry::host_target()): {
                    "url": format!("{}/{name}.tar.gz", server.uri()),
                    "sha256": hex::encode(sha2::Sha256::digest(&archive))}}})
        })
        .collect();
    // Every artifact download fails.
    Mock::given(matchers::method("GET"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&server)
        .await;
    Mock::given(matchers::method("POST"))
        .and(matchers::path("/resolve"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(
                json!({"graph": nodes, "edges": [{"from": "harness", "to": "ade"}]}),
            ),
        )
        .mount(&server)
        .await;
    let daemon = crate::daemon::Daemon::start(
        "ws://127.0.0.1:1/ws".into(),
        format!("staged-download-{}", uuid::Uuid::new_v4()),
        None,
        crate::daemon::EnginePolicy::External,
    );
    let cache = tempfile::tempdir().unwrap();
    let workers = ["harness@latest".to_string()];
    let result = crate::state::TEST_PACKAGE_CACHE
        .scope(
            cache.path().to_path_buf(),
            crate::registry::TEST_REGISTRY.scope(
                server.uri(),
                daemon.stage_update(&path, &workers, "staged-download".into()),
            ),
        )
        .await;
    daemon.shutdown().await;

    assert!(result.is_err(), "a failed download must not stage");
    // The engine update prints the cause; the rows only read as failed.
    for worker in ["harness", "ade"] {
        let state = update_row_state(&path, "staged-download", worker);
        assert!(
            matches!(&state, UpdateState::Error(text) if text == "Update failed"),
            "{worker}: {state:?}"
        );
    }
}
