//! Two `#[iii_sdk::function]` definitions with one id: `register_worker`
//! fails as a second registration call with one id fails. A test binary of
//! its own: every `register_worker` of this binary would fail.

use std::panic::catch_unwind;

use iii_sdk::{Error, InitOptions, register_worker};
use serde_json::Value;

#[iii_sdk::function(function_id = "test::fn_macro::twice")]
async fn first(input: Value) -> Result<Value, Error> {
    Ok(input)
}

#[iii_sdk::function(function_id = "test::fn_macro::twice")]
async fn second(input: Value) -> Result<Value, Error> {
    Ok(input)
}

#[test]
fn two_definitions_with_one_id_panic() {
    // Port 1 refuses connections: nothing reaches an engine.
    let duplicate = catch_unwind(|| {
        register_worker("ws://127.0.0.1:1", InitOptions::default());
    });
    let message = duplicate.expect_err("a duplicate id panics");
    let message = message
        .downcast_ref::<String>()
        .cloned()
        .unwrap_or_default();
    assert!(
        message.contains("function id 'test::fn_macro::twice' already registered"),
        "{message}"
    );
    // The functions stay plain functions.
    let _ = (first, second);
}
