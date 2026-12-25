//! Runs the shared `worker_names` vectors in
//! `sdk/fixtures/protocol/worker-names/`, which every SDK that encodes an
//! `AuthResult` runs too.

use std::path::Path;

use iii_helpers::worker_connection_manager::AuthResult;
use serde_json::Value;

#[test]
fn worker_names_vectors() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../../fixtures/protocol/worker-names/vectors.json");
    let text = std::fs::read_to_string(path).expect("read the shared vectors");
    let vectors: Value = serde_json::from_str(&text).expect("parse the shared vectors");
    let cases = vectors["cases"].as_array().expect("cases");
    assert!(!cases.is_empty());
    for case in cases {
        let result: AuthResult = serde_json::from_value(case["auth_result"].clone()).unwrap();
        let sent = serde_json::to_value(result).unwrap();
        assert_eq!(
            sent.get("worker_names"),
            case["sent"].get("worker_names"),
            "{case}"
        );
    }
}
