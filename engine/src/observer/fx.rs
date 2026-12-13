// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! Observe is a read of the source worker and a prospective call of the target.
//! Normal event deliveries start a new tree under the current creator's limit;
//! a host explicitly calling through an observer cannot clear an inherited limit.

use std::sync::Arc;

use iii_fx_policy::{FunctionId, Name, ScopeLimit};
use serde_json::{Map, json};

use super::{Deps, FnKey, Observer, ObserverRegistry};
use crate::{
    engine::fx_graph::RouteEvidence, function::HandlerFn, fx::context::FxPath, protocol::ErrorBody,
    worker_connections::WorkerConnection,
};

pub(super) type CheckedObserverRoute = (Arc<HandlerFn>, FxPath);

impl ObserverRegistry {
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
        let path = FxPath::root(scope);
        check_source(deps, source, scope)?;
        let handler = deps
            .functions
            .get_handler(&target.0, &target.1)
            .ok_or_else(|| missing_evidence(target))?;
        deps.fx.check_route(&target.0, &target.1, &handler, &path)?;
        Ok(())
    }

    pub(super) fn fx_observer_path(
        &self,
        deps: &Deps,
        observer: &Observer,
        parent: Option<FxPath>,
    ) -> Result<Option<FxPath>, ErrorBody> {
        if observer.is_engine_owned() || !deps.workers.has_fx_scope() {
            return Ok(parent);
        }
        let creator = observer.observing_connection();
        let scope = deps.workers.fx_scope(&creator).ok_or_else(|| {
            ErrorBody::new(
                "FX_DENIED",
                "The observer's creating connection is no longer live",
            )
        })?;
        if let Some(scope) = &scope {
            check_source(deps, &observer.function, scope)?;
        }
        Ok(FxPath::with_worker(parent, scope.as_deref()))
    }

    /// Resolve and check before the explicit call consumes a fire or a slot.
    /// Keep the exact handler that was checked through dispatch.
    pub(super) fn prepare_fx_observer_call(
        &self,
        observer: &Observer,
        parent: Option<FxPath>,
    ) -> Result<Option<CheckedObserverRoute>, ErrorBody> {
        let Some(deps) = self.deps.get() else {
            return if parent.is_some() {
                Err(missing_evidence(&observer.target))
            } else {
                Ok(None)
            };
        };
        let Some(path) = self.fx_observer_path(deps, observer, parent)? else {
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

fn check_source(deps: &Deps, source: &FnKey, scope: &ScopeLimit) -> Result<(), ErrorBody> {
    let missing = || missing_evidence(source);
    let handler = deps
        .functions
        .get_handler(&source.0, &source.1)
        .ok_or_else(missing)?;
    let evidence = deps
        .fx
        .route_evidence(&source.0, &source.1, &handler)
        .ok_or_else(missing)?;
    let RouteEvidence::Worker { owner, snapshot } = evidence else {
        return Ok(());
    };
    let owner_id = owner.to_string();
    let owner_name = deps
        .workers
        .get_worker_name(&owner)
        .and_then(|label| Name::new(&label).ok())
        .map_or_else(|| Name::new(&owner_id), Ok)
        .map_err(|_| missing())?;
    let source_id = FunctionId::new(&source.1).map_err(|_| missing())?;
    let view = snapshot
        .function(&source_id)
        .filter(|view| view.live && view.owner == owner_id)
        .ok_or_else(missing)?;
    if scope
        .tiers()
        .iter()
        .any(|tier| tier.limit().covers_worker_read(&owner_name))
    {
        return Ok(());
    }
    let tier = scope.tiers().first().ok_or_else(missing)?;
    let message = format!(
        "Observing {} requires read access to worker {owner_name}",
        source.1
    );
    let details = Map::from_iter([
        ("function_id".into(), json!(source_id)),
        ("tier".into(), json!(tier.name())),
        ("tier_from".into(), json!(scope.origin())),
        ("grade_required".into(), json!(tier.grade())),
        ("grade_found".into(), json!(view.hop.effective_grade())),
        ("missing_text".into(), json!(message)),
        ("path".into(), json!([source.1])),
        (
            "change".into(),
            json!(format!(
                "Observe a source you can read, or grant read access to {owner_name} if intended."
            )),
        ),
        ("graph_version".into(), json!(snapshot.version())),
    ]);
    Err(ErrorBody::new("FX_DENIED", message).with_details(details))
}
