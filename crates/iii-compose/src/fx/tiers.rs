// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! Offline entry previews for explicit calls in Compose workers' interfaces.
//! A callsite uses the source container's tiers and the recorded source and
//! target bounds. The source's effects and upstream context are not part of
//! the entry check. Copied effects can restrict it but do not declare callsites.

pub(super) mod bound;
mod evidence;
#[cfg(test)]
mod tests;
mod wire;

use std::{collections::BTreeSet, sync::Arc};

use iii_fx_policy::{
    Denial, FunctionId, GradeSource, Name, Origin, Reason, ScopeLimit, denial_details,
    graph::{Namespace, SummaryMode},
};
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
const LIMITATIONS: &str = "Decisions describe only the Compose files and recorded interface facts. They do not establish live ownership, hosted routes, RBAC, learned or dynamic calls, or upstream scopes. Recorded source and immediate-target bounds narrow the entry independently. Bounds at deeper declared hops need exact hop context (copies are not hops); private bounds are unavailable. Enforced is earned only at run time, while a live seal holds; `requires-seal` names the fx.sealed containers a call needs and is a requirement, not a live seal. A breach that the engine recorded for a worker makes all its functions unknown at run time; this report does not read the breach table, so it can still say `allowed` or `requires-seal` for that worker. Marked FunctionRef requests at the target or a deeper declared hop require actual payload data. A local interface without a source fingerprint is used as recorded; packages use matching lock entries and installed receipts, not source fingerprint comparison or rehashing of extracted bytes.";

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
            let mut calls = Vec::new();
            for target in targets {
                let outcome = match &scope {
                    Err(reason) => Decision::Unknown {
                        reason: reason.clone(),
                    },
                    Ok(scope) => decide(&evidence, key, source, target, scope.as_slice()),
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

fn decide(
    evidence: &Evidence,
    key: &str,
    source: &FunctionId,
    target: &FunctionId,
    worker_scopes: &[ScopeLimit],
) -> Decision {
    let source_record = match evidence.definition(source) {
        Ok(recorded) => recorded,
        Err(reason) => return Decision::Unknown { reason },
    };
    let entry = match evidence.entry_evidence(target) {
        Ok(entry) => entry,
        Err(reason) => return Decision::Unknown { reason },
    };
    let target_record = match evidence.definition(target) {
        Ok(recorded) => recorded,
        Err(reason) => return Decision::Unknown { reason },
    };
    let mut scopes = worker_scopes.to_vec();
    let mut bound_problem = None;
    for bound in std::iter::once(&source_record.bound)
        .chain((source != target).then_some(&target_record.bound))
    {
        match bound {
            Ok(Some(scope)) => scopes.push(scope.clone()),
            Err(reason) => {
                bound_problem.get_or_insert(reason);
            }
            Ok(None) => (),
        }
    }
    // The source's request affects admission to that source, not the
    // static scopes it carries into this independently recorded call.
    let payload_unknown = |id: &FunctionId| Decision::Unknown {
        reason: format!(
            "'{id}' needs actual payload function references (x-iii-function-ref); their effects cannot be checked offline"
        ),
    };
    let Some(view) = evidence.snapshot.function(target) else {
        return Decision::Unknown {
            reason: format!("no local graph entry for '{target}'"),
        };
    };
    // A second pass reads each `fx.sealed` worker as sealed. A seal only raises
    // grades, so it can turn only a refusal into a seal requirement.
    let checked = match view.evaluate_entry(&scopes) {
        Ok(()) => Ok(None),
        Err(denial) => match evidence.sealed_snapshot.function(target) {
            Some(sealed) if sealed.evaluate_entry(&scopes).is_ok() => {
                Ok(Some(evidence.sealed_workers(target)))
            }
            _ => Err(denial),
        },
    };
    match checked {
        Ok(seal) => {
            if let Some(reason) = bound_problem {
                Decision::Unknown {
                    reason: reason.clone(),
                }
            } else if let Some(id) = entry.needs_payload {
                payload_unknown(id)
            } else if let Some(id) = entry.bound_hop {
                Decision::Unknown {
                    reason: format!(
                        "'{id}' has a known or unavailable function bound at a deeper hop; the exact hop context cannot be checked offline"
                    ),
                }
            } else if let Some(workers) = seal {
                Decision::RequiresSeal { workers }
            } else {
                Decision::Allowed
            }
        }
        Err(mut denial) => {
            if entry.needs_payload == Some(target) && denial_can_depend_on_payload(&denial, &scopes)
            {
                // One conditional refusal must not hide an independent static one.
                let (effective, guard) = view.summaries_with_refs(SummaryMode::Entry, &[]);
                let proved = [&effective, &guard].into_iter().find_map(|summary| {
                    scopes.iter().find_map(|scope| {
                        let scope = std::slice::from_ref(scope);
                        iii_fx_policy::evaluate(scope, summary)
                            .err()
                            .filter(|denial| !denial_can_depend_on_payload(denial, scope))
                    })
                });
                match proved {
                    Some(proved) => denial = proved,
                    None => return payload_unknown(target),
                }
            }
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

// Resolved references add facts and can only lower the chain grade. The
// exception is a reference making the root itself count as explicitly Unknown:
// with an open Unknown grant, the evaluator can waive an empty-chain floor or
// the proof of connection absence. A deeper function's payload does not join
// the root's entry check, so it cannot relax even those denials here.
fn denial_can_depend_on_payload(denial: &Denial, scopes: &[ScopeLimit]) -> bool {
    matches!(
        denial.reason,
        Reason::Grade {
            source: GradeSource::ChainFloor | GradeSource::ConnectionAbsence,
            ..
        }
    ) && scopes
        .iter()
        .find(|scope| scope.origin() == &denial.origin)
        .is_some_and(|scope| {
            scope
                .tiers()
                .iter()
                .any(|tier| tier.limit().connects_all() && tier.admits_unknown(&denial.function_id))
        })
}

/// Register the read-only inspector with the Compose daemon.
pub fn register(daemon: &Arc<Daemon>) {
    let shared = Arc::clone(daemon);
    let mut registration = RegisterFunction::new_async(move |input: Value| {
        let daemon = Arc::clone(&shared);
        let request = super::decode_request::<TiersRequest>(FUNCTION_ID, input);
        async move { handle(daemon, request?).await }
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
