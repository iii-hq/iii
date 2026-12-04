// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! Earned Effects, part 2 (prototype).
//!
//! A function declares what it touches (`effects`). A tier says what a caller
//! may reach. The engine tests every routed call against the tiers of its
//! chain: the tier of the worker that started the chain, and the tier of each
//! worker on the path. The engine keeps no graph: the registration of each
//! function is all it has.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::Mutex;

use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Value, json};

pub const EFFECTS_DENIED: &str = "EFFECTS_DENIED";
pub const EFFECTS_ORIGIN_UNKNOWN: &str = "EFFECTS_ORIGIN_UNKNOWN";

/// The file with the tier definitions. The prototype reads it at start-up.
pub const TIERS_FILE_ENV: &str = "III_TIERS_FILE";
/// A file that gets one JSON line per routed call. A tester reads it to learn
/// what a function did through other functions.
pub const EVENTS_FILE_ENV: &str = "III_EFFECTS_EVENTS_FILE";
/// A file of mocks, for a tester: the engine answers a call that a mock of
/// the file names, and no worker gets it. The file is a JSON list of
/// `{"function", "request": {"payload"}, "response": {"result" | "error"}}`.
pub const MOCKS_FILE_ENV: &str = "III_EFFECTS_MOCKS_FILE";

// ---------- what a function declares ----------

/// What a function declares. Each key is a list of resources.
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Effects {
    pub read: Vec<Resource>,
    pub write: Vec<Resource>,
    pub destroy: Vec<Resource>,
    pub external: Vec<Resource>,
}

/// One resource a function touches.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Resource {
    pub resource: String,
    /// The payload fields that hold the scope. Empty: the function has no binding.
    #[serde(default)]
    pub fields: Vec<String>,
}

impl Effects {
    /// The effects in the list that the SDK of a worker reads from its
    /// `interface.json`: `{"list": [{"kind", "name"}], "grade", "laws"}`.
    ///
    /// The list has what the code of the function does itself. A `call`
    /// gives nothing here: the engine tests the called function at its own
    /// hop. The resource of an effect is its name, as `notes:Notes`.
    pub fn from_listed(listed: &Value) -> Result<Self, String> {
        let list = listed
            .get("list")
            .and_then(Value::as_array)
            .ok_or("`list` is not an array")?;
        let mut effects = Self::default();
        for item in list {
            let kind = item.get("kind").and_then(Value::as_str).unwrap_or("");
            // A copy of what a called function does is not an effect of this one.
            if item.get("by").is_some() || matches!(kind, "call" | "unknown") {
                continue;
            }
            let level = match kind {
                "read" => &mut effects.read,
                "write" => &mut effects.write,
                "delete" => &mut effects.destroy,
                "get" | "post" | "connect" => &mut effects.external,
                other => return Err(format!("the kind `{other}` is not known")),
            };
            let name = item
                .get("name")
                .and_then(Value::as_str)
                .ok_or_else(|| format!("an effect of kind `{kind}` has no `name`"))?;
            if !level.iter().any(|resource| resource.resource == name) {
                level.push(Resource {
                    resource: name.to_string(),
                    fields: Vec::new(),
                });
            }
        }
        Ok(effects)
    }
}

// ---------- what a tier allows ----------

/// A tier. A key that is absent allows nothing.
#[derive(Debug, Default, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Tier {
    pub read: Allowed,
    pub write: Allowed,
    pub destroy: Allowed,
    pub external: Allowed,
    /// The functions without `effects` that this tier accepts.
    pub unknown: Unknown,
}

/// What one level of a tier allows: nothing, `all`, or a list of items.
#[derive(Debug, Default, Clone)]
pub enum Allowed {
    #[default]
    Nothing,
    All,
    Rules(Vec<Rule>),
}

/// One item of a tier.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Rule {
    pub resource: String,
    /// Payload field -> allowed values. Empty: the whole resource.
    #[serde(default)]
    pub fields: BTreeMap<String, Vec<String>>,
}

/// The unknown functions a tier accepts: none, `all`, or a list of function ids.
#[derive(Debug, Default, Clone)]
pub enum Unknown {
    #[default]
    Nothing,
    All,
    Functions(Vec<String>),
}

impl Unknown {
    fn accepts(&self, function_id: &str) -> bool {
        match self {
            Unknown::Nothing => false,
            Unknown::All => true,
            Unknown::Functions(list) => list.iter().any(|f| f == function_id),
        }
    }
}

#[derive(Deserialize)]
#[serde(untagged)]
enum WordOr<T> {
    Word(String),
    List(Vec<T>),
}

fn all_word<E: serde::de::Error>(word: &str) -> Result<(), E> {
    if word == "all" || word == "*" {
        Ok(())
    } else {
        Err(E::custom(format!(
            "expected `all` or a list, found `{word}`"
        )))
    }
}

impl<'de> Deserialize<'de> for Allowed {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        match WordOr::<Rule>::deserialize(deserializer)? {
            WordOr::Word(word) => all_word(&word).map(|()| Allowed::All),
            WordOr::List(rules) => Ok(Allowed::Rules(rules)),
        }
    }
}

impl<'de> Deserialize<'de> for Unknown {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        match WordOr::<String>::deserialize(deserializer)? {
            WordOr::Word(word) => all_word(&word).map(|()| Unknown::All),
            WordOr::List(functions) => Ok(Unknown::Functions(functions)),
        }
    }
}

#[derive(Deserialize)]
struct TiersFile {
    #[serde(default)]
    tiers: HashMap<String, Tier>,
}

// ---------- the test ----------

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Level {
    Read,
    Write,
    Destroy,
    External,
}

impl Level {
    fn name(self) -> &'static str {
        match self {
            Level::Read => "read",
            Level::Write => "write",
            Level::Destroy => "destroy",
            Level::External => "external",
        }
    }
}

/// One thing a tier did not allow.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Denied {
    /// `read`, `write`, `destroy`, `external` or `unknown`.
    pub level: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resource: Option<String>,
    /// Only at the level `unknown`: the function that declares no effects.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub function: Option<String>,
    pub reason: &'static str,
    /// The bound fields the call sent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub asked: Option<BTreeMap<String, Value>>,
    /// What the tier allows for this resource.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allowed: Option<Vec<BTreeMap<String, Vec<String>>>>,
    /// The functions of the path that did not declare this effect.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub not_declared_by: Vec<String>,
}

/// The tier keys that count for a level: destroy includes write, and write includes read.
fn keys_for(tier: &Tier, level: Level) -> Vec<&Allowed> {
    match level {
        Level::Read => vec![&tier.read, &tier.write, &tier.destroy],
        Level::Write => vec![&tier.write, &tier.destroy],
        Level::Destroy => vec![&tier.destroy],
        Level::External => vec![&tier.external],
    }
}

/// Is every value of this payload field in the list the tier allows?
fn value_allowed(value: &Value, allowed: &[String]) -> bool {
    match value {
        Value::String(text) => allowed.iter().any(|a| a == text),
        Value::Array(items) => items.iter().all(|item| value_allowed(item, allowed)),
        Value::Number(_) | Value::Bool(_) => {
            let text = value.to_string();
            allowed.contains(&text)
        }
        Value::Null | Value::Object(_) => false,
    }
}

/// Why this item of the tier does not accept the call. `None`: it accepts.
fn mismatch(rule: &Rule, used: &Resource, payload: &Value) -> Option<&'static str> {
    for (field, values) in &rule.fields {
        if !used.fields.contains(field) {
            return Some("tier_field_unknown");
        }
        match payload.get(field) {
            None | Some(Value::Null) => return Some("field_required"),
            Some(value) if !value_allowed(value, values) => return Some("value_not_allowed"),
            Some(_) => {}
        }
    }
    None
}

/// Tests one resource of a call against the tier. `None`: it fits.
fn check(level: Level, used: &Resource, payload: &Value, tier: &Tier) -> Option<Denied> {
    let keys = keys_for(tier, level);
    if keys.iter().any(|key| matches!(key, Allowed::All)) {
        return None;
    }

    // Step 1: does the tier have an item for this resource?
    let rules: Vec<&Rule> = keys
        .iter()
        .flat_map(|key| match key {
            Allowed::Rules(rules) => rules.iter().collect(),
            _ => vec![],
        })
        .filter(|rule| rule.resource == used.resource)
        .collect();
    let denied = |reason| Denied {
        level: level.name(),
        resource: Some(used.resource.clone()),
        function: None,
        reason,
        asked: Some(
            used.fields
                .iter()
                .filter_map(|f| payload.get(f).map(|v| (f.clone(), v.clone())))
                .collect(),
        ),
        allowed: Some(rules.iter().map(|rule| rule.fields.clone()).collect()),
        not_declared_by: vec![],
    };
    if rules.is_empty() {
        return Some(denied("resource_not_allowed"));
    }

    // No binding: the scope is checked deeper, at the function that has the binding.
    if used.fields.is_empty() {
        return None;
    }

    // Step 2: do the fields of this call match one item?
    let mut first = None;
    for rule in &rules {
        // No mismatch: this item accepts the call.
        let reason = mismatch(rule, used, payload)?;
        first.get_or_insert(reason);
    }
    Some(denied(first.unwrap_or("value_not_allowed")))
}

fn levels(effects: &Effects) -> [(Level, &Vec<Resource>); 4] {
    [
        (Level::Read, &effects.read),
        (Level::Write, &effects.write),
        (Level::Destroy, &effects.destroy),
        (Level::External, &effects.external),
    ]
}

/// Does the function fit in the tier? Returns everything the tier denied.
/// `effects` is `None` for a function that declares no effects.
pub fn admit(
    function_id: &str,
    effects: Option<&Effects>,
    payload: &Value,
    tier: &Tier,
) -> Vec<Denied> {
    let Some(effects) = effects else {
        if tier.unknown.accepts(function_id) {
            return vec![];
        }
        return vec![Denied {
            level: "unknown",
            resource: None,
            function: Some(function_id.to_string()),
            reason: "effects_unknown",
            asked: None,
            allowed: None,
            not_declared_by: vec![],
        }];
    };
    levels(effects)
        .into_iter()
        .flat_map(|(level, list)| list.iter().map(move |used| (level, used)))
        .filter_map(|(level, used)| check(level, used, payload, tier))
        .collect()
}

/// Did the function declare this effect? A higher level covers a lower one.
fn declares(effects: &Effects, level: &str, resource: &str) -> bool {
    let has = |list: &Vec<Resource>| list.iter().any(|r| r.resource == resource);
    match level {
        "read" => has(&effects.read) || has(&effects.write) || has(&effects.destroy),
        "write" => has(&effects.write) || has(&effects.destroy),
        "destroy" => has(&effects.destroy),
        "external" => has(&effects.external),
        _ => true,
    }
}

// ---------- the chain ----------

/// One tier that limits a chain, and the worker that has it.
#[derive(Debug, Clone, PartialEq)]
pub struct Limit {
    pub tier: String,
    pub worker: String,
}

/// What the engine keeps for one invocation in progress.
#[derive(Debug, Clone, Default)]
pub struct Chain {
    pub limits: Vec<Limit>,
    /// The routed functions of the chain, from the first one to this one.
    pub path: Vec<String>,
    /// The worker that started the chain.
    pub started_by: String,
}

/// Why the engine did not deliver a call.
#[derive(Debug, Clone)]
pub struct Refusal {
    pub code: &'static str,
    pub message: String,
    pub details: Value,
}

/// One routed call, as the engine sees it.
pub struct RoutedCall<'a> {
    /// The id the engine gave to this invocation.
    pub invocation_id: &'a str,
    pub function_id: &'a str,
    /// `None`: the function declares no effects.
    pub effects: Option<&'a Effects>,
    pub payload: &'a Value,
    /// The worker that makes the call, and its tier.
    pub worker: &'a str,
    pub worker_tier: Option<&'a str>,
    /// `None`: no handler made this call, so the chain starts here.
    /// `Some`: the invocation the call was made under.
    pub origin: Option<&'a str>,
}

/// The tiers, what each function registered, the tier of each worker, and
/// the chains in progress.
#[derive(Default)]
pub struct EffectsState {
    tiers: HashMap<String, Tier>,
    chains: Mutex<HashMap<String, Chain>>,
    /// (namespace, function id) -> the effects the function registered.
    /// A function that registered none has no entry.
    declared: Mutex<HashMap<(String, String), Effects>>,
    /// (namespace, function id) -> the list that the SDK of the worker read
    /// from its `interface.json`, as it came: `{"list", "grade", "laws"}`.
    listed: Mutex<HashMap<(String, String), Value>>,
    /// Worker id -> the tier name the worker sent.
    worker_tiers: Mutex<HashMap<String, String>>,
    /// The record of routed calls, when `III_EFFECTS_EVENTS_FILE` names a file.
    events: Option<Mutex<std::fs::File>>,
    /// The file of mocks, when `III_EFFECTS_MOCKS_FILE` names one.
    mocks: Option<std::path::PathBuf>,
}

/// One routed call, as the engine writes it to the record.
pub struct RecordedCall<'a> {
    pub invocation_id: &'a str,
    pub function_id: &'a str,
    pub namespace: &'a str,
    pub payload: &'a Value,
    /// The worker that made the call, from its connection.
    pub caller_worker: &'a str,
    /// The function that made the call, as its SDK says it.
    pub caller_function: Option<&'a str>,
    /// The invocation that entered through the engine and led to this call.
    pub origin: Option<&'a str>,
    /// The observer that the host called through, for a call through an
    /// observer: a delivery to the observer's target, not a call of the host.
    pub observer: Option<&'a str>,
    /// The place in the file of mocks of the mock that answered the call.
    pub mock: Option<usize>,
}

/// True when `value` has what `want` has: each key of an object, at any
/// depth, and every other value as it is.
fn has(value: &Value, want: &Value) -> bool {
    match (value, want) {
        (Value::Object(value), Value::Object(want)) => want
            .iter()
            .all(|(key, want)| value.get(key).is_some_and(|value| has(value, want))),
        _ => value == want,
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl EffectsState {
    pub fn new(tiers: HashMap<String, Tier>) -> Self {
        Self {
            tiers,
            ..Self::default()
        }
    }

    /// Stores what a function registered. `None`: the function is unknown.
    pub fn set_declared(&self, namespace: &str, function_id: &str, effects: Option<Effects>) {
        let key = (namespace.to_string(), function_id.to_string());
        match effects {
            Some(effects) => lock(&self.declared).insert(key, effects),
            None => lock(&self.declared).remove(&key),
        };
    }

    /// The effects a function registered. `None`: it registered none.
    pub fn declared(&self, namespace: &str, function_id: &str) -> Option<Effects> {
        lock(&self.declared)
            .get(&(namespace.to_string(), function_id.to_string()))
            .cloned()
    }

    /// Stores the list that a function registered from its `interface.json`.
    pub fn set_listed(&self, namespace: &str, function_id: &str, listed: Option<Value>) {
        let key = (namespace.to_string(), function_id.to_string());
        match listed {
            Some(listed) => lock(&self.listed).insert(key, listed),
            None => lock(&self.listed).remove(&key),
        };
    }

    /// The list that a function registered from its `interface.json`.
    pub fn listed(&self, namespace: &str, function_id: &str) -> Option<Value> {
        lock(&self.listed)
            .get(&(namespace.to_string(), function_id.to_string()))
            .cloned()
    }

    /// Stores the tier name a worker sent when it registered.
    pub fn set_worker_tier(&self, worker_id: &str, tier: Option<String>) {
        match tier {
            Some(tier) => {
                if self.enabled() && !self.has_tier(&tier) {
                    tracing::error!(worker_id, tier = %tier, "effects: the worker names a tier that is not defined; every call it makes is refused");
                }
                lock(&self.worker_tiers).insert(worker_id.to_string(), tier)
            }
            None => lock(&self.worker_tiers).remove(worker_id),
        };
    }

    pub fn worker_tier(&self, worker_id: &str) -> Option<String> {
        lock(&self.worker_tiers).get(worker_id).cloned()
    }

    /// Reads the tier definitions from the file named in `III_TIERS_FILE`.
    /// No variable: no tiers, and the engine tests nothing.
    pub fn from_env() -> Self {
        let mut state = Self::tiers_from_env();
        state.events = std::env::var(EVENTS_FILE_ENV).ok().and_then(|path| {
            std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&path)
                .map_err(|error| tracing::error!(file = %path, %error, "effects: cannot open the events file"))
                .ok()
                .map(Mutex::new)
        });
        state.mocks = std::env::var(MOCKS_FILE_ENV).ok().map(Into::into);
        state
    }

    /// The first mock of the file that names the function, and whose payload
    /// the call has: its place in the file, and its response. The file is
    /// read each time, so the tester can change it between calls.
    pub fn mock_of(&self, function_id: &str, payload: &Value) -> Option<(usize, Value)> {
        let text = std::fs::read_to_string(self.mocks.as_deref()?).ok()?;
        let mocks: Vec<Value> = serde_json::from_str(&text)
            .map_err(|error| tracing::error!(%error, "effects: cannot read the mocks file"))
            .ok()?;
        mocks.iter().enumerate().find_map(|(index, mock)| {
            let wanted = mock.pointer("/request/payload");
            (mock.get("function").and_then(Value::as_str) == Some(function_id)
                && wanted.is_none_or(|wanted| has(payload, wanted)))
            .then(|| (index, mock.get("response").cloned().unwrap_or(Value::Null)))
        })
    }

    fn tiers_from_env() -> Self {
        let Ok(path) = std::env::var(TIERS_FILE_ENV) else {
            return Self::default();
        };
        match Self::load(Path::new(&path)) {
            Ok(state) => {
                let mut names: Vec<&String> = state.tiers.keys().collect();
                names.sort();
                tracing::info!(file = %path, tiers = ?names, "effects: tiers loaded");
                state
            }
            Err(error) => {
                tracing::error!(file = %path, %error, "effects: cannot read the tiers file; no tier applies");
                Self::default()
            }
        }
    }

    pub fn load(path: &Path) -> anyhow::Result<Self> {
        let text = std::fs::read_to_string(path)?;
        Self::parse(&text)
    }

    pub fn parse(yaml: &str) -> anyhow::Result<Self> {
        let file: TiersFile = serde_yaml::from_str(yaml)?;
        Ok(Self::new(file.tiers))
    }

    /// No tier is defined: the engine tests nothing.
    /// Whether the engine records each routed call.
    pub fn records(&self) -> bool {
        self.events.is_some()
    }

    /// Appends one JSON line for a routed call, with what the called function
    /// declared.
    pub fn record_call(&self, call: &RecordedCall<'_>) {
        self.record(json!({
            "kind": "call",
            "invocation_id": call.invocation_id,
            "function_id": call.function_id,
            "namespace": call.namespace,
            "payload": call.payload,
            "declared": self.declared(call.namespace, call.function_id),
            "caller_worker": call.caller_worker,
            "caller_function": call.caller_function,
            "origin": call.origin,
            "observer": call.observer,
            "mock": call.mock,
        }));
    }

    /// Appends one JSON line for a registered function, with what it declared.
    /// A tester reads it to know the effects of a function that no case called.
    pub fn record_registration(&self, namespace: &str, function_id: &str, worker: &str) {
        self.record(json!({
            "kind": "register",
            "function_id": function_id,
            "namespace": namespace,
            "worker": worker,
            "declared": self.declared(namespace, function_id),
        }));
    }

    /// Appends one JSON line for a client that the engine refused: another
    /// live worker has its name in the namespace. A tester reads it to say
    /// that a worker made a second client.
    pub fn record_rejection(&self, namespace: &str, worker: &str, code: &str) {
        self.record(json!({
            "kind": "rejected",
            "namespace": namespace,
            "worker": worker,
            "code": code,
        }));
    }

    fn record(&self, mut line: Value) {
        let Some(events) = &self.events else {
            return;
        };
        let ts_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        line["ts_ms"] = json!(ts_ms);
        use std::io::Write;
        if let Err(error) = writeln!(lock(events), "{line}") {
            tracing::warn!(%error, "effects: cannot write to the events file");
        }
    }

    pub fn enabled(&self) -> bool {
        !self.tiers.is_empty()
    }

    pub fn has_tier(&self, name: &str) -> bool {
        self.tiers.contains_key(name)
    }

    /// The test of one routed call. `Ok`: the engine delivers the call.
    /// `declared` gives the registered effects of a function of the path.
    pub fn route(
        &self,
        call: RoutedCall<'_>,
        declared: &dyn Fn(&str) -> Option<Effects>,
    ) -> Result<(), Refusal> {
        if !self.enabled() {
            return Ok(());
        }
        let mut chains = lock(&self.chains);

        let mut chain = match call.origin {
            // No handler made this call: the chain starts here.
            None => Chain {
                started_by: call.worker.to_string(),
                ..Chain::default()
            },
            Some(origin) => match chains.get(origin) {
                Some(chain) => chain.clone(),
                // The call names an invocation the engine does not know: it does not run.
                None => {
                    return Err(Refusal {
                        code: EFFECTS_ORIGIN_UNKNOWN,
                        message: format!(
                            "The call to {} names an invocation the engine does not know.",
                            call.function_id
                        ),
                        details: json!({
                            "function_id": call.function_id,
                            "caller": { "worker": call.worker, "invocation_id": origin },
                        }),
                    });
                }
            },
        };
        if let Some(tier) = call.worker_tier
            && !chain.limits.iter().any(|limit| limit.tier == tier)
        {
            chain.limits.push(Limit {
                tier: tier.to_string(),
                worker: call.worker.to_string(),
            });
        }

        for limit in &chain.limits {
            let mut denied = match self.tiers.get(&limit.tier) {
                Some(tier) => admit(call.function_id, call.effects, call.payload, tier),
                None => vec![Denied {
                    level: "tier",
                    resource: None,
                    function: None,
                    reason: "tier_not_defined",
                    asked: None,
                    allowed: None,
                    not_declared_by: vec![],
                }],
            };
            if denied.is_empty() {
                continue;
            }
            // Which functions of the path did not declare what was denied?
            for item in &mut denied {
                let Some(resource) = &item.resource else {
                    continue;
                };
                item.not_declared_by = chain
                    .path
                    .iter()
                    .filter(|function_id| {
                        declared(function_id)
                            .is_some_and(|effects| !declares(&effects, item.level, resource))
                    })
                    .cloned()
                    .collect();
            }
            let mut path = chain.path.clone();
            path.push(call.function_id.to_string());
            return Err(Refusal {
                code: EFFECTS_DENIED,
                message: message(call.function_id, limit, &denied),
                details: json!({
                    "function_id": call.function_id,
                    "tier": { "name": limit.tier, "worker": limit.worker },
                    "denied": denied,
                    "started_by": chain.started_by,
                    "path": path,
                }),
            });
        }

        chain.path.push(call.function_id.to_string());
        chains.insert(call.invocation_id.to_string(), chain);
        Ok(())
    }

    /// The invocation ended: the engine forgets its chain.
    pub fn finish(&self, invocation_id: &str) {
        if !self.enabled() {
            return;
        }
        lock(&self.chains).remove(invocation_id);
    }
}

/// Forgets the chain of an invocation when the invocation ends, on every exit.
pub struct ChainGuard {
    state: std::sync::Arc<EffectsState>,
    invocation_id: String,
}

impl ChainGuard {
    pub fn new(state: std::sync::Arc<EffectsState>, invocation_id: String) -> Self {
        Self {
            state,
            invocation_id,
        }
    }
}

impl Drop for ChainGuard {
    fn drop(&mut self) {
        self.state.finish(&self.invocation_id);
    }
}

/// One sentence for a person.
fn message(function_id: &str, limit: &Limit, denied: &[Denied]) -> String {
    let first = &denied[0];
    let what = match (first.reason, &first.resource) {
        ("effects_unknown", _) => format!("{function_id} declares no effects"),
        ("tier_not_defined", _) => format!("the tier {} is not defined", limit.tier),
        ("resource_not_allowed", Some(resource)) => {
            format!("{function_id} needs {} on {resource}", first.level)
        }
        (reason, Some(resource)) => format!(
            "{function_id} asks {} on {resource} ({reason})",
            first.level
        ),
        (reason, None) => format!("{function_id}: {reason}"),
    };
    let verb = if first.reason == "effects_unknown" {
        "accept"
    } else {
        "allow"
    };
    let mut text = format!(
        "{what}. The tier {} of worker {} does not {verb} it.",
        limit.tier, limit.worker
    );
    if !first.not_declared_by.is_empty() {
        text.push_str(&format!(
            " {} does not declare this effect.",
            first.not_declared_by.join(", ")
        ));
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_list_of_an_interface_gives_the_effects_of_the_function() {
        let listed = json!({
            "grade": "confirmed",
            "laws": ["idempotent"],
            "list": [
                { "kind": "write", "name": "notes:Notes", "place": { "memory": "notes" }, "grade": "ran" },
                { "kind": "read", "name": "notes:Notes", "grade": "ran" },
                { "kind": "delete", "name": "notes:Notes" },
                { "kind": "get", "name": "notes:FEED_URL" },
                { "kind": "post", "name": "notes:FEED_URL" },
                { "kind": "call", "function": "audit::record", "grade": "seen" },
                { "kind": "write", "name": "audit:AuditLog", "by": "audit::record" },
                { "kind": "unknown", "function": "state::get", "by": "state::get" },
            ],
        });
        let effects = Effects::from_listed(&listed).unwrap();
        let names = |level: &[Resource]| {
            level
                .iter()
                .map(|resource| resource.resource.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(names(&effects.read), ["notes:Notes"]);
        // What `audit::record` writes is not a write of this function.
        assert_eq!(names(&effects.write), ["notes:Notes"]);
        assert_eq!(names(&effects.destroy), ["notes:Notes"]);
        // One name, one resource: a GET and a POST of one host.
        assert_eq!(names(&effects.external), ["notes:FEED_URL"]);
    }

    #[test]
    fn a_list_with_a_kind_not_known_or_with_no_name_is_refused() {
        let unknown = json!({ "list": [{ "kind": "erase", "name": "notes:Notes" }] });
        assert!(Effects::from_listed(&unknown).is_err());
        let nameless = json!({ "list": [{ "kind": "write" }] });
        assert!(Effects::from_listed(&nameless).is_err());
        assert!(Effects::from_listed(&json!({ "list": "all" })).is_err());
    }

    #[test]
    fn the_state_keeps_the_list_of_a_function() {
        let state = EffectsState::default();
        let listed = json!({ "grade": "declared", "laws": [], "list": [] });
        state.set_listed("shop", "notes::get", Some(listed.clone()));
        assert_eq!(state.listed("shop", "notes::get"), Some(listed));
        state.set_listed("shop", "notes::get", None);
        assert_eq!(state.listed("shop", "notes::get"), None);
    }

    #[test]
    fn a_refused_client_is_in_the_record() {
        let dir = std::env::temp_dir().join(format!("iii-rejected-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("events.jsonl");
        let state = EffectsState {
            events: Some(Mutex::new(std::fs::File::create(&file).unwrap())),
            ..EffectsState::default()
        };

        state.record_rejection("default", "orders", "WORKER_NAMESPACE_CONFLICT");

        let line: Value =
            serde_json::from_str(std::fs::read_to_string(&file).unwrap().trim()).unwrap();
        assert_eq!(line["kind"], "rejected");
        assert_eq!(line["worker"], "orders");
        assert_eq!(line["namespace"], "default");
        assert_eq!(line["code"], "WORKER_NAMESPACE_CONFLICT");
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_mock_answers_the_call_that_has_its_payload() {
        let dir = std::env::temp_dir().join(format!("iii-mocks-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("mocks.json");
        let mocks = json!([
            {"function": "stock::reserve", "request": {"payload": {"sku": "tea"}},
             "response": {"result": {"reserved": true}}},
            {"function": "stock::reserve", "response": {"error": {"code": "OUT", "message": "no stock"}}},
        ]);
        std::fs::write(&file, mocks.to_string()).unwrap();
        let state = EffectsState {
            mocks: Some(file),
            ..EffectsState::default()
        };

        // The call has the payload of the first mock, and one more key.
        let (index, response) = state
            .mock_of("stock::reserve", &json!({"sku": "tea", "qty": 2}))
            .unwrap();
        assert_eq!((index, &response["result"]["reserved"]), (0, &json!(true)));
        // Another payload: the mock with no payload answers.
        let (index, response) = state
            .mock_of("stock::reserve", &json!({"sku": "mate"}))
            .unwrap();
        assert_eq!((index, &response["error"]["code"]), (1, &json!("OUT")));
        // A function that no mock names, and a state with no file.
        assert!(state.mock_of("notes::save", &json!({})).is_none());
        assert!(
            EffectsState::default()
                .mock_of("stock::reserve", &json!({}))
                .is_none()
        );
        std::fs::remove_dir_all(dir).ok();
    }

    const TIERS: &str = r#"
tiers:
  browse:
    read: all
  editor:
    write:
      - resource: notes
        fields:
          tenant: ["42"]
  browse_legacy:
    read: all
    unknown:
      - legacy::export
  open:
    read: all
    unknown: all
"#;

    fn read(resource: &str, fields: &[&str]) -> Effects {
        Effects {
            read: vec![Resource {
                resource: resource.into(),
                fields: fields.iter().map(|f| f.to_string()).collect(),
            }],
            ..Effects::default()
        }
    }

    fn write(resource: &str, fields: &[&str]) -> Effects {
        Effects {
            write: vec![Resource {
                resource: resource.into(),
                fields: fields.iter().map(|f| f.to_string()).collect(),
            }],
            ..Effects::default()
        }
    }

    fn call<'a>(
        invocation_id: &'a str,
        function_id: &'a str,
        effects: Option<&'a Effects>,
        payload: &'a Value,
        worker: &'a str,
        worker_tier: Option<&'a str>,
        origin: Option<&'a str>,
    ) -> RoutedCall<'a> {
        RoutedCall {
            invocation_id,
            function_id,
            effects,
            payload,
            worker,
            worker_tier,
            origin,
        }
    }

    fn nothing(_: &str) -> Option<Effects> {
        None
    }

    #[test]
    fn without_tiers_nothing_is_tested() {
        let state = EffectsState::default();
        let payload = json!({});
        assert!(
            state
                .route(
                    call("I1", "a::b", None, &payload, "w", None, Some("gone")),
                    &nothing
                )
                .is_ok()
        );
    }

    #[test]
    fn a_read_fits_in_browse_and_a_write_does_not() {
        let state = EffectsState::parse(TIERS).unwrap();
        let payload = json!({ "tenant": "42" });
        let get = read("notes", &["tenant"]);
        let save = write("notes", &["tenant"]);
        assert!(
            state
                .route(
                    call(
                        "I1",
                        "notes::get",
                        Some(&get),
                        &payload,
                        "support",
                        Some("browse"),
                        None
                    ),
                    &nothing
                )
                .is_ok()
        );
        let refusal = state
            .route(
                call(
                    "I2",
                    "notes::save",
                    Some(&save),
                    &payload,
                    "support",
                    Some("browse"),
                    None,
                ),
                &nothing,
            )
            .unwrap_err();
        assert_eq!(refusal.code, EFFECTS_DENIED);
        assert_eq!(
            refusal.details["tier"],
            json!({ "name": "browse", "worker": "support" })
        );
        assert_eq!(
            refusal.details["denied"][0]["reason"],
            "resource_not_allowed"
        );
        assert_eq!(refusal.details["path"], json!(["notes::save"]));
    }

    #[test]
    fn the_scope_comes_from_the_payload() {
        let state = EffectsState::parse(TIERS).unwrap();
        let save = write("notes", &["tenant"]);
        let ok = json!({ "tenant": "42" });
        let other = json!({ "tenant": "99" });
        let missing = json!({});
        assert!(
            state
                .route(
                    call(
                        "I1",
                        "notes::save",
                        Some(&save),
                        &ok,
                        "w",
                        Some("editor"),
                        None
                    ),
                    &nothing
                )
                .is_ok()
        );
        let refusal = state
            .route(
                call(
                    "I2",
                    "notes::save",
                    Some(&save),
                    &other,
                    "w",
                    Some("editor"),
                    None,
                ),
                &nothing,
            )
            .unwrap_err();
        assert_eq!(refusal.details["denied"][0]["reason"], "value_not_allowed");
        assert_eq!(
            refusal.details["denied"][0]["asked"],
            json!({ "tenant": "99" })
        );
        assert_eq!(
            refusal.details["denied"][0]["allowed"],
            json!([{ "tenant": ["42"] }])
        );
        let refusal = state
            .route(
                call(
                    "I3",
                    "notes::save",
                    Some(&save),
                    &missing,
                    "w",
                    Some("editor"),
                    None,
                ),
                &nothing,
            )
            .unwrap_err();
        assert_eq!(refusal.details["denied"][0]["reason"], "field_required");
    }

    #[test]
    fn a_function_without_effects_needs_the_unknown_key() {
        let state = EffectsState::parse(TIERS).unwrap();
        let payload = json!({});
        let refusal = state
            .route(
                call(
                    "I1",
                    "legacy::export",
                    None,
                    &payload,
                    "w",
                    Some("browse"),
                    None,
                ),
                &nothing,
            )
            .unwrap_err();
        assert_eq!(
            refusal.details["denied"],
            json!([{ "level": "unknown", "function": "legacy::export", "reason": "effects_unknown" }])
        );
        assert!(
            state
                .route(
                    call(
                        "I2",
                        "legacy::export",
                        None,
                        &payload,
                        "w",
                        Some("browse_legacy"),
                        None
                    ),
                    &nothing
                )
                .is_ok()
        );
        assert!(
            state
                .route(
                    call(
                        "I3",
                        "other::fn",
                        None,
                        &payload,
                        "w",
                        Some("browse_legacy"),
                        None
                    ),
                    &nothing
                )
                .is_err()
        );
        assert!(
            state
                .route(
                    call("I4", "other::fn", None, &payload, "w", Some("open"), None),
                    &nothing
                )
                .is_ok()
        );
    }

    #[test]
    fn the_limit_of_the_starter_reaches_the_inner_call() {
        let state = EffectsState::parse(TIERS).unwrap();
        let payload = json!({ "tenant": "42" });
        let report = read("notes", &[]);
        let save = write("notes", &["tenant"]);
        let declared =
            |function_id: &str| (function_id == "reports::build").then(|| read("notes", &[]));

        // support (browse) calls reports::build, hosted by a worker with the tier editor.
        state
            .route(
                call(
                    "I1",
                    "reports::build",
                    Some(&report),
                    &payload,
                    "support",
                    Some("browse"),
                    None,
                ),
                &declared,
            )
            .unwrap();
        // reports::build calls notes::save: editor allows it, and browse does not.
        let refusal = state
            .route(
                call(
                    "I2",
                    "notes::save",
                    Some(&save),
                    &payload,
                    "reports",
                    Some("editor"),
                    Some("I1"),
                ),
                &declared,
            )
            .unwrap_err();
        assert_eq!(
            refusal.details["tier"],
            json!({ "name": "browse", "worker": "support" })
        );
        assert_eq!(refusal.details["started_by"], "support");
        assert_eq!(
            refusal.details["path"],
            json!(["reports::build", "notes::save"])
        );
        assert_eq!(
            refusal.details["denied"][0]["not_declared_by"],
            json!(["reports::build"])
        );
    }

    #[test]
    fn an_unknown_origin_is_refused_and_a_finished_one_is_forgotten() {
        let state = EffectsState::parse(TIERS).unwrap();
        let payload = json!({ "tenant": "42" });
        let get = read("notes", &["tenant"]);
        let refusal = state
            .route(
                call(
                    "I2",
                    "notes::get",
                    Some(&get),
                    &payload,
                    "w",
                    None,
                    Some("L1"),
                ),
                &nothing,
            )
            .unwrap_err();
        assert_eq!(refusal.code, EFFECTS_ORIGIN_UNKNOWN);

        state
            .route(
                call(
                    "I1",
                    "notes::get",
                    Some(&get),
                    &payload,
                    "w",
                    Some("browse"),
                    None,
                ),
                &nothing,
            )
            .unwrap();
        assert!(
            state
                .route(
                    call(
                        "I3",
                        "notes::get",
                        Some(&get),
                        &payload,
                        "w",
                        None,
                        Some("I1")
                    ),
                    &nothing
                )
                .is_ok()
        );
        state.finish("I1");
        assert!(
            state
                .route(
                    call(
                        "I4",
                        "notes::get",
                        Some(&get),
                        &payload,
                        "w",
                        None,
                        Some("I1")
                    ),
                    &nothing
                )
                .is_err()
        );
    }

    #[test]
    fn the_state_keeps_registrations_and_worker_tiers() {
        let state = EffectsState::parse(TIERS).unwrap();
        assert_eq!(state.declared("default", "notes::get"), None);
        state.set_declared("default", "notes::get", Some(read("notes", &["tenant"])));
        assert_eq!(
            state.declared("default", "notes::get"),
            Some(read("notes", &["tenant"]))
        );
        state.set_declared("default", "notes::get", None);
        assert_eq!(state.declared("default", "notes::get"), None);

        state.set_worker_tier("w1", Some("browse".into()));
        assert_eq!(state.worker_tier("w1").as_deref(), Some("browse"));

        // A tier that is not defined refuses the call.
        let payload = json!({});
        let get = read("notes", &[]);
        let refusal = state
            .route(
                call(
                    "I1",
                    "notes::get",
                    Some(&get),
                    &payload,
                    "w",
                    Some("typo"),
                    None,
                ),
                &nothing,
            )
            .unwrap_err();
        assert_eq!(refusal.details["denied"][0]["reason"], "tier_not_defined");
    }

    #[test]
    fn a_tier_word_other_than_all_is_an_error() {
        assert!(EffectsState::parse("tiers:\n  bad:\n    read: some\n").is_err());
        assert!(EffectsState::parse("tiers:\n  bad:\n    reed: all\n").is_err());
    }
}
