// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! `engine::fx::find`: functions by what their whole chain does, never does, and earned.
//!
//! The query is `iii_fx_policy::graph::find` over the live graph. This file adds what only
//! the engine knows: what the caller may see, the laws of checked proofs, who observes, and
//! the decision that a call from this caller would get now. That preview is the one of
//! `engine::fx::check`, with the scope of the originating caller. It gives no authority:
//! each call is decided again when it is made. No candidate is ever called.

use std::collections::{BTreeMap, BTreeSet};

use iii_fx_policy::graph::{Act, Found, FunctionView, Gap, Query, Reader, Snapshot};
use iii_fx_policy::{FunctionId, PolicyGrade};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{Engine, Session};
use crate::{
    fx::enforced::ShownGrade,
    observer::InvocationCtx,
    protocol::{DEFAULT_NAMESPACE, ErrorBody},
};

pub(crate) const FX_FIND: &str = "engine::fx::find";
const DEFAULT_LIMIT: usize = 20;
const MAX_LIMIT: usize = 200;

/// The functions of the engine that change nothing that a worker keeps: a chain that calls
/// one can still be known to write nothing. Any other one is a gap.
const HARMLESS: [&str; 21] = [
    "configuration::get",
    "configuration::list",
    "configuration::schema",
    "engine::baggage::get",
    "engine::baggage::get_all",
    "engine::baggage::set",
    "engine::functions::info",
    "engine::functions::list",
    "engine::fx::breaches",
    "engine::fx::check",
    FX_FIND,
    "engine::health::check",
    "engine::log::debug",
    "engine::log::error",
    "engine::log::info",
    "engine::log::trace",
    "engine::log::warn",
    "engine::observers::get",
    "engine::observers::list",
    "engine::workers::info",
    "engine::workers::list",
];

// Strict: a condition with a typo in its name would be no condition, and the answer would
// hold functions that the caller asked to leave out.
#[derive(Debug, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct FxFindInput {
    /// The engine stamps the caller in each payload.
    #[serde(default, rename = "_caller_worker_id")]
    #[schemars(skip)]
    _caller: serde::de::IgnoredAny,
    /// The namespace to search. Default: `default`.
    #[serde(default)]
    namespace: Option<String>,
    /// What the chain must do, each item: `read state:Entry`, `write queue`, `delete`, `call queue::define`, `connect web:URL`, `connect` or `io`. Without a name, any one counts. A `write` finds a delete too.
    #[serde(default)]
    does: Vec<String>,
    /// What the chain must never do, in the same form. A function is a match only when this is established for its whole chain; one that a gap leaves open is in `undecided`.
    #[serde(default)]
    never: Vec<String>,
    /// The lowest grade that the whole chain must have now.
    #[serde(default)]
    #[schemars(with = "Option<ShownGrade>")]
    min_grade: Option<PolicyGrade>,
    /// Laws that a checked proof must show: `retry` (many tries leave what one call leaves), `same-reply` (a second call replies the same) or `silent` (a second call tells nobody anything new), each as long as nobody else changes the entries in between. A law that only the author states does not count.
    #[serde(default)]
    laws: BTreeSet<String>,
    /// Only functions that can run again after a lost answer, whatever happened in between: a proof shows that they change nothing and call nothing.
    #[serde(default)]
    safe_to_retry: bool,
    /// Only these functions, such as the results of a search by capability.
    #[serde(default)]
    function_ids: Option<BTreeSet<String>>,
    /// Only functions that a call from this caller would reach now. `refused` says why the others would not be.
    #[serde(default)]
    callable: bool,
    /// How many functions of each list to return: 20 by default, at most 200.
    #[serde(default)]
    limit: Option<usize>,
}

#[derive(Debug, Default, Serialize, JsonSchema)]
pub(crate) struct FxFindOutput {
    /// The version of the graph that this is an answer for. A change makes a new one.
    graph_version: Option<String>,
    /// Every condition is established, the least authority first.
    matches: Vec<FxFound>,
    /// Nothing contradicts `never`, and `missing` keeps it from being established.
    undecided: Vec<FxFound>,
    /// With `callable`: functions that match, and that a call from this caller would not reach.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    refused: Vec<FxRefused>,
    /// How many of each list `limit` left out.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    more: BTreeMap<&'static str, usize>,
    /// Why nothing matches, when nothing does.
    #[serde(skip_serializing_if = "Option::is_none")]
    hint: Option<String>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub(crate) struct FxFound {
    function_id: String,
    namespace: String,
    /// Its own grade now.
    grade: ShownGrade,
    /// The lowest grade on its chain: the one that a tier compares.
    chain_grade: ShownGrade,
    /// Everything that the chain states, without the calls.
    effects: BTreeSet<String>,
    /// For each item of `does`, the calls from this function to the one that does it.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    via: Vec<Vec<String>>,
    /// What is not known of the chain.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    missing: Vec<String>,
    /// The laws that a checked proof establishes for the function itself.
    #[serde(skip_serializing_if = "BTreeSet::is_empty")]
    laws: BTreeSet<String>,
    /// A proof shows that it changes nothing and calls nothing.
    safe_to_retry: bool,
    /// How many observers it has now. Each one can start more work, which is not on the chain.
    observers: usize,
}

#[derive(Debug, Serialize, JsonSchema)]
pub(crate) struct FxRefused {
    function_id: String,
    error: ErrorBody,
}

fn invalid(message: String) -> ErrorBody {
    ErrorBody::new("invalid_input", message)
}

fn missing(gap: &Gap) -> String {
    match gap {
        Gap::Unreadable(id) => format!("nobody could read {id}: its grade is unknown"),
        Gap::Missing(id) => format!("{id} is called, and nothing registers it now"),
        Gap::NotLive(id) => format!("the worker of {id} has left"),
        Gap::Elsewhere(namespace, id) => {
            format!("{id} runs in the namespace {}", namespace.as_str())
        }
        Gap::Hosted(id) => format!("the engine hosts {id}, and no record states its effects"),
        Gap::Unnamed(id) => format!("{id} calls a function whose id the graph cannot hold"),
        Gap::Hidden => "the chain goes on in a function that this session cannot see".to_owned(),
    }
}

impl Engine {
    /// `visible`: whether the session of the caller may see a function.
    pub(crate) fn fx_find(
        &self,
        input: FxFindInput,
        session: Option<&Session>,
        visible: &dyn Fn(&str, &FunctionId) -> bool,
    ) -> Result<FxFindOutput, ErrorBody> {
        let namespace = input.namespace.as_deref().unwrap_or(DEFAULT_NAMESPACE);
        let limit = input.limit.unwrap_or(DEFAULT_LIMIT);
        if !(1..=MAX_LIMIT).contains(&limit) {
            return Err(invalid(format!("limit must be from 1 to {MAX_LIMIT}")));
        }
        if let Some(law) = input.laws.iter().find(|law| {
            serde_json::from_value::<iii_fx_proof::Law>(Value::String((*law).clone())).is_err()
        }) {
            return Err(invalid(format!(
                "{law:?} is no law: write retry, same-reply or silent"
            )));
        }
        let acts = |texts: &[String]| -> Result<Vec<Act>, ErrorBody> {
            texts
                .iter()
                .map(|text| Act::parse(text).map_err(invalid))
                .collect()
        };
        let query = Query {
            does: acts(&input.does)?,
            never: acts(&input.never)?,
            min_grade: input.min_grade,
        };
        let Some(snapshot) = self.fx_graphs.snapshot(namespace) else {
            return Ok(FxFindOutput {
                hint: Some(format!(
                    "no function with effects is registered in {namespace}"
                )),
                ..FxFindOutput::default()
            });
        };

        // The laws come from the proofs that count now: one without a live seal, or of effects
        // that the function did not register, gives none.
        let proof = |view: &FunctionView| {
            (view.run_grade() == iii_fx_policy::EarnedGrade::Proven).then(|| {
                let owner = view.owner.parse().ok()?;
                self.fx_seal.standing(&owner, &view.function_id, &view.own)
            })?
        };
        let consider = |id: &FunctionId, view: &FunctionView| {
            // What a worker that left once stated is not something that anyone can call.
            if !view.live {
                return false;
            }
            if input
                .function_ids
                .as_ref()
                .is_some_and(|ids| !ids.contains(id.as_str()))
            {
                return false;
            }
            if input.laws.is_empty() && !input.safe_to_retry {
                return true;
            }
            proof(view).is_some_and(|proof| {
                input.laws.is_subset(&proof.laws())
                    && (!input.safe_to_retry || proof.changes_nothing())
            })
        };
        let reader = Reader {
            consider: &consider,
            visible: &|id| visible(namespace, id),
            harmless: &|id| HARMLESS.contains(&id.as_str()),
        };
        let mut findings = snapshot.find(&query, &reader);

        let mut refused = Vec::new();
        if input.callable {
            // The scope of the caller, as `engine::fx::check` gets it. One decision for each
            // function, before the limit, so that a refused one takes no place.
            let ctx = InvocationCtx::current();
            for list in [&mut findings.matches, &mut findings.undecided] {
                list.retain(|found| {
                    let id = found.function_id.as_str();
                    match self.fx_preview(ctx.as_deref(), session, namespace, id) {
                        Ok(()) => true,
                        Err(error) => {
                            refused.push(FxRefused {
                                function_id: id.to_owned(),
                                error,
                            });
                            false
                        }
                    }
                });
            }
        }
        let hint = findings.matches.is_empty().then(|| {
            nothing(
                &input,
                &findings.undecided,
                &refused,
                &query,
                &snapshot,
                &reader,
            )
        });
        let mut more = BTreeMap::new();
        let mut cut = |name, len: usize| {
            if len > limit {
                more.insert(name, len - limit);
            }
        };
        cut("matches", findings.matches.len());
        cut("undecided", findings.undecided.len());
        cut("refused", refused.len());
        refused.truncate(limit);

        let shown = |found: Found| {
            let proof = snapshot
                .function(&found.function_id)
                .and_then(|view| proof(view));
            let names = |path: Vec<FunctionId>| path.iter().map(ToString::to_string).collect();
            FxFound {
                namespace: namespace.to_owned(),
                grade: found.grade.into(),
                chain_grade: found.chain_grade.into(),
                effects: found.effects,
                via: found.via.into_iter().map(names).collect(),
                missing: found.gaps.iter().map(missing).collect(),
                safe_to_retry: proof.as_ref().is_some_and(|proof| proof.changes_nothing()),
                laws: proof.map(|proof| proof.laws()).unwrap_or_default(),
                observers: self
                    .observers
                    .observer_count(namespace, found.function_id.as_str()),

                function_id: found.function_id.to_string(),
            }
        };
        Ok(FxFindOutput {
            graph_version: Some(snapshot.version().to_owned()),
            matches: findings
                .matches
                .into_iter()
                .take(limit)
                .map(shown)
                .collect(),
            undecided: findings
                .undecided
                .into_iter()
                .take(limit)
                .map(shown)
                .collect(),
            refused,
            more,
            hint: hint.flatten(),
        })
    }
}

/// Which condition leaves nothing. It relaxes nothing by itself.
fn nothing(
    input: &FxFindInput,
    undecided: &[Found],
    refused: &[FxRefused],
    query: &Query,
    snapshot: &Snapshot,
    reader: &Reader<'_>,
) -> Option<String> {
    if !refused.is_empty() {
        return Some(format!(
            "matching functions: {}. The scope of this caller refuses each of them: see refused",
            refused.len()
        ));
    }
    if !undecided.is_empty() {
        return Some(
            "no function is known to never do this: missing says what each one in undecided needs"
                .to_owned(),
        );
    }
    if query.min_grade.is_some() {
        let relaxed = Query {
            min_grade: None,
            ..query.clone()
        };
        let best = snapshot
            .find(&relaxed, reader)
            .matches
            .iter()
            .map(|found| ShownGrade::from(found.chain_grade))
            .max_by_key(|grade| *grade as u8);
        if let Some(best) = best {
            let best = serde_json::to_value(best).ok()?;
            return Some(format!(
                "functions match everything but min_grade: the best chain has {}",
                best.as_str()?
            ));
        }
    }
    if !input.laws.is_empty() || input.safe_to_retry {
        return Some(
            "no function with a checked proof of this matches the other conditions".into(),
        );
    }
    Some("no function that you can see does this and avoids that".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workers::{engine_fn::EngineFunctionsWorker, traits::Worker};
    use std::sync::Arc;

    /// A name in the list that no engine has would hide a gap.
    #[tokio::test]
    async fn every_harmless_function_of_the_engine_worker_exists() {
        let engine = Arc::new(Engine::new());
        EngineFunctionsWorker::create(engine.clone(), None)
            .await
            .unwrap()
            .register_functions(engine.clone());
        for id in [
            "engine::functions::info",
            "engine::functions::list",
            FX_FIND,
            "engine::fx::check",
            "engine::fx::breaches",
            "engine::workers::list",
            "engine::workers::info",
        ] {
            assert!(HARMLESS.contains(&id), "{id}");
            assert!(
                engine.functions.get(DEFAULT_NAMESPACE, id).is_some(),
                "{id}"
            );
        }
        let mut sorted = HARMLESS;
        sorted.sort_unstable();
        assert_eq!(sorted, HARMLESS);
        for id in HARMLESS {
            for change in [
                "set", "clear", "register", "ensure", "delete", "attach", "arm",
            ] {
                assert!(
                    !id.ends_with(&format!("::{change}")) || id == "engine::baggage::set",
                    "{id}"
                );
            }
        }
    }
}
