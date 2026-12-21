//! Function input policy over an isolated WebSocket mock.

#[path = "common/mock_engine.rs"]
mod mock_engine;

use std::time::Duration;

use iii_sdk::{
    CallAction, CallRequest, Dispatch, Error, InitOptions, PayloadFunctionRef, RegisterFunction,
    WorkerIdentityMode,
    protocol::{
        FEATURE_FX_CONTEXT_V1, FEATURE_FX_FUNCTION_POLICY_V1, FEATURE_FX_PUBLICATION_V1,
        FEATURE_OBSERVE_V1, FEATURE_OBSERVE_V2, FUNCTION_NAMESPACE_CONFLICT,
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

fn publication(messages: &[Value], id: &str) -> Uuid {
    let frame = messages
        .iter()
        .rfind(|f| f["type"] == "registerfunction" && f["id"] == id)
        .expect("missing registration");
    let raw = frame["publication_id"]
        .as_str()
        .expect("missing publication identity");
    let token = Uuid::parse_str(raw).expect("invalid publication identity");
    assert_eq!(raw, token.to_string(), "expected a canonical UUID");
    token
}

fn assert_negotiated_set(messages: &[Value], expected: &[&str]) {
    let (tagged, untagged): (Vec<_>, Vec<_>) = messages
        .iter()
        .filter(|f| f["type"] == "registerfunction")
        .cloned()
        .partition(|f| f.get("publication_id").is_some());
    // One tagged frame per function after the ack: no legacy frame first.
    assert_registration_set(&untagged, &[]);
    assert_registration_set(&tagged, expected);
    let tokens: std::collections::HashSet<_> =
        expected.iter().map(|id| publication(&tagged, id)).collect();
    assert_eq!(tokens.len(), expected.len());
}
fn ack(mock: &MockEngine, policy: bool) {
    let mut features = vec![
        FEATURE_FX_CONTEXT_V1,
        FEATURE_OBSERVE_V1,
        FEATURE_OBSERVE_V2,
    ];
    if policy {
        features.push(FEATURE_FX_FUNCTION_POLICY_V1);
        features.push(FEATURE_FX_PUBLICATION_V1);
    }
    mock.send_to_client(json!({
        "type":"workerregistered", "worker_id":"mock-worker", "features":features
    }));
}

fn registered(mock: &MockEngine, id: &str, namespace: &str, token: Uuid) {
    mock.send_to_client(json!({
        "type":"functionregistered", "id":id, "namespace":namespace,
        "publication_id":token, "revision":1, "local_dispatch":false, "observers":[]
    }));
}

fn rejected(mock: &MockEngine, id: &str, namespace: &str, token: Uuid, code: &str, owner: &str) {
    mock.send_to_client(json!({
        "type":"registrationrejected", "function_id":id, "namespace":namespace,
        "publication_id":token, "code":code, "owner_worker_id":owner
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
    assert_registration_set(&barrier(mock).await, &[]);
}

fn client_for(mock: &MockEngine) -> iii_sdk::IIIClient {
    client_in_namespace(mock, "mock-ns")
}

fn client_in_namespace(mock: &MockEngine, namespace: &str) -> iii_sdk::IIIClient {
    register_worker(
        mock.url(),
        InitOptions {
            identity: WorkerIdentityMode::Explicit,
            metadata: Some(WorkerMetadata {
                name: "worker".into(),
                namespace: Some(namespace.into()),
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
async fn every_registration_waits_for_each_socket_ack() {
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
    assert_registration_set(&barrier(&mock).await, &[]);

    ack(&mock, true);
    let messages = barrier(&mock).await;
    assert_negotiated_set(&messages, &[LEGACY, TYPED, INLINE, NAMED]);
    let typed_token = publication(&messages, TYPED);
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
    registered(&mock, TYPED, "mock-ns", typed_token);
    mock.send_to_client(json!({
        "type":"functionregistered", "id":LEGACY, "namespace":"mock-ns",
        "publication_id":publication(&messages, LEGACY),
        "revision":1, "local_dispatch":true, "observers":[]
    }));
    let parent = Uuid::new_v4();
    let scope = Uuid::new_v4();
    mock.send_to_client(json!({
        "type":"invokefunction", "function_id":TYPED, "invocation_id":parent,
        "publication_id":typed_token,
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
    assert!(child.get("publication_id").is_none());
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
    assert_negotiated_set(&messages, &[LEGACY, TYPED, INLINE, NAMED, LATE]);
    assert_ne!(publication(&messages, TYPED), typed_token);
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
    let frames = barrier(&mock).await;
    let entry = publication(&frames, "test::entry");
    registered(&mock, "test::entry", "mock-ns", entry);
    mock.send_to_client(json!({
        "type":"functionregistered", "id":LEGACY, "namespace":"mock-ns",
        "publication_id":publication(&frames, LEGACY),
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
            "publication_id":entry,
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
        assert!(child.get("publication_id").is_none());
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
    let mut previous_socket = None;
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
        assert!(
            frames
                .iter()
                .find(|f| is_external(f))
                .unwrap()
                .get("publication_id")
                .is_none()
        );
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
            "features":[FEATURE_OBSERVE_V1, FEATURE_FX_FUNCTION_POLICY_V1, FEATURE_FX_PUBLICATION_V1]
        }));
        let token = publication(&wait_for_registration(&mock, NAMED, 1).await, NAMED);
        registered(&mock, NAMED, "elsewhere", token);
        registered(&mock, NAMED, "mock-ns", Uuid::new_v4());
        let stale_socket = previous_socket.replace(token);
        if let Some(stale) = stale_socket {
            assert_ne!(token, stale);
            registered(&mock, NAMED, "mock-ns", stale);
            rejected(
                &mock,
                NAMED,
                "mock-ns",
                stale,
                FUNCTION_NAMESPACE_CONFLICT,
                "",
            );
        }
        mock.send_to_client(json!({
            "type":"functionregistered", "id":NAMED, "namespace":"mock-ns",
            "revision":1, "local_dispatch":false, "observers":[]
        }));
        mock.send_to_client(json!({
            "type":"functionregistered", "id":NAMED, "publication_id":token,
            "revision":1, "local_dispatch":false, "observers":[]
        }));
        mock.send_to_client(json!({
            "type":"registrationrejected", "function_id":NAMED, "namespace":"mock-ns",
            "code":FUNCTION_NAMESPACE_CONFLICT, "owner_worker_id":""
        }));
        mock.send_to_client(json!({
            "type":"registrationrejected", "function_id":NAMED, "publication_id":token,
            "code":FUNCTION_NAMESPACE_CONFLICT, "owner_worker_id":""
        }));
        assert!(!barrier(&mock).await.iter().any(is_own_call));
        assert!(futures_util::poll!(&mut call).is_pending());
        registered(&mock, NAMED, "mock-ns", token);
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
            assert!(frames[invocation].get("publication_id").is_none());
            mock.send_to_client(json!({
                "type":"invocationresult", "function_id":NAMED,
                "invocation_id":frames[invocation]["invocation_id"], "result":value
            }));
        };
        let (result, ()) = tokio::join!(call, respond);
        assert_eq!(result.unwrap(), value);
        if let Some(stale) = stale_socket {
            assert_denied(
                &mock,
                json!({
                    "type":"invokefunction", "function_id":NAMED, "invocation_id":Uuid::new_v4(),
                    "publication_id":stale, "data":"retired socket"
                }),
            )
            .await;
        }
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
    let token = publication(&wait_for_registration(&mock, NAMED, 1).await, NAMED);
    registered(&mock, NAMED, "mock-ns", token);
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
    // Removed before the ack: this socket's engine never had the old one.
    assert_eq!(count_register(&frames, "unregisterfunction", NAMED), 0);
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
async fn missing_observe_or_publication_support_only_disables_restricted_calls() {
    for missing in [FEATURE_OBSERVE_V1, FEATURE_FX_PUBLICATION_V1] {
        let mock = MockEngine::start().await;
        let client = client_for(&mock);
        let echo = || RegisterFunction::new(Ok::<Value, Error>);
        client.register_function(NAMED, echo().bound("read-only"));
        client.register_function(LEGACY, echo());
        wait_for_announcement(&mock).await;
        let features: Vec<_> = [
            FEATURE_OBSERVE_V1,
            FEATURE_OBSERVE_V2,
            FEATURE_FX_CONTEXT_V1,
            FEATURE_FX_FUNCTION_POLICY_V1,
            FEATURE_FX_PUBLICATION_V1,
        ]
        .into_iter()
        .filter(|f| *f != missing)
        .collect();
        mock.send_to_client(json!({
            "type":"workerregistered", "worker_id":"mock-worker", "features":features
        }));
        assert_eq!(
            void_call(&client, NAMED, "denied", WAIT)
                .await
                .unwrap_err()
                .code(),
            Some("UNSUPPORTED")
        );
        let frames = assert_no_invocation(&mock, NAMED).await;
        assert_eq!(count_register(&frames, "registerfunction", NAMED), 0);
        if missing == FEATURE_FX_PUBLICATION_V1 {
            assert_registration_set(&frames, &[LEGACY]);
            assert!(frames.iter().all(|f| f.get("publication_id").is_none()));
            let forged = json!({"type":"invokefunction", "function_id":LEGACY,
                "invocation_id":Uuid::new_v4(), "fx_context":Uuid::new_v4(),
                "publication_id":Uuid::new_v4(), "data":"restricted"});
            assert!(delivery_result(&mock, forged).await["error"].is_object());
        }
        void_call(&client, LEGACY, "ordinary", WAIT).await.unwrap();
        assert_eq!(outgoing_call(&mock, LEGACY).await["data"], "ordinary");
        let ordinary = json!({"type":"invokefunction", "function_id":LEGACY,
            "invocation_id":Uuid::new_v4(), "data":"legacy bytes"});
        assert_eq!(
            delivery_result(&mock, ordinary).await["result"],
            "legacy bytes"
        );
        client.shutdown_async().await;
    }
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
    let token = publication(&wait_for_registration(&mock, NAMED, 1).await, NAMED);
    let call = void_call(&client, NAMED, "conflict", WAIT * 2);
    tokio::pin!(call);
    assert!(futures_util::poll!(&mut call).is_pending());
    rejected(
        &mock,
        NAMED,
        "elsewhere",
        token,
        FUNCTION_NAMESPACE_CONFLICT,
        "other-worker",
    );
    assert_no_invocation(&mock, NAMED).await;
    assert!(futures_util::poll!(&mut call).is_pending());
    rejected(
        &mock,
        NAMED,
        "mock-ns",
        token,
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
    let token = publication(&wait_for_registration(&mock, NAMED, 1).await, NAMED);
    registered(&mock, NAMED, "mock-ns", token);
    void_call(&client, NAMED, "accepted", WAIT).await.unwrap();
    assert_eq!(outgoing_call(&mock, NAMED).await["data"], "accepted");
    mock.clear();
    rejected(
        &mock,
        NAMED,
        "mock-ns",
        token,
        FUNCTION_NAMESPACE_CONFLICT,
        "",
    );
    // Reordering cannot revive the revoked attempt.
    registered(&mock, NAMED, "mock-ns", token);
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
async fn unanswered_publication_does_not_block_replacement_or_authorize_its_call() {
    for (old_policy, hook_refused) in [(false, false), (true, false), (false, true)] {
        let mock = MockEngine::start().await;
        let client = client_for(&mock);
        wait_for_announcement(&mock).await;
        ack(&mock, true);
        barrier(&mock).await;
        let echo = || RegisterFunction::new(Ok::<Value, Error>);
        let old = client.register_function(
            NAMED,
            if old_policy {
                echo().bound("old")
            } else {
                echo()
            },
        );
        let a = publication(&wait_for_registration(&mock, NAMED, 1).await, NAMED);
        if hook_refused {
            rejected(&mock, NAMED, "mock-ns", a, "HOOK_REJECTED", "");
            barrier(&mock).await;
        }
        old.unregister();
        client.register_function(NAMED, echo().bound("replacement"));
        let frames = wait_for_registration(&mock, NAMED, 2).await;
        let b = publication(&frames, NAMED);
        assert_ne!(a, b);
        assert_eq!(count_register(&frames, "unregisterfunction", NAMED), 1);
        let call = void_call(&client, NAMED, "replacement", WAIT * 2);
        tokio::pin!(call);
        assert!(futures_util::poll!(&mut call).is_pending());
        registered(&mock, NAMED, "mock-ns", a);
        rejected(&mock, NAMED, "mock-ns", a, FUNCTION_NAMESPACE_CONFLICT, "");
        assert_no_invocation(&mock, NAMED).await;
        assert!(futures_util::poll!(&mut call).is_pending());
        registered(&mock, NAMED, "mock-ns", b);
        call.await.unwrap();
        let frame = outgoing_call(&mock, NAMED).await;
        assert_eq!(frame["data"], "replacement");
        assert!(frame["invocation_id"].is_null());
        client.shutdown_async().await;
    }
}

#[tokio::test]
async fn direct_refusal_is_terminal_for_its_attempt_but_not_its_successor() {
    for code in [FUNCTION_NAMESPACE_CONFLICT, "HOOK_REJECTED"] {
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
        let a = publication(&wait_for_registration(&mock, NAMED, 1).await, NAMED);
        let waiting = void_call(&client, NAMED, "waiting", WAIT * 2);
        tokio::pin!(waiting);
        assert!(futures_util::poll!(&mut waiting).is_pending());
        // The empty owner is not a revocation discriminator: the token names the attempt.
        rejected(&mock, NAMED, "mock-ns", a, code, "");
        registered(&mock, NAMED, "mock-ns", a);
        assert_eq!(
            tokio::time::timeout(WAIT, waiting)
                .await
                .unwrap()
                .unwrap_err()
                .code(),
            Some(code)
        );
        assert_eq!(
            void_call(&client, NAMED, "after refusal", WAIT)
                .await
                .unwrap_err()
                .code(),
            Some(code)
        );
        assert_no_invocation(&mock, NAMED).await;

        old.unregister();
        register();
        let b = publication(&wait_for_registration(&mock, NAMED, 2).await, NAMED);
        assert_ne!(b, a);
        registered(&mock, NAMED, "mock-ns", b);
        rejected(&mock, NAMED, "mock-ns", a, code, "");
        void_call(&client, NAMED, "recovered", WAIT).await.unwrap();
        assert_eq!(outgoing_call(&mock, NAMED).await["data"], "recovered");
        client.shutdown_async().await;
    }
}

#[tokio::test]
#[allow(deprecated)] // Exercise the legacy external HTTP registration path.
async fn unacknowledged_http_can_be_replaced_by_a_bound_socket_handler_without_reconnecting() {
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
    wait_for_announcement(&mock).await;
    ack(&mock, true);
    // One tagged frame after the ack, no legacy frame before it.
    let http_token = publication(&wait_for_registration(&mock, LEGACY, 1).await, LEGACY);
    void_call(&client, LEGACY, "ordinary http", WAIT)
        .await
        .unwrap();
    assert_eq!(outgoing_call(&mock, LEGACY).await["data"], "ordinary http");

    // No receipt for the ordinary HTTP registration, and no reconnect between transports.
    mock.clear();
    ordinary.unregister();
    client.register_function(
        LEGACY,
        RegisterFunction::new(Ok::<Value, Error>).bound("replacement"),
    );
    let frames = wait_for_registration(&mock, LEGACY, 1).await;
    let socket_token = publication(&frames, LEGACY);
    assert_ne!(http_token, socket_token);
    let ready = void_call(&client, LEGACY, "bound socket", WAIT * 2);
    tokio::pin!(ready);
    assert!(futures_util::poll!(&mut ready).is_pending());
    assert_no_invocation(&mock, LEGACY).await;
    registered(&mock, LEGACY, "mock-ns", socket_token);
    ready.await.unwrap();
    assert_eq!(outgoing_call(&mock, LEGACY).await["data"], "bound socket");
    let delivered = json!({"type":"invokefunction", "function_id":LEGACY, "data":"socket handler",
        "invocation_id":Uuid::new_v4(), "publication_id":socket_token});
    assert_eq!(
        delivery_result(&mock, delivered).await["result"],
        "socket handler"
    );
    client.shutdown_async().await;
}

/// A policy-bearing function unregistered and registered again before the
/// ack: the engine has nothing of it from this socket, so it gets no
/// `unregisterfunction`, then one tagged registration, and the new handler
/// answers a call bound to it.
#[tokio::test]
async fn a_policy_function_registered_again_before_the_ack_stays_registered() {
    let mock = MockEngine::start().await;
    let client = client_for(&mock);
    let answer = |text: &'static str| RegisterFunction::new(move |_: Value| Ok(json!(text)));
    let first = client.register_function(NAMED, answer("first").bound("read-only"));
    wait_for_announcement(&mock).await;
    first.unregister();
    client.register_function(NAMED, answer("second").bound("read-only"));
    ack(&mock, true);
    wait_for_registration(&mock, NAMED, 1).await;
    let frames = barrier(&mock).await;
    let of_named: Vec<_> = frames
        .iter()
        .filter(|f| f["id"] == NAMED)
        .map(|f| f["type"].clone())
        .collect();
    assert_eq!(of_named, [json!("registerfunction")], "{frames:#?}");
    let token = publication(&frames, NAMED);
    registered(&mock, NAMED, "mock-ns", token);
    let call = json!({"type":"invokefunction", "function_id":NAMED, "data":"x",
        "invocation_id":Uuid::new_v4(), "publication_id":token});
    assert_eq!(delivery_result(&mock, call).await["result"], "second");
    client.shutdown_async().await;
}

async fn delivery_result(mock: &MockEngine, frame: Value) -> Value {
    let id = frame["invocation_id"]
        .as_str()
        .expect("expected a request")
        .to_owned();
    mock.send_to_client(frame);
    let matches = |f: &Value| f["type"] == "invocationresult" && f["invocation_id"] == id;
    mock.wait_for(|frames| frames.iter().any(matches), WAIT)
        .await
        .into_iter()
        .find(matches)
        .expect("missing invocation result")
}

async fn assert_denied(mock: &MockEngine, frame: Value) {
    let stamp = frame["publication_id"].as_str().map(str::to_owned);
    let result = delivery_result(mock, frame).await;
    assert_eq!(result["error"]["code"], "FX_DENIED", "{result}");
    if let Some(stamp) = stamp {
        assert!(!result["error"].to_string().contains(&stamp));
    }
}

// Only substitute fixture UUIDs at the wire boundary. IDs, prefixes, namespace,
// payloads and missing fields must pass through exactly as specified by the fixture.
fn stamped(frame: &Value, registration: &Value, token: Uuid) -> Value {
    assert!(registration["publication_id"].is_string());
    assert_eq!(frame["publication_id"], registration["publication_id"]);
    let mut frame = frame.clone();
    frame["publication_id"] = json!(token);
    frame
}

fn fixture_registration(frames: &[Value], template: &Value) -> Uuid {
    let id = template["id"].as_str().unwrap();
    let token = publication(frames, id);
    let wire = frames
        .iter()
        .find(|f| f["publication_id"] == json!(token))
        .unwrap();
    for (key, expected) in stamped(template, template, token).as_object().unwrap() {
        assert_eq!(&wire[key.as_str()], expected, "registration field {key}");
    }
    token
}

#[tokio::test]
async fn delayed_delivery_cannot_retarget_the_prefixed_replacement() {
    let fixture: Value =
        serde_json::from_str(include_str!("../../../../fixtures/fx/publication-v1.json")).unwrap();
    assert_eq!(fixture["feature"], FEATURE_FX_PUBLICATION_V1);
    assert_eq!(fixture["field"], "publication_id");
    let namespace = fixture["namespace"].as_str().unwrap();
    let submitted = fixture["submitted_id"].as_str().unwrap();
    let effective = fixture["effective_id"].as_str().unwrap();
    assert_ne!(submitted, effective);
    let reg_a = &fixture["register_a"];
    let reg_b = &fixture["register_b"];
    assert_ne!(reg_a["publication_id"], reg_b["publication_id"]);
    let cases = fixture["deliveries_after_b"].as_array().unwrap();
    let case = |name: &str| cases.iter().find(|c| c["name"] == name).unwrap();
    let mock = MockEngine::start().await;
    let client = client_in_namespace(&mock, namespace);
    let (ran, mut runs) = tokio::sync::mpsc::unbounded_channel();
    let register = |label: &'static str| {
        let ran = ran.clone();
        client.register_function(
            submitted,
            RegisterFunction::new(move |data: Value| {
                ran.send((label, data)).unwrap();
                Ok(json!(label))
            })
            .bound("read-only"),
        )
    };
    let old = register("A");
    wait_for_announcement(&mock).await;
    ack(&mock, true);
    let a = fixture_registration(&wait_for_registration(&mock, submitted, 1).await, reg_a);
    registered(&mock, effective, namespace, a);
    let held = stamped(&case("stale-a")["frame"], reg_a, a);
    let mut live_a = held.clone();
    live_a["invocation_id"] = json!(Uuid::new_v4());
    assert_eq!(delivery_result(&mock, live_a).await["result"], "A");
    assert_eq!(runs.try_recv().unwrap(), ("A", held["data"].clone()));

    old.unregister();
    register("B");
    let b = fixture_registration(&wait_for_registration(&mock, submitted, 2).await, reg_b);
    assert_ne!(a, b);
    let current = stamped(&case("current-b")["frame"], reg_b, b);
    let mut unconfirmed = current.clone();
    unconfirmed["function_id"] = json!(submitted);
    unconfirmed["invocation_id"] = json!(Uuid::new_v4());
    assert_denied(&mock, unconfirmed).await;
    assert!(runs.try_recv().is_err());

    // Resolve the effective route after waiting, not when constructing the request.
    let pending = client.call(
        CallRequest::new(submitted, json!("before receipt"))
            .dispatch(Dispatch::Remote)
            .timeout(WAIT * 2),
    );
    tokio::pin!(pending);
    assert!(futures_util::poll!(&mut pending).is_pending());
    assert_no_invocation(&mock, submitted).await;
    assert_no_invocation(&mock, effective).await;
    mock.send_to_client(stamped(&fixture["accepted_b"], reg_b, b));
    registered(&mock, effective, namespace, a);
    mock.send_to_client(stamped(&fixture["rejected_a"], reg_a, a));
    let respond = async {
        let call = outgoing_call(&mock, effective).await;
        assert_eq!(call["data"], "before receipt");
        mock.send_to_client(json!({
            "type":"invocationresult", "function_id":effective,
            "invocation_id":call["invocation_id"], "result":"prefixed response"
        }));
    };
    let (result, ()) = tokio::join!(pending, respond);
    assert_eq!(result.unwrap(), "prefixed response");
    for item in cases {
        let frame = match item["name"].as_str().unwrap() {
            "stale-a" => held.clone(), // Admitted for A, released only after B's receipt.
            "current-b" => current.clone(),
            "missing-publication-for-b" => item["frame"].clone(),
            name => panic!("unhandled fixture delivery: {name}"),
        };
        match item["expected"].as_str().unwrap() {
            "refuse" => assert_denied(&mock, frame).await,
            "dispatch-b" => {
                let data = frame["data"].clone();
                assert_eq!(delivery_result(&mock, frame).await["result"], "B");
                assert_eq!(runs.try_recv().unwrap(), ("B", data));
            }
            other => panic!("unhandled fixture outcome: {other}"),
        }
        assert!(
            runs.try_recv().is_err(),
            "unexpected handler execution: {item}"
        );
    }

    // Correlation does not let the caller choose a publication. A self-call
    // uses the engine's effective ID without putting the stamp on the request.
    mock.clear(); // The accepted identities and held delivery are already captured.
    void_call(&client, submitted, "self-call", WAIT)
        .await
        .unwrap();
    assert_eq!(outgoing_call(&mock, effective).await["data"], "self-call");
    assert_no_invocation(&mock, submitted).await;

    for bad in [
        json!("not-a-uuid"),
        json!(b.simple().to_string()),
        json!(Uuid::new_v4()),
    ] {
        let mut frame = current.clone();
        frame["invocation_id"] = json!(Uuid::new_v4());
        frame["publication_id"] = bad;
        assert_denied(&mock, frame).await;
    }
    let mut wrong_prefix = current.clone();
    wrong_prefix["function_id"] = json!(format!("other::{submitted}"));
    wrong_prefix["invocation_id"] = json!(Uuid::new_v4());
    assert_denied(&mock, wrong_prefix).await;
    assert!(runs.try_recv().is_err());

    for (frame, data) in [
        (&held, "stale void"),
        (&case("missing-publication-for-b")["frame"], "bare void"),
        (&current, "current void"),
    ] {
        let mut frame = frame.clone();
        frame.as_object_mut().unwrap().remove("invocation_id");
        frame["data"] = json!(data);
        mock.send_to_client(frame);
    }
    let event = tokio::time::timeout(WAIT, runs.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(event, ("B", json!("current void")));
    let frames = barrier(&mock).await;
    assert!(
        !frames
            .iter()
            .any(|f| f["type"] == "invocationresult" && f["invocation_id"].is_null())
    );

    rejected(
        &mock,
        effective,
        namespace,
        b,
        FUNCTION_NAMESPACE_CONFLICT,
        "",
    );
    mock.send_to_client(stamped(&fixture["accepted_b"], reg_b, b));
    let mut revoked = current;
    revoked["invocation_id"] = json!(Uuid::new_v4());
    assert_denied(&mock, revoked).await;
    assert!(runs.try_recv().is_err());

    let ordinary = &fixture["ordinary_delivery"];
    let id = ordinary["function_id"].as_str().unwrap();
    client.register_function(id, RegisterFunction::new(Ok::<Value, Error>));
    let token = publication(&wait_for_registration(&mock, id, 1).await, id);
    registered(&mock, id, namespace, token);
    assert_eq!(
        delivery_result(&mock, ordinary.clone()).await["result"],
        ordinary["data"]
    );
    let mut restricted = ordinary.clone();
    restricted["invocation_id"] = json!(Uuid::new_v4());
    restricted["fx_context"] = json!(Uuid::new_v4());
    assert_denied(&mock, restricted).await;
    client.shutdown_async().await;
}

const CREATE_PIPE: &str = "engine::channels::create";

async fn outgoing_call(mock: &MockEngine, id: &str) -> Value {
    let matching = |frame: &Value| frame["type"] == "invokefunction" && frame["function_id"] == id;
    let frames = mock
        .wait_for(|frames| frames.iter().any(matching), WAIT)
        .await;
    let frame = frames
        .into_iter()
        .find(matching)
        .expect("missing outgoing call");
    assert!(
        frame.get("publication_id").is_none(),
        "outbound calls cannot select a publication"
    );
    frame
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
                "publication_id":publication(&frames, "test::source"),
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
    let token = publication(&wait_for_registration(&mock, NAMED, 1).await, NAMED);
    registered(&mock, NAMED, "mock-ns", token);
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

#[tokio::test]
#[allow(deprecated)] // Exercise the legacy external HTTP registration path.
#[should_panic(expected = "Function policy is not supported for external HTTP invocations")]
async fn http_registration_with_a_bound_is_refused_locally() {
    use iii_helpers::http::{HttpInvocationConfig, HttpMethod};

    let mock = MockEngine::start().await;
    let client = client_for(&mock);
    client.register_function(
        NAMED,
        RegisterFunction::http(HttpInvocationConfig {
            url: "http://127.0.0.1:0/unused".into(),
            method: HttpMethod::Post,
            timeout_ms: None,
            headers: Default::default(),
            auth: None,
        })
        .bound("read-only"),
    );
}

#[tokio::test]
#[allow(deprecated)] // Exercise the legacy external HTTP registration path.
#[should_panic(expected = "Function policy is not supported for external HTTP invocations")]
async fn http_registration_with_a_marked_request_schema_is_refused_locally() {
    use iii_helpers::http::{HttpInvocationConfig, HttpMethod};

    let mock = MockEngine::start().await;
    let client = client_for(&mock);
    client.register_function(
        NAMED,
        RegisterFunction::http(HttpInvocationConfig {
            url: "http://127.0.0.1:0/unused".into(),
            method: HttpMethod::Post,
            timeout_ms: None,
            headers: Default::default(),
            auth: None,
        })
        .request_format(json!({"type":"object","properties":{"ref":{"type":"string","x-iii-function-ref":true}}})),
    );
}
