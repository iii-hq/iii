// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

mod payload_references;

use super::*;
use crate::{fx::context::FxPath, workers::worker::worker_socket::WorkerSocketUpgrade};
use axum::{
    extract::ConnectInfo,
    http::{HeaderMap, Uri},
    routing::get,
};
use iii_sdk::{CallRequest, InitOptions, RegisterFunction, WorkerIdentityMode};
use std::{net::SocketAddr, time::Duration};
use tokio::{
    net::TcpListener,
    sync::{Notify, watch},
    task::JoinHandle,
    time::timeout,
};

const WAIT: Duration = Duration::from_secs(10);

fn sdk_options() -> InitOptions {
    InitOptions {
        identity: WorkerIdentityMode::Explicit,
        otel: Some(iii_helpers::observability::OtelConfig {
            enabled: Some(false),
            ..Default::default()
        }),
        ..Default::default()
    }
}

struct TestSocket {
    url: String,
    stop: watch::Sender<bool>,
    task: JoinHandle<()>,
}

impl TestSocket {
    async fn start(engine: &Arc<Engine>) -> Self {
        // Only the mount is test-specific; the upgrade runs the normal engine socket.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}/", listener.local_addr().unwrap());
        let (stop, shutdown) = watch::channel(false);
        let mut server_shutdown = shutdown.clone();
        let server_engine = engine.clone();
        let app = axum::Router::new().route(
            "/",
            get(
                move |ws: WorkerSocketUpgrade,
                      uri: Uri,
                      headers: HeaderMap,
                      ConnectInfo(peer): ConnectInfo<SocketAddr>| {
                    let engine = server_engine.clone();
                    let shutdown = shutdown.clone();
                    async move {
                        ws.max_message_size(crate::workers::worker::MAX_JSON_MESSAGE_BYTES)
                            .on_upgrade(move |socket| async move {
                                engine
                                    .handle_worker(
                                        socket,
                                        peer,
                                        uri,
                                        headers,
                                        Default::default(),
                                        shutdown,
                                    )
                                    .await
                                    .unwrap();
                            })
                    }
                },
            ),
        );
        let task = tokio::spawn(async move {
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .with_graceful_shutdown(async move {
                let _ = server_shutdown.wait_for(|stopping| *stopping).await;
            })
            .await
            .unwrap();
        });
        Self { url, stop, task }
    }

    async fn shutdown(mut self) {
        self.stop.send_replace(true);
        timeout(WAIT, &mut self.task)
            .await
            .expect("socket shutdown")
            .unwrap();
    }
}

impl Drop for TestSocket {
    fn drop(&mut self) {
        self.stop.send_replace(true);
        self.task.abort();
    }
}

#[tokio::test]
async fn restricted_sdk_child_round_trip() {
    const HOST: &str = "interop::host";
    const LEAF: &str = "interop::leaf";
    ensure_default_meter();
    let engine = Arc::new(Engine::new());
    crate::workers::engine_fn::EngineFunctionsWorker::new(engine.clone())
        .register_functions(engine.clone());
    let (caller, _rx) = connect(&engine, DEFAULT_NAMESPACE).await;
    let (leaf, mut incoming) = connect(&engine, DEFAULT_NAMESPACE).await;
    enable_fx_delivery(&leaf);
    let leaf_publication = register_fx(&engine, &leaf, &mut incoming, LEAF, None).await;
    let ready = Arc::new(Notify::new());
    let published = ready.clone();
    engine
        .functions
        .set_change_listener(Arc::new(move |_, _, name| {
            if name == HOST {
                published.notify_one();
            }
        }));

    let socket = TestSocket::start(&engine).await;
    let sdk = iii_sdk::register_worker(&socket.url, sdk_options());
    sdk.wait_until_registered(WAIT).await.unwrap();
    let _function = sdk.register_function(
        HOST,
        RegisterFunction::new_async(|_: Value| async {
            match iii_sdk::current_client()?
                .call(CallRequest::new(LEAF, json!({})))
                .await
            {
                Err(iii_sdk::Error::Remote {
                    code,
                    details: Some(details),
                    ..
                }) => Ok(json!({"code":code,"details":details})),
                _ => Err(iii_sdk::Error::Handler(
                    "expected structured remote error".into(),
                )),
            }
        }),
    );
    timeout(WAIT, ready.notified())
        .await
        .expect("SDK function publication");
    let owner = engine
        .function_owners
        .get(&(DEFAULT_NAMESPACE.into(), HOST.into()))
        .unwrap()
        .0;
    let host = engine.worker_registry.get_worker(&owner).unwrap();
    let scope = serde_json::from_value(json!({"origin":{"worker":"interop"},"allowed_effects":[{"name":"reader","grade":"declared","effects":{"read":"all","connects":"all"},"unknown":"all"}]})).unwrap();
    let path = FxPath::try_from(vec![scope]).unwrap();
    let details = json!({"scope":{"allowed_effects":["reader"]}});
    let invoke = engine.remember_invocation(
        &caller,
        None,
        HOST,
        Some(DEFAULT_NAMESPACE),
        json!({}),
        None,
        None,
        None,
        None,
        None,
        Some(path.clone()),
    );
    let respond = async {
        let Message::InvokeFunction {
            function_id,
            invocation_id: Some(id),
            fx_context: Some(reference),
            publication_id: Some(stamp),
            ..
        } = next_protocol_frame(&mut incoming).await
        else {
            panic!("expected restricted child delivery")
        };
        assert_eq!(function_id, LEAF);
        assert_eq!(stamp, leaf_publication);
        assert!(
            leaf.fx_bindings
                .resolve(reference.reference(), DEFAULT_NAMESPACE)
                .unwrap()
                == Some(path.entered(HOST, true).entered(LEAF, true))
        );
        // The parent lease is still live, yet cannot resolve the child's reference.
        assert!(
            host.fx_bindings
                .resolve(reference.reference(), DEFAULT_NAMESPACE)
                .is_err()
        );
        let reply = serde_json::from_value(json!({"type":"invocationresult","function_id":LEAF,"invocation_id":id,"error":{"code":"LEAF_ERROR","message":"test refusal","details":details}})).unwrap();
        engine.router_msg(&leaf, &reply).await.unwrap();
    };
    let (result, ()) = timeout(WAIT, async { tokio::join!(invoke, respond) })
        .await
        .expect("SDK round trip");
    assert_eq!(
        result.unwrap().unwrap(),
        Some(json!({"code":"LEAF_ERROR","details":details}))
    );
    timeout(WAIT, sdk.shutdown_async())
        .await
        .expect("SDK shutdown");
    socket.shutdown().await;
}

/// The frame of a job names a publication and has no path: the SDK runs it, and the calls that
/// the provider makes have no limits.
#[tokio::test]
async fn an_sdk_provider_takes_the_job_of_a_limited_caller() {
    use crate::engine::ENQUEUE_PROVIDER_FUNCTION_ID as PROVIDER;
    const TARGET: &str = "interop::read";
    ensure_default_meter();
    let engine = Arc::new(Engine::new());
    crate::workers::engine_fn::EngineFunctionsWorker::new(engine.clone())
        .register_functions(engine.clone());
    let (caller, mut replies) = connect(&engine, DEFAULT_NAMESPACE).await;
    let (leaf, mut incoming) = connect(&engine, DEFAULT_NAMESPACE).await;
    enable_fx_delivery(&leaf);
    register_fx(&engine, &leaf, &mut incoming, TARGET, effects(json!([]))).await;
    let fx = crate::fx::WorkerFx::parse(&json!({"allowed_effects":[{
        "name":"reader","grade":"declared","effects":{"read":"all","connects":"all"},"unknown":"all"
    }]}))
    .unwrap();
    let scope = fx.scope(Some("caller"), &caller.id.to_string()).unwrap();
    engine.set_worker_fx(&caller.id, fx, scope);

    let socket = TestSocket::start(&engine).await;
    let sdk = iii_sdk::register_worker(&socket.url, sdk_options());
    sdk.wait_until_registered(WAIT).await.unwrap();
    let (jobs, mut received) = tokio::sync::mpsc::unbounded_channel();
    let _provider = sdk.register_function(
        PROVIDER,
        RegisterFunction::new_async(move |job: Value| {
            let jobs = jobs.clone();
            async move {
                let scopes = iii_sdk::current_client()?
                    .call(CallRequest::new("engine::fx::check", json!({})))
                    .await?;
                jobs.send((job, scopes)).unwrap();
                Ok::<_, iii_sdk::Error>(json!({}))
            }
        }),
    );
    // A round trip on the same connection comes after the registration.
    sdk.call(CallRequest::new("engine::fx::check", json!({})))
        .await
        .unwrap();

    let mut message = call(TARGET, None, None);
    if let Message::InvokeFunction { action, .. } = &mut message {
        *action = Some(crate::protocol::CallAction::Enqueue {
            queue: "jobs".into(),
        });
    }
    engine.router_msg(&caller, &message).await.unwrap();
    let Message::InvocationResult {
        result: Some(receipt),
        error: None,
        ..
    } = next_protocol_frame(&mut replies).await
    else {
        panic!("expected a receipt")
    };
    let (job, scopes) = received.try_recv().unwrap();
    assert_eq!(job["function_id"], json!(TARGET));
    assert_eq!(job["messageReceiptId"], receipt["messageReceiptId"]);
    assert_eq!(scopes["scopes"], json!([]));
    timeout(WAIT, sdk.shutdown_async())
        .await
        .expect("SDK shutdown");
    socket.shutdown().await;
}
