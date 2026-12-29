// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! End-to-end test for the `iii-stream` ↔ `configuration` worker integration:
//! seed-on-first-boot, no-clobber across worker restarts, an `auth_function`
//! hot-apply with no rebind, a full pub/sub adapter hot-swap, a host/port
//! rebind of the live WebSocket listener, the strict gates that keep the
//! previous adapter/server when a stored value cannot be resolved or bound, and
//! `${VAR:default}` expansion on read.
//!
//! Modeled on `engine/tests/http_configuration_e2e.rs` — composes the two
//! workers against a real `FsAdapter` on a `tempfile::tempdir()`. No engine
//! boot, no subprocess; one test connects a client WebSocket to check who
//! `auth_function` admits.

mod observe_support;

use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};

use iii::engine::{Engine, EngineTrait, Handler, RegisterFunctionRequest};
use iii::function::FunctionResult;
use iii::protocol::ErrorBody;
use iii::workers::configuration::ConfigurationWorker;
use iii::workers::configuration::adapters::ConfigurationAdapter;
use iii::workers::configuration::adapters::fs::FsAdapter;
use iii::workers::configuration::structs::ConfigurationSetInput;
use iii::workers::stream::StreamWorker;
use iii::workers::traits::Worker;

const CONFIG_ID: &str = "iii-stream";

struct Harness {
    engine: Arc<Engine>,
    configuration: ConfigurationWorker,
    // Keep the shutdown channel alive for the worker lifecycle: dropping the
    // sender would gracefully stop the stream server task.
    shutdown_tx: tokio::sync::watch::Sender<bool>,
    shutdown_rx: tokio::sync::watch::Receiver<bool>,
}

async fn build_harness(dir: &std::path::Path) -> Harness {
    let adapter = FsAdapter::new(Some(json!({ "directory": dir.to_str().unwrap() })))
        .await
        .expect("fs adapter");
    build_harness_on(Arc::new(adapter)).await
}

async fn build_harness_on(adapter: Arc<dyn ConfigurationAdapter>) -> Harness {
    iii::workers::observability::metrics::ensure_default_meter();
    let engine = Arc::new(Engine::new());

    let configuration = ConfigurationWorker::for_test(engine.clone(), adapter);
    configuration
        .initialize()
        .await
        .expect("configuration initialize");
    Worker::register_functions(&configuration, engine.clone());

    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    Harness {
        engine,
        configuration,
        shutdown_tx,
        shutdown_rx,
    }
}

/// Create, initialize, and start an `iii-stream` worker with the given seed.
async fn start_stream_worker(harness: &Harness, seed: Value) -> StreamWorker {
    let worker = StreamWorker::for_test(harness.engine.clone(), Some(seed))
        .await
        .expect("stream worker");
    worker.initialize().await.expect("stream initialize");
    Worker::register_functions(&worker, harness.engine.clone());
    worker
        .start_background_tasks(harness.shutdown_rx.clone(), harness.shutdown_tx.clone())
        .await
        .expect("stream start_background_tasks");
    worker
}

async fn set_value(harness: &Harness, value: Value) {
    let result = harness
        .configuration
        .set_fn(ConfigurationSetInput {
            flush: true,
            id: CONFIG_ID.to_string(),
            value,
            caller_worker_id: None,
        })
        .await;
    match result {
        FunctionResult::Success(_) => {}
        FunctionResult::Failure(err) => panic!("configuration::set failed: {err:?}"),
        _ => panic!("unexpected configuration::set result"),
    }
}

/// Assert `configuration::set` rejects a value against the closed adapter schema
/// with `SCHEMA_INVALID` (the bus guard that keeps an unknown adapter name or a
/// stray config key from ever reaching the worker).
async fn set_value_expect_rejection(harness: &Harness, value: Value) {
    let result = harness
        .configuration
        .set_fn(ConfigurationSetInput {
            flush: true,
            id: CONFIG_ID.to_string(),
            value: value.clone(),
            caller_worker_id: None,
        })
        .await;
    match result {
        FunctionResult::Failure(err) => assert_eq!(
            err.code, "SCHEMA_INVALID",
            "expected schema rejection for {value}: {err:?}"
        ),
        FunctionResult::Success(_) => panic!("configuration::set must reject {value}"),
        _ => panic!("unexpected configuration::set result for {value}"),
    }
}

/// Apply the stored entry synchronously, as a change of it does, so
/// assertions can't pass vacuously before the (also async) configuration
/// listener applies the change.
async fn drive_apply(worker: &StreamWorker) {
    worker.on_configuration_change().await;
}

async fn stored_value(harness: &Harness, raw: bool) -> Value {
    harness
        .engine
        .call(
            iii::engine::Cause::unknown(),
            "configuration::get",
            json!({ "id": CONFIG_ID, "raw": raw }),
        )
        .await
        .expect("configuration::get")
        .expect("get returns a body")
}

/// Poll until `predicate` returns true or the deadline elapses. The listener
/// spawns its apply, so observable effects are eventually consistent.
async fn wait_for(mut predicate: impl FnMut() -> bool, what: &str) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        if predicate() {
            return;
        }
        if tokio::time::Instant::now() > deadline {
            panic!("timed out waiting for {what}");
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

async fn wait_for_async<F, Fut>(mut predicate: F, what: &str)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        if predicate().await {
            return;
        }
        if tokio::time::Instant::now() > deadline {
            panic!("timed out waiting for {what}");
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

/// Serializes the whole suite so no two tests contend for TCP ports. The stream
/// worker binds a real listener in `start_background_tasks`; cargo runs these
/// `#[tokio::test]`s in parallel, so without this lock two tests could draw the
/// same just-freed port and collide with `EADDRINUSE`. Each test
/// holds the lock for its whole lifetime. `tokio::sync::Mutex` never poisons, so
/// a panicking test still releases it cleanly.
static PORT_SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Ports below the default ephemeral range (32768+ on Linux), so no
/// outgoing connection takes one. Lock files stay in the temp dir on purpose:
/// deleting a locked file would let two processes lock two files of one name.
const PORT_RANGE: std::ops::Range<u16> = 20_000..30_000;

/// Lock files that claim a port for the life of this test process.
static CLAIMED: std::sync::Mutex<Vec<std::fs::File>> = std::sync::Mutex::new(Vec::new());

/// Reserve a free TCP port. Another test process (nextest runs one per test)
/// may run at the same time, and a port freed by dropping a listener on port 0
/// can be taken before the test binds it. So each port is claimed with an
/// exclusive lock file held until this process exits, and checked free.
fn free_port() -> u16 {
    use std::hash::{BuildHasher, RandomState};
    let span = PORT_RANGE.len() as u64;
    let mut at = RandomState::new().hash_one(std::process::id()) % span;
    for _ in 0..PORT_RANGE.len() {
        let port = PORT_RANGE.start + at as u16;
        at = (at + 1) % span;
        let path = std::env::temp_dir().join(format!("iii-stream-e2e-port-{port}.lock"));
        let Ok(file) = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(path)
        else {
            continue;
        };
        if file.try_lock().is_err() || std::net::TcpListener::bind(("127.0.0.1", port)).is_err() {
            continue;
        }
        CLAIMED.lock().unwrap().push(file);
        return port;
    }
    panic!("no free port in {PORT_RANGE:?}");
}

#[tokio::test]
async fn first_boot_seeds_configuration_entry() {
    let _serial = PORT_SERIAL.lock().await;
    let dir = tempfile::tempdir().unwrap();
    let harness = build_harness(dir.path()).await;

    let _worker = start_stream_worker(
        &harness,
        json!({ "host": "127.0.0.1", "port": 0, "auth_function": "auth::seeded" }),
    )
    .await;

    let stored = stored_value(&harness, false).await;
    assert_eq!(stored["id"], CONFIG_ID);
    assert_eq!(stored["value"]["host"], "127.0.0.1");
    assert_eq!(stored["value"]["port"], 0);
    assert_eq!(stored["value"]["auth_function"], "auth::seeded");
}

#[tokio::test]
async fn auth_function_hot_applies_without_rebind() {
    let _serial = PORT_SERIAL.lock().await;
    let dir = tempfile::tempdir().unwrap();
    let harness = build_harness(dir.path()).await;

    let worker = start_stream_worker(&harness, json!({ "host": "127.0.0.1", "port": 0 })).await;
    assert!(worker.config_snapshot().auth_function.is_none());
    let before = worker.adapter_snapshot();

    // Same address + same adapter: only `auth_function` changes, so the running
    // server picks it up per connection with no rebind and no adapter swap.
    set_value(
        &harness,
        json!({ "host": "127.0.0.1", "port": 0, "auth_function": "auth::live" }),
    )
    .await;

    wait_for(
        || worker.config_snapshot().auth_function.as_deref() == Some("auth::live"),
        "auth_function to hot-apply",
    )
    .await;
    assert!(
        Arc::ptr_eq(&before, &worker.adapter_snapshot()),
        "an auth_function-only change must not rebuild the adapter"
    );
}

#[tokio::test]
async fn runtime_edits_survive_worker_restart() {
    let _serial = PORT_SERIAL.lock().await;
    let dir = tempfile::tempdir().unwrap();
    let harness = build_harness(dir.path()).await;
    let seed = json!({ "host": "127.0.0.1", "port": 0 });

    let worker = start_stream_worker(&harness, seed.clone()).await;

    // Operator repoints the adapter at runtime.
    set_value(
        &harness,
        json!({ "host": "127.0.0.1", "port": 0, "adapter": { "name": "kv", "config": { "channel_size": 128 } } }),
    )
    .await;
    drive_apply(&worker).await;
    wait_for(
        || {
            worker
                .config_snapshot()
                .adapter
                .as_ref()
                .and_then(|a| a.config.as_ref())
                .and_then(|c| c["channel_size"].as_u64())
                == Some(128)
        },
        "adapter edit to apply",
    )
    .await;

    // "Restart": a fresh worker with a different seed must NOT clobber the
    // stored value, and must adopt it as the live config (the boot fetch makes
    // the persisted value the source of truth). The adapter instance rebuild is
    // covered separately by `boot_rebuilds_adapter_from_persisted_value`.
    worker.destroy().await.expect("destroy");
    let restarted = start_stream_worker(
        &harness,
        json!({ "host": "127.0.0.1", "port": 0, "adapter": { "name": "kv" } }),
    )
    .await;

    assert_eq!(
        restarted
            .config_snapshot()
            .adapter
            .as_ref()
            .and_then(|a| a.config.as_ref())
            .and_then(|c| c["channel_size"].as_u64()),
        Some(128),
        "restarted worker must adopt the persisted adapter, not its seed"
    );
}

#[tokio::test]
async fn boot_rebuilds_adapter_from_persisted_value() {
    // Observes the boot adapter-adoption path directly (not via config_snapshot,
    // which the boot fetch sets regardless): the seed-built adapter instance
    // must be REPLACED at boot when the persisted value selects a different
    // effective adapter. Asserting `Arc` identity makes this non-vacuous — a
    // regression that drops boot adoption would leave the seed adapter in place
    // and fail here.
    let _serial = PORT_SERIAL.lock().await;
    let dir = tempfile::tempdir().unwrap();
    let harness = build_harness(dir.path()).await;

    // First boot seeds + registers, then persist an adapter differing from the
    // restart worker's seed.
    let first = start_stream_worker(&harness, json!({ "host": "127.0.0.1", "port": 0 })).await;
    set_value(
        &harness,
        json!({ "host": "127.0.0.1", "port": 0, "adapter": { "name": "kv", "config": { "channel_size": 200 } } }),
    )
    .await;
    first.destroy().await.expect("destroy");

    // Restart with a seed whose effective adapter (kv, no config) differs from
    // the persisted one, so boot adoption must rebuild the backend.
    let restarted = StreamWorker::for_test(
        harness.engine.clone(),
        Some(json!({ "host": "127.0.0.1", "port": 0 })),
    )
    .await
    .expect("stream worker");
    let seed_adapter = restarted.adapter_snapshot();
    restarted.initialize().await.expect("initialize");
    Worker::register_functions(&restarted, harness.engine.clone());
    restarted
        .start_background_tasks(harness.shutdown_rx.clone(), harness.shutdown_tx.clone())
        .await
        .expect("start_background_tasks");

    assert!(
        !Arc::ptr_eq(&seed_adapter, &restarted.adapter_snapshot()),
        "boot adoption must rebuild the adapter from the persisted value, not keep the seed instance"
    );
}

#[tokio::test]
async fn boot_resolve_failure_reconciles_config_to_served_adapter() {
    // When the persisted config selects an unresolvable adapter, boot keeps the
    // seed-built backend AND reverts the live config's adapter field to match,
    // so config_snapshot() never advertises a backend that is not running (and a
    // future no-op apply comparison can't treat the bad adapter as applied).
    let _serial = PORT_SERIAL.lock().await;
    let dir = tempfile::tempdir().unwrap();
    let harness = build_harness(dir.path()).await;

    // First boot seeds + persists a valid `iii-stream` entry to disk.
    let first = start_stream_worker(&harness, json!({ "host": "127.0.0.1", "port": 0 })).await;
    first.destroy().await.expect("destroy");

    // Hand-edit the persisted yaml so its stored adapter is an unresolvable name.
    // This bypasses `configuration::set`'s closed-schema guard exactly as a
    // manual edit of the persisted file would; deserialization stays lenient, so
    // the bad value loads on the next prime.
    let entry_path = dir.path().join("iii-stream.yaml");
    let mut entry: serde_yaml::Value =
        serde_yaml::from_str(&std::fs::read_to_string(&entry_path).expect("read persisted entry"))
            .expect("parse persisted entry");
    entry
        .get_mut("value")
        .and_then(|v| v.as_mapping_mut())
        .expect("persisted value mapping")
        .insert(
            serde_yaml::Value::String("adapter".to_string()),
            serde_yaml::from_str("name: does-not-exist").unwrap(),
        );
    std::fs::write(&entry_path, serde_yaml::to_string(&entry).unwrap())
        .expect("write hand-edited entry");

    // A fresh harness re-primes the configuration store from disk, loading the
    // unresolvable adapter that the bus would never have accepted.
    let harness = build_harness(dir.path()).await;

    let restarted = StreamWorker::for_test(
        harness.engine.clone(),
        Some(json!({ "host": "127.0.0.1", "port": 0 })),
    )
    .await
    .expect("stream worker");
    let seed_adapter = restarted.adapter_snapshot();
    restarted.initialize().await.expect("initialize");
    Worker::register_functions(&restarted, harness.engine.clone());
    restarted
        .start_background_tasks(harness.shutdown_rx.clone(), harness.shutdown_tx.clone())
        .await
        .expect("start_background_tasks");

    assert!(
        Arc::ptr_eq(&seed_adapter, &restarted.adapter_snapshot()),
        "an unresolvable boot adapter must keep the seed-built backend"
    );
    assert!(
        restarted.config_snapshot().adapter.is_none(),
        "the live config adapter must be reconciled to the served (seed) backend, not the unresolved stored value"
    );
}

#[tokio::test]
async fn adapter_hot_swap_rebuilds_backend() {
    let _serial = PORT_SERIAL.lock().await;
    let dir = tempfile::tempdir().unwrap();
    let harness = build_harness(dir.path()).await;

    let worker = start_stream_worker(&harness, json!({ "host": "127.0.0.1", "port": 0 })).await;
    let before = worker.adapter_snapshot();

    // A distinguishing adapter config flips the effective adapter, forcing the
    // full backend hot-swap path. Address is unchanged, so no rebind.
    set_value(
        &harness,
        json!({ "host": "127.0.0.1", "port": 0, "adapter": { "name": "kv", "config": { "channel_size": 64 } } }),
    )
    .await;
    drive_apply(&worker).await;

    let after = worker.adapter_snapshot();
    assert!(
        !Arc::ptr_eq(&before, &after),
        "an adapter change must rebuild the backend instance"
    );
    assert_eq!(
        worker
            .config_snapshot()
            .adapter
            .as_ref()
            .and_then(|a| a.config.as_ref())
            .and_then(|c| c["channel_size"].as_u64()),
        Some(64),
        "the live config must reflect the applied adapter"
    );
}

#[tokio::test]
async fn set_rejects_unknown_adapter_and_stray_config() {
    // The closed per-adapter schema guards `configuration::set`: an unknown
    // adapter name or a config key outside the chosen adapter's schema is
    // rejected at the bus, so the worker never has to resolve a backend that
    // can't exist. (The worker's defensive keep-previous behavior for a
    // hand-edited persisted file that bypasses this guard is covered by the
    // `configuration.rs` unit tests.)
    let _serial = PORT_SERIAL.lock().await;
    let dir = tempfile::tempdir().unwrap();
    let harness = build_harness(dir.path()).await;

    let _worker = start_stream_worker(&harness, json!({ "host": "127.0.0.1", "port": 0 })).await;

    // Unknown adapter name.
    set_value_expect_rejection(
        &harness,
        json!({ "host": "127.0.0.1", "port": 0, "adapter": { "name": "does-not-exist" } }),
    )
    .await;
    // Stray config key for a known adapter (kv reads store_method/file_path/
    // save_interval_ms/channel_size).
    set_value_expect_rejection(
        &harness,
        json!({ "host": "127.0.0.1", "port": 0, "adapter": { "name": "kv", "config": { "bogus": 1 } } }),
    )
    .await;
    // A valid known adapter is still accepted.
    set_value(
        &harness,
        json!({ "host": "127.0.0.1", "port": 0, "adapter": { "name": "redis", "config": { "redis_url": "redis://localhost:6379" } } }),
    )
    .await;
}

#[tokio::test]
async fn port_change_rebinds_the_listener() {
    let _serial = PORT_SERIAL.lock().await;
    let dir = tempfile::tempdir().unwrap();
    let harness = build_harness(dir.path()).await;

    let port_a = free_port();
    let port_b = free_port();
    assert_ne!(port_a, port_b);

    let _worker =
        start_stream_worker(&harness, json!({ "host": "127.0.0.1", "port": port_a })).await;
    tokio::net::TcpStream::connect(("127.0.0.1", port_a))
        .await
        .expect("initial port accepts connections");

    set_value(&harness, json!({ "host": "127.0.0.1", "port": port_b })).await;

    wait_for_async(
        || async {
            tokio::net::TcpStream::connect(("127.0.0.1", port_b))
                .await
                .is_ok()
        },
        "rebind to the new port",
    )
    .await;

    // The old listener is torn down once the new one is live.
    wait_for_async(
        || async {
            tokio::net::TcpStream::connect(("127.0.0.1", port_a))
                .await
                .is_err()
        },
        "old listener to release the previous port",
    )
    .await;
}

#[tokio::test]
async fn failed_rebind_keeps_previous_server() {
    let _serial = PORT_SERIAL.lock().await;
    let dir = tempfile::tempdir().unwrap();
    let harness = build_harness(dir.path()).await;

    let port_a = free_port();
    let port_b = free_port();
    assert_ne!(port_a, port_b);

    let worker =
        start_stream_worker(&harness, json!({ "host": "127.0.0.1", "port": port_a })).await;
    tokio::net::TcpStream::connect(("127.0.0.1", port_a))
        .await
        .expect("initial port accepts connections");

    // Occupy port_b so the rebind's bind() fails. Hold it for the rest of the
    // test.
    let _blocker = std::net::TcpListener::bind(("127.0.0.1", port_b)).expect("occupy port_b");

    set_value(&harness, json!({ "host": "127.0.0.1", "port": port_b })).await;
    drive_apply(&worker).await;

    // Old server still serving on port_a; the live config was not mutated.
    tokio::net::TcpStream::connect(("127.0.0.1", port_a))
        .await
        .expect("old port still accepts after failed rebind");
    assert_eq!(worker.config_snapshot().port, port_a);
}

#[tokio::test]
async fn restart_falls_back_to_seed_when_stored_address_unbindable() {
    let _serial = PORT_SERIAL.lock().await;
    let dir = tempfile::tempdir().unwrap();
    let harness = build_harness(dir.path()).await;

    let port_a = free_port();
    let port_b = free_port();
    assert_ne!(port_a, port_b);
    let seed = json!({ "host": "127.0.0.1", "port": port_a });

    let worker = start_stream_worker(&harness, seed.clone()).await;

    // Occupy port_b for the whole test, then persist an edit pointing at it.
    // The hot rebind fails (all-or-nothing), but the bad value is now stored.
    let _blocker = std::net::TcpListener::bind(("127.0.0.1", port_b)).expect("occupy port_b");
    set_value(&harness, json!({ "host": "127.0.0.1", "port": port_b })).await;
    drive_apply(&worker).await;

    // Restart (ReloadManager semantics). The boot fetch returns the stored
    // unbindable address; the worker must fall back to the seed instead of
    // failing to start — a bad runtime edit must not become a stream outage.
    worker.destroy().await.expect("destroy");
    wait_for_async(
        || async {
            tokio::net::TcpStream::connect(("127.0.0.1", port_a))
                .await
                .is_err()
        },
        "old listener to release port_a",
    )
    .await;
    let restarted = start_stream_worker(&harness, seed).await;

    tokio::net::TcpStream::connect(("127.0.0.1", port_a))
        .await
        .expect("restarted server falls back to the seed address");
    assert_eq!(restarted.config_snapshot().port, port_a);
}

#[tokio::test]
async fn restart_refuses_seed_fallback_that_widens_loopback() {
    let _serial = PORT_SERIAL.lock().await;
    let dir = tempfile::tempdir().unwrap();
    let harness = build_harness(dir.path()).await;

    let port_a = free_port();
    let port_b = free_port();
    assert_ne!(port_a, port_b);
    // Non-loopback seed; the runtime edit restricts the listener to loopback.
    let seed = json!({ "host": "0.0.0.0", "port": port_a });

    let worker = start_stream_worker(&harness, seed.clone()).await;

    let _blocker = std::net::TcpListener::bind(("127.0.0.1", port_b)).expect("occupy port_b");
    set_value(&harness, json!({ "host": "127.0.0.1", "port": port_b })).await;
    drive_apply(&worker).await;

    worker.destroy().await.expect("destroy");
    wait_for_async(
        || async {
            tokio::net::TcpStream::connect(("127.0.0.1", port_a))
                .await
                .is_err()
        },
        "old listener to release port_a",
    )
    .await;

    // Restart: the stored loopback address cannot bind, and the 0.0.0.0 seed
    // would WIDEN the listen surface — the worker must refuse and fail to start
    // rather than silently exposing every interface.
    let restarted = StreamWorker::for_test(harness.engine.clone(), Some(seed))
        .await
        .expect("stream worker");
    restarted.initialize().await.expect("initialize");
    Worker::register_functions(&restarted, harness.engine.clone());
    let result = restarted
        .start_background_tasks(harness.shutdown_rx.clone(), harness.shutdown_tx.clone())
        .await;
    assert!(
        result.is_err(),
        "loopback-widening fallback must be refused, got: {result:?}"
    );
}

#[tokio::test]
async fn env_placeholders_expand_on_read() {
    let _serial = PORT_SERIAL.lock().await;
    // Scrub the var so the `${VAR:default}` default branch is what we exercise.
    // SAFETY: runs before the harness spawns any task; remove_var is unsafe in
    // edition 2024 because concurrent env access is UB.
    unsafe { std::env::remove_var("STREAM_CFG_E2E_HOST") };

    let dir = tempfile::tempdir().unwrap();
    let harness = build_harness(dir.path()).await;

    let worker = start_stream_worker(
        &harness,
        json!({ "host": "${STREAM_CFG_E2E_HOST:127.0.0.1}", "port": 0 }),
    )
    .await;

    // The live snapshot sees the expanded value.
    assert_eq!(worker.config_snapshot().host, "127.0.0.1");

    // The stored value keeps the placeholder verbatim (raw read).
    let raw = stored_value(&harness, true).await;
    assert_eq!(
        raw["value"]["host"], "${STREAM_CFG_E2E_HOST:127.0.0.1}",
        "the persisted value must retain the placeholder for re-expansion"
    );
}

/// Connect to the stream listener with `token` and join the group that holds
/// the secret. `Ok` is the first frame received, `Err` the HTTP status of a
/// refused handshake.
async fn join_with_token(port: u16, token: &str) -> Result<String, u16> {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::{Error, Message};

    let url = format!("ws://127.0.0.1:{port}/?token={token}");
    let mut client = match tokio_tungstenite::connect_async(url).await {
        Ok((client, _)) => client,
        Err(Error::Http(response)) => return Err(response.status().as_u16()),
        Err(other) => panic!("unexpected connection error: {other}"),
    };
    let join = json!({
        "type": "join",
        "data": { "subscriptionId": "s", "streamName": "payroll", "groupId": "2026" }
    });
    client
        .send(Message::Text(join.to_string().into()))
        .await
        .expect("send join");
    let frame = tokio::time::timeout(Duration::from_secs(5), client.next())
        .await
        .expect("a frame in time")
        .expect("an open socket")
        .expect("a valid frame");
    Ok(frame.into_text().expect("a text frame").to_string())
}

#[tokio::test]
async fn only_a_client_the_auth_function_gives_a_context_connects() {
    let _serial = PORT_SERIAL.lock().await;
    let dir = tempfile::tempdir().unwrap();
    let harness = build_harness(dir.path()).await;
    let port = free_port();
    let worker = start_stream_worker(&harness, json!({ "host": "127.0.0.1", "port": port })).await;
    harness
        .engine
        .call(
            iii::engine::Cause::unknown(),
            "stream::set",
            json!({
                "stream_name": "payroll", "group_id": "2026", "item_id": "ceo",
                "data": { "salary": "top-secret" }
            }),
        )
        .await
        .expect("stream::set");

    // Without an auth function every client connects, as before.
    let frame = join_with_token(port, "none").await.expect("admitted");
    assert!(frame.contains("top-secret"), "{frame}");

    // A function nobody registered admits nobody.
    set_value(
        &harness,
        json!({ "host": "127.0.0.1", "port": port, "auth_function": "auth::stream" }),
    )
    .await;
    drive_apply(&worker).await;
    assert_eq!(join_with_token(port, "context").await, Err(401));

    harness.engine.register_function_handler(
        RegisterFunctionRequest {
            function_id: "auth::stream".to_string(),
            description: None,
            request_format: None,
            response_format: None,
            metadata: None,
        },
        Handler::new(|input: Value| async move {
            FunctionResult::Success(match input["query_params"]["token"][0].as_str() {
                Some("context") => Some(json!({ "context": { "user": "alice" } })),
                Some("empty-context") => Some(json!({ "context": {} })),
                Some("nothing") => None,
                Some("null") => Some(Value::Null),
                Some("false") => Some(json!(false)),
                Some("text") => Some(json!("no")),
                Some("list") => Some(json!([{ "user": "mallory" }])),
                Some("empty") => Some(json!({})),
                Some("null-context") => Some(json!({ "context": null })),
                Some("unauthorized") => Some(json!({ "unauthorized": true })),
                Some("both") => Some(json!({ "unauthorized": true, "context": {} })),
                _ => {
                    return FunctionResult::Failure(ErrorBody::new("unauthorized", "bad token"));
                }
            })
        }),
    );

    for token in ["context", "empty-context"] {
        let frame = join_with_token(port, token).await.expect(token);
        assert!(frame.contains("top-secret"), "{token}: {frame}");
    }
    for token in [
        "throws",
        "nothing",
        "null",
        "false",
        "text",
        "list",
        "empty",
        "null-context",
        "unauthorized",
        "both",
    ] {
        assert_eq!(join_with_token(port, token).await, Err(401), "{token}");
    }
}

/// Destroy `worker` and start another one on `seed`, on the engine of `harness`.
async fn restart_stream_worker(
    harness: &Harness,
    worker: StreamWorker,
    port: u16,
    seed: Value,
) -> StreamWorker {
    worker.destroy().await.expect("destroy");
    wait_for_async(
        || async {
            tokio::net::TcpStream::connect(("127.0.0.1", port))
                .await
                .is_err()
        },
        "old listener to release its port",
    )
    .await;
    start_stream_worker(harness, seed).await
}

/// The seed address replaces a stored one that cannot be bound. The stored
/// `auth_function` still decides who connects there.
#[tokio::test]
async fn the_seed_address_keeps_the_stored_auth_function() {
    let _serial = PORT_SERIAL.lock().await;
    let dir = tempfile::tempdir().unwrap();
    let harness = build_harness(dir.path()).await;
    let (port_a, port_b) = (free_port(), free_port());
    assert_ne!(port_a, port_b);
    let seed = json!({ "host": "127.0.0.1", "port": port_a });
    let worker = start_stream_worker(&harness, seed.clone()).await;

    let _blocker = std::net::TcpListener::bind(("127.0.0.1", port_b)).expect("occupy port_b");
    set_value(
        &harness,
        json!({ "host": "127.0.0.1", "port": port_b, "auth_function": "auth::stream" }),
    )
    .await;

    let restarted = restart_stream_worker(&harness, worker, port_a, seed).await;
    assert_eq!(restarted.config_snapshot().port, port_a);
    assert_eq!(join_with_token(port_a, "none").await, Err(401));
}

/// A stored configuration that cannot be read may name an `auth_function`, so
/// nobody connects until it is read.
#[tokio::test]
async fn an_unreadable_stored_configuration_admits_nobody() {
    let _serial = PORT_SERIAL.lock().await;
    let dir = tempfile::tempdir().unwrap();
    let harness = build_harness(dir.path()).await;
    let port = free_port();
    let seed = json!({ "host": "127.0.0.1", "port": port });
    let worker = start_stream_worker(&harness, seed.clone()).await;

    // Nothing sets this variable, and it has no default: reading it fails.
    set_value(
        &harness,
        json!({ "host": "127.0.0.1", "port": port, "auth_function": "${STREAM_CFG_E2E_UNSET}" }),
    )
    .await;

    // Another engine on the same store: it has no schema until the worker
    // registers it, as after a restart of the process.
    let harness = build_harness(dir.path()).await;
    let restarted = restart_stream_worker(&harness, worker, port, seed.clone()).await;
    assert_eq!(join_with_token(port, "none").await, Err(503));

    // Readable again: its `auth_function` decides, and without one all connect.
    set_value(
        &harness,
        json!({ "host": "127.0.0.1", "port": port, "auth_function": "auth::stream" }),
    )
    .await;
    drive_apply(&restarted).await;
    assert_eq!(join_with_token(port, "none").await, Err(401));
    set_value(&harness, seed).await;
    drive_apply(&restarted).await;
    assert!(join_with_token(port, "none").await.is_ok());
}

/// Registers `auth::stream`, which admits the token `context` only.
fn register_auth_function(engine: &Arc<Engine>) {
    engine.register_function_handler(
        RegisterFunctionRequest {
            function_id: "auth::stream".to_string(),
            description: None,
            request_format: None,
            response_format: None,
            metadata: None,
        },
        Handler::new(|input: Value| async move {
            FunctionResult::Success(match input["query_params"]["token"][0].as_str() {
                Some("context") => Some(json!({ "context": {} })),
                _ => None,
            })
        }),
    );
}

/// A slip in the stored file, found at the next start: the file stays as it is
/// and nobody connects. Its `auth_function` decides again once it is repaired,
/// without a restart, on the address of the seed or on another one.
#[tokio::test]
async fn a_broken_configuration_file_admits_nobody_until_it_is_repaired() {
    let _serial = PORT_SERIAL.lock().await;
    let (port_a, port_b) = (free_port(), free_port());
    assert_ne!(port_a, port_b);
    for (seed_host, seed_port, stored_port) in [
        ("127.0.0.1", port_a, port_a),
        ("127.0.0.1", port_a, port_b),
        // The listener that refuses clients holds the stored port.
        ("0.0.0.0", port_a, port_a),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("iii-stream.yaml");
        let stored =
            json!({ "host": "127.0.0.1", "port": stored_port, "auth_function": "auth::stream" });
        let harness = build_harness(dir.path()).await;
        let worker = start_stream_worker(&harness, stored.clone()).await;
        let good = std::fs::read(&path).unwrap();

        let broken = [&good[..], b"port: [45112\n"].concat();
        std::fs::write(&path, &broken).unwrap();
        // Another engine on the same store, as after a restart of the process.
        let harness = build_harness(dir.path()).await;
        register_auth_function(&harness.engine);
        let seed = json!({ "host": seed_host, "port": seed_port });
        let restarted = restart_stream_worker(&harness, worker, stored_port, seed).await;

        for token in ["none", "context"] {
            assert_eq!(join_with_token(seed_port, token).await, Err(503), "{token}");
        }
        assert_eq!(std::fs::read(&path).unwrap(), broken);

        std::fs::write(&path, &good).unwrap();
        wait_for(
            || restarted.config_snapshot().auth_function.as_deref() == Some("auth::stream"),
            "the repaired configuration to apply",
        )
        .await;
        assert_eq!(restarted.config_snapshot().host, "127.0.0.1");
        assert_eq!(join_with_token(stored_port, "none").await, Err(401));
        assert!(join_with_token(stored_port, "context").await.is_ok());

        // The schema is known again too, so it can be set.
        set_value(&harness, stored).await;
        set_value_expect_rejection(&harness, json!({ "port": "wrong" })).await;
        restarted.destroy().await.expect("destroy");
    }
}

/// The repaired file names an address that cannot be bound: the worker goes on
/// refusing clients where it did, until an address can.
#[tokio::test]
async fn a_repaired_address_that_cannot_be_bound_admits_nobody() {
    let _serial = PORT_SERIAL.lock().await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("iii-stream.yaml");
    std::fs::write(&path, "port: [45112\n").unwrap();
    let harness = build_harness(dir.path()).await;
    register_auth_function(&harness.engine);
    let (seed_port, stored_port) = (free_port(), free_port());
    assert_ne!(seed_port, stored_port);
    let seed = json!({ "host": "127.0.0.1", "port": seed_port });
    let worker = start_stream_worker(&harness, seed).await;
    assert_eq!(join_with_token(seed_port, "context").await, Err(503));

    let blocker = std::net::TcpListener::bind(("127.0.0.1", stored_port)).expect("occupy");
    std::fs::write(
        &path,
        format!(
            "id: iii-stream\nname: n\ndescription: d\nvalue:\n  host: 127.0.0.1\n  \
             port: {stored_port}\n  auth_function: auth::stream\n"
        ),
    )
    .unwrap();
    drive_apply(&worker).await;
    assert_eq!(join_with_token(seed_port, "context").await, Err(503));

    drop(blocker);
    drive_apply(&worker).await;
    assert_eq!(join_with_token(stored_port, "none").await, Err(401));
    assert!(join_with_token(stored_port, "context").await.is_ok());
}

/// The same over the `bridge` adapter: the broken file is the remote engine's.
#[tokio::test(flavor = "multi_thread")]
async fn a_broken_remote_configuration_file_admits_nobody_until_it_is_repaired() {
    use iii::workers::configuration::adapters::bridge::BridgeAdapter;
    let _serial = PORT_SERIAL.lock().await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("iii-stream.yaml");
    std::fs::write(&path, "port: [45112\n").unwrap();
    let remote = observe_support::spawn_engine(Default::default()).await;
    let fs = FsAdapter::new(Some(json!({ "directory": dir.path() })))
        .await
        .expect("fs adapter");
    let authority = ConfigurationWorker::for_test(remote.engine.clone(), Arc::new(fs));
    authority.initialize().await.expect("initialize");
    Worker::register_functions(&authority, remote.engine.clone());

    let bridge = BridgeAdapter::new(format!("ws://127.0.0.1:{}", remote.port))
        .await
        .expect("bridge adapter");
    let harness = build_harness_on(Arc::new(bridge)).await;
    register_auth_function(&harness.engine);
    let port = free_port();
    let seed = json!({ "host": "127.0.0.1", "port": port });
    let worker = start_stream_worker(&harness, seed).await;
    assert_eq!(join_with_token(port, "none").await, Err(503));
    assert_eq!(std::fs::read(&path).unwrap(), b"port: [45112\n");

    std::fs::write(
        &path,
        format!(
            "id: iii-stream\nname: n\ndescription: d\nvalue:\n  host: 127.0.0.1\n  \
             port: {port}\n  auth_function: auth::stream\n"
        ),
    )
    .unwrap();
    wait_for(
        || worker.config_snapshot().auth_function.as_deref() == Some("auth::stream"),
        "the repaired configuration to reach the local worker",
    )
    .await;
    assert_eq!(join_with_token(port, "none").await, Err(401));
    assert!(join_with_token(port, "context").await.is_ok());
    harness.configuration.destroy().await.expect("destroy");
}

/// A file that breaks while the engine runs changes nothing, a restart of the
/// worker included.
#[tokio::test]
async fn a_file_that_breaks_while_running_keeps_the_auth_function() {
    let _serial = PORT_SERIAL.lock().await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("iii-stream.yaml");
    let harness = build_harness(dir.path()).await;
    register_auth_function(&harness.engine);
    let port = free_port();
    let seed = json!({ "host": "127.0.0.1", "port": port });
    let worker = start_stream_worker(&harness, seed.clone()).await;
    set_value(
        &harness,
        json!({ "host": "127.0.0.1", "port": port, "auth_function": "auth::stream" }),
    )
    .await;
    drive_apply(&worker).await;

    std::fs::write(&path, "port: [45112\n").unwrap();
    // Past the watcher's debounce.
    tokio::time::sleep(Duration::from_millis(1200)).await;
    assert_eq!(join_with_token(port, "none").await, Err(401));

    let _restarted = restart_stream_worker(&harness, worker, port, seed).await;
    assert_eq!(join_with_token(port, "none").await, Err(401));
    assert!(join_with_token(port, "context").await.is_ok());
    assert_eq!(std::fs::read(&path).unwrap(), b"port: [45112\n");
}

/// A line that loses its indentation leaves the value. The listener does not
/// open for it, neither at start nor while it runs.
#[tokio::test]
async fn a_configuration_that_lost_its_indentation_admits_nobody() {
    let _serial = PORT_SERIAL.lock().await;
    for value in [
        "value:\nauth_function: auth::stream\nhost: 127.0.0.1\nport: PORT\n",
        "value:\n  host: 127.0.0.1\n  port: PORT\nauth_function: auth::stream\n",
    ] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("iii-stream.yaml");
        let port = free_port();
        let head = "id: iii-stream\nname: n\ndescription: d\n";
        let slip = format!("{head}{}", value.replace("PORT", &port.to_string()));
        std::fs::write(&path, &slip).unwrap();
        let harness = build_harness(dir.path()).await;
        register_auth_function(&harness.engine);
        let seed = json!({ "host": "127.0.0.1", "port": port });
        let worker = start_stream_worker(&harness, seed).await;
        assert_eq!(join_with_token(port, "none").await, Err(503));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), slip);

        let good = format!(
            "{head}value:\n  host: 127.0.0.1\n  port: {port}\n  auth_function: auth::stream\n"
        );
        std::fs::write(&path, good).unwrap();
        wait_for(
            || worker.config_snapshot().auth_function.as_deref() == Some("auth::stream"),
            "the repaired configuration to apply",
        )
        .await;
        assert_eq!(join_with_token(port, "none").await, Err(401));

        std::fs::write(&path, &slip).unwrap();
        // Past the watcher's debounce.
        tokio::time::sleep(Duration::from_millis(1200)).await;
        assert_eq!(join_with_token(port, "none").await, Err(401));
        assert!(join_with_token(port, "context").await.is_ok());
        worker.destroy().await.expect("destroy");
    }
}

/// The remote engine of the bridge comes up after this one: no event tells
/// that its configuration can be read now.
#[tokio::test(flavor = "multi_thread")]
async fn a_remote_configuration_applies_once_the_remote_engine_is_up() {
    use iii::workers::configuration::adapters::bridge::BridgeAdapter;
    let _serial = PORT_SERIAL.lock().await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("iii-stream.yaml");
    let (port, front) = (free_port(), free_port());
    let stored = format!(
        "id: iii-stream\nname: n\ndescription: d\nvalue:\n  host: 127.0.0.1\n  \
         port: {port}\n  auth_function: auth::stream\n"
    );
    std::fs::write(&path, &stored).unwrap();
    let bridge = BridgeAdapter::new(format!("ws://127.0.0.1:{front}"))
        .await
        .expect("bridge adapter");
    let harness = build_harness_on(Arc::new(bridge)).await;
    register_auth_function(&harness.engine);
    let seed = json!({ "host": "127.0.0.1", "port": port });
    let worker = start_stream_worker(&harness, seed).await;
    assert_eq!(join_with_token(port, "none").await, Err(503));

    let remote = observe_support::spawn_engine(Default::default()).await;
    let fs = FsAdapter::new(Some(json!({ "directory": dir.path() })))
        .await
        .expect("fs adapter");
    let authority = ConfigurationWorker::for_test(remote.engine.clone(), Arc::new(fs));
    authority.initialize().await.expect("initialize");
    Worker::register_functions(&authority, remote.engine.clone());
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", front))
        .await
        .expect("bind the remote address");
    tokio::spawn(async move {
        while let Ok((mut local, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut engine = tokio::net::TcpStream::connect(("127.0.0.1", remote.port))
                    .await
                    .expect("connect to the remote engine");
                let _ = tokio::io::copy_bidirectional(&mut local, &mut engine).await;
            });
        }
    });

    // The calls sent before the remote engine came up time out first, which takes a minute.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(240);
    while worker.config_snapshot().auth_function.is_none() {
        assert!(tokio::time::Instant::now() < deadline, "never applied");
        assert_eq!(join_with_token(port, "none").await, Err(503));
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(join_with_token(port, "none").await, Err(401));
    assert!(join_with_token(port, "context").await.is_ok());
    let kept: Value = serde_yaml::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(kept["value"]["auth_function"], "auth::stream");
}

/// Two cases that no event reports: a link whose target appears later, and a
/// broken file that is removed. The first applies. The second opens nothing:
/// an editor can remove a file to write it again.
#[cfg(unix)]
#[tokio::test]
async fn a_configuration_that_appears_later_applies_and_a_removed_one_does_not() {
    let _serial = PORT_SERIAL.lock().await;
    let (dir, volume) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let path = dir.path().join("iii-stream.yaml");
    let target = volume.path().join("stream.yaml");
    std::os::unix::fs::symlink(&target, &path).unwrap();
    let harness = build_harness(dir.path()).await;
    register_auth_function(&harness.engine);
    let port = free_port();
    let seed = json!({ "host": "127.0.0.1", "port": port });
    let worker = start_stream_worker(&harness, seed).await;
    assert_eq!(join_with_token(port, "none").await, Err(503));

    std::fs::remove_file(&path).unwrap();
    drive_apply(&worker).await;
    tokio::time::sleep(Duration::from_secs(7)).await;
    assert_eq!(join_with_token(port, "none").await, Err(503));

    std::fs::write(
        &target,
        format!(
            "id: iii-stream\nname: n\ndescription: d\nvalue:\n  host: 127.0.0.1\n  \
             port: {port}\n  auth_function: auth::stream\n"
        ),
    )
    .unwrap();
    std::os::unix::fs::symlink(volume.path().join("missing"), &path).unwrap();
    tokio::time::sleep(Duration::from_millis(1200)).await;
    assert_eq!(join_with_token(port, "none").await, Err(503));
    std::fs::rename(&target, volume.path().join("missing")).unwrap();
    wait_for(
        || worker.config_snapshot().auth_function.as_deref() == Some("auth::stream"),
        "the configuration behind the link to apply",
    )
    .await;
    assert_eq!(join_with_token(port, "none").await, Err(401));
    set_value(&harness, json!({ "host": "127.0.0.1", "port": port })).await;
}
