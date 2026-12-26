use iii_sdk::Error;
use serde_json::Value;

// An id set by hand is taken as the registration call takes it: no error.
#[iii_sdk::function(function_id = "orders.create")]
pub async fn dotted(order: Value) -> Result<Value, Error> {
    Ok(order)
}

#[iii_sdk::function(function_id = "")]
pub async fn empty(order: Value) -> Result<Value, Error> {
    Ok(order)
}

const ID: &str = "orders::create";

#[iii_sdk::function(function_id = ID)]
pub async fn not_a_literal(order: Value) -> Result<Value, Error> {
    Ok(order)
}

fn main() {}
