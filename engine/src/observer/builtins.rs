// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! `engine::observers::list | get | dispose` (protocol.md §3.6).
//!
//! What a caller may see is gated like an invocation: an observer is visible
//! when the caller's session may invoke the observed function, and for a
//! sealed session (iii fx) only when its own run owns that function now: a row
//! tells about the worker that observes it. Disposing one
//! takes more: the observing worker itself, or an unrestricted caller (one
//! with no RBAC in force: an in-process engine call, or a connection to a
//! worker manager without an `rbac` section, which is trusted with every
//! function already).

use std::{collections::BTreeMap, sync::Arc};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{ObserverRegistry, lifecycle::Observer};
use crate::{
    engine::Engine,
    protocol::{ErrorBody, observe_codes},
    workers::worker::rbac_session::Session,
};

#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
pub struct ListObserversInput {
    /// Only observers of this function.
    #[serde(default)]
    pub function_id: Option<String>,
    /// Only observers of functions in this namespace.
    #[serde(default)]
    pub namespace: Option<String>,
    /// Only observers created by this worker (its name or its connection id).
    #[serde(default)]
    pub worker: Option<String>,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct ObserverIdInput {
    /// The observer id.
    pub id: String,
    /// Injected by the engine from the calling worker.
    #[serde(rename = "_caller_worker_id", default)]
    pub caller_worker_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct ObserverTargetInfo {
    pub function_id: String,
    pub namespace: String,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct ObservingWorkerInfo {
    /// The observing connection's id; the nil UUID for an observer the
    /// engine owns.
    pub worker_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub worker_name: Option<String>,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct ReasonInfo {
    pub code: String,
    pub message: String,
}

/// One observer, as `engine::observers::list` and `get` report it. The
/// activation metadata is not included.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct ObserverInfo {
    pub id: String,
    /// The observed function.
    pub function_id: String,
    pub namespace: String,
    pub args: Value,
    /// The observer's filters, normalized.
    pub filters: Value,
    pub target: ObserverTargetInfo,
    pub capture: Vec<String>,
    /// The outcomes the observer fires on: `success`, `error` or both
    /// (`fires` stays the count of its activations).
    pub fires_on: Vec<String>,
    pub worker: ObservingWorkerInfo,
    pub state: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<ReasonInfo>,
    pub fires: u64,
    /// Dropped events by drop reason; only non-zero counts.
    pub dropped: BTreeMap<String, u64>,
    /// Activations that started and did not complete, by reason (`TIMEOUT`,
    /// `TARGET_UNAVAILABLE`, `TARGET_ERROR`); only non-zero counts.
    pub activation_failures: BTreeMap<String, u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_fires: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_in_ms: Option<u64>,
    pub max_in_flight: u32,
    pub created_at_ms: u64,
}

/// What happens after a function because somebody observes it: one observer, and what its target
/// does. It is not an effect of the function, whose own effects and grade stay as they are.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct ObservedByInfo {
    pub id: String,
    /// The worker that made the observer. Absent for one of the engine.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub worker_name: Option<String>,
    pub state: String,
    /// The outcomes that it fires on: `success`, `error` or both.
    pub fires_on: Vec<String>,
    /// The function that it calls.
    pub target: ObserverTargetInfo,
    /// What the target does. Absent when it says nothing, or when the caller may not see it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub effects: Option<crate::fx::FunctionEffects>,
    /// The grade that counts for the target. Absent when `effects` is absent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub grade: Option<crate::fx::enforced::ShownGrade>,
}

/// The most observers of one function that `engine::functions::info` shows. `observer_count` has
/// the number of all.
const MOST_SHOWN: usize = 32;

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct ObserversListResult {
    pub observers: Vec<ObserverInfo>,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct DisposeObserverResult {
    /// Whether an observer with this id existed and was disposed.
    pub disposed: bool,
}

impl ObserverRegistry {
    fn info(&self, observer: &Observer) -> ObserverInfo {
        let (state, reason) = observer.snapshot_state();
        let observing = observer.observing();
        ObserverInfo {
            id: observer.id_for_worker(),
            function_id: observer.function.1.clone(),
            namespace: observer.function.0.clone(),
            args: observer.args.clone(),
            filters: observer.filter.to_normalized(),
            target: ObserverTargetInfo {
                function_id: observer.target.1.clone(),
                namespace: observer.target.0.clone(),
            },
            capture: observer
                .capture
                .to_list()
                .iter()
                .map(|c| c.to_string())
                .collect(),
            fires_on: super::host_view::fires(observer.capture)
                .into_iter()
                .map(str::to_string)
                .collect(),
            worker: ObservingWorkerInfo {
                worker_id: observing.connection.to_string(),
                worker_name: observing.worker_name.as_deref().map(str::to_string),
            },
            state: state.to_string(),
            reason: reason.map(|r| ReasonInfo {
                code: r.code,
                message: r.message,
            }),
            fires: observer.fires(),
            dropped: observer.drop_snapshot(),
            activation_failures: observer.failure_snapshot(),
            max_fires: observer.policy.max_fires,
            expires_in_ms: observer.policy.expires_in_ms,
            max_in_flight: observer.policy.max_in_flight,
            created_at_ms: observer.created_at_ms,
        }
    }

    fn visible(engine: &Engine, session: Option<&Arc<Session>>, observer: &Observer) -> bool {
        let (namespace, function_id) = (&observer.function.0, &observer.function.1);
        session.is_none_or(|session| {
            session
                .fx_seal
                .as_ref()
                .is_none_or(|bond| engine.sealed_owns_function(bond, namespace, function_id))
                && engine.is_function_allowed(session, Some(namespace), function_id)
        })
    }

    /// The observers of a function that the caller may see, the oldest first, each with what its
    /// target does.
    pub fn observed_by(
        &self,
        engine: &Engine,
        session: Option<&Session>,
        namespace: &str,
        function_id: &str,
    ) -> Vec<ObservedByInfo> {
        let entry = self.function_entry(&(namespace.to_string(), function_id.to_string()));
        let mut observers = entry.map(|entry| entry.observers()).unwrap_or_default();
        observers.sort_by_key(|o| (o.created_at_ms, o.id_for_worker()));
        observers.truncate(MOST_SHOWN);
        let sees = |namespace: &str, function_id: &str| {
            session.is_none_or(|session| {
                let seal = session.fx_seal.as_ref();
                seal.is_none_or(|bond| engine.sealed_owns_function(bond, namespace, function_id))
                    && engine.is_function_allowed(session, Some(namespace), function_id)
            })
        };
        if !sees(namespace, function_id) {
            return Vec::new();
        }
        let shown = observers.into_iter().map(|observer| {
            let info = self.info(&observer);
            let ObserverTargetInfo {
                function_id,
                namespace,
            } = &info.target;
            let target = sees(namespace, function_id)
                .then(|| engine.functions.get(namespace, function_id))
                .flatten();
            ObservedByInfo {
                effects: target.as_ref().and_then(|f| f.effects.as_deref().cloned()),
                grade: target.and_then(|f| engine.fx_info_grade(namespace, function_id, &f)),
                id: info.id,
                worker_name: info.worker.worker_name,
                state: info.state,
                fires_on: info.fires_on,
                target: info.target.clone(),
            }
        });
        shown.collect()
    }

    /// `engine::observers::list`.
    pub fn list_infos(
        &self,
        engine: &Engine,
        session: Option<&Arc<Session>>,
        input: &ListObserversInput,
    ) -> ObserversListResult {
        let mut observers: Vec<ObserverInfo> = self
            .observers()
            .iter()
            .filter(|o| {
                input
                    .function_id
                    .as_ref()
                    .is_none_or(|f| *f == o.function.1)
            })
            .filter(|o| input.namespace.as_ref().is_none_or(|n| *n == o.function.0))
            .filter(|o| {
                input.worker.as_ref().is_none_or(|w| {
                    let observing = o.observing();
                    observing.connection.to_string() == *w
                        || observing.worker_name.as_deref() == Some(w.as_str())
                })
            })
            .filter(|o| Self::visible(engine, session, o))
            .map(|o| self.info(o))
            .collect();
        observers.sort_by(|a, b| (a.created_at_ms, &a.id).cmp(&(b.created_at_ms, &b.id)));
        ObserversListResult { observers }
    }

    /// `engine::observers::get`. An observer the caller may not see does not
    /// exist for it.
    pub fn get_info(
        &self,
        engine: &Engine,
        session: Option<&Arc<Session>>,
        id: &str,
    ) -> Result<ObserverInfo, ErrorBody> {
        self.get(id)
            .filter(|o| Self::visible(engine, session, o))
            .map(|o| self.info(&o))
            .ok_or_else(|| not_found(id))
    }

    /// `engine::observers::dispose`: by the observing worker (whatever it may
    /// see of the observed function now), or by an unrestricted caller.
    pub fn dispose_by_caller(
        &self,
        engine: &Engine,
        session: Option<&Arc<Session>>,
        input: &ObserverIdInput,
    ) -> Result<DisposeObserverResult, ErrorBody> {
        let Some(observer) = self.get(&input.id) else {
            return Err(not_found(&input.id));
        };
        // On a mesh that enforces identity, only the user, or a worker with no limits, ends the
        // observer of another.
        let limited = engine.identities.is_enforced()
            && session.is_some_and(|session| match &session.standing {
                crate::identity::Standing::Worker(identity) => identity.is_limited(),
                standing => standing.is_stranger(),
            });
        let unrestricted = session.is_none_or(|s| s.config.rbac.is_none()) && !limited;
        let is_observing_worker = input
            .caller_worker_id
            .as_deref()
            .and_then(|id| uuid::Uuid::parse_str(id).ok())
            .is_some_and(|id| id == observer.observing().connection);
        if !is_observing_worker && !Self::visible(engine, session, &observer) {
            return Err(not_found(&input.id));
        }
        if !unrestricted && !is_observing_worker {
            return Err(ErrorBody::new(
                observe_codes::FORBIDDEN,
                format!(
                    "observer `{}` can only be disposed by the worker that created it",
                    input.id
                ),
            ));
        }
        self.dispose(
            &observer,
            observe_codes::UNOBSERVED,
            "disposed through engine::observers::dispose",
        );
        Ok(DisposeObserverResult { disposed: true })
    }
}

fn not_found(id: &str) -> ErrorBody {
    ErrorBody::new(
        observe_codes::OBSERVER_NOT_FOUND,
        format!("no observer `{id}`"),
    )
}
