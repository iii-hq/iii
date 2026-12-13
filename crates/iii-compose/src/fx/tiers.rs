// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! Offline entry previews for explicit calls in Compose workers' interfaces.
//! The source function groups the callsites; only its container's tier applies.
//! Neither the source function's effects nor its upstream context are part of the
//! entry check. Copied effects can restrict an entry but do not declare callsites.

mod evidence;
#[cfg(test)]
mod tests;
mod wire;

use std::{collections::BTreeSet, sync::Arc};

use iii_fx_policy::{FunctionId, Name, Origin, ScopeLimit, denial_details, graph::Namespace};
use iii_sdk::RegisterFunction;
use serde_json::{Value, json};

use super::{Place, error::FxError, place_of, target, trust};
use crate::{config::ComposeFile, daemon::Daemon, lockfile, remote::schema_for_value};
use evidence::Evidence;
pub use wire::{
    CallDecision, Decision, Refusal, SourceCalls, TiersRequest, TiersResult, WorkerTiers,
};

/// The Compose function for inspecting tiers and declared calls from local files.
pub const FUNCTION_ID: &str = "fx::tiers";
const DESCRIPTION: &str = "Preview Compose worker tiers and their declared outbound calls using only local files. No workers run, and nothing is installed or written. Offline tier decisions are not live authorization.";
const GRANT_UNION: &str = "Within a worker, grants add per effect; the lowest applicable minimum grade wins. No assigned tiers means no worker-tier restriction.";
const LIMITATIONS: &str = "Decisions describe only the Compose files and recorded interface facts. They do not establish live ownership, hosted routes, RBAC, learned or dynamic calls, upstream scopes, function bounds or FunctionRef. A local interface without a source fingerprint is used as recorded; packages use matching lock entries and installed receipts, not source fingerprint comparison or rehashing of extracted bytes.";

/// Read only local files. `container` filters the report, not the dependency graph.
pub fn inspect(request: &TiersRequest, place: &Place) -> Result<TiersResult, FxError> {
    let file = request
        .file
        .as_deref()
        .filter(|file| !file.trim().is_empty())
        .map(|file| target::resolve_path(file, &place.working))
        .or_else(|| place.compose.clone())
        .ok_or_else(|| FxError::bad("no Compose file; give `file=<path>`"))?;
    let mut compose = target::load_compose(&file)?;
    if let Some(key) = &request.container
        && !compose.containers.contains_key(key)
    {
        return Err(FxError::bad(format!("unknown Compose container '{key}'")));
    }
    let mut warnings = BTreeSet::new();
    if let Err(error) = lockfile::attach(&mut compose) {
        warnings.insert(format!("cannot attach Compose lock: {error}"));
    }
    let namespace = Namespace::new(compose.namespace.as_deref().unwrap_or("default"))
        .map_err(|error| FxError::bad(error.to_string()))?;
    let evidence = Evidence::read(&compose, namespace, &mut warnings)?;
    let mut workers = Vec::new();
    let mut keys: Vec<_> = compose.containers.keys().collect();
    keys.sort_unstable();
    for key in keys {
        if request.container.as_ref().is_some_and(|only| only != key) {
            continue;
        }
        let container = &compose.containers[key];
        let tiers = container.fx.tiers();
        let scope = if tiers.is_empty() {
            Ok(None)
        } else {
            scope_name(&compose, key)
                .and_then(|name| ScopeLimit::new(Origin::Worker(name), tiers.to_vec()))
                .map(Some)
                .map_err(|error| {
                    format!("container '{key}' cannot provide a worker tier scope: {error}")
                })
        };
        if let Err(reason) = &scope {
            warnings.insert(reason.clone());
        }
        let mut sources = Vec::new();
        for (source, targets) in evidence.calls(key) {
            let source_problem = evidence.definition_problem(source);
            let mut calls = Vec::new();
            for target in targets {
                let outcome = match (source_problem.as_deref(), &scope) {
                    (Some(reason), _) => Decision::Unknown {
                        reason: reason.into(),
                    },
                    (_, Err(reason)) => Decision::Unknown {
                        reason: reason.clone(),
                    },
                    (None, Ok(scope)) => decide(&evidence, key, target, scope.as_slice()),
                };
                if let Decision::Unknown { reason } = &outcome {
                    warnings.insert(format!("'{key}' {source} -> {target}: {reason}"));
                }
                calls.push(CallDecision {
                    function_id: target.to_string(),
                    outcome,
                });
            }
            sources.push(SourceCalls {
                source: source.to_string(),
                calls,
            });
        }
        workers.push(WorkerTiers {
            container: key.clone(),
            ceiling: trust::ceiling(container, &compose.fx.trusted_authors).as_str(),
            tiers: tiers.to_vec(),
            sources,
        });
    }
    Ok(TiersResult {
        file: compose.path,
        grant_union: GRANT_UNION,
        limitations: LIMITATIONS,
        workers,
        warnings: warnings.into_iter().collect(),
    })
}

fn scope_name(compose: &ComposeFile, key: &str) -> Result<Name, iii_fx_policy::PolicyError> {
    Name::new(key).or_else(|_| {
        // Hex is injective over the original UTF-8 bytes. A trailing dash cannot
        // collide with another encoded key; skip any real keys in this project.
        let mut label = format!("compose-key-{}", hex::encode(key));
        while compose.containers.contains_key(&label) {
            label.push('-');
        }
        Name::new(&label)
    })
}

fn decide(evidence: &Evidence, key: &str, target: &FunctionId, scopes: &[ScopeLimit]) -> Decision {
    if let Some(reason) = evidence.entry_problem(target) {
        return Decision::Unknown { reason };
    }
    let Some(view) = evidence.snapshot.function(target) else {
        return Decision::Unknown {
            reason: format!("no local graph entry for '{target}'"),
        };
    };
    match view.evaluate_entry(scopes) {
        Ok(()) => Decision::Allowed,
        Err(denial) => {
            // This is a fresh entry. The declaring function is shown separately,
            // not fabricated as an already-authorized hop in the diagnostic path.
            let mut details = denial_details(
                &denial,
                view.entry.effective_grade(),
                &[target.to_string()],
                None,
            );
            let mut message = details
                .get("missing_text")
                .and_then(Value::as_str)
                .unwrap_or("call refused by the worker tier")
                .to_owned();
            if let Origin::Worker(label) = &denial.origin
                && label.as_str() != key
            {
                message.push_str(&format!(
                    " The offline scope label {label} represents Compose container {key:?}."
                ));
                details.insert("missing_text".into(), Value::from(message.clone()));
            }
            Decision::Denied {
                error: Refusal {
                    code: "FX_DENIED",
                    message,
                    details,
                },
            }
        }
    }
}

/// Register the read-only inspector with the Compose daemon.
pub fn register(daemon: &Arc<Daemon>) {
    let shared = Arc::clone(daemon);
    let mut registration = RegisterFunction::new_async(move |request: TiersRequest| {
        let daemon = Arc::clone(&shared);
        async move { handle(daemon, request).await }
    })
    .description(DESCRIPTION)
    .metadata(json!({"idempotent": true, "default_timeout_ms": 60_000}));
    if let Some(schema) = schema_for_value::<TiersRequest>() {
        registration = registration.request_format(schema);
    }
    if let Some(schema) = schema_for_value::<TiersResult>() {
        registration = registration.response_format(schema);
    }
    daemon
        .engine()
        .client()
        .register_function(FUNCTION_ID, registration);
}

async fn handle(daemon: Arc<Daemon>, request: TiersRequest) -> Result<Value, iii_sdk::Error> {
    let place = place_of(&daemon, request.file.as_deref())
        .await
        .map_err(|error| error.to_remote())?;
    let result = tokio::task::spawn_blocking(move || inspect(&request, &place))
        .await
        .map_err(|error| FxError::bad(format!("fx::tiers stopped: {error}")).to_remote())?
        .map_err(|error| error.to_remote())?;
    serde_json::to_value(result).map_err(|error| FxError::bad(error.to_string()).to_remote())
}
