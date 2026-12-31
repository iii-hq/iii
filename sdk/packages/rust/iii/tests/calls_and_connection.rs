//! What a call can expect of the worker's one connection: it waits for the
//! connection and for the worker's registrations within its own timeout, and
//! its timeout ends that call only.
//!
//! These tests do NOT require a running engine.

mod common;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::net::{TcpListener, TcpSocket, TcpStream};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};

use iii_helpers::observability::OtelConfig;
use iii_sdk::runtime::IIIConnectionState;
use iii_sdk::{
    CallAction, CallRequest, Error, IIIClient, InitOptions, InputStream, ObserverOptions,
    RegisterFunction, Source, register_worker,
};

use common::mock_engine::{MockEngine, count_type};

const WAIT: Duration = Duration::from_secs(20);
const MIB: usize = 1024 * 1024;

fn hello() -> Value {
    json!({
        "type": "workerregistered", "worker_id": "w-1",
        "features": ["observe.v1", "observe.v2", "fx.publication.v1"]
    })
}

fn worker(url: &str) -> IIIClient {
    register_worker(
        url,
        InitOptions {
            otel: Some(OtelConfig {
                enabled: Some(false),
                ..OtelConfig::default()
            }),
            ..InitOptions::default()
        },
    )
}

fn echo() -> RegisterFunction {
    RegisterFunction::new(|input: Value| Ok::<_, Error>(input))
}

/// A call that waits at most `timeout`.
fn request(function_id: &str, payload: Value, timeout: Duration) -> CallRequest {
    CallRequest {
        timeout_ms: Some(timeout.as_millis() as u64),
        ..CallRequest::new(function_id, payload)
    }
}

type Socket = WebSocketStream<TcpStream>;

/// The next connection of the worker and the path it asked for.
async fn accept(listener: &TcpListener) -> (Socket, String) {
    let (stream, _) = tokio::time::timeout(WAIT, listener.accept())
        .await
        .expect("no connection")
        .unwrap();
    let path = Arc::new(Mutex::new(String::new()));
    let asked = path.clone();
    #[allow(clippy::result_large_err)]
    let note = move |request: &Request, response: Response| {
        *asked.lock().unwrap() = request.uri().path().to_string();
        Ok(response)
    };
    let ws = tokio_tungstenite::accept_hdr_async(stream, note)
        .await
        .unwrap();
    let path = path.lock().unwrap().clone();
    (ws, path)
}

async fn send(ws: &mut Socket, frame: Value) {
    ws.send(Message::Text(frame.to_string().into()))
        .await
        .unwrap();
}

/// The next call of `function_id` on `ws`.
async fn next_call(ws: &mut Socket, function_id: &str) -> Value {
    loop {
        let frame = tokio::time::timeout(WAIT, ws.next())
            .await
            .unwrap_or_else(|_| panic!("no call of {function_id}"))
            .unwrap_or_else(|| panic!("the connection ended before the call of {function_id}"))
            .unwrap_or_else(|error| panic!("the connection broke: {error}"));
        if let Message::Text(text) = frame {
            let frame: Value = serde_json::from_str(text.as_str()).unwrap();
            if frame["type"] == "invokefunction" && frame["function_id"] == function_id {
                return frame;
            }
        }
    }
}

async fn answer(ws: &mut Socket, call: &Value, result: Value) {
    let frame = json!({
        "type": "invocationresult", "invocation_id": call["invocation_id"],
        "function_id": call["function_id"], "result": result
    });
    send(ws, frame).await;
}

/// A call whose timeout ends while the link is still taking its large
/// message: that call times out, its message goes out whole, and the
/// connection stays, with the worker's functions and its other calls.
async fn a_large_message_outlasts_its_call(size: usize) {
    // A small window: the link takes only a part until the engine reads.
    let socket = TcpSocket::new_v4().unwrap();
    socket.set_recv_buffer_size(256 * 1024).unwrap();
    socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let listener = socket.listen(16).unwrap();
    let iii = worker(&format!("ws://{}", listener.local_addr().unwrap()));
    let (mut engine, _) = accept(&listener).await;
    send(&mut engine, hello()).await;
    iii.wait_until_registered(WAIT).await.unwrap();

    let started = tokio::time::Instant::now();
    let payload = Value::String("x".repeat(size));
    let large = iii
        .call(request("large", payload, Duration::from_secs(2)))
        .await;
    assert!(matches!(large, Err(Error::Timeout)), "{large:?}");
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "the call ends at its own timeout"
    );
    let other = tokio::spawn({
        let iii = iii.clone();
        async move { iii.call(request("other", Value::Null, WAIT)).await }
    });
    tokio::time::sleep(Duration::from_millis(400)).await;

    let call = next_call(&mut engine, "large").await;
    assert_eq!(
        call["data"].as_str().unwrap().len(),
        size,
        "a whole message"
    );
    let call = next_call(&mut engine, "other").await;
    answer(&mut engine, &call, json!("done")).await;
    assert_eq!(other.await.unwrap().unwrap(), json!("done"));
    assert!(
        tokio::time::timeout(Duration::from_millis(200), listener.accept())
            .await
            .is_err(),
        "the worker reconnected"
    );
    iii.shutdown_async().await;
}

#[tokio::test]
async fn a_large_message_in_one_frame_outlasts_its_call() {
    a_large_message_outlasts_its_call(15 * MIB).await;
}

#[tokio::test]
async fn a_large_message_in_fragments_outlasts_its_call() {
    a_large_message_outlasts_its_call(20 * MIB).await;
}

/// A call that passes a stream, made before the worker is connected, waits
/// for the connection like any other call.
#[tokio::test]
async fn a_call_with_a_stream_waits_for_the_connection() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let iii = worker(&format!("ws://{}", listener.local_addr().unwrap()));
    let call = tokio::spawn({
        let iii = iii.clone();
        async move {
            let payload = json!({ "body": InputStream::from_bytes("hello") });
            iii.call(request("files::store", payload, WAIT)).await
        }
    });
    // The engine is slow to take the connection.
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!call.is_finished(), "{:?}", call.await);

    let (mut engine, _) = accept(&listener).await;
    send(&mut engine, hello()).await;
    let create = next_call(&mut engine, "engine::channels::create").await;
    let end =
        |direction: &str| json!({ "channel_id": "c-1", "access_key": "k", "direction": direction });
    let pipe = json!({ "writer": end("write"), "reader": end("read") });
    answer(&mut engine, &create, pipe).await;
    let store = next_call(&mut engine, "files::store").await;
    assert_eq!(store["data"]["body"]["channel_id"], "c-1", "{store:#?}");

    let (mut pipe, path) = accept(&listener).await;
    assert!(path.contains("c-1"), "{path}");
    let mut body = Vec::new();
    while let Some(Ok(frame)) = tokio::time::timeout(WAIT, pipe.next()).await.unwrap() {
        match frame {
            Message::Binary(bytes) => body.extend_from_slice(&bytes),
            Message::Close(_) => break,
            _ => {}
        }
    }
    assert_eq!(body, b"hello");
    answer(&mut engine, &store, json!("stored")).await;
    assert_eq!(call.await.unwrap().unwrap(), json!("stored"));
    iii.shutdown_async().await;
}

/// That wait ends with the timeout of the call.
#[tokio::test]
async fn a_call_with_a_stream_times_out_without_a_connection() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let iii = worker(&format!("ws://{}", listener.local_addr().unwrap()));
    let payload = json!({ "body": InputStream::from_bytes("hello") });
    let call = iii.call(request("files::store", payload, Duration::from_millis(300)));
    let result = tokio::time::timeout(WAIT, call).await.unwrap();
    assert!(matches!(result, Err(Error::Timeout)), "{result:?}");
    iii.shutdown_async().await;
}

/// What a frame is, for an order: its type with the function or the source
/// it names.
fn name(frame: &Value) -> String {
    let of = match frame["type"].as_str().unwrap() {
        "invokefunction" | "invocationresult" => &frame["function_id"],
        "observe" => &frame["source"]["function_id"],
        _ => &frame["id"],
    };
    format!(
        "{} {}",
        frame["type"].as_str().unwrap(),
        of.as_str().unwrap_or_default()
    )
}

async fn announced(mock: &MockEngine) {
    let is_announcement = |m: &Value| m["function_id"] == "engine::workers::register";
    let msgs = mock
        .wait_for(|msgs| msgs.iter().any(is_announcement), WAIT)
        .await;
    assert!(msgs.iter().any(is_announcement), "no announcement");
}

/// Every frame the worker sent before it answered a ping sent now, in order.
/// The worker reads its connection, so the hello of the test is still ahead.
async fn sent_before_a_ping(mock: &MockEngine) -> Vec<String> {
    let pongs = count_type(&mock.received_messages(), "pong");
    mock.send_to_client(json!({ "type": "ping" }));
    let msgs = mock
        .wait_for(|msgs| count_type(msgs, "pong") > pongs, WAIT)
        .await;
    assert!(count_type(&msgs, "pong") > pongs, "no pong: {msgs:#?}");
    // what the pong could have overtaken
    tokio::time::sleep(Duration::from_millis(200)).await;
    mock.received_messages().iter().map(name).collect()
}

async fn void(iii: &IIIClient, function_id: &str) {
    let request = CallRequest {
        action: Some(CallAction::Void),
        ..CallRequest::new(function_id, Value::Null)
    };
    iii.call(request).await.unwrap();
}

/// The frames from the hello on, once `count` of them came.
async fn after_hello(mock: &MockEngine, count: usize) -> Vec<String> {
    mock.clear();
    mock.send_to_client(hello());
    mock.wait_for_count(count, WAIT).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    mock.received_messages().iter().map(name).collect()
}

const ANNOUNCEMENT: &str = "invokefunction engine::workers::register";

/// On each connection the registrations go out first. The calls and the
/// observes made before that follow them, in the order the code made them.
#[tokio::test]
async fn calls_and_observes_follow_the_registrations_in_order() {
    let mock = MockEngine::start().await;
    let iii = worker(mock.url());
    iii.register_function("me::cb", echo());
    void(&iii, "one").await;
    let _first = iii.observe(Source::function("two"), "me::cb");
    void(&iii, "three").await;
    announced(&mock).await;
    void(&iii, "four").await;
    let _second = iii.observe(Source::function("five"), "me::cb");
    void(&iii, "six").await;
    assert_eq!(sent_before_a_ping(&mock).await, [ANNOUNCEMENT, "pong "]);
    assert_eq!(
        after_hello(&mock, 7).await,
        [
            "registerfunction me::cb",
            "invokefunction one",
            "observe two",
            "invokefunction three",
            "invokefunction four",
            "observe five",
            "invokefunction six",
        ]
    );
    iii.shutdown_async().await;
}

/// The same on a reconnect: the registrations, the observers it had, then
/// what the code did since, an answer among it.
#[tokio::test]
async fn a_reconnect_keeps_that_order() {
    let mock = MockEngine::start().await;
    let iii = worker(mock.url());
    let finish = Arc::new(tokio::sync::Notify::new());
    iii.register_function(
        "me::slow",
        RegisterFunction::new_async({
            let finish = finish.clone();
            move |input: Value| {
                let finish = finish.clone();
                async move {
                    finish.notified().await;
                    Ok::<_, Error>(input)
                }
            }
        }),
    );
    let again = || ObserverOptions::default().id("again");
    let old = iii.observe_with(Source::function("a"), "me::slow", again());
    let _kept = iii.observe(Source::function("kept"), "me::slow");
    announced(&mock).await;
    after_hello(&mock, 3).await;
    mock.send_to_client(json!({
        "type": "invokefunction", "function_id": "me::slow", "data": null,
        "invocation_id": "00000000-0000-4000-8000-000000000001"
    }));
    sent_before_a_ping(&mock).await;

    mock.clear();
    mock.close_active_connection();
    let down = tokio::time::Instant::now() + WAIT;
    while iii.get_connection_state() == IIIConnectionState::Connected {
        assert!(tokio::time::Instant::now() < down, "still connected");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    void(&iii, "first").await;
    old.dispose().await.unwrap();
    let _new = iii.observe_with(Source::function("b"), "me::slow", again());
    announced(&mock).await;
    finish.notify_one();
    tokio::time::sleep(Duration::from_millis(100)).await;
    void(&iii, "second").await;
    assert_eq!(
        sent_before_a_ping(&mock).await,
        ["reattach ", ANNOUNCEMENT, "pong "]
    );
    assert_eq!(
        after_hello(&mock, 7).await,
        [
            "registerfunction me::slow",
            "observe kept",
            "invokefunction first",
            "unobserve again",
            "observe b",
            "invocationresult me::slow",
            "invokefunction second",
        ]
    );
    iii.shutdown_async().await;
}

/// A call waits for the registrations within its timeout. One that timed out
/// is not sent after them.
#[tokio::test]
async fn the_wait_for_the_registrations_counts_in_the_timeout() {
    let mock = MockEngine::start().await;
    let iii = worker(mock.url());
    iii.register_function("me::cb", echo());
    announced(&mock).await;
    let result = iii
        .call(request("late", Value::Null, Duration::from_millis(300)))
        .await;
    assert!(matches!(result, Err(Error::Timeout)), "{result:?}");
    void(&iii, "kept").await;
    assert_eq!(
        after_hello(&mock, 2).await,
        ["registerfunction me::cb", "invokefunction kept"]
    );
    iii.shutdown_async().await;
}

/// A worker that stops before the hello still sends the void calls it made.
#[tokio::test]
async fn a_shutdown_sends_the_calls_that_wait() {
    let mock = MockEngine::start().await;
    let iii = worker(mock.url());
    announced(&mock).await;
    sent_before_a_ping(&mock).await;
    void(&iii, "last::words").await;
    iii.shutdown_async().await;
    let is_call = |m: &Value| m["function_id"] == "last::words";
    let msgs = mock.wait_for(|msgs| msgs.iter().any(is_call), WAIT).await;
    assert!(msgs.iter().any(is_call), "{msgs:#?}");
}
