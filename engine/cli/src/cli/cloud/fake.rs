// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! A fake iii cloud for the tests: the real client against an in-process engine where a worker
//! registers `cloud::*` functions. The engine serves its workers at `/`, iii cloud under
//! `/_iii/ws` (channels at `/_iii/ws/ws/channels/..`): a small proxy drops the prefix, and answers
//! `uploads.create` (plain HTTP) itself.

use std::any::Any;
use std::future::Future;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::Cloud;
use super::session::Source;

/// An upload as the fake received it.
#[derive(Debug, Clone)]
pub struct Received {
    pub head: String,
    pub size: usize,
    /// The archive sent.
    pub body: Vec<u8>,
}

/// The uploads the proxy received, in order.
pub type Uploads = Arc<Mutex<Vec<Received>>>;

pub struct FakeCloud {
    /// The worker that registers the `cloud::*` functions.
    pub worker: iii_sdk::IIIClient,
    engine_port: u16,
    /// Each call of a function, in order: its id and its input.
    calls: Arc<Mutex<Vec<(String, Value)>>>,
    /// The functions registered, which [`FakeCloud::connect`] waits for.
    ids: Vec<&'static str>,
    alive: Vec<Box<dyn Any>>,
}

impl FakeCloud {
    /// An engine with no `cloud::*` function yet: register them, then [`FakeCloud::connect`].
    pub async fn start(dir: &Path) -> Self {
        let engine_port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let engine = iii::EngineBuilder::new()
            .add_worker(
                "configuration",
                Some(json!({"adapter":{"name":"fs","config":{"directory":dir}}})),
            )
            .add_worker(
                "iii-worker-manager",
                Some(json!({"host":"127.0.0.1","port":engine_port})),
            )
            .build()
            .await
            .unwrap();
        for worker in engine.running() {
            worker
                .worker
                .start_background_tasks(worker.shutdown_tx.subscribe(), worker.shutdown_tx.clone())
                .await
                .unwrap();
        }
        let worker = iii_sdk::register_worker(
            &format!("ws://127.0.0.1:{engine_port}"),
            iii_sdk::InitOptions {
                identity: iii_sdk::WorkerIdentityMode::Explicit,
                ..Default::default()
            },
        );
        Self {
            worker,
            engine_port,
            calls: Arc::default(),
            ids: Vec::new(),
            alive: vec![Box::new(engine)],
        }
    }

    /// `id` answers what `handler` makes of its input; each call is recorded first.
    pub fn function<F, Fut>(&mut self, id: &'static str, handler: F)
    where
        F: Fn(Value) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Value, iii_sdk::Error>> + Send + 'static,
    {
        let calls = self.calls.clone();
        let registered = self.worker.register_function(
            id,
            iii_sdk::RegisterFunction::new_async(move |input: Value| {
                calls.lock().unwrap().push((id.to_owned(), input.clone()));
                handler(input)
            }),
        );
        self.ids.push(id);
        self.alive.push(Box::new(registered));
    }

    /// `id` always answers `value`.
    pub fn answer(&mut self, id: &'static str, value: Value) {
        self.function(id, move |_| {
            let value = value.clone();
            async move { Ok(value) }
        });
    }

    /// `id` always fails as iii cloud's API does: `status`, with the error body.
    pub fn refuse(&mut self, id: &'static str, status: u16, code: &str, message: &str, fix: &str) {
        let (code, message, fix) = (code.to_owned(), message.to_owned(), fix.to_owned());
        self.function(id, move |_| {
            let error = refusal(status, &code, &message, &fix);
            async move { Err(error) }
        });
    }

    /// The CLI's connection with `source`, through the proxy, once the engine lists every function
    /// registered here (so the CLI can call it); the proxy answers the first `busy` uploads 429.
    /// The calls so far are forgotten.
    pub async fn connect(&mut self, source: Source, busy: u8) -> (Cloud, Uploads) {
        self.listed().await;
        let uploads = Uploads::default();
        let port = proxy(self.engine_port, uploads.clone(), busy).await;
        let cloud = Cloud::connect_with(format!("http://127.0.0.1:{port}"), source, "a-key")
            .await
            .unwrap();
        self.calls.lock().unwrap().clear();
        (cloud, uploads)
    }

    /// Returns once `engine::functions::list` lists every function registered here; 10 s at most.
    async fn listed(&self) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            let request = iii_sdk::CallRequest {
                timeout_ms: Some(2_000),
                ..iii_sdk::CallRequest::new("engine::functions::list", json!({"prefix": "cloud::"}))
            };
            let listed: Vec<String> = match self.worker.call(request).await {
                Ok(answer) => answer["functions"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|f| f["function_id"].as_str().map(str::to_owned))
                    .collect(),
                // Not connected yet.
                Err(_) => Vec::new(),
            };
            let missing: Vec<&str> = (self.ids.iter().copied())
                .filter(|id| !listed.iter().any(|l| l == id))
                .collect();
            if missing.is_empty() {
                return;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "the engine does not list {missing:?}"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// The functions called, in order.
    pub fn called(&self) -> Vec<String> {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .map(|(id, _)| id.clone())
            .collect()
    }

    /// The inputs of the calls of `id`, in order.
    pub fn inputs(&self, id: &str) -> Vec<Value> {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .filter(|(called, _)| called == id)
            .map(|(_, input)| input.clone())
            .collect()
    }
}

/// The iii error of an API refusal, as iii cloud's functions make it: the body's `code`, its
/// `message` and `fix` as one sentence, and the HTTP answer in `stacktrace`.
pub fn refusal(status: u16, code: &str, message: &str, fix: &str) -> iii_sdk::Error {
    iii_sdk::Error::Remote {
        code: code.to_owned(),
        message: format!("{message} {fix}").trim_end().to_owned(),
        details: None,
        stacktrace: Some(
            json!({"status": status, "body": {"code": code, "message": message, "fix": fix}})
                .to_string(),
        ),
    }
}

/// The environments the fake keys and projects have.
pub fn staging() -> Value {
    json!({"id": "e1", "name": "staging", "production": false, "branch": "main"})
}

pub fn production() -> Value {
    json!({"id": "e2", "name": "production", "production": true, "branch": "main"})
}

/// What `keys.current` answers for a key with `permissions`.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Key {
    /// Of staging, from an iii cloud that sends only `environment`.
    Older,
    /// Of staging, from an iii cloud that lists `environments` too.
    One,
    /// Of staging and production: `environment` is null.
    Two,
}

pub fn key_answer(key: Key, permissions: &[&str]) -> Value {
    let mut answer = json!({
        "key": {"key_id": "k1", "name": "ci", "permissions": permissions, "expires_at": null},
        "team": {"id": "t1", "name": "Acme", "slug": "acme"},
        "project": {"id": "p1", "name": "web", "endpoint_slug": "web-x1"},
    });
    match key {
        Key::Older => answer["environment"] = staging(),
        Key::One => {
            answer["environment"] = staging();
            answer["environments"] = json!([staging()]);
        }
        Key::Two => {
            answer["environment"] = Value::Null;
            answer["environments"] = json!([staging(), production()]);
        }
    }
    answer
}

/// Answers an `uploads.create` whose first bytes are `first`: 429 while `busy` says so, then 201
/// with the stored upload.
async fn upload(
    client: &mut tokio::net::TcpStream,
    mut first: Vec<u8>,
    uploads: &Mutex<Vec<Received>>,
    busy: &Mutex<u8>,
) {
    let end = loop {
        if let Some(at) = first.windows(4).position(|w| w == b"\r\n\r\n") {
            break at + 4;
        }
        let mut more = vec![0; 8192];
        let n = client.read(&mut more).await.unwrap();
        first.extend_from_slice(&more[..n]);
    };
    let head = String::from_utf8_lossy(&first[..end]).to_ascii_lowercase();
    let length: usize = head
        .lines()
        .find_map(|l| l.strip_prefix("content-length:"))
        .map_or(0, |v| v.trim().parse().unwrap());
    let mut body = first[end..].to_vec();
    while body.len() < length {
        let mut more = vec![0; 65536];
        let n = client.read(&mut more).await.unwrap();
        body.extend_from_slice(&more[..n]);
    }
    uploads.lock().unwrap().push(Received {
        head: head.clone(),
        size: body.len(),
        body: body.clone(),
    });
    let busy_now = {
        let mut left = busy.lock().unwrap();
        let now = *left > 0;
        *left = left.saturating_sub(1);
        now
    };
    let (status, extra, answer) = if busy_now {
        (
            "429 Too Many Requests",
            "Retry-After: 1\r\n",
            json!({"code": "RATE_LIMITED", "message": "iii cloud is receiving other archives."}),
        )
    } else {
        (
            "201 Created",
            "",
            json!({"id": "u1", "size": body.len(), "files": 1, "expires_at": "2026-12-05T12:00:00Z"}),
        )
    };
    let answer = answer.to_string();
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\n{extra}Content-Length: {}\r\nConnection: close\r\n\r\n{answer}",
        answer.len()
    );
    client.write_all(response.as_bytes()).await.unwrap();
    let _ = client.shutdown().await;
}

async fn proxy(engine_port: u16, uploads: Uploads, busy: u8) -> u16 {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let busy = Arc::new(Mutex::new(busy));
    iii_compose_base::task::spawn(async move {
        while let Ok((mut client, _)) = listener.accept().await {
            let (uploads, busy) = (uploads.clone(), busy.clone());
            iii_compose_base::task::spawn(async move {
                let mut first = vec![0; 8192];
                let n = client.read(&mut first).await.unwrap();
                if first[..n].starts_with(b"POST /api/v1/") {
                    first.truncate(n);
                    upload(&mut client, first, &uploads, &busy).await;
                    return;
                }
                let head = String::from_utf8_lossy(&first[..n]).replacen("GET /_iii/ws", "GET ", 1);
                let head = head.replacen("GET  ", "GET / ", 1);
                let mut engine = tokio::net::TcpStream::connect(("127.0.0.1", engine_port))
                    .await
                    .unwrap();
                engine.write_all(head.as_bytes()).await.unwrap();
                let _ = tokio::io::copy_bidirectional(&mut client, &mut engine).await;
            });
        }
    });
    port
}
