// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

#[cfg(test)]
mod transport_tests;

use std::fmt;

use iii_fx_policy::{NamedTier, Origin};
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

use super::{Engine, Session, fx_graph::RouteInput, stamp_invocation_input};
use crate::{
    fx::context::FxPath,
    observer::InvocationCtx,
    protocol::{DEFAULT_NAMESPACE, ErrorBody},
};

pub(crate) const FX_CHECK: &str = "engine::fx::check";
const MAX_FX_CHECK_CALLS: usize = 256;

/// Whether a call is a question about the caller's own scope (`engine::fx::check` or
/// `engine::fx::find`): it gets the path of the caller as it is, and it is no call edge.
pub(crate) fn is_fx_check(namespace: &str, function_id: &str) -> bool {
    namespace == DEFAULT_NAMESPACE
        && (function_id == FX_CHECK || function_id == super::fx_find::FX_FIND)
}

#[derive(Deserialize, JsonSchema)]
pub(crate) struct FxCheckInput {
    /// Ordinary direct calls to check in the given order. Omit or send an empty list to see only the held scopes.
    #[serde(default, deserialize_with = "deserialize_calls")]
    #[schemars(length(max = "MAX_FX_CHECK_CALLS"))]
    calls: Vec<FxCheckCall>,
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
    /// Held scopes, from outermost to innermost. Tiers add grants within a scope; the scopes intersect.
    scopes: Vec<FxCheckScope>,
    decisions: Vec<FxCheckDecision>,
}

#[derive(Serialize, JsonSchema)]
struct FxCheckScope {
    #[schemars(schema_with = "origin_schema")]
    origin: Origin,
    #[schemars(schema_with = "tiers_schema")]
    tiers: Vec<NamedTier>,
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
        ("minProperties", json!(1)),
        ("maxProperties", json!(1)),
        ("additionalProperties", json!(false)),
        (
            "properties",
            json!({
                "worker": {"type": "string"}, "session": {"type": "string"},
                "entry_point": {"type": "string"}, "bound": {"type": "string"}
            }),
        ),
    ])
}

fn tiers_schema(_: &mut SchemaGenerator) -> Schema {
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
}

impl Engine {
    /// The decision that a direct call of `function_id` from the caller `ctx` would get now,
    /// with no payload: the one of `engine::fx::check`.
    pub(crate) fn fx_preview(
        &self,
        ctx: Option<&InvocationCtx>,
        session: Option<&Session>,
        namespace: &str,
        function_id: &str,
    ) -> Result<(), ErrorBody> {
        let caller = ctx.and_then(|ctx| ctx.connection_id());
        let delivered = ctx.and_then(|ctx| ctx.fx_delivery()).map(|fx| fx.path());
        let own = delivered.is_none().then(|| {
            let scope = caller.and_then(|id| self.worker_registry.fx_scope(&id).flatten());
            FxPath::with_worker(None, scope.as_deref())
        });
        self.preview_fx_route(
            caller.zip(session),
            caller,
            Some(namespace),
            function_id,
            delivered.or(own.flatten().as_ref()),
            json!({}),
        )
    }

    pub(crate) fn fx_check(&self, input: FxCheckInput, session: Option<&Session>) -> FxCheckOutput {
        let ctx = InvocationCtx::current();
        let caller = ctx.as_ref().and_then(|ctx| ctx.connection_id());
        // The FX router delivers this built-in with the path it received, unextended.
        // Only use the live connection's worker tier if there was no dispatch path.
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
        let scopes = path
            .into_iter()
            .flat_map(|path| path.as_ref())
            .map(|scope| FxCheckScope {
                origin: scope.origin().clone(),
                tiers: scope.tiers().to_vec(),
            })
            .collect();
        let decisions = input
            .calls
            .into_iter()
            .map(|call| {
                let function_id = call.function_id;
                let error = self
                    .preview_fx_route(
                        caller.zip(session),
                        caller,
                        call.namespace.as_deref(),
                        &function_id,
                        path,
                        call.payload,
                    )
                    .err();
                FxCheckDecision {
                    function_id,
                    namespace: call
                        .namespace
                        .unwrap_or_else(|| DEFAULT_NAMESPACE.to_owned()),
                    allowed: error.is_none(),
                    error,
                }
            })
            .collect();
        FxCheckOutput { scopes, decisions }
    }

    fn preview_fx_route(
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
            )?;
            if let Some(middleware) =
                self.invoke_middleware(session, namespace, function_id, caller)
            {
                if self.middleware_refuses_fx_route(namespace, function_id, path) {
                    return Err(super::restricted_middleware_refusal());
                }
                let handler = self.internal_function_handler(namespace, middleware)?;
                self.observers.route(namespace, middleware, None)?;
                if self.fx_graphs.has_policy() {
                    let envelope =
                        super::middleware_input(namespace, function_id, &payload, None, session);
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
                stamp_invocation_input(&mut payload, caller);
            }
            self.fx_graphs.check_route(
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
