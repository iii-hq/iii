// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! `engine::fx::call`: a call with limits that its caller puts on it.
//!
//! The router takes it apart, so what runs is the call that it names, in every respect as the
//! caller would have made it: its namespace, its record, what its handler sees as its caller. The
//! limits come on top of what the caller is under, and hold for each call that comes from it.
//!
//! It is a function and no field of a call, so each SDK has it, and an engine that does not know it
//! answers that, where one that does not know a field would run the call without limits.

use std::borrow::Cow;

use iii_fx_policy::NamedEffectSet;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::Value;

use super::{
    Engine,
    fx_check::{asked_scope, effect_sets_schema, silent},
};
use crate::{
    fx::context::FxPath,
    protocol::{DEFAULT_NAMESPACE, ErrorBody, Message},
    worker_connections::WorkerConnection,
};

pub(crate) const FX_CALL: &str = "engine::fx::call";

#[derive(Debug, Deserialize, JsonSchema)]
pub(crate) struct FxCallInput {
    /// The function to call. `engine::fx::call` itself is one: then the limits of both hold.
    function_id: String,
    /// Its namespace. Omitted means `default`.
    #[serde(default)]
    namespace: Option<String>,
    /// The input of the function.
    #[serde(default)]
    payload: Value,
    /// What the call may do, itself and through every function it leads to: anything that is in
    /// one of these effect sets, and that the caller itself may do. Refused with `FX_DENIED`
    /// otherwise, before anything runs.
    #[schemars(schema_with = "effect_sets_schema")]
    allowed_effects: Vec<NamedEffectSet>,
}

/// How many limits one call has at most.
const MOST_LIMITS: usize = 16;

/// A call, and the limits on it.
type Limited = (Message, Vec<Vec<NamedEffectSet>>);

/// The call that `call` of [`FX_CALL`] stands for, and the limits on it, all of which hold. `None`:
/// it is another call.
pub(super) fn taken_apart(call: &Message) -> Option<Result<Limited, ErrorBody>> {
    let Message::InvokeFunction {
        function_id,
        namespace,
        data,
        activation: None,
        ..
    } = call
    else {
        return None;
    };
    if !is_fx_call(namespace.as_deref(), function_id) {
        return None;
    }
    let mut limits = Vec::new();
    let mut data = Cow::Borrowed(data);
    loop {
        let input = match FxCallInput::deserialize(data.as_ref()) {
            Ok(input) => input,
            Err(error) => return Some(Err(invalid(error.to_string()))),
        };
        limits.push(input.allowed_effects);
        if !is_fx_call(input.namespace.as_deref(), &input.function_id) {
            let mut inner = call.clone();
            if let Message::InvokeFunction {
                function_id,
                namespace,
                data,
                ..
            } = &mut inner
            {
                *function_id = input.function_id;
                *namespace = input.namespace;
                *data = input.payload;
            }
            return Some(Ok((inner, limits)));
        }
        if limits.len() == MOST_LIMITS {
            return Some(Err(invalid(format!(
                "a call has at most {MOST_LIMITS} limits"
            ))));
        }
        data = Cow::Owned(input.payload);
    }
}

fn is_fx_call(namespace: Option<&str>, function_id: &str) -> bool {
    function_id == FX_CALL && namespace.unwrap_or(DEFAULT_NAMESPACE) == DEFAULT_NAMESPACE
}

pub(crate) fn invalid(message: impl Into<String>) -> ErrorBody {
    ErrorBody::new("INVALID_ARGUMENTS", message)
}

impl Engine {
    /// `path` with the `limits` that `worker` puts on a call. Refused as `engine::fx::check`
    /// with them refuses it: also when it reaches a function of the engine itself that says
    /// nothing of its effects, which no later check sees.
    pub(super) fn asked_fx_path(
        &self,
        worker: &WorkerConnection,
        mut path: Option<FxPath>,
        limits: &[Vec<NamedEffectSet>],
        namespace: Option<&str>,
        function_id: &str,
        payload: &Value,
    ) -> Result<Option<FxPath>, ErrorBody> {
        let name = self.worker_registry.get_worker_name(&worker.id);
        for sets in limits {
            let scope = asked_scope(name.as_deref(), sets.clone())?;
            path = FxPath::with_worker(path, Some(&scope));
        }
        let session = worker
            .session
            .as_deref()
            .map(|session| (worker.id, session));
        let (_, hosted) = self.fx_reach(session, namespace, function_id, payload)?;
        match silent(&hosted) {
            Some(refused) => Err(refused),
            None => Ok(path),
        }
    }
}
