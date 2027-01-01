// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! `engine::fx::needs`: what a worker has to be allowed before it can do what it does, from its
//! `interface.json` and the functions that the mesh has now. Nothing runs and nothing changes.

use std::collections::{BTreeMap, BTreeSet};

use iii_fx_policy::{
    CallSummary, EarnedGrade, FunctionId, Level, Name, NamedEffectSet, denial_details, evaluate,
    graph::{NamespaceGraph, SummaryMode, project_registration},
};
use schemars::{JsonSchema, r#gen::SchemaGenerator, schema::Schema};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use super::{Engine, fx_check::effect_sets_schema};
use crate::{
    function::FunctionsRegistry,
    fx::FunctionEffects,
    protocol::{DEFAULT_NAMESPACE, ErrorBody},
};

/// The owner of the functions of a worker that is not there yet. No connection has this name.
const NEW: &str = "fx-needs";

#[derive(Deserialize, JsonSchema)]
pub(crate) struct FxNeedsInput {
    /// The name of the worker. It is also the name of the effect set.
    pub worker: String,
    /// The namespace that the worker runs in. `default` when it is left out.
    pub namespace: Option<String>,
    /// The `functions` of its `interface.json`. Without them: the ones that the running worker of
    /// this name has now.
    pub functions: Option<Vec<InterfaceFunction>>,
    /// The functions of other workers that it observes, such as `queue::on-message`.
    #[serde(default)]
    pub observes: Vec<String>,
}

/// A function of an `interface.json`. Other fields are left alone.
#[derive(Deserialize, JsonSchema)]
pub(crate) struct InterfaceFunction {
    id: String,
    /// `null`: nobody knows.
    effects: Option<Vec<Value>>,
    grade: Option<Value>,
    earned_by: Option<Value>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub(crate) struct FxNeedsOutput {
    worker: String,
    /// The effect sets that let it do all of this and nothing more: for `fx.allowed_effects` of a
    /// worker, in the compose file or in `compose::add`.
    #[schemars(schema_with = "effect_sets_schema")]
    allowed_effects: Vec<NamedEffectSet>,
    /// What it can touch through the functions that it calls. The engine holds it to this once
    /// it runs with `allowed_effects`.
    touches: Vec<Touch>,
    /// What its own code touches without a call. Only a sealed worker is held to this.
    own: Vec<Touch>,
    /// What `allowed_effects` still refuses, such as a call of a function that reaches one whose
    /// effects nobody knows.
    refused: Vec<Refused>,
    /// Whether the policy of the mesh asks for `fx.sealed: true` of a worker that the user does not
    /// add, such as one that an agent wrote.
    sealed: bool,
    /// Functions that it calls or observes, and no worker serves now.
    missing: Vec<String>,
    /// Whether a worker of this name runs now with effect sets.
    #[serde(skip_serializing_if = "Option::is_none")]
    now: Option<Now>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct Touch {
    /// `read`, `write`, `delete`, `connect`, `io`, `observe`, or `unknown`: nobody knows what this
    /// function does.
    kind: &'static str,
    /// The resource, connection, or function. Absent for `io`, and for a connection whose address
    /// has no name.
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<String>,
    /// The functions of other workers that do it, when this worker calls them.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    through: Vec<String>,
    /// The same, for people.
    text: String,
}

#[derive(Debug, Serialize, JsonSchema)]
struct Refused {
    function_id: String,
    reason: String,
}

#[derive(Debug, Serialize, JsonSchema)]
struct Now {
    /// The effect sets that it runs with.
    #[schemars(schema_with = "now_schema")]
    allowed_effects: Vec<NamedEffectSet>,
    /// The calls that go beyond them.
    beyond: Vec<Refused>,
}

fn now_schema(generator: &mut SchemaGenerator) -> Schema {
    effect_sets_schema(generator)
}

/// What was found of one kind, with the functions that do it.
#[derive(Default)]
pub(super) struct Found(BTreeMap<(&'static str, Option<String>), BTreeSet<String>>);

impl Found {
    pub(super) fn add(
        &mut self,
        kind: &'static str,
        name: Option<&str>,
        through: Option<&FunctionId>,
    ) {
        let entry = self.0.entry((kind, name.map(str::to_owned))).or_default();
        entry.extend(through.map(ToString::to_string));
    }

    pub(super) fn summary(&mut self, call: &CallSummary, through: Option<&FunctionId>) {
        for (level, kind) in [
            (Level::Delete, "delete"),
            (Level::Write, "write"),
            (Level::Read, "read"),
        ] {
            for name in call.effects(level) {
                self.add(kind, Some(name.as_str()), through);
            }
        }
        for name in call.connects() {
            self.add("connect", Some(name.as_str()), through);
        }
        if call.unnamed_connections() > 0 {
            self.add("connect", None, through);
        }
        if call.io() {
            self.add("io", None, through);
        }
        for function in call.unknown() {
            self.add("unknown", Some(function.as_str()), through);
        }
    }

    /// What `other` does not have.
    pub(super) fn without(&self, other: &Self) -> Self {
        let own = self.0.iter().filter(|(key, _)| !other.0.contains_key(key));
        Self(own.map(|(key, by)| (key.clone(), by.clone())).collect())
    }

    pub(super) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Whether there is something of this kind with this name. `None` is any.
    pub(super) fn has(&self, kind: Option<&str>, name: Option<&str>) -> bool {
        kind.is_none() && name.is_none()
            || self.0.keys().any(|(of, called)| {
                kind.is_none_or(|kind| kind == *of)
                    && name.is_none_or(|name| called.as_deref() == Some(name))
            })
    }

    /// The effects of `functions`, and the `proposed` ones, say where a connection leads, and how
    /// it speaks.
    pub(super) fn list(self, functions: &FunctionsRegistry, proposed: &[Value]) -> Vec<Touch> {
        let wanted = self.0.keys().filter(|(kind, _)| *kind == "connect");
        let wanted: BTreeSet<&str> = wanted.filter_map(|(_, name)| name.as_deref()).collect();
        let mut leads: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        let mut look = |item: &Value| {
            let name = item["name"].as_str().filter(|name| wanted.contains(name));
            if let Some((name, to)) = name.zip(leads_to(&item["place"])) {
                leads.entry(name.to_owned()).or_default().insert(to);
            }
        };
        if !wanted.is_empty() {
            proposed.iter().for_each(&mut look);
            for function in functions.iter() {
                let effects = function.effects.as_deref();
                let list = effects.and_then(|all| all.list.as_ref());
                list.into_iter().flatten().for_each(&mut look);
            }
        }
        let order = [
            "delete", "write", "read", "observe", "connect", "io", "unknown",
        ];
        let mut all: Vec<Touch> = self
            .0
            .into_iter()
            .map(|((kind, name), through)| {
                let through: Vec<String> = through.into_iter().collect();
                let connection = name.as_deref().filter(|_| kind == "connect");
                let leads = connection.and_then(|name| leads.get(name));
                let text = text(kind, name.as_deref(), leads, &through);
                Touch {
                    kind,
                    name,
                    through,
                    text,
                }
            })
            .collect();
        all.sort_by_key(|touch| order.iter().position(|kind| *kind == touch.kind));
        all
    }
}

/// Where a connection leads, and how it speaks there: `tls, api.example.com:443`. `None` where the
/// worker doesn't say how.
fn leads_to(place: &Value) -> Option<String> {
    let protocol = place["protocol"].as_str()?;
    let given = [("env", "the variable"), ("config", "the setting")];
    let given = given.iter().find_map(|(key, what)| {
        let default = place["default"].as_str();
        let default = default.map_or(String::new(), |at| format!(", else {at}"));
        Some(format!("{what} {}{default}", place[key].as_str()?))
    });
    let at = given.or_else(|| match (place["host"].as_str(), &place["port"]) {
        (Some(host), Value::Number(port)) => Some(format!("{host}:{port}")),
        (host, _) => host.or(place["socket"].as_str()).map(str::to_owned),
    });
    Some(format!("{protocol}, {}", at?))
}

fn text(
    kind: &str,
    name: Option<&str>,
    leads: Option<&BTreeSet<String>>,
    through: &[String],
) -> String {
    // `state:Entry` is the resource Entry of the worker state.
    let of = |name: &str| match name.split_once(':') {
        Some((worker, what)) if !what.starts_with(':') => format!("{what} of {worker}"),
        _ => name.to_owned(),
    };
    let name = name.unwrap_or_default();
    let what = match kind {
        "read" => format!("reads {}", of(name)),
        "write" => format!("changes {}", of(name)),
        "delete" => format!("deletes {}", of(name)),
        "observe" => format!("sees each call of {name}"),
        "connect" if name.is_empty() => "connects to an address that has no name".to_owned(),
        "connect" => match leads {
            Some(leads) => {
                let mut all: Vec<&str> = leads.iter().take(3).map(String::as_str).collect();
                let more = format!("{} more", leads.len().saturating_sub(3));
                all.extend((leads.len() > 3).then_some(more.as_str()));
                format!("connects to {} ({})", of(name), all.join("; "))
            }
            None => format!("connects to the address in {}", of(name)),
        },
        "io" => "reaches the outside world, such as files, processes or the network".to_owned(),
        _ => format!("calls {name}, and nobody says what that does"),
    };
    if kind == "unknown" && through.iter().all(|by| by == name) || through.is_empty() {
        return what;
    }
    format!("{what}, through {}", through.join(", "))
}

impl Engine {
    /// `visible` says whether the caller may see a function. One that it may not see is missing.
    pub(crate) fn fx_needs(
        &self,
        input: FxNeedsInput,
        visible: impl Fn(&str) -> bool,
    ) -> Result<FxNeedsOutput, ErrorBody> {
        let bad = |message: String| ErrorBody::new("INVALID_ARGUMENTS", message);
        let worker = Name::new(&input.worker).map_err(|error| bad(error.to_string()))?;
        let namespace = input.namespace.as_deref().unwrap_or(DEFAULT_NAMESPACE);
        let owners = self.worker_registry.fx_owners_of(namespace, &input.worker);
        let mut graph = self.fx_graphs.trial(namespace).map_err(bad)?;

        let mut own = Vec::new();
        let mut proposed: Vec<Value> = Vec::new();
        match input.functions {
            Some(functions) => {
                for function in functions {
                    proposed.extend(function.effects.iter().flatten().cloned());
                    own.push(propose(&mut graph, function).map_err(bad)?);
                }
            }
            None => {
                let live = graph.snapshot();
                let owners: Vec<String> = owners.iter().map(ToString::to_string).collect();
                own.extend(
                    live.functions()
                        .filter(|(_, view)| view.live && owners.contains(&view.owner))
                        .map(|(id, _)| id.clone()),
                );
                if own.is_empty() {
                    return Err(bad(format!(
                        "no worker {:?} runs in {namespace}, so give the `functions` of its interface.json",
                        input.worker
                    )));
                }
            }
        }

        let snapshot = graph.snapshot();
        let mut missing = BTreeSet::new();
        let mut touches = Found::default();
        let mut mine = Found::default();
        let mut targets = BTreeSet::new();
        for id in &own {
            let Some(view) = snapshot.function(id) else {
                continue;
            };
            mine.summary(&view.hop, None);
            targets.extend(view.own.calls.iter().chain(&view.own.unknown).cloned());
        }
        // Its own functions count as its own code, whether it calls them over the mesh or not.
        mine.0.retain(|(kind, _), _| *kind != "unknown");

        let mut calls: Vec<CallSummary> = Vec::new();
        let mut unserved: Vec<FunctionId> = Vec::new();
        for id in targets {
            if snapshot.is_hosted(&id) {
                continue;
            }
            // What its own functions call in others is among the targets.
            if own.contains(&id) {
                continue;
            }
            match snapshot.function(&id) {
                Some(view) if view.live && visible(id.as_str()) => {
                    let (entry, guard) = view.summaries_with_refs(SummaryMode::Entry, &[]);
                    touches.summary(&entry, Some(&id));
                    if guard.as_ref() != entry.as_ref() {
                        calls.push(guard.into_owned());
                    }
                    calls.push(entry.into_owned());
                }
                _ => {
                    missing.insert(id.to_string());
                    touches.add("unknown", Some(id.as_str()), Some(&id));
                    unserved.push(id);
                }
            }
        }
        for id in unserved {
            calls.push(nothing_known(&id));
        }

        let mut observes = BTreeSet::new();
        for source in &input.observes {
            touches.add("observe", Some(source), None);
            let id = FunctionId::new(source).map_err(|error| bad(error.to_string()))?;
            match snapshot.function(&id) {
                Some(view) if view.live && visible(source) => {
                    let name = uuid::Uuid::parse_str(&view.owner)
                        .ok()
                        .and_then(|owner| self.worker_registry.get_worker_name(&owner));
                    // The engine checks an observer by this name too.
                    if let Ok(name) = Name::new(name.as_deref().unwrap_or(&view.owner)) {
                        observes.insert(name);
                    }
                }
                _ if snapshot.is_hosted(&id) => {}
                _ => {
                    missing.insert(source.clone());
                }
            }
        }

        let calls: Vec<&CallSummary> = calls.iter().collect();
        let needs = iii_fx_policy::needs(&worker, &calls, &observes)
            .map_err(|error| bad(error.to_string()))?;
        let reason = |denial: &iii_fx_policy::Denial, found: EarnedGrade| {
            let path = [denial.function_id.to_string()];
            let details = denial_details(denial, found, &path, None);
            Refused {
                function_id: denial.function_id.to_string(),
                reason: details
                    .get("missing_text")
                    .and_then(Value::as_str)
                    .unwrap_or("refused")
                    .to_owned(),
            }
        };
        let found = |denial: &iii_fx_policy::Denial| {
            calls
                .iter()
                .find(|call| *call.function_id() == denial.function_id)
                .map_or(EarnedGrade::Unknown, |call| call.effective_grade())
        };
        let now = owners
            .iter()
            .find_map(|owner| self.worker_registry.fx_scope(owner).flatten())
            .map(|scope| {
                let mut beyond: BTreeMap<String, Refused> = BTreeMap::new();
                for call in &calls {
                    if let Err(denial) = evaluate(std::slice::from_ref(scope.as_ref()), call) {
                        beyond
                            .entry(denial.function_id.to_string())
                            .or_insert_with(|| reason(&denial, call.effective_grade()));
                    }
                }
                Now {
                    allowed_effects: scope.allowed_effects().to_vec(),
                    beyond: beyond.into_values().collect(),
                }
            });
        Ok(FxNeedsOutput {
            worker: input.worker,
            refused: needs
                .refused
                .iter()
                .map(|denial| reason(denial, found(denial)))
                .collect(),
            allowed_effects: needs.allowed_effects,
            touches: touches.list(&self.functions, &proposed),
            own: mine.list(&self.functions, &proposed),
            sealed: self.identities.is_enforced(),
            missing: missing.into_iter().collect(),
            now,
        })
    }
}

/// Registers a function of an `interface.json` in a graph that nobody else reads.
fn propose(graph: &mut NamespaceGraph, function: InterfaceFunction) -> Result<FunctionId, String> {
    let id = FunctionId::new(&function.id).map_err(|error| error.to_string())?;
    let mut entry = Map::from_iter([("list".to_owned(), json!(function.effects))]);
    entry.extend(function.grade.map(|grade| ("grade".to_owned(), grade)));
    entry.extend(
        function
            .earned_by
            .filter(Value::is_object)
            .map(|by| ("earned_by".to_owned(), by)),
    );
    let effects = FunctionEffects::parse(&Value::Object(entry))
        .map_err(|error| format!("{}: {error}", function.id))?;
    graph
        .register(project_registration(
            id.clone(),
            NEW.to_owned(),
            EarnedGrade::Confirmed,
            effects.grade.into(),
            effects.list.as_deref(),
        ))
        .map_err(|error| error.to_string())?;
    Ok(id)
}

/// The call of a function that no worker serves now.
fn nothing_known(id: &FunctionId) -> CallSummary {
    iii_fx_policy::CallBuilder::new(id.clone())
        .unknown(id.clone())
        .build()
        .0
}
