use iii_sdk::Error;
use serde_json::Value;

#[iii_sdk::function(function_id = "orders::get", bound = "read-only", bound = "enforced")]
pub async fn get(order: Value) -> Result<Value, Error> {
    Ok(order)
}

#[iii_sdk::function(function_id = "orders::put", description = "a", description = "b")]
pub async fn put(order: Value) -> Result<Value, Error> {
    Ok(order)
}

fn main() {}
