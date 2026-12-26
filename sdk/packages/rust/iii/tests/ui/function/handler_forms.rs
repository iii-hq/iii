use iii_sdk::Error;
use serde_json::Value;

pub struct Orders;

impl Orders {
    #[iii_sdk::function(function_id = "orders::method")]
    pub fn method(&self, order: Value) -> Result<Value, Error> {
        Ok(order)
    }
}

#[iii_sdk::function(function_id = "orders::none")]
pub fn no_request() -> Result<Value, Error> {
    Ok(Value::Null)
}

#[iii_sdk::function(function_id = "orders::three")]
pub fn three(order: Value, metadata: Option<Value>, extra: u8) -> Result<Value, Error> {
    let _ = (metadata, extra);
    Ok(order)
}

#[iii_sdk::function(function_id = "orders::generic")]
pub fn generic<T>(order: T) -> Result<T, Error> {
    Ok(order)
}

#[iii_sdk::function(function_id = "orders::unsafe")]
pub unsafe fn not_safe(order: Value) -> Result<Value, Error> {
    Ok(order)
}

#[iii_sdk::function(function_id = "orders::item")]
pub struct NotAFunction;

fn main() {}
