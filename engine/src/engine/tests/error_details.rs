// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

use super::*;

#[tokio::test]
async fn router_preserves_error_details() {
    ensure_default_meter();
    let engine = Engine::new();
    let connect = || async {
        let (tx, rx) = mpsc::channel(8);
        let worker = WorkerConnection::new(tx);
        engine.worker_registry.register_worker(worker.clone());
        engine.begin_namespace_resolution(&worker);
        engine.resolve_connection_namespace(&worker, "errors").await;
        (worker, rx)
    };
    let (caller, mut caller_rx) = connect().await;
    let (callee, mut callee_rx) = connect().await;
    let name = "errors::fail";
    engine
        .router_msg(&callee, &register_function_msg(name))
        .await
        .unwrap();
    let fixture: serde_json::Value = serde_json::from_str(include_str!(
        "../../../../sdk/fixtures/fx/error-details-cases.json"
    ))
    .unwrap();
    for case in fixture["cases"].as_array().unwrap() {
        let id = uuid::Uuid::new_v4();
        let call = serde_json::from_value(json!({"type":"invokefunction", "invocation_id":id,
            "function_id":name, "namespace":"errors", "data":{}}))
        .unwrap();
        engine.router_msg(&caller, &call).await.unwrap();
        assert!(matches!(next_protocol_frame(&mut callee_rx).await,
            Message::InvokeFunction { invocation_id: Some(delivery), .. } if delivery == id));
        let reply = serde_json::from_value(json!({"type":"invocationresult", "invocation_id":id,
            "function_id":name, "error":case["error"]}))
        .unwrap();
        engine.router_msg(&callee, &reply).await.unwrap();
        let result = next_protocol_frame(&mut caller_rx).await;
        assert!(
            matches!(&result, Message::InvocationResult { invocation_id, result: None, .. } if *invocation_id == id)
        );
        assert_eq!(
            serde_json::to_value(result).unwrap()["error"],
            case["error"],
            "{}",
            case["name"]
        );
    }
}
