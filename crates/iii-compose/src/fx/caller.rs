// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! Who calls the function of a case: the check itself, a connection for this case alone, `"caller":
//! { "connection": {} }`, or an observer of the check, `"caller": { "observer": {} }`. A function can
//! do something else for an observer: its call has an activation, and no worker as its caller.
//!
//! ```text
//! the check has SOURCE ── a call through its observer of SOURCE ─► the engine ─► the function
//!                      ◄── the answer of the function ────────────────┘
//! ```

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use futures::{SinkExt, StreamExt};
use iii_helpers::observability::inject_baggage;
use iii_sdk::protocol::CallRequest;
use iii_sdk::{
    Error, IIIClient, ObserveRejection, Observer, ObserverHandle, ObserverOptions, RegisterFunction,
};
use serde_json::{Value, json};
use tokio::net::TcpStream;
use tokio::time::{Instant, timeout_at};
use tokio_tungstenite::tungstenite::{Message, client::IntoClientRequest};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async};
use uuid::Uuid;

use super::error::FxError;
use super::json::Json;
use super::own;
use super::run::{CallFrom, Case, NO_ANSWER, OwnConnection};
use super::stack::{CallsReader, Stack};

/// The function of the check that its observers observe. No worker may call or register it.
pub const SOURCE: &str = "iii-fx-check::source";

/// The error of a case whose connection closed before the answer.
const CLOSED: &str = "connection_closed";

/// More than the engine gives a worker to answer.
const ACTIVE: Duration = Duration::from_secs(40);

/// By the id of the observer: what the engine told the check, which has [`SOURCE`].
type Told = Arc<Mutex<BTreeMap<String, Observer>>>;

/// [`SOURCE`] on the engine.
pub struct Observers {
    client: IIIClient,
    told: Told,
}

/// The observer of one call.
pub struct Through {
    handle: ObserverHandle,
    observer: Observer,
}

impl Observers {
    /// Registers [`SOURCE`]. Before the code of any worker runs: then none can have the name.
    pub fn new(client: &IIIClient) -> Observers {
        let told = Told::default();
        let source = client.register_function(
            SOURCE,
            RegisterFunction::new_async(|_: Value| async { Ok::<_, Error>(Value::Null) }),
        );
        let into = told.clone();
        source.on_observer_added(move |observer: Observer| {
            let into = into.clone();
            async move {
                let mut into = into.lock().unwrap_or_else(PoisonError::into_inner);
                into.insert(observer.id().to_string(), observer);
                Ok::<_, ObserveRejection>(())
            }
        });
        Observers {
            client: client.clone(),
            told,
        }
    }

    /// An active observer whose target is the function of the case. None: the check calls it.
    /// Only a function of `worker`, by the record as `calls` has it and by the engine: the engine
    /// refuses no target to the check.
    pub async fn open(
        &self,
        stack: &Stack,
        calls: &CallsReader,
        worker: &str,
        case: &Case,
    ) -> Result<Option<Through>, FxError> {
        if case.caller != Some(CallFrom::Observer) {
            return Ok(None);
        }
        own::check(stack, calls, worker, &case.function).await?;
        let failed = |why: String| {
            FxError::bad(format!(
                "case `{}`: the check cannot call `{}` through an observer: {why}.",
                case.name, case.function
            ))
        };
        // The function gets the metadata of its observer.
        let mut options = ObserverOptions::default();
        if let Some(metadata) = &case.metadata {
            let metadata = serde_json::to_value(Json::Object(metadata.clone()));
            options = options.metadata(metadata.unwrap_or(Value::Null));
        }
        let function = case.function.as_str();
        let handle = self.client.observe_with(SOURCE, function, options);
        match tokio::time::timeout(ACTIVE, handle.ready()).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => return Err(failed(error.to_string())),
            Err(_) => return Err(failed(format!("no answer in {} s", ACTIVE.as_secs()))),
        }
        let mut told = self.told.lock().unwrap_or_else(PoisonError::into_inner);
        let observer = told.remove(handle.id());
        let observer = observer.ok_or_else(|| failed("the engine did not tell it".into()))?;
        Ok(Some(Through { handle, observer }))
    }
}

impl Through {
    /// Calls the function of the case, and waits for its answer.
    pub async fn call(
        &self,
        stack: &Stack,
        case: &Case,
        payload: Value,
        timeout: Duration,
    ) -> Result<Value, Error> {
        let request = CallRequest::observer(&self.observer, payload).timeout(timeout);
        stack.send_case(case, request, timeout).await
    }

    pub async fn close(self) {
        // The engine of the check ends soon: an observer that stays calls nothing.
        let _ = self.handle.dispose().await;
    }
}

/// The connection of one case, as the one of a page: it has no function, and no process to tell. It has
/// the token of the check, so the record knows that it is no worker.
pub struct Connection {
    socket: WebSocketStream<MaybeTlsStream<TcpStream>>,
    own: OwnConnection,
    /// What the engine calls it.
    pub id: String,
    /// It ended before each of its calls had an answer.
    pub left: Option<Left>,
    /// The answers of its calls after the first one: a case takes nothing from them, but a worker can
    /// make a new id in each one.
    pub others: Vec<Value>,
}

/// The function of the calls that a connection left can still run.
pub struct Left {
    /// The ids of the calls.
    pub calls: Vec<String>,
    /// How the case ended.
    pub why: String,
}

/// The calls of a case, or the one with the name.
struct Calls {
    /// The ones with no answer yet, by their place.
    open: Vec<(usize, String)>,
    /// The result of the first one, or an error of one of them.
    answer: Result<Value, Error>,
}

impl Calls {
    fn of(ids: impl IntoIterator<Item = String>) -> Calls {
        Calls {
            open: ids.into_iter().enumerate().collect(),
            answer: Ok(Value::Null),
        }
    }
}

const REFUSED: &str = "the refusal of the `name` of its connection";

impl Connection {
    /// Connects, and says its name. The engine refuses the name of a worker that is there.
    pub async fn open(stack: &Stack, own: &OwnConnection) -> Result<Connection, String> {
        let mut request = stack.url().into_client_request().map_err(text)?;
        let token = stack.check_token().parse().map_err(text)?;
        request.headers_mut().insert("Authorization", token);
        let opened = async {
            let connected = connect_async(request).await;
            let mut connection = Connection {
                socket: connected.map_err(text)?.0,
                own: own.clone(),
                id: String::new(),
                left: None,
                others: Vec::new(),
            };
            let told = connection.read("workerregistered").await?;
            connection.id = text_of(&told["worker_id"]);
            if own.names_after_ms.is_none()
                && let Some(named) = connection.say_name().await?
            {
                let mut calls = Calls::of([named]);
                connection.answers(&mut calls).await?;
                let refused = |error| format!("{REFUSED}: {error}");
                calls.answer.map_err(refused)?;
            }
            Ok(connection)
        };
        let opened = tokio::time::timeout(ACTIVE, opened).await;
        opened.unwrap_or(Err("the engine did not answer".into()))
    }

    /// Calls the function of the case, and waits for its answer, until it closes or for `timeout`: see
    /// [`Self::left`].
    pub async fn call(
        &mut self,
        case: &Case,
        payload: Value,
        timeout: Duration,
    ) -> Result<Value, Error> {
        let mut call = json!({ "function_id": case.function, "data": payload });
        if let Some(from) = &self.own.from_function {
            call["caller"] = json!({ "function_id": from });
        }
        if let Some(metadata) = &case.metadata {
            call["metadata"] = json!(metadata);
        }
        if let Some(baggage) = inject_baggage().filter(|_| !case.baggage.is_empty()) {
            call["baggage"] = json!(baggage);
        }
        let mut calls = Calls::of([]);
        match self.wait(call, &mut calls, timeout).await {
            Ok(()) => calls.answer,
            Err(why) => {
                let _ = self.socket.close(None).await;
                let calls = calls.open.into_iter().map(|(_, id)| id).collect();
                self.left = Some(Left { calls, why });
                Err(Error::NotConnected)
            }
        }
    }

    /// Makes the calls, and waits for each answer. `Err`: why there is none any more.
    async fn wait(
        &mut self,
        call: Value,
        calls: &mut Calls,
        timeout: Duration,
    ) -> Result<(), String> {
        for at in 0..self.own.calls.unwrap_or(1) {
            let id = self.invoke(call.clone()).await?;
            calls.open.push((at, id));
        }
        let start = Instant::now();
        let after = |ms: u64| start + Duration::from_millis(ms);
        if let Some(ms) = self.own.names_after_ms {
            if let Ok(ended) = timeout_at(after(ms), self.answers(calls)).await {
                return ended;
            }
            self.say_name().await?;
        }
        let closes = self.own.closes_after_ms.map(after);
        let end = closes.unwrap_or(start + timeout);
        match (timeout_at(end, self.answers(calls)).await, closes) {
            (Ok(ended), _) => ended,
            (Err(_), Some(_)) => Err(format!("the error `{CLOSED}`")),
            // The ones with no answer still run.
            (Err(_), None) => Err(NO_ANSWER.into()),
        }
    }

    async fn say_name(&mut self) -> Result<Option<String>, String> {
        let Some(name) = &self.own.name else {
            return Ok(None);
        };
        let data = json!({ "runtime": "browser", "name": name });
        let named = json!({ "function_id": "engine::workers::register", "data": data });
        self.invoke(named).await.map(Some)
    }

    async fn invoke(&mut self, mut call: Value) -> Result<String, String> {
        let id = Uuid::new_v4().to_string();
        call["type"] = json!("invokefunction");
        call["invocation_id"] = json!(id);
        let sent = self.socket.send(Message::Text(call.to_string().into()));
        sent.await.map_err(text)?;
        Ok(id)
    }

    /// Reads until each of `calls` has its answer. The only other call is the one with the name.
    async fn answers(&mut self, calls: &mut Calls) -> Result<(), String> {
        while !calls.open.is_empty() {
            let mut answer = self.read("invocationresult").await?;
            let error = answer["error"].take();
            let open = calls.open.iter();
            let Some(place) = { open }.position(|(_, id)| answer["invocation_id"] == **id) else {
                match error.is_null() {
                    true => continue,
                    false => return Err(REFUSED.into()),
                }
            };
            let (at, _) = calls.open.remove(place);
            if !error.is_null() {
                calls.answer = Err(Error::Remote {
                    code: text_of(&error["code"]),
                    message: text_of(&error["message"]),
                    stacktrace: None,
                    details: None,
                });
            } else if at > 0 {
                self.others.push(answer["result"].take());
            } else if calls.answer.is_ok() {
                calls.answer = Ok(answer["result"].take());
            }
        }
        Ok(())
    }

    /// The next message of the type `kind`. It can stop at each `await`: no message is lost.
    async fn read(&mut self, kind: &str) -> Result<Value, String> {
        const LOST: &str = "the loss of its connection";
        loop {
            let message = self.socket.next().await.and_then(Result::ok);
            let message = match message.ok_or(LOST)? {
                Message::Text(text) => text,
                Message::Close(_) => return Err(LOST.into()),
                _ => continue,
            };
            let message: Value = serde_json::from_str(&message).map_err(text)?;
            match message["type"].as_str() {
                Some("registrationrejected") => return Err(REFUSED.into()),
                Some(of) if of == kind => return Ok(message),
                _ => {}
            }
        }
    }

    /// Closes it, and waits until its name is free: the next case can have the same one.
    pub async fn close(&mut self, stack: &Stack) {
        // The engine can be the one that closed it.
        let _ = self.socket.close(None).await;
        let Some(name) = &self.own.name else {
            return;
        };
        let end = Instant::now() + ACTIVE;
        while Instant::now() < end {
            let info = stack.call("engine::workers::info", json!({ "name": name }), ACTIVE);
            match info.await {
                Ok(info) if info["worker"]["id"] == *self.id => {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                _ => return,
            }
        }
    }
}

fn text(error: impl std::fmt::Display) -> String {
    error.to_string()
}

fn text_of(value: &Value) -> String {
    value.as_str().unwrap_or_default().to_string()
}
