// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! Observe is a read of the source worker and a prospective call of the target.
//! Normal event deliveries start a new tree under the current creator's limit;
//! a host explicitly calling through an observer cannot clear an inherited limit.

#[cfg(test)]
mod tests;

use std::sync::Arc;

use iii_fx_policy::{EarnedGrade, FunctionId, Name, ScopeLimit};
use serde_json::{Map, json};
use uuid::Uuid;

use super::{Deps, FnKey, Observer, ObserverRegistry};
use crate::{
    engine::fx_graph::RouteEvidence, function::HandlerFn, fx::context::FxPath, protocol::ErrorBody,
    worker_connections::WorkerConnection,
};

pub(super) type CheckedObserverRoute = (Arc<HandlerFn>, FxPath);

/// Evidence captured from the producing handler or authenticated reporting socket, not from
/// `Caller` or a lookup during evaluation/delivery. Keep only the facts the read check needs,
/// not the entire graph snapshot (which can outlive a registration in either queue).
#[derive(Default)]
pub(super) enum SourceProvenance {
    #[default]
    Unknown,
    Hosted,
    Worker(Box<WorkerSource>),
}

pub(super) struct WorkerSource {
    owner: Uuid,
    name: Name,
    grade: EarnedGrade,
    graph_version: Box<str>,
}

impl SourceProvenance {
    fn capture(deps: &Deps, source: &FnKey, handler: &Arc<HandlerFn>) -> Self {
        match deps.fx.route_evidence(&source.0, &source.1, handler) {
            Some(RouteEvidence::Hosted) => Self::Hosted,
            Some(RouteEvidence::Worker { owner, snapshot }) => {
                let owner_id = owner.to_string();
                let Ok(source_id) = FunctionId::new(&source.1) else {
                    return Self::Unknown;
                };
                let Some(view) = snapshot
                    .function(&source_id)
                    .filter(|view| view.live && view.owner == owner_id)
                else {
                    return Self::Unknown;
                };
                let Ok(name) = deps
                    .workers
                    .get_worker_name(&owner)
                    .and_then(|label| Name::new(&label).ok())
                    .map_or_else(|| Name::new(&owner_id), Ok)
                else {
                    return Self::Unknown;
                };
                Self::Worker(Box::new(WorkerSource {
                    owner,
                    name,
                    grade: view.hop.effective_grade(),
                    graph_version: snapshot.version().into(),
                }))
            }
            None => Self::Unknown,
        }
    }

    pub(super) fn heap_bytes(&self) -> usize {
        match self {
            Self::Worker(source) => {
                std::mem::size_of::<WorkerSource>()
                    + source.name.as_str().len()
                    + source.graph_version.len()
            }
            Self::Hosted | Self::Unknown => 0,
        }
    }

    pub(super) fn for_worker(self, producer: Uuid) -> Self {
        match &self {
            Self::Worker(source) if source.owner == producer => self,
            _ => Self::Unknown,
        }
    }

    fn check_read(&self, source: &FnKey, scope: &ScopeLimit) -> Result<(), ErrorBody> {
        let WorkerSource {
            name,
            grade,
            graph_version,
            ..
        } = match self {
            Self::Unknown => return Err(missing_evidence(source)),
            Self::Hosted => return Ok(()),
            Self::Worker(worker) => worker.as_ref(),
        };
        if scope
            .tiers()
            .iter()
            .any(|tier| tier.limit().covers_worker_read(name))
        {
            return Ok(());
        }
        let tier = scope
            .tiers()
            .first()
            .ok_or_else(|| missing_evidence(source))?;
        let message = format!(
            "Observing {} requires read access to worker {name}",
            source.1
        );
        let details = Map::from_iter([
            ("function_id".into(), json!(source.1)),
            ("tier".into(), json!(tier.name())),
            ("tier_from".into(), json!(scope.origin())),
            ("grade_required".into(), json!(tier.grade())),
            ("grade_found".into(), json!(grade)),
            ("missing_text".into(), json!(message)),
            ("path".into(), json!([source.1])),
            (
                "change".into(),
                json!(format!(
                    "Observe a source you can read, or grant read access to {name} if intended."
                )),
            ),
            ("graph_version".into(), json!(graph_version)),
        ]);
        Err(ErrorBody::new("FX_DENIED", message).with_details(details))
    }
}

impl ObserverRegistry {
    pub(super) fn resolved_source(
        &self,
        source: &FnKey,
        handler: &Arc<HandlerFn>,
    ) -> SourceProvenance {
        self.deps
            .get()
            .filter(|deps| deps.workers.has_fx_scope())
            .map_or(SourceProvenance::Unknown, |deps| {
                SourceProvenance::capture(deps, source, handler)
            })
    }

    pub(super) fn current_source(&self, source: &FnKey) -> SourceProvenance {
        let Some(deps) = self.deps.get().filter(|deps| deps.workers.has_fx_scope()) else {
            return SourceProvenance::Unknown;
        };
        deps.functions
            .get_handler(&source.0, &source.1)
            .map_or(SourceProvenance::Unknown, |handler| {
                SourceProvenance::capture(deps, source, &handler)
            })
    }

    pub(super) fn check_fx_creation(
        &self,
        worker: &WorkerConnection,
        source: &FnKey,
        target: &FnKey,
    ) -> Result<(), ErrorBody> {
        // The Observe frame does not carry a continuation. Do not allow a
        // restricted delivery to install unrestricted work for later.
        if !worker.fx_bindings.unused() {
            worker.fx_bindings.resolve(None, "")?;
        }
        let scope = worker.fx_scope.current.load();
        let Some(scope) = scope.as_deref() else {
            return Ok(());
        };
        let deps = self.deps.get().ok_or_else(|| missing_evidence(source))?;
        // An absent endpoint is pending, not denied. An available endpoint with
        // missing evidence or a denial is not pending, even if the other is absent.
        if let Some(handler) = deps.functions.get_handler(&source.0, &source.1) {
            SourceProvenance::capture(deps, source, &handler).check_read(source, scope)?;
        }
        if let Some(handler) = deps.functions.get_handler(&target.0, &target.1) {
            deps.fx
                .check_route(&target.0, &target.1, &handler, &FxPath::root(scope))?;
        }
        Ok(())
    }

    fn fx_observer_scope(
        &self,
        deps: &Deps,
        observer: &Observer,
    ) -> Result<Option<Arc<ScopeLimit>>, ErrorBody> {
        if observer.is_engine_owned() || !deps.workers.has_fx_scope() {
            return Ok(None);
        }
        deps.workers
            .fx_scope(&observer.observing_connection())
            .ok_or_else(|| {
                ErrorBody::new(
                    "FX_DENIED",
                    "The observer's creating connection is no longer live",
                )
            })
    }

    /// Check an event before it can consume a fire or enter the activation queue,
    /// and again against the exact handler the activation will dispatch to.
    pub(super) fn check_fx_activation(
        &self,
        deps: &Deps,
        observer: &Observer,
        source: &SourceProvenance,
        target_handler: Option<&Arc<HandlerFn>>,
    ) -> Result<Option<FxPath>, ErrorBody> {
        let Some(scope) = self.fx_observer_scope(deps, observer)? else {
            return Ok(None);
        };
        source.check_read(&observer.function, &scope)?;
        let target = &*observer.target;
        let resolved;
        let handler = if let Some(handler) = target_handler {
            handler
        } else {
            resolved = deps
                .functions
                .get_handler(&target.0, &target.1)
                .ok_or_else(|| missing_evidence(target))?;
            &resolved
        };
        deps.fx
            .check_route(&target.0, &target.1, handler, &FxPath::root(&scope))
            .map(Some)
    }

    /// Resolve and check before the explicit call consumes a fire or a slot.
    /// Keep the exact handler that was checked through dispatch.
    pub(super) fn prepare_fx_observer_call(
        &self,
        observer: &Observer,
        producer: Uuid,
        parent: Option<FxPath>,
    ) -> Result<Option<CheckedObserverRoute>, ErrorBody> {
        let Some(deps) = self.deps.get() else {
            return if parent.is_some() {
                Err(missing_evidence(&observer.target))
            } else {
                Ok(None)
            };
        };
        let scope = self.fx_observer_scope(deps, observer)?;
        if let Some(scope) = &scope {
            self.current_source(&observer.function)
                .for_worker(producer)
                .check_read(&observer.function, scope)?;
        }
        let Some(path) = FxPath::with_worker(parent, scope.as_deref()) else {
            return Ok(None);
        };
        let target = &*observer.target;
        self.route(
            &target.0,
            &target.1,
            (!observer.is_engine_owned()).then(|| observer.observing_connection()),
        )?;
        let handler = deps
            .functions
            .get_handler(&target.0, &target.1)
            .ok_or_else(|| missing_evidence(target))?;
        let path = deps.fx.check_route(&target.0, &target.1, &handler, &path)?;
        Ok(Some((handler, path)))
    }
}

fn missing_evidence(key: &FnKey) -> ErrorBody {
    ErrorBody::new(
        "FX_DENIED",
        format!(
            "No current FX policy evidence for {} in namespace {}",
            key.1, key.0
        ),
    )
}
