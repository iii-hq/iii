//! Function input policy over an isolated WebSocket mock.

#[path = "common/mock_engine.rs"]
mod mock_engine;

use std::time::Duration;

use iii_sdk::{
    CallAction, CallRequest, Error, InitOptions, PayloadFunctionRef, RegisterFunction,
    WorkerIdentityMode,
    protocol::{FEATURE_FX_CONTEXT_V1, FEATURE_FX_FUNCTION_POLICY_V1, FEATURE_OBSERVE_V2},
    register_worker,
    runtime::{FunctionRef, WorkerMetadata},
};
use mock_engine::{MockEngine, count_register, count_type};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

const WAIT: Duration = Duration::from_secs(8);
const NAMED: &str = "test::named";
const INLINE: &str = "test::inline";
const TYPED: &str = "test::typed";
const LEGACY: &str = "test::legacy";
const LATE: &str = "test::late";
const BAD: &str = "test::bad";

fn inline() -> Value {
    json!({"grade":"confirmed", "effects":{"read":"all"}, "unknown":["test::legacy"]})
}

#[test]
fn payload_reference_is_only_a_validated_string() {
    type Reference = PayloadFunctionRef<(), ()>;
    let reference = Reference::new(LEGACY).unwrap();
    assert_eq!(serde_json::to_value(reference.clone()).unwrap(), LEGACY);
    let decoded = serde_json::from_value::<Reference>(json!(LEGACY)).unwrap();
    assert_eq!(decoded.id(), LEGACY);

    for malformed in [
        json!("sensitive-data"),
        json!({"id":LEGACY}),
        json!(19007812),
        Value::Null,
    ] {
        let error = serde_json::from_value::<Reference>(malformed)
            .unwrap_err()
            .to_string();
        assert!(!error.contains("sensitive-data") && !error.contains("19007812"));
    }
}

#[test]
fn optional_reference_keeps_the_marker_without_requiring_the_property() {
    #[derive(serde::Serialize, JsonSchema)]
    struct Input {
        #[serde(skip_serializing_if = "Option::is_none")]
        target: Option<PayloadFunctionRef<(), ()>>,
    }
    let schema = serde_json::to_value(schemars::schema_for!(Input)).unwrap();
    assert!(schema.get("required").is_none());
    let expected = json!({"type":["string", "null"], "x-iii-function-ref":true});
    assert_eq!(schema["properties"]["target"], expected);
    let omitted = serde_json::to_value(Input { target: None }).unwrap();
    assert_eq!(omitted, json!({}));
}

#[derive(Deserialize, JsonSchema)]
struct RefInput {
    nested: RefHolder,
}

#[derive(Deserialize, JsonSchema)]
struct RefHolder {
    target: PayloadFunctionRef<u32, u32>,
}

#[iii_sdk::function(function_id = "test::typed")]
async fn forward(input: RefInput) -> Result<u32, Error> {
    input.nested.target.call(7).await
}

#[iii_sdk::function(function_id = "test::inline", bound = inline())]
fn inline_bound(input: Value) -> Result<Value, Error> {
    Ok(input)
}

async fn wait_for_announcement(mock: &MockEngine) {
    let announced = |frames: &[Value]| {
        frames
            .iter()
            .any(|frame| frame["function_id"] == "engine::workers::register")
    };
    assert!(announced(&mock.wait_for(announced, WAIT).await));
}

async fn barrier(mock: &MockEngine) -> Vec<Value> {
    let pongs = count_type(&mock.received_messages(), "pong");
    mock.send_to_client(json!({"type":"ping"}));
    let messages = mock
        .wait_for(|frames| count_type(frames, "pong") > pongs, WAIT)
        .await;
    assert_eq!(count_type(&messages, "pong"), pongs + 1);
    messages
}

fn assert_registration_set(messages: &[Value], expected: &[&str]) {
    assert_eq!(count_type(messages, "registerfunction"), expected.len());
    for id in expected {
        assert_eq!(count_register(messages, "registerfunction", id), 1, "{id}");
    }
}

fn ack(mock: &MockEngine, policy: bool) {
    let mut features = vec![FEATURE_FX_CONTEXT_V1, FEATURE_OBSERVE_V2];
    if policy {
        features.push(FEATURE_FX_FUNCTION_POLICY_V1);
    }
    mock.send_to_client(json!({
        "type":"workerregistered", "worker_id":"mock-worker", "features":features
    }));
}

async fn reconnect(mock: &MockEngine) {
    mock.clear();
    mock.close_active_connection();
    wait_for_announcement(mock).await;
    assert_registration_set(&barrier(mock).await, &[LEGACY]);
}

fn client_for(mock: &MockEngine) -> iii_sdk::IIIClient {
    register_worker(
        mock.url(),
        InitOptions {
            identity: WorkerIdentityMode::Explicit,
            metadata: Some(WorkerMetadata {
                name: "worker".into(),
                namespace: Some("mock-ns".into()),
                ..WorkerMetadata::default()
            }),
            otel: Some(iii_helpers::observability::OtelConfig {
                enabled: Some(false),
                ..Default::default()
            }),
            ..InitOptions::default()
        },
    )
}

#[tokio::test]
async fn policy_waits_for_each_socket_ack_while_ordinary_registration_does_not() {
    let mock = MockEngine::start().await;
    let client = client_for(&mock);
    let echo = || RegisterFunction::new(|input: Value| Ok(input));
    let unmarked = json!({
        "type":"object", "properties":{"x-iii-function-ref":{"type":"string"}},
        "examples":[{"x-iii-function-ref":true}]
    });
    let legacy: FunctionRef = client.register_function(LEGACY, echo().request_format(unmarked));
    assert_eq!(legacy.id, LEGACY);
    client.register_function(NAMED, echo().bound("read-only"));
    client.register_function(BAD, echo().bound(json!({"effects":{}})));
    wait_for_announcement(&mock).await;
    assert_registration_set(&barrier(&mock).await, &[LEGACY]);

    ack(&mock, true);
    let messages = barrier(&mock).await;
    assert_registration_set(&messages, &[LEGACY, TYPED, INLINE, NAMED]);
    let registration = |id: &str| {
        messages
            .iter()
            .find(|m| m["type"] == "registerfunction" && m["id"] == id)
            .unwrap()
    };
    assert!(registration(LEGACY).get("bound").is_none());
    assert_eq!(registration(NAMED)["bound"], "read-only");
    assert_eq!(registration(INLINE)["bound"], inline());
    let request = &registration(TYPED)["request_format"];
    assert_eq!(
        request["properties"]["nested"]["$ref"],
        "#/definitions/RefHolder"
    );
    assert_eq!(
        request["definitions"]["RefHolder"]["properties"]["target"],
        json!({"type":"string", "x-iii-function-ref":true})
    );

    // A reference to a worker-local target still routes through the engine.
    mock.send_to_client(json!({
        "type":"functionregistered", "id":LEGACY, "namespace":"mock-ns",
        "revision":1, "local_dispatch":true, "observers":[]
    }));
    let parent = Uuid::new_v4();
    let scope = Uuid::new_v4();
    mock.send_to_client(json!({
        "type":"invokefunction", "function_id":TYPED, "invocation_id":parent,
        "fx_context":scope, "data":{"nested":{"target":LEGACY}}
    }));
    let is_child = |f: &Value| f["type"] == "invokefunction" && f["function_id"] == LEGACY;
    let frames = mock
        .wait_for(|frames| frames.iter().any(is_child), WAIT)
        .await;
    let child = frames
        .iter()
        .find(|f| is_child(f))
        .expect("typed reference must invoke the engine");
    assert_eq!(child["data"], 7);
    assert_eq!(child["namespace"], "mock-ns");
    assert_eq!(child["fx_context"], json!(scope));
    assert_eq!(child["caller"]["function_id"], TYPED);
    assert_eq!(child["caller"]["invocation_id"], json!(parent));
    mock.send_to_client(json!({
        "type":"invocationresult", "function_id":LEGACY,
        "invocation_id":child["invocation_id"], "result":42
    }));
    let is_parent =
        |f: &Value| f["type"] == "invocationresult" && f["invocation_id"] == json!(parent);
    let frames = mock
        .wait_for(|frames| frames.iter().any(is_parent), WAIT)
        .await;
    assert_eq!(frames.iter().find(|f| is_parent(f)).unwrap()["result"], 42);

    // An older engine never sees policy frames, even after a capable socket
    // acknowledged them and for new registrations on the legacy socket.
    reconnect(&mock).await;
    ack(&mock, false);
    assert_registration_set(&barrier(&mock).await, &[LEGACY]);
    client.register_function(LATE, echo().bound("enforced"));
    assert_registration_set(&barrier(&mock).await, &[LEGACY]);

    reconnect(&mock).await;
    ack(&mock, true);
    let messages = barrier(&mock).await;
    assert_registration_set(&messages, &[LEGACY, TYPED, INLINE, NAMED, LATE]);
    let replayed = messages.iter().find(|m| m["id"] == INLINE).unwrap();
    assert_eq!(replayed["bound"], inline());
    client.shutdown_async().await;
}

#[tokio::test]
async fn local_target_routes_through_engine_only_under_inherited_fx() {
    let mock = MockEngine::start().await;
    let client = client_for(&mock);
    let target =
        client.register_function(LEGACY, RegisterFunction::new(|_: Value| Ok(json!("local"))));
    let caller = client.clone();
    client.register_function(
        "test::entry",
        RegisterFunction::new_async(move |value| {
            let caller = caller.clone();
            async move {
                if value == "cleared" {
                    iii_sdk::scope(None, async {
                        assert!(iii_sdk::current_invocation().is_none());
                        caller.call(CallRequest::new(LEGACY, value)).await
                    })
                    .await
                } else {
                    caller.call(CallRequest::new(LEGACY, value)).await
                }
            }
        }),
    );
    wait_for_announcement(&mock).await;
    ack(&mock, true);
    mock.send_to_client(json!({
        "type":"functionregistered", "id":LEGACY, "namespace":"mock-ns",
        "revision":1, "local_dispatch":true, "observers":[]
    }));
    barrier(&mock).await;
    assert!(target.local_dispatch_active());
    assert_eq!(
        client
            .call(CallRequest::new(LEGACY, Value::Null))
            .await
            .unwrap(),
        "local"
    );

    for mode in ["retained", "cleared"] {
        mock.clear();
        let parent = Uuid::new_v4();
        let scope = Uuid::new_v4();
        mock.send_to_client(json!({
            "type":"invokefunction", "function_id":"test::entry", "invocation_id":parent,
            "fx_context":scope, "data":mode
        }));
        let is_target = |f: &Value| f["type"] == "invokefunction" && f["function_id"] == LEGACY;
        let frames = mock
            .wait_for(|frames| frames.iter().any(is_target), WAIT)
            .await;
        let child = frames
            .iter()
            .find(|f| is_target(f))
            .expect("scoped call must reach the engine");
        assert_eq!(child["data"], mode);
        assert_eq!(child["fx_context"], json!(scope));
        mock.send_to_client(json!({
            "type":"invocationresult", "function_id":LEGACY,
            "invocation_id":child["invocation_id"], "error":{"code":"FX_DENIED", "message":"not permitted"}
        }));
        let is_answer =
            |f: &Value| f["type"] == "invocationresult" && f["invocation_id"] == json!(parent);
        let frames = mock
            .wait_for(|frames| frames.iter().any(is_answer), WAIT)
            .await;
        assert_eq!(
            frames.iter().find(|f| is_answer(f)).unwrap()["error"]["code"],
            "FX_DENIED"
        );
    }
    client.shutdown_async().await;
}

#[tokio::test]
async fn owned_policy_call_waits_for_registration_on_each_socket() {
    let mock = MockEngine::start().await;
    let client = client_for(&mock);
    client.register_function(
        NAMED,
        RegisterFunction::new(|value: Value| Ok(value)).bound("read-only"),
    );
    for value in [1, 2] {
        wait_for_announcement(&mock).await;
        let call = client.call(CallRequest::new(NAMED, json!(value)));
        tokio::pin!(call);
        tokio::select! {
            biased;
            result = &mut call => panic!("self-call resolved before negotiation: {result:?}"),
            _ = std::future::ready(()) => {}
        }
        // A call to the same id in a different namespace must not wait.
        client
            .call(
                CallRequest::new(NAMED, Value::Null)
                    .namespace("elsewhere")
                    .action(CallAction::Void),
            )
            .await
            .unwrap();
        let is_external = |f: &Value| f["function_id"] == NAMED && f["namespace"] == "elsewhere";
        let frames = mock
            .wait_for(|frames| frames.iter().any(is_external), WAIT)
            .await;
        assert!(frames.iter().any(is_external));
        let is_own_call = |f: &Value| {
            f["type"] == "invokefunction"
                && f["function_id"] == NAMED
                && f["namespace"] == "mock-ns"
        };
        assert!(!frames.iter().any(is_own_call));
        assert_eq!(count_register(&frames, "registerfunction", NAMED), 0);

        ack(&mock, true);
        let respond = async {
            let frames = mock
                .wait_for(|frames| frames.iter().any(is_own_call), WAIT)
                .await;
            let registration = frames
                .iter()
                .position(|f| f["type"] == "registerfunction" && f["id"] == NAMED)
                .unwrap();
            let invocation = frames.iter().position(is_own_call).unwrap();
            assert!(registration < invocation);
            mock.send_to_client(json!({
                "type":"invocationresult", "function_id":NAMED,
                "invocation_id":frames[invocation]["invocation_id"], "result":value
            }));
        };
        let (result, ()) = tokio::join!(call, respond);
        assert_eq!(result.unwrap(), value);
        if value == 1 {
            mock.clear();
            mock.close_active_connection();
        }
    }
    client.shutdown_async().await;
}
