//! `#[iii_sdk::function]`: `register_worker` registers each definition of the
//! test binary, with the options of its attribute.
//!
//! The engine tests require a running III engine (`III_URL`).

mod common;

use std::panic::{AssertUnwindSafe, catch_unwind};

use iii_sdk::{CallRequest, Error, InitOptions, RegisterFunction, register_worker};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

#[derive(Deserialize, JsonSchema)]
pub struct AddInput {
    a: i64,
    b: i64,
}

#[derive(Serialize, JsonSchema)]
pub struct AddOutput {
    sum: i64,
}

/// Async and typed, with options.
#[iii_sdk::function(
    function_id = "test::fn_macro::add",
    description = "Adds two numbers",
    metadata = json!({ "owner": "sdk" }),
)]
pub async fn add(input: AddInput) -> Result<AddOutput, Error> {
    Ok(AddOutput {
        sum: input.a + input.b,
    })
}

/// Sync, with the metadata as its second argument. The calls go through the
/// engine.
#[iii_sdk::function(function_id = "test::fn_macro::echo", local_dispatch = false)]
fn echo(input: Value, metadata: Option<Value>) -> Result<Value, Error> {
    Ok(json!({ "input": input, "metadata": metadata }))
}

/// A schema in the options wins over the handler's types.
#[iii_sdk::function(
    function_id = "test::fn_macro::shaped",
    request_format = json!({ "type": "object", "title": "Shaped" })
)]
async fn shaped(input: AddInput) -> Result<AddOutput, Error> {
    add(input).await
}

/// The observers' args of a function.
#[derive(JsonSchema)]
pub struct HiddenArgs {
    #[allow(dead_code)]
    tenant: String,
}

#[iii_sdk::function(
    function_id = "test::fn_macro::hidden",
    private,
    observable = false,
    args_format = HiddenArgs
)]
async fn hidden(input: Value) -> Result<Value, Error> {
    Ok(input)
}

#[tokio::test]
async fn the_function_stays_callable() {
    let sum = add(AddInput { a: 1, b: 2 }).await.unwrap().sum;
    assert_eq!(sum, 3);
    assert_eq!(
        echo(json!(1), Some(json!({ "k": "v" }))).unwrap(),
        json!({ "input": 1, "metadata": { "k": "v" } })
    );
    assert_eq!(hidden(json!("x")).await.unwrap(), json!("x"));
}

/// A registration call with the id of a definition fails as a second
/// registration call with one id fails.
#[tokio::test]
async fn a_registration_call_with_the_id_of_a_definition_panics() {
    // Port 1 refuses connections: nothing reaches an engine.
    let worker = register_worker("ws://127.0.0.1:1", InitOptions::default());
    let duplicate = catch_unwind(AssertUnwindSafe(|| {
        worker.register_function(
            "test::fn_macro::add",
            RegisterFunction::new_async(|input: Value| async move { Ok(input) }),
        );
    }));
    let message = duplicate.expect_err("a duplicate id panics");
    let message = message
        .downcast_ref::<String>()
        .cloned()
        .unwrap_or_default();
    assert!(message.contains("already registered"), "{message}");
    worker.shutdown_async().await;
}

/// `engine::functions::info` of `id`, once the engine has it.
async fn function_info(worker: &iii_sdk::IIIClient, id: &str) -> Value {
    for _ in 0..50 {
        let info = worker
            .call(CallRequest::new(
                "engine::functions::info",
                json!({ "function_id": id }),
            ))
            .await;
        if let Ok(info) = info {
            return info;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    panic!("{id} is not registered");
}

#[tokio::test]
async fn register_worker_registers_each_definition() {
    let worker = common::shared_iii();

    let info = function_info(worker, "test::fn_macro::add").await;
    assert_eq!(info["description"], "Adds two numbers");
    assert_eq!(info["metadata"], json!({ "owner": "sdk" }));
    assert_eq!(info["request_schema"]["title"], "AddInput");
    assert_eq!(info["response_schema"]["title"], "AddOutput");

    let info = function_info(worker, "test::fn_macro::shaped").await;
    assert_eq!(
        info["request_schema"],
        json!({ "type": "object", "title": "Shaped" })
    );
    assert_eq!(info["response_schema"]["title"], "AddOutput");

    let info = function_info(worker, "test::fn_macro::hidden").await;
    assert_eq!(info["private"], true);
    assert_eq!(info["observable"], false);
    assert_eq!(info["args_format"]["title"], "HiddenArgs");

    let sum = worker
        .call(CallRequest::new(
            "test::fn_macro::add",
            json!({ "a": 2, "b": 3 }),
        ))
        .await
        .expect("call add");
    assert_eq!(sum, json!({ "sum": 5 }));

    function_info(worker, "test::fn_macro::echo").await;
    let echoed = worker
        .call(CallRequest::new("test::fn_macro::echo", json!("hi")).metadata(json!({ "k": 1 })))
        .await
        .expect("call echo");
    assert_eq!(echoed, json!({ "input": "hi", "metadata": { "k": 1 } }));
}
