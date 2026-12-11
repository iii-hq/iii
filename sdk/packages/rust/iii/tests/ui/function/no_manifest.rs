use iii_sdk::Error;
use serde_json::Value;

// No `iii.worker.yaml` gives the worker name of the id.
#[iii_sdk::function(description = "Create an order")]
pub async fn create(order: Value) -> Result<Value, Error> {
    Ok(order)
}

fn main() {
    // The function stays as written: no error here.
    let _ = create(Value::Null);
}
