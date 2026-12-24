// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! Who calls the function of a case: the check itself, or an observer of the check, `"caller":
//! { "observer": {} }`. A function can do something else for an observer: its call has an
//! activation, and no worker as its caller.
//!
//! ```text
//! the check has SOURCE ── a call through its observer of SOURCE ─► the engine ─► the function
//!                      ◄── the answer of the function ────────────────┘
//! ```

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use iii_sdk::protocol::CallRequest;
use iii_sdk::{
    Error, IIIClient, ObserveRejection, Observer, ObserverHandle, ObserverOptions, RegisterFunction,
};
use serde_json::Value;

use super::error::FxError;
use super::json::Json;
use super::own;
use super::run::{CallFrom, Case};
use super::stack::{CallsReader, Stack};

/// The function of the check that its observers observe. No worker may call or register it.
pub const SOURCE: &str = "iii-fx-check::source";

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
