//! Function input policy over an isolated WebSocket mock.

#[path = "common/mock_engine.rs"]
mod mock_engine;

use std::time::Duration;

use iii_sdk::{
    CallAction, CallRequest, Dispatch, Error, InitOptions, PayloadFunctionRef, RegisterFunction,
    WorkerIdentityMode,
    protocol::{
        FEATURE_FX_CONTEXT_V1, FEATURE_FX_FUNCTION_POLICY_V1, FEATURE_OBSERVE_V1,
        FEATURE_OBSERVE_V2, FUNCTION_NAMESPACE_CONFLICT,
    },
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
    let mut features = vec![
        FEATURE_FX_CONTEXT_V1,
        FEATURE_OBSERVE_V1,
        FEATURE_OBSERVE_V2,
    ];
    if policy {
        features.push(FEATURE_FX_FUNCTION_POLICY_V1);
    }
    mock.send_to_client(json!({
        "type":"workerregistered", "worker_id":"mock-worker", "features":features
    }));
}

fn registered(mock: &MockEngine, id: &str, namespace: &str) {
    mock.send_to_client(json!({
        "type":"functionregistered", "id":id, "namespace":namespace,
        "revision":1, "local_dispatch":false, "observers":[]
    }));
}

fn rejected(mock: &MockEngine, id: &str, namespace: &str, code: &str, owner: &str) {
    mock.send_to_client(json!({
        "type":"registrationrejected", "function_id":id, "namespace":namespace,
        "code":code, "owner_worker_id":owner
    }));
}

async fn wait_for_registration(mock: &MockEngine, id: &str, count: usize) -> Vec<Value> {
    let matches = |frames: &[Value]| count_register(frames, "registerfunction", id) == count;
    let frames = mock.wait_for(matches, WAIT).await;
    assert!(matches(&frames), "missing publication {count} of {id}");
    frames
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
    tokio::time::timeout(WAIT, async {
        while !target.local_dispatch_active() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the target never became eligible for local dispatch");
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

        // A regular engine need not advertise observe.v2 for policy replies.
        mock.send_to_client(json!({
            "type":"workerregistered", "worker_id":"mock-worker",
            "features":[FEATURE_OBSERVE_V1, FEATURE_FX_FUNCTION_POLICY_V1]
        }));
        wait_for_registration(&mock, NAMED, 1).await;
        registered(&mock, NAMED, "elsewhere");
        registered(&mock, "test::unrelated", "mock-ns");
        assert!(!barrier(&mock).await.iter().any(is_own_call));
        assert!(futures_util::poll!(&mut call).is_pending());
        registered(&mock, NAMED, "mock-ns");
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

#[tokio::test]
async fn removing_an_owned_policy_releases_its_dependents_without_retargeting() {
    let mock = MockEngine::start().await;
    let client = client_for(&mock);
    let register = || {
        client.register_function(
            NAMED,
            RegisterFunction::new(|value: Value| Ok(value)).bound("read-only"),
        )
    };
    let old = register();
    wait_for_announcement(&mock).await;
    let make_call = || {
        client.call(
            CallRequest::new(NAMED, json!("old"))
                .dispatch(Dispatch::Remote)
                .timeout(WAIT * 2)
                .action(CallAction::Void),
        )
    };
    let (started, pending) = tokio::sync::oneshot::channel();
    let waiting = tokio::spawn({
        let client = client.clone();
        async move {
            let call = client.call(
                CallRequest::new(NAMED, json!("waiting"))
                    .dispatch(Dispatch::Remote)
                    .timeout(WAIT * 2)
                    .action(CallAction::Void),
            );
            tokio::pin!(call);
            assert!(futures_util::poll!(&mut call).is_pending());
            started.send(()).unwrap();
            call.await
        }
    });
    tokio::time::timeout(WAIT, pending).await.unwrap().unwrap();
    let racing = make_call();
    tokio::pin!(racing);
    assert!(futures_util::poll!(&mut racing).is_pending());
    old.unregister();
    let error = tokio::time::timeout(WAIT, waiting)
        .await
        .unwrap()
        .unwrap()
        .unwrap_err();
    assert_eq!(error.code(), Some("function_not_found"));
    let _replacement = register();
    old.unregister(); // A stale handle cannot remove its replacement either.
    let error = tokio::time::timeout(WAIT, racing)
        .await
        .unwrap()
        .unwrap_err();
    assert_eq!(error.code(), Some("function_not_found"));

    ack(&mock, true);
    wait_for_registration(&mock, NAMED, 1).await;
    registered(&mock, NAMED, "mock-ns");
    client
        .call(
            CallRequest::new(NAMED, json!("new"))
                .dispatch(Dispatch::Remote)
                .timeout(WAIT)
                .action(CallAction::Void),
        )
        .await
        .unwrap();
    let is_new = |f: &Value| f["function_id"] == NAMED && f["data"] == "new";
    let frames = mock
        .wait_for(|frames| frames.iter().any(is_new), WAIT)
        .await;
    assert!(frames.iter().any(is_new));
    assert_eq!(count_register(&frames, "unregisterfunction", NAMED), 1);
    assert_eq!(count_register(&frames, "registerfunction", NAMED), 1);
    assert!(
        !frames
            .iter()
            .any(|f| f["function_id"] == NAMED && f["data"] != "new")
    );
    client.shutdown_async().await;
}

#[tokio::test]
async fn shutting_down_with_a_dependent_void_call_returns_not_connected() {
    let mock = MockEngine::start().await;
    let client = client_for(&mock);
    client.register_function(
        NAMED,
        RegisterFunction::new(|value: Value| Ok(value)).bound("read-only"),
    );
    wait_for_announcement(&mock).await;
    let call = client.call(
        CallRequest::new(NAMED, Value::Null)
            .dispatch(Dispatch::Remote)
            .timeout(WAIT * 2)
            .action(CallAction::Void),
    );
    tokio::pin!(call);
    assert!(futures_util::poll!(&mut call).is_pending());
    client.shutdown_async().await;
    assert!(matches!(
        tokio::time::timeout(WAIT, call).await.unwrap(),
        Err(Error::NotConnected)
    ));
    assert!(
        !mock
            .received_messages()
            .iter()
            .any(|m| m["function_id"] == NAMED)
    );
}

async fn void_call(
    client: &iii_sdk::IIIClient,
    id: &str,
    data: &str,
    timeout: Duration,
) -> Result<Value, Error> {
    client
        .call(
            CallRequest::new(id, json!(data))
                .dispatch(Dispatch::Remote)
                .action(CallAction::Void)
                .timeout(timeout),
        )
        .await
}

async fn assert_no_invocation(mock: &MockEngine, id: &str) -> Vec<Value> {
    let frames = barrier(mock).await;
    assert!(
        !frames
            .iter()
            .any(|f| f["type"] == "invokefunction" && f["function_id"] == id)
    );
    frames
}

#[tokio::test]
async fn policy_without_observe_v1_fails_closed_but_an_ordinary_void_call_does_not_wait() {
    let mock = MockEngine::start().await;
    let client = client_for(&mock);
    client.register_function(
        NAMED,
        RegisterFunction::new(Ok::<Value, Error>).bound("read-only"),
    );
    client.register_function(LEGACY, RegisterFunction::new(Ok::<Value, Error>));
    wait_for_announcement(&mock).await;
    mock.send_to_client(json!({
        "type":"workerregistered", "worker_id":"mock-worker",
        "features":[FEATURE_OBSERVE_V2, FEATURE_FX_FUNCTION_POLICY_V1]
    }));
    assert_eq!(
        void_call(&client, NAMED, "denied", WAIT)
            .await
            .unwrap_err()
            .code(),
        Some("UNSUPPORTED")
    );
    assert_registration_set(&assert_no_invocation(&mock, NAMED).await, &[LEGACY]);
    void_call(&client, LEGACY, "ordinary", WAIT).await.unwrap();
    assert_eq!(outgoing_call(&mock, LEGACY).await["data"], "ordinary");
    client.shutdown_async().await;
}

#[tokio::test]
async fn namespace_conflict_rejects_dependents_without_routing_to_the_other_owner() {
    let mock = MockEngine::start().await;
    let client = client_for(&mock);
    client.register_function(
        NAMED,
        RegisterFunction::new(Ok::<Value, Error>).bound("read-only"),
    );
    wait_for_announcement(&mock).await;
    ack(&mock, true);
    wait_for_registration(&mock, NAMED, 1).await;
    let call = void_call(&client, NAMED, "conflict", WAIT * 2);
    tokio::pin!(call);
    assert!(futures_util::poll!(&mut call).is_pending());
    rejected(
        &mock,
        NAMED,
        "elsewhere",
        FUNCTION_NAMESPACE_CONFLICT,
        "other-worker",
    );
    assert_no_invocation(&mock, NAMED).await;
    assert!(futures_util::poll!(&mut call).is_pending());
    rejected(
        &mock,
        NAMED,
        "mock-ns",
        FUNCTION_NAMESPACE_CONFLICT,
        "other-worker",
    );
    let error = tokio::time::timeout(WAIT, call).await.unwrap().unwrap_err();
    assert_eq!(error.code(), Some(FUNCTION_NAMESPACE_CONFLICT));
    assert_no_invocation(&mock, NAMED).await;
    void_call(&client, LEGACY, "ordinary", WAIT).await.unwrap();
    assert_eq!(outgoing_call(&mock, LEGACY).await["data"], "ordinary");
    client.shutdown_async().await;
}

#[tokio::test]
async fn conflict_revokes_a_policy_registration_after_acceptance() {
    let mock = MockEngine::start().await;
    let client = client_for(&mock);
    client.register_function(
        NAMED,
        RegisterFunction::new(Ok::<Value, Error>).bound("read-only"),
    );
    wait_for_announcement(&mock).await;
    ack(&mock, true);
    wait_for_registration(&mock, NAMED, 1).await;
    registered(&mock, NAMED, "mock-ns");
    void_call(&client, NAMED, "accepted", WAIT).await.unwrap();
    assert_eq!(outgoing_call(&mock, NAMED).await["data"], "accepted");
    mock.clear();
    rejected(&mock, NAMED, "mock-ns", FUNCTION_NAMESPACE_CONFLICT, "");
    // There is no outstanding publication whose acceptance could restore it.
    registered(&mock, NAMED, "mock-ns");
    assert_no_invocation(&mock, NAMED).await;
    assert_eq!(
        void_call(&client, NAMED, "revoked", WAIT)
            .await
            .unwrap_err()
            .code(),
        Some(FUNCTION_NAMESPACE_CONFLICT)
    );
    assert_no_invocation(&mock, NAMED).await;
    client.shutdown_async().await;
}

#[tokio::test]
async fn a_policy_replacement_waits_for_its_own_reply_after_retiring_the_predecessor() {
    for (old_policy, refused) in [(false, false), (true, false), (true, true)] {
        let mock = MockEngine::start().await;
        let client = client_for(&mock);
        let echo = || RegisterFunction::new(Ok::<Value, Error>);
        let old = client.register_function(
            NAMED,
            if old_policy {
                echo().bound("old")
            } else {
                echo()
            },
        );
        wait_for_announcement(&mock).await;
        ack(&mock, true);
        wait_for_registration(&mock, NAMED, 1).await;
        old.unregister();
        client.register_function(NAMED, echo().bound("replacement"));
        let call = void_call(&client, NAMED, "replacement", WAIT);
        tokio::pin!(call);
        assert!(futures_util::poll!(&mut call).is_pending());
        let frames = assert_no_invocation(&mock, NAMED).await;
        assert_eq!(count_register(&frames, "unregisterfunction", NAMED), 1);
        assert_eq!(count_register(&frames, "registerfunction", NAMED), 1);

        if refused {
            rejected(&mock, NAMED, "mock-ns", "INVALID_FUNCTION_POLICY", "");
        } else {
            registered(&mock, NAMED, "mock-ns");
        }
        wait_for_registration(&mock, NAMED, 2).await;
        assert_no_invocation(&mock, NAMED).await;
        assert!(futures_util::poll!(&mut call).is_pending());
        registered(&mock, NAMED, "mock-ns");
        call.await.unwrap();
        let frame = outgoing_call(&mock, NAMED).await;
        assert_eq!(frame["data"], "replacement");
        assert!(frame["invocation_id"].is_null());
        client.shutdown_async().await;
    }
}

#[tokio::test]
async fn out_of_band_conflict_does_not_retire_an_unanswered_registration() {
    let mock = MockEngine::start().await;
    let client = client_for(&mock);
    let register = || {
        client.register_function(
            NAMED,
            RegisterFunction::new(Ok::<Value, Error>).bound("read-only"),
        )
    };
    let old = register();
    wait_for_announcement(&mock).await;
    ack(&mock, true);
    wait_for_registration(&mock, NAMED, 1).await;
    rejected(&mock, NAMED, "mock-ns", FUNCTION_NAMESPACE_CONFLICT, "");
    assert_eq!(
        void_call(&client, NAMED, "old", WAIT)
            .await
            .unwrap_err()
            .code(),
        Some(FUNCTION_NAMESPACE_CONFLICT)
    );
    old.unregister();
    register();
    registered(&mock, NAMED, "mock-ns");
    assert!(matches!(
        void_call(&client, NAMED, "replacement", Duration::from_millis(500)).await,
        Err(Error::Timeout)
    ));
    let frames = assert_no_invocation(&mock, NAMED).await;
    assert_eq!(count_register(&frames, "registerfunction", NAMED), 1);
    client.shutdown_async().await;
}

#[tokio::test]
#[allow(deprecated)] // Exercise the legacy external HTTP registration path.
async fn external_http_has_no_success_reply_and_policy_http_only_accepts_a_refusal() {
    use iii_helpers::http::{HttpInvocationConfig, HttpMethod};

    let mock = MockEngine::start().await;
    let client = client_for(&mock);
    let http = || {
        RegisterFunction::http(HttpInvocationConfig {
            url: "http://127.0.0.1:0/unused".into(),
            method: HttpMethod::Post,
            timeout_ms: None,
            headers: Default::default(),
            auth: None,
        })
    };
    let ordinary = client.register_function(LEGACY, http());
    client.register_function(NAMED, http().bound("read-only"));
    wait_for_announcement(&mock).await;
    ack(&mock, true);
    let frames = wait_for_registration(&mock, NAMED, 1).await;
    assert!(
        frames
            .iter()
            .any(|f| f["id"] == NAMED && f["invocation"].is_object())
    );
    void_call(&client, LEGACY, "ordinary http", WAIT)
        .await
        .unwrap();
    assert_eq!(outgoing_call(&mock, LEGACY).await["data"], "ordinary http");

    let policy_http = void_call(&client, NAMED, "policy http", WAIT * 2);
    tokio::pin!(policy_http);
    registered(&mock, NAMED, "mock-ns");
    assert_no_invocation(&mock, NAMED).await;
    assert!(futures_util::poll!(&mut policy_http).is_pending());
    rejected(&mock, NAMED, "mock-ns", "INVALID_FUNCTION_POLICY", "");
    let error = tokio::time::timeout(WAIT, policy_http)
        .await
        .unwrap()
        .unwrap_err();
    assert_eq!(error.code(), Some("INVALID_FUNCTION_POLICY"));
    assert_no_invocation(&mock, NAMED).await;

    ordinary.unregister();
    client.register_function(
        LEGACY,
        RegisterFunction::new(Ok::<Value, Error>).bound("replacement"),
    );
    assert!(matches!(
        void_call(&client, LEGACY, "must not send", Duration::from_millis(500)).await,
        Err(Error::Timeout)
    ));
    let frames = barrier(&mock).await;
    assert_eq!(count_register(&frames, "registerfunction", LEGACY), 1);
    assert!(
        !frames
            .iter()
            .any(|f| f["function_id"] == LEGACY && f["data"] == "must not send")
    );
    client.shutdown_async().await;
}

const CREATE_PIPE: &str = "engine::channels::create";

async fn outgoing_call(mock: &MockEngine, id: &str) -> Value {
    let matching = |frame: &Value| frame["type"] == "invokefunction" && frame["function_id"] == id;
    let frames = mock
        .wait_for(|frames| frames.iter().any(matching), WAIT)
        .await;
    frames
        .into_iter()
        .find(matching)
        .expect("missing outgoing call")
}

fn answer_pipe(mock: &MockEngine, create: &Value) {
    mock.send_to_client(json!({
        "type":"invocationresult", "function_id":CREATE_PIPE, "invocation_id":create["invocation_id"],
        "result":{
            "writer":{"channel_id":"test-pipe", "access_key":"writer", "direction":"write"},
            "reader":{"channel_id":"test-pipe", "access_key":"reader", "direction":"read"}
        }
    }));
}

#[tokio::test]
async fn expired_stream_setup_does_not_dispatch_the_child() {
    for observer in [false, true] {
        let mock = MockEngine::start().await;
        let client = client_for(&mock);
        wait_for_announcement(&mock).await;
        ack(&mock, true);
        barrier(&mock).await;

        let (writer, mut reader) = tokio::io::duplex(64);
        let out = iii_sdk::OutputStream::to_writer(writer);
        let payload = json!({"sink":out.clone()});
        let token = payload["sink"].clone();
        let request = if observer {
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
            client
                .register_function(
                    "test::source",
                    RegisterFunction::new(|value: Value| Ok(value)),
                )
                .on_observer_added(move |observer| {
                    let tx = tx.clone();
                    async move {
                        tx.send(observer).unwrap();
                        Ok(())
                    }
                });
            let is_source =
                |f: &Value| f["type"] == "registerfunction" && f["id"] == "test::source";
            let frames = mock
                .wait_for(|frames| frames.iter().any(is_source), WAIT)
                .await;
            assert!(frames.iter().any(is_source));
            mock.send_to_client(json!({
                "type":"functionregistered", "id":"test::source", "namespace":"mock-ns",
                "revision":1, "local_dispatch":true,
                "observers":[{"id":Uuid::new_v4(), "target":NAMED, "args":{}, "filters":{},
                              "fires_on":["success"], "capture":[]}]
            }));
            let observer = tokio::time::timeout(WAIT, rx.recv())
                .await
                .unwrap()
                .unwrap();
            CallRequest::observer(&observer, payload)
        } else {
            CallRequest::new(NAMED, payload).into()
        };
        let call = client.call(
            request
                .timeout(Duration::from_millis(300))
                .action(CallAction::Void),
        );
        tokio::pin!(call);
        assert!(futures_util::poll!(&mut call).is_pending());
        let create = outgoing_call(&mock, CREATE_PIPE).await;
        assert!(matches!(
            tokio::time::timeout(WAIT, call).await.unwrap(),
            Err(Error::Timeout)
        ));
        assert!(serde_json::from_value::<iii_sdk::OutputStream>(token).is_err());
        assert!(out.write(b"not sent").await.is_err());
        assert_eq!(
            tokio::io::AsyncReadExt::read(&mut reader, &mut [0])
                .await
                .unwrap(),
            0
        );

        answer_pipe(&mock, &create);
        let frames = barrier(&mock).await;
        assert!(!frames.iter().any(|m| m["function_id"] == NAMED));
        client.shutdown_async().await;
    }
}

#[tokio::test]
async fn routed_call_uses_one_deadline_for_pipe_registration_and_result() {
    let mock = MockEngine::start().await;
    let client = client_for(&mock);
    client.register_function(
        NAMED,
        RegisterFunction::new(|value: Value| Ok(value)).bound("read-only"),
    );
    wait_for_announcement(&mock).await;
    let (_writer, reader) = tokio::io::duplex(64);
    let payload = json!({"source":iii_sdk::InputStream::from_reader(reader)});
    let budget = Duration::from_secs(2);
    let started = tokio::time::Instant::now();
    let call = client.call(
        CallRequest::new(NAMED, payload)
            .dispatch(Dispatch::Remote)
            .timeout(budget),
    );
    tokio::pin!(call);
    assert!(futures_util::poll!(&mut call).is_pending());
    let create = outgoing_call(&mock, CREATE_PIPE).await;
    tokio::time::sleep_until(started + Duration::from_millis(1200)).await;
    answer_pipe(&mock, &create);
    assert!(futures_util::poll!(&mut call).is_pending());
    let frames = barrier(&mock).await;
    assert_eq!(count_register(&frames, "registerfunction", NAMED), 0);
    assert!(!frames.iter().any(|m| m["function_id"] == NAMED));
    ack(&mock, true);
    wait_for_registration(&mock, NAMED, 1).await;
    registered(&mock, NAMED, "mock-ns");
    let (result, child) = tokio::join!(
        tokio::time::timeout_at(started + budget + Duration::from_millis(400), &mut call),
        outgoing_call(&mock, NAMED),
    );
    assert_eq!(child["data"]["source"]["channel_id"], "test-pipe");
    assert!(matches!(
        result.expect("stream setup must not reset the deadline"),
        Err(Error::Timeout)
    ));
    client.shutdown_async().await;
}
