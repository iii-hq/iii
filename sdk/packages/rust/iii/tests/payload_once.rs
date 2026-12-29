//! A typed function's payload is read once from the engine's frame and its
//! result is written once: what the engine gets back is what it always got.
//! (These workers export no traces: a recorded payload is read as a tree.)
mod common;

use std::time::Duration;

use common::mock_engine::{MockEngine, count_type};
use iii_helpers::observability::OtelConfig;
use iii_sdk::{Error, IIIClient, InitOptions, RegisterFunction, register_worker};
use serde::{Deserialize, Serialize, Serializer};
use serde_json::{Value, json};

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

fn worker(mock: &MockEngine) -> IIIClient {
    let otel = OtelConfig {
        enabled: Some(false),
        ..OtelConfig::default()
    };
    let options = InitOptions {
        otel: Some(otel),
        ..InitOptions::default()
    };
    register_worker(mock.url(), options)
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
    let mock = MockEngine::start().await;
    let iii = worker(&mock);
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
    let mock = MockEngine::start().await;
    let iii = worker(&mock);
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
