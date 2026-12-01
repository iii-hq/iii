//! A worker session that sends nothing for `idle_timeout_ms` is closed and
//! cleaned up, freeing its name and functions: a frozen process or a lost
//! node keeps its TCP connection open and sends no FIN. The engine pings a
//! quiet session, so a client that only answers pings (a browser, an SDK
//! that never pings) stays.

use std::sync::Arc;
use std::time::Duration;

use futures_util::StreamExt;
use iii::engine::Engine;
use iii::workers::traits::Worker;
use iii::workers::worker::WorkerManager;
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_tungstenite::tungstenite::Message as WsMessage;

const IDLE_TIMEOUT_MS: u64 = 300;

async fn spawn_engine() -> (u16, Arc<Engine>) {
    iii::workers::observability::metrics::ensure_default_meter();
    let probe = TcpListener::bind("127.0.0.1:0").await.expect("bind probe");
    let port = probe.local_addr().expect("local_addr").port();
    drop(probe);

    let engine = Arc::new(Engine::new());
    let config = json!({ "port": port, "host": "127.0.0.1", "idle_timeout_ms": IDLE_TIMEOUT_MS });
    let worker = WorkerManager::create(engine.clone(), Some(config))
        .await
        .expect("create WorkerManager");
    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    worker
        .start_background_tasks(shutdown_rx, shutdown_tx)
        .await
        .expect("start WorkerManager");
    tokio::time::sleep(Duration::from_millis(150)).await;
    (port, engine)
}

fn connected(engine: &Engine) -> usize {
    engine.worker_registry.workers.len()
}

/// Upgrades, then never reads or answers again: a frozen peer.
#[tokio::test]
async fn a_peer_that_never_answers_is_dropped_at_the_idle_deadline() {
    let (port, engine) = spawn_engine().await;
    let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    stream
        .write_all(
            b"GET / HTTP/1.1\r\nHost: x\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
              Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n",
        )
        .await
        .unwrap();
    let opened = tokio::time::Instant::now();
    let mut buf = [0u8; 4096];
    let closed = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            match stream.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(_) => continue, // the 101, WorkerRegistered, pings: never answered
            }
        }
    })
    .await;
    assert!(closed.is_ok(), "a peer that never answers must be dropped");
    assert!(opened.elapsed() >= Duration::from_millis(IDLE_TIMEOUT_MS));
    assert_eq!(connected(&engine), 0, "its session is cleaned up");
}

/// Sends nothing on its own but answers pings, as tungstenite does while
/// reading: it stays for many idle periods.
#[tokio::test]
async fn a_quiet_peer_that_answers_pings_stays() {
    let (port, engine) = spawn_engine().await;
    let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://127.0.0.1:{port}/"))
        .await
        .unwrap();
    let mut pings = 0;
    let _ = tokio::time::timeout(Duration::from_millis(IDLE_TIMEOUT_MS * 5), async {
        while let Some(frame) = ws.next().await {
            match frame.expect("the engine must not drop it") {
                WsMessage::Ping(_) => pings += 1,
                WsMessage::Close(_) => panic!("the engine closed a peer that answers pings"),
                _ => {}
            }
        }
        panic!("the engine closed a peer that answers pings");
    })
    .await;
    assert!(
        pings >= 3,
        "the engine pings a quiet session ({pings} pings)"
    );
    assert_eq!(connected(&engine), 1);
}
