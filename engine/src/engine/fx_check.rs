// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

#[cfg(test)]
mod transport_tests;

use std::fmt;

use iii_fx_policy::{CallSummary, FunctionId, Name, NamedEffectSet, Origin, ScopeLimit};
use schemars::{
    JsonSchema,
    r#gen::SchemaGenerator,
    schema::{Schema, SchemaObject},
};
use serde::{
    Deserialize, Deserializer, Serialize,
    de::{self, IgnoredAny, SeqAccess, Visitor},
};
use serde_json::{Value, json};
use uuid::Uuid;

use super::{
    Engine, Session,
    fx_graph::RouteInput,
    fx_needs::{Found, Touch},
};
use crate::{
    fx::context::FxPath,
    observer::InvocationCtx,
    protocol::{DEFAULT_NAMESPACE, ErrorBody},
    worker_connections::WorkerConnection,
};

pub(crate) const FX_CHECK: &str = "engine::fx::check";
const MAX_FX_CHECK_CALLS: usize = 256;

pub(crate) fn is_fx_check(namespace: &str, function_id: &str) -> bool {
    namespace == DEFAULT_NAMESPACE && function_id == FX_CHECK
}

#[derive(Deserialize, JsonSchema)]
pub(crate) struct FxCheckInput {
    /// Ordinary direct calls to check in the given order. Omit or send an empty list to see only the held scopes.
    #[serde(default, deserialize_with = "deserialize_calls")]
    #[schemars(length(max = "MAX_FX_CHECK_CALLS"))]
    calls: Vec<FxCheckCall>,
    /// Check the calls against these effect sets too, as if the caller ran with them. A function
    /// that the engine serves itself does not say what it touches, so here it is not allowed.
    #[serde(default)]
    #[schemars(schema_with = "effect_sets_schema")]
    allowed_effects: Option<Vec<NamedEffectSet>>,
    /// Say what each call can touch.
    #[serde(default)]
    touches: bool,
}

fn deserialize_calls<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Vec<FxCheckCall>, D::Error> {
    struct CallsVisitor;

    impl<'de> Visitor<'de> for CallsVisitor {
        type Value = Vec<FxCheckCall>;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("a sequence")
        }

        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
            let too_many_calls = || {
                de::Error::custom(format_args!(
                    "calls must contain at most {MAX_FX_CHECK_CALLS} entries; split the request into smaller batches"
                ))
            };
            // The engine deserializes from a JSON Value, which supplies the exact length.
            let len = seq.size_hint().unwrap_or_default();
            if len > MAX_FX_CHECK_CALLS {
                return Err(too_many_calls());
            }

            let mut calls = Vec::with_capacity(len);
            for _ in 0..MAX_FX_CHECK_CALLS {
                let Some(call) = seq.next_element()? else {
                    return Ok(calls);
                };
                calls.push(call);
            }
            // A streaming deserializer may not know the length. Check for one
            // extra element without parsing it as a call.
            if seq.next_element::<IgnoredAny>()?.is_some() {
                return Err(too_many_calls());
            }
            Ok(calls)
        }
    }

    deserializer.deserialize_seq(CallsVisitor)
}

/// The origin of the effect sets that an input brings along.
const ASKED: &str = "asked";

/// The effect sets that `by` puts on a call of its own.
fn asked_scope(by: Option<&str>, sets: Vec<NamedEffectSet>) -> Result<ScopeLimit, ErrorBody> {
    by.and_then(|by| Name::new(by).ok())
        .map_or_else(|| Name::new(ASKED), Ok)
        .and_then(|worker| ScopeLimit::new(Origin { worker }, sets))
        .map_err(|error| ErrorBody::new("INVALID_ARGUMENTS", error.to_string()))
}

fn says_nothing(id: &FunctionId) -> ErrorBody {
    ErrorBody::new(
        "FX_DENIED",
        format!("The engine serves {id} itself, and nobody says what it touches"),
    )
}

#[derive(Deserialize, JsonSchema)]
struct FxCheckCall {
    function_id: String,
    /// Exact target namespace. Omit to check in `default`, as for a routed call.
    namespace: Option<String>,
    /// The actual input to check for marked function references. Omitted means JSON null.
    #[serde(default)]
    payload: Value,
}

#[derive(Serialize, JsonSchema)]
pub(crate) struct FxCheckOutput {
    /// Held scopes, from outermost to innermost. Effect sets add grants within a scope; the scopes intersect.
    scopes: Vec<FxCheckScope>,
    decisions: Vec<FxCheckDecision>,
}

#[derive(Serialize, JsonSchema)]
struct FxCheckScope {
    #[schemars(schema_with = "origin_schema")]
    origin: Origin,
    #[schemars(schema_with = "effect_sets_schema")]
    allowed_effects: Vec<NamedEffectSet>,
}

// Wire schema for the shared policy's serialized types; the engine uses the
// shared types themselves for serialization rather than mapping policy data.
fn schema_keywords<const N: usize>(keywords: [(&str, Value); N]) -> Schema {
    Schema::Object(SchemaObject {
        extensions: keywords
            .into_iter()
            .map(|(key, value)| (key.into(), value))
            .collect(),
        ..SchemaObject::default()
    })
}

fn origin_schema(_: &mut SchemaGenerator) -> Schema {
    schema_keywords([
        ("type", json!("object")),
        ("additionalProperties", json!(false)),
        ("required", json!(["worker"])),
        ("properties", json!({"worker": {"type": "string"}})),
    ])
}

pub(super) fn effect_sets_schema(_: &mut SchemaGenerator) -> Schema {
    let grant = json!({"oneOf": [{"const": "all"}, {"type": "array", "items": {"type": "string"}, "uniqueItems": true}]});
    schema_keywords([
        ("type", json!("array")),
        ("minItems", json!(1)),
        (
            "items",
            json!({"type": "object", "additionalProperties": false,
                "required": ["name", "grade", "effects"],
                "properties": {
                    "name": {"type": "string"},
                    "grade": {"enum": ["self-declared", "declared", "confirmed", "enforced", "proven"]},
                    "effects": {"type": "object", "additionalProperties": false, "properties": {
                        "read": grant,
                        "write": grant,
                        "delete": grant,
                        "connects": grant,
                        "io": {"const": true}
                    }},
                    "unknown": grant
                }
            }),
        ),
    ])
}

#[derive(Serialize, JsonSchema)]
struct FxCheckDecision {
    function_id: String,
    namespace: String,
    /// The route passed the checks possible without dispatching. This is not an authorization token.
    allowed: bool,
    /// The ordinary routed error, or `route_undetermined` when middleware must run to decide.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(with = "ErrorBody")]
    error: Option<ErrorBody>,
    /// What the call can touch, itself and through others. Only with `touches: true`, and for a
    /// function that is there.
    #[serde(skip_serializing_if = "Option::is_none")]
    touches: Option<Vec<Touch>>,
}

impl Engine {
    pub(crate) fn fx_check(
        &self,
        input: FxCheckInput,
        session: Option<&Session>,
    ) -> Result<FxCheckOutput, ErrorBody> {
        let ctx = InvocationCtx::current();
        let caller = ctx.as_ref().and_then(|ctx| ctx.connection_id());
        // The FX router delivers this built-in with the path it received, unextended.
        // Only use the live connection's worker effect set if there was no dispatch path.
        let fallback = || {
            FxPath::with_worker(
                None,
                caller
                    .and_then(|id| self.worker_registry.fx_scope(&id).flatten())
                    .as_deref(),
            )
        };
        let path = ctx
            .as_ref()
            .and_then(|ctx| ctx.fx_delivery())
            .map(|fx| fx.path());
        let fallback_path = path.is_none().then(fallback).flatten();
        let path = path.or(fallback_path.as_ref());
        let strict = input.allowed_effects.is_some();
        let asked = match input.allowed_effects {
            Some(sets) => FxPath::with_worker(path.cloned(), Some(&asked_scope(None, sets)?)),
            None => None,
        };
        let path = asked.as_ref().or(path);
        let scopes = path
            .into_iter()
            .flat_map(|path| path.as_ref())
            .map(|scope| FxCheckScope {
                origin: scope.origin().clone(),
                allowed_effects: scope.allowed_effects().to_vec(),
            })
            .collect();
        let decisions = input
            .calls
            .into_iter()
            .map(|call| {
                let function_id = call.function_id;
                let seen = (strict || input.touches).then(|| {
                    self.fx_reach(
                        caller.zip(session),
                        call.namespace.as_deref(),
                        &function_id,
                        &call.payload,
                    )
                });
                let unsaid = match &seen {
                    Some(Ok((_, hosted))) if strict => hosted.first().map(says_nothing),
                    _ => None,
                };
                let touches = match seen {
                    Some(Ok((summary, hosted))) if input.touches => {
                        let mut found = Found::default();
                        if let Some(summary) = summary {
                            found.summary(&summary, None);
                        }
                        for id in &hosted {
                            found.add("unknown", Some(id.as_str()), None);
                        }
                        Some(found.list())
                    }
                    _ => None,
                };
                let error = self
                    .preview_fx_route(
                        caller.zip(session),
                        caller,
                        call.namespace.as_deref(),
                        &function_id,
                        path,
                        call.payload,
                    )
                    .err()
                    .or(unsaid);
                FxCheckDecision {
                    function_id,
                    namespace: call
                        .namespace
                        .unwrap_or_else(|| DEFAULT_NAMESPACE.to_owned()),
                    allowed: error.is_none(),
                    error,
                    touches,
                }
            })
            .collect();
        Ok(FxCheckOutput { scopes, decisions })
    }

    /// The path of a call that `worker` puts `sets` on. Refused as [`fx_check`](Self::fx_check)
    /// with these sets refuses it: also when it reaches a function of the engine itself that
    /// says nothing of its effects, which no later check sees.
    pub(super) fn asked_fx_path(
        &self,
        worker: &WorkerConnection,
        path: Option<FxPath>,
        sets: &[NamedEffectSet],
        namespace: Option<&str>,
        function_id: &str,
        payload: &Value,
    ) -> Result<FxPath, ErrorBody> {
        let name = self.worker_registry.get_worker_name(&worker.id);
        let scope = asked_scope(name.as_deref(), sets.to_vec())?;
        let session = worker
            .session
            .as_deref()
            .map(|session| (worker.id, session));
        let (_, hosted) = self.fx_reach(session, namespace, function_id, payload)?;
        match hosted.first() {
            Some(silent) => Err(says_nothing(silent)),
            None => Ok(FxPath::with_worker(path, Some(&scope)).expect("a scope makes a path")),
        }
    }

    /// See [`FxGraphs::reach`](super::fx_graph::FxGraphs::reach). For a function that the caller
    /// may call.
    fn fx_reach(
        &self,
        session: Option<(Uuid, &Session)>,
        requested_namespace: Option<&str>,
        function_id: &str,
        payload: &Value,
    ) -> Result<(Option<CallSummary>, Vec<FunctionId>), ErrorBody> {
        if let Some((_, session)) = session {
            self.check_invoke_permission(session, requested_namespace, function_id, payload, false)
                .map_err(|refused| refused.error)?;
        }
        let (_, handler) = self.resolve_function_handler(requested_namespace, function_id)?;
        let namespace = requested_namespace.unwrap_or(DEFAULT_NAMESPACE);
        self.fx_graphs
            .reach(namespace, function_id, &handler, payload)
    }

    pub(crate) fn preview_fx_route(
        &self,
        session: Option<(Uuid, &Session)>,
        caller: Option<Uuid>,
        requested_namespace: Option<&str>,
        function_id: &str,
        path: Option<&FxPath>,
        mut payload: Value,
    ) -> Result<(), ErrorBody> {
        let namespace = requested_namespace.unwrap_or(DEFAULT_NAMESPACE);
        if namespace.trim().is_empty() {
            return Err(super::invalid_invoke_namespace());
        }
        if let Some((caller, session)) = session {
            self.check_invoke_permission(
                session,
                requested_namespace,
                function_id,
                &payload,
                false,
            )
            .map_err(|refused| refused.error)?;
            if let Some(middleware) =
                self.invoke_middleware(session, namespace, function_id, caller)
            {
                if path.is_some() {
                    return Err(super::restricted_middleware_refusal());
                }
                let handler = self.internal_function_handler(namespace, middleware)?;
                self.observers.route(namespace, middleware, None)?;
                if self.fx_graphs.has_policy() {
                    let envelope = session.middleware_input(namespace, function_id, payload, &None);
                    self.fx_graphs.check_route(
                        namespace,
                        middleware,
                        &handler,
                        None,
                        RouteInput::Payload(&envelope),
                    )?;
                }
                return Err(ErrorBody::new(
                    "route_undetermined",
                    "Middleware must run to decide this route",
                ));
            }
        }
        let (_, handler) = self.resolve_function_handler(requested_namespace, function_id)?;
        self.observers.route(namespace, function_id, caller)?;
        if path.is_some() || self.fx_graphs.has_policy() {
            if let Some(caller) = caller {
                crate::invocation::caller_stamp::stamp_caller(&mut payload, caller);
            }
            self.route_check(caller, session.map(|(_, session)| session))
                .call(
                    namespace,
                    function_id,
                    &handler,
                    path,
                    RouteInput::Payload(&payload),
                )?;
        }
        Ok(())
    }
}
