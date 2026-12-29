//! A typed function's payload is read once from the engine's frame and its
//! result is written once: what the engine gets back is what it always got.
//! (These workers export no traces: a recorded payload is read as a tree.)
mod common;

use std::time::Duration;

use common::mock_engine::{MockEngine, count_type, legacy_hello};
use futures_util::{SinkExt, StreamExt};
use iii_helpers::observability::OtelConfig;
use iii_sdk::{
    CallRequest, Error, IIIClient, InitOptions, InputStream, RegisterFunction, register_worker,
};
use serde::{Deserialize, Serialize, Serializer};
use serde_json::{Value, json};
use tokio::net::{TcpListener, TcpStream};
use tokio_tungstenite::{WebSocketStream, tungstenite::Message};

/// The first error of a process captures a backtrace, whose symbols are read
/// from the disk: seconds, in an unoptimized build on a busy machine.
const WAIT: Duration = Duration::from_secs(30);

#[derive(Deserialize, schemars::JsonSchema)]
struct Input {
    #[serde(default)]
    name: String,
    #[serde(default)]
    items: Vec<Value>,
    /// Stamped by the engine, which writes it into an object only.
    #[serde(rename = "_caller_worker_id")]
    caller: Option<String>,
}

#[derive(Serialize, schemars::JsonSchema)]
struct Output {
    zone: String,
    caller: Option<String>,
    items: Vec<Value>,
    ratio: f32,
    #[serde(serialize_with = "or_panic")]
    #[schemars(with = "String")]
    checked: String,
}

fn or_panic<S: Serializer>(value: &str, serializer: S) -> Result<S::Ok, S::Error> {
    assert!(value != "unwritable", "a serializer that panics");
    serializer.serialize_str(value)
}

fn worker(url: &str) -> IIIClient {
    let otel = OtelConfig {
        enabled: Some(false),
        ..OtelConfig::default()
    };
    let options = InitOptions {
        otel: Some(otel),
        ..InitOptions::default()
    };
    register_worker(url, options)
}

fn call(number: usize, function: &str, data: &str) -> String {
    let id = uuid::Uuid::from_u128(number as u128);
    format!(
        r#"{{"type":"invokefunction","invocation_id":"{id}","function_id":"{function}","data":{data}}}"#
    )
}

async fn answer(mock: &MockEngine, number: usize) -> Value {
    let id = uuid::Uuid::from_u128(number as u128).to_string();
    let is_it = |msg: &Value| msg["type"] == "invocationresult" && msg["invocation_id"] == id;
    mock.wait_for(|msgs| msgs.iter().any(is_it), WAIT)
        .await
        .into_iter()
        .find(is_it)
        .unwrap_or_else(|| panic!("no answer to call {number}"))
}

#[tokio::test]
async fn typed_functions_answer_as_from_a_tree() {
    let mock = MockEngine::start_with_hello(legacy_hello()).await;
    let iii = worker(mock.url());
    let work = |input: Input| {
        if input.name == "panic" {
            panic!("a handler that panics");
        }
        if input.name == "refuse" {
            return Err(Error::Handler("refused".into()));
        }
        Ok(Output {
            zone: "z".into(),
            caller: input.caller,
            items: input.items,
            ratio: 0.1,
            checked: input.name,
        })
    };
    let _sync = iii.register_function("once::sync", RegisterFunction::new(work));
    let _async = iii.register_function(
        "once::async",
        RegisterFunction::new_async(move |input: Input| async move { work(input) }),
    );
    let _value = iii.register_function(
        "once::value",
        RegisterFunction::new_async(|input: Value| async move { Ok(input) }),
    );
    mock.wait_for(|msgs| count_type(msgs, "registerfunction") >= 3, WAIT)
        .await;

    let deep = format!("{}{}", "[".repeat(300), "]".repeat(300));
    let mut number = 0;
    let mut run = async |function: &str, data: &str| {
        number += 1;
        mock.send_text_to_client(call(number, function, data));
        answer(&mock, number).await
    };
    for function in ["once::sync", "once::async"] {
        let done = run(
            function,
            r#"{"name":"né","items":[1,{"b":2.50}],"_caller_worker_id":"w"}"#,
        )
        .await;
        assert_eq!(done["function_id"], function);
        assert_eq!(
            done["result"],
            json!({
                "zone": "z",
                "caller": "w",
                "items": [1, { "b": 2.5 }],
                "ratio": f64::from(0.1_f32),
                "checked": "né",
            })
        );
        assert!(done.get("error").is_none(), "{done}");

        // Its second item would land in the member the engine stamps.
        let forged = run(function, r#"["né",[],"someone-else"]"#).await;
        let message = forged["error"]["message"].as_str().unwrap();
        assert!(message.contains("expected an object"), "{forged}");

        let wrong = run(function, r#"{"name":1}"#).await;
        let message = wrong["error"]["message"].as_str().unwrap();
        assert!(message.contains("invalid type"), "{wrong}");

        let refused = run(function, r#"{"name":"refuse"}"#).await;
        assert!(
            refused["error"]["message"]
                .as_str()
                .unwrap()
                .contains("refused")
        );

        for name in ["panic", "unwritable"] {
            let panicked = run(function, &json!({ "name": name }).to_string()).await;
            let message = panicked["error"]["message"].as_str().unwrap();
            assert!(message.contains("panics"), "{panicked}");
        }

        // Deeper than a tree may be: its caller waited for an answer before.
        let refused = run(function, &format!(r#"{{"items":{deep}}}"#)).await;
        assert!(refused["error"]["message"].is_string(), "{refused}");
    }
    assert_eq!(run("once::value", "null").await["result"], Value::Null);
    let echoed = run("once::value", r#"{"b":[1, "é"],"a":1e2}"#).await;
    assert_eq!(echoed["result"], json!({ "a": 100.0, "b": [1, "é"] }));
    iii.shutdown_async().await;
}

/// Results wait for the socket together and go out in one write; each is
/// still its own frame.
#[tokio::test]
async fn answers_that_wait_together_all_arrive() {
    let mock = MockEngine::start_with_hello(legacy_hello()).await;
    let iii = worker(mock.url());
    let _echo = iii.register_function(
        "once::echo",
        RegisterFunction::new_async(|input: Value| async move { Ok(input) }),
    );
    mock.wait_for(|msgs| count_type(msgs, "registerfunction") >= 1, WAIT)
        .await;
    for burst in 0..50 {
        for at in 0..10 {
            let number = burst * 10 + at;
            mock.send_text_to_client(call(number, "once::echo", &number.to_string()));
        }
        // The mock keeps 16 frames for a client that is behind.
        mock.wait_for(
            |msgs| count_type(msgs, "invocationresult") >= (burst + 1) * 10,
            WAIT,
        )
        .await;
    }
    for number in 0..500 {
        assert_eq!(answer(&mock, number).await["result"], number);
    }
    iii.shutdown_async().await;
}

/// The `details` of an error pass both ways, and no backtrace of the worker.
#[tokio::test]
async fn an_error_keeps_its_details() {
    let mock = MockEngine::start_with_hello(legacy_hello()).await;
    let iii = worker(mock.url());
    let details = json!({ "row": 7, "columns": ["a", { "b": null }] });
    let failing = {
        let details = details.as_object().cloned();
        move |input: Input| {
            Err::<Output, _>(Error::Remote {
                code: "ROW".into(),
                message: input.name,
                stacktrace: None,
                details: details.clone().map(Box::new),
            })
        }
    };
    let _function = iii.register_function("once::fails", RegisterFunction::new(failing));
    mock.wait_for(|msgs| count_type(msgs, "registerfunction") >= 1, WAIT)
        .await;
    mock.send_text_to_client(call(1, "once::fails", r#"{"name":"no such row"}"#));
    let answered = answer(&mock, 1).await;
    assert_eq!(
        answered["error"],
        json!({ "code": "ROW", "message": "no such row", "details": details })
    );
    assert!(answered.get("result").is_none(), "{answered}");

    let caller = iii.clone();
    let waiting = tokio::spawn(async move {
        caller
            .call(CallRequest::new("other::fails", json!({})))
            .await
    });
    let is_call = |msg: &Value| msg["function_id"] == "other::fails";
    let msgs = mock.wait_for(|msgs| msgs.iter().any(is_call), WAIT).await;
    let id = &msgs.iter().find(|msg| is_call(msg)).unwrap()["invocation_id"];
    mock.send_text_to_client(format!(
        r#"{{"type":"invocationresult","invocation_id":{id},"function_id":"other::fails","error":{}}}"#,
        answered["error"]
    ));
    let error = waiting.await.unwrap().unwrap_err();
    let error = error.invocation_error().expect("the function's own error");
    assert_eq!(error.code, "ROW");
    assert_eq!(error.stacktrace, None);
    assert_eq!(error.details.map(Value::Object), Some(details));
    iii.shutdown_async().await;
}

type Socket = WebSocketStream<TcpStream>;

/// The worker's next connection, and what it asked for.
async fn accept(listener: &TcpListener) -> (Socket, String) {
    let (stream, _) = tokio::time::timeout(WAIT, listener.accept())
        .await
        .expect("no connection")
        .unwrap();
    let mut asked = [0; 1024];
    let read = stream.peek(&mut asked).await.unwrap();
    let asked = String::from_utf8_lossy(&asked[..read]);
    let asked = asked.lines().next().unwrap_or_default().to_string();
    (
        tokio_tungstenite::accept_async(stream).await.unwrap(),
        asked,
    )
}

async fn next_json(engine: &mut Socket, is_it: impl Fn(&Value) -> bool) -> Value {
    let next = async {
        loop {
            if let Message::Text(text) = engine.next().await.unwrap().unwrap() {
                let frame = serde_json::from_str(&text).unwrap();
                if is_it(&frame) {
                    return frame;
                }
            }
        }
    };
    // Pings don't make it wait longer.
    tokio::time::timeout(WAIT, next)
        .await
        .expect("the worker didn't send it")
}

/// All that a function wrote to a stream.
async fn read_pipe(mut pipe: Socket) -> Vec<u8> {
    let mut read = Vec::new();
    let whole = async {
        loop {
            match pipe.next().await {
                Some(Ok(Message::Binary(bytes))) => read.extend_from_slice(&bytes),
                Some(Ok(Message::Close(_))) => return,
                Some(Ok(_)) => {}
                other => panic!("the pipe was cut: {other:?}"),
            }
        }
    };
    tokio::time::timeout(WAIT, whole).await.expect("no end");
    read
}

/// What names an end of a pipe on the wire.
fn end(id: &str, direction: &str) -> Value {
    json!({ "channel_id": id, "access_key": "k", "direction": direction })
}

/// Gives the worker the pipe that it asks for, and returns its next answer.
async fn answer_with_pipe(engine: &mut Socket, id: &str) -> Value {
    let is_create = |it: &Value| it["function_id"] == "engine::channels::create";
    let create = next_json(engine, is_create).await;
    let pipe = json!({ "writer": end(id, "write"), "reader": end(id, "read") });
    let created = format!(
        r#"{{"type":"invocationresult","invocation_id":{},"function_id":"engine::channels::create","result":{pipe}}}"#,
        create["invocation_id"]
    );
    engine.send(Message::Text(created.into())).await.unwrap();
    next_json(engine, |it| it["type"] == "invocationresult").await
}

/// Streams of typed functions, whose payloads come and go as text: an input is
/// read, an output that the function's type leaves out is closed for it, and
/// the source of a result is still pumped after the answer.
#[tokio::test]
async fn streams_pass_through_typed_functions() {
    #[derive(Deserialize, schemars::JsonSchema)]
    struct Files {
        file: InputStream,
    }
    #[derive(Serialize, schemars::JsonSchema)]
    struct Copy {
        bytes: usize,
        file: InputStream,
    }
    fn copy(bytes: Vec<u8>) -> Result<Copy, Error> {
        Ok(Copy {
            bytes: bytes.len(),
            file: InputStream::from_bytes(bytes),
        })
    }

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let iii = worker(&format!("ws://{}", listener.local_addr().unwrap()));
    let _copies = iii.register_function(
        "once::copy",
        RegisterFunction::new_async(|input: Files| async move {
            copy(input.file.read_all().await?.to_ascii_uppercase())
        }),
    );
    let _opens = iii.register_function(
        "once::open",
        RegisterFunction::new(|input: Input| copy(input.name.into_bytes())),
    );
    let (mut engine, _) = accept(&listener).await;
    let send = |text: String| Message::Text(text.into());
    engine.send(send(legacy_hello().to_string())).await.unwrap();
    for _ in 0..2 {
        next_json(&mut engine, |it| it["type"] == "registerfunction").await;
    }

    let input = json!({ "file": end("c-in", "read"), "log": end("c-log", "write") });
    let copied = call(1, "once::copy", &input.to_string());
    engine.send(send(copied)).await.unwrap();
    let (mut source, asked) = accept(&listener).await;
    assert!(asked.contains("c-in"), "{asked}");
    source.send(Message::Binary("hello".into())).await.unwrap();
    source.close(None).await.unwrap();
    let copied = answer_with_pipe(&mut engine, "c-copy").await;
    assert_eq!(
        copied["result"],
        json!({ "bytes": 5, "file": end("c-copy", "read") })
    );
    // Only now does the engine let the pipes in.
    let mut written = Vec::new();
    for _ in 0..2 {
        let (pipe, asked) = accept(&listener).await;
        let of_result = asked.contains("c-copy");
        assert!(of_result || asked.contains("c-log"), "{asked}");
        written.push((of_result, read_pipe(pipe).await));
    }
    written.sort();
    assert_eq!(written, [(false, vec![]), (true, b"HELLO".to_vec())]);

    // No stream in the input: the result alone is looked into.
    let opened = call(2, "once::open", r#"{"name":"a file"}"#);
    engine.send(send(opened)).await.unwrap();
    let opened = answer_with_pipe(&mut engine, "c-open").await;
    assert_eq!(
        opened["result"],
        json!({ "bytes": 6, "file": end("c-open", "read") })
    );
    let (pipe, asked) = accept(&listener).await;
    assert!(asked.contains("c-open"), "{asked}");
    assert_eq!(read_pipe(pipe).await, b"a file");
    iii.shutdown_async().await;
}
