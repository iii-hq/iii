// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

use std::collections::HashMap;

use serde::de::{self, MapAccess, Visitor};
use serde::ser::SerializeMap;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;

use crate::function::Function;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RbacConfig {
    #[serde(default)]
    pub auth_function_id: Option<String>,
    #[serde(default)]
    pub expose_functions: Vec<FunctionFilter>,
    /// Called before a function is registered, with its `function_id`,
    /// `description`, `metadata`, `namespace`, `private`, `observable`,
    /// `args_format` (when set) and the session's `context`. An object answer
    /// may rewrite `function_id`, `description`, `metadata`, `private`,
    /// `observable` and `args_format`; anything else denies.
    #[serde(default)]
    pub on_function_registration_function_id: Option<String>,
    /// Called before an observer is created. An object answer may rewrite
    /// `function_id`, `target_function_id`, `args`, `filters` and `metadata`;
    /// anything else denies (`FORBIDDEN`).
    #[serde(default)]
    pub on_observer_registration_function_id: Option<String>,
}

/// `rbac` keys an earlier engine read and this one ignores: the key, the key
/// that replaces it and what to do.
const REMOVED_KEYS: [(&str, &str, &str); 2] = [
    (
        "on_trigger_registration_function_id",
        "on_observer_registration_function_id",
        "use on_observer_registration_function_id, which gates every observer",
    ),
    (
        "on_trigger_type_registration_function_id",
        "on_function_registration_function_id",
        "use on_function_registration_function_id: an event source is a function \
         registered with args_format and private",
    ),
];

/// Logs one `warn` for each removed key set in `rbac` whose replacement is
/// set (see [`removed_key_warnings`]).
pub(crate) fn warn_removed_keys(rbac: &Value) -> anyhow::Result<()> {
    for (key, message) in removed_key_warnings(rbac)? {
        tracing::warn!(key = %key, "{message}");
    }
    Ok(())
}

/// The removed keys set in `rbac`, each with its warning. A key set to
/// `null` (a `${VAR:}` template whose variable is unset resolves to it)
/// counts as unset, for the removed key and for its replacement alike. A
/// removed key whose replacement is not set is an error: the config relied
/// on a gate this engine reads under the replacement key only, and would
/// boot with it off.
fn removed_key_warnings(rbac: &Value) -> anyhow::Result<Vec<(&'static str, String)>> {
    let set = |key: &str| rbac.get(key).is_some_and(|value| !value.is_null());
    let mut warnings = Vec::new();
    for (key, replacement_key, replacement) in REMOVED_KEYS {
        if !set(key) {
            continue;
        }
        if !set(replacement_key) {
            anyhow::bail!("rbac.{key} is no longer read and its gate would be off: {replacement}");
        }
        warnings.push((key, format!("rbac.{key} is ignored: {replacement}")));
    }
    Ok(warnings)
}

#[derive(Debug, Clone, Serialize)]
pub struct WildcardPattern {
    raw: String,
}

impl WildcardPattern {
    pub fn new(pattern: &str) -> Self {
        Self {
            raw: pattern.to_string(),
        }
    }

    pub fn matches(&self, value: &str) -> bool {
        wildcard_match(&self.raw, value)
    }

    pub fn raw(&self) -> &str {
        &self.raw
    }
}

/// `*` stands for any text. The parts between the stars are found in order,
/// each at its first place after the one before; a part before the first star
/// starts `value`, and one after the last ends it.
fn wildcard_match(pattern: &str, value: &str) -> bool {
    let Some((first, rest)) = pattern.split_once('*') else {
        return pattern == value;
    };
    let Some(mut left) = value.strip_prefix(first) else {
        return false;
    };
    let mut last = rest;
    for part in rest.split('*') {
        last = part;
        match left.find(part) {
            Some(at) => left = &left[at + part.len()..],
            None => return false,
        }
    }
    value.ends_with(last)
}

#[derive(Debug, Clone)]
pub enum MetadataValue {
    Exact(Value),
    Wildcard(WildcardPattern),
}

impl Serialize for MetadataValue {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        // Round-trip with `parse_metadata_value`: an exact value serializes as
        // the raw JSON (so `Exact(true)` -> `true`, not `{"Exact":true}`), and a
        // wildcard as the `match("...")` string it is parsed back from. The
        // derived enum-tagged form did NOT round-trip.
        match self {
            MetadataValue::Exact(value) => value.serialize(serializer),
            MetadataValue::Wildcard(pattern) => {
                serializer.serialize_str(&format!("match(\"{}\")", pattern.raw()))
            }
        }
    }
}

impl MetadataValue {
    fn matches(&self, value: &Value) -> bool {
        match self {
            MetadataValue::Exact(expected) => value == expected,
            MetadataValue::Wildcard(pattern) => {
                if let Some(s) = value.as_str() {
                    pattern.matches(s)
                } else {
                    false
                }
            }
        }
    }
}

#[derive(Debug, Clone)]
enum FilterMatcher {
    Match(WildcardPattern),
    Metadata(HashMap<String, MetadataValue>),
}

/// One `expose_functions` rule: a matcher plus an optional namespace scope.
///
/// The namespace is optional and additive. When present, the rule applies only
/// to that namespace; when absent it applies to the `default` namespace only —
/// a rule without a namespace does NOT match a function reached in another
/// namespace.
#[derive(Debug, Clone)]
pub struct FunctionFilter {
    matcher: FilterMatcher,
    namespace: Option<String>,
}

impl FunctionFilter {
    /// A wildcard-id rule scoped to the `default` namespace. Chain
    /// [`FunctionFilter::in_namespace`] to scope it elsewhere.
    pub fn match_pattern(pattern: &str) -> Self {
        Self {
            matcher: FilterMatcher::Match(WildcardPattern::new(pattern)),
            namespace: None,
        }
    }

    /// A metadata rule scoped to the `default` namespace. Chain
    /// [`FunctionFilter::in_namespace`] to scope it elsewhere.
    pub fn metadata(map: HashMap<String, MetadataValue>) -> Self {
        Self {
            matcher: FilterMatcher::Metadata(map),
            namespace: None,
        }
    }

    /// Scope this rule to `namespace` instead of the `default` one.
    pub fn in_namespace(mut self, namespace: impl Into<String>) -> Self {
        self.namespace = Some(namespace.into());
        self
    }

    /// Whether this rule exposes `function_id` reached in `namespace`. A rule
    /// scoped to a namespace (explicit, or `default` when absent) only matches
    /// a request in that same namespace.
    pub fn matches(&self, function_id: &str, namespace: &str, metadata: Option<&Value>) -> bool {
        let rule_ns = self
            .namespace
            .as_deref()
            .unwrap_or(crate::protocol::DEFAULT_NAMESPACE);
        if rule_ns != namespace {
            return false;
        }
        match &self.matcher {
            FilterMatcher::Match(pattern) => pattern.matches(function_id),
            FilterMatcher::Metadata(expected) => {
                let Some(metadata) = metadata else {
                    return false;
                };
                let Some(obj) = metadata.as_object() else {
                    return false;
                };
                expected
                    .iter()
                    .all(|(key, matcher)| obj.get(key).is_some_and(|v| matcher.matches(v)))
            }
        }
    }
}

impl Serialize for FunctionFilter {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        // A namespace-less `match` rule keeps the compact string form; anything
        // carrying a namespace (or a metadata matcher) uses the map form so it
        // round-trips through `Deserialize`.
        match (&self.matcher, &self.namespace) {
            (FilterMatcher::Match(pattern), None) => {
                serializer.serialize_str(&format!("match(\"{}\")", pattern.raw()))
            }
            _ => {
                let mut map = serializer.serialize_map(None)?;
                match &self.matcher {
                    FilterMatcher::Match(pattern) => map.serialize_entry("match", pattern.raw())?,
                    FilterMatcher::Metadata(expected) => {
                        map.serialize_entry("metadata", expected)?
                    }
                }
                if let Some(namespace) = &self.namespace {
                    map.serialize_entry("namespace", namespace)?;
                }
                map.end()
            }
        }
    }
}

fn parse_match_pattern(s: &str) -> Option<&str> {
    let inner = s.trim().strip_prefix("match(")?.strip_suffix(')')?;
    ['"', '\'']
        .into_iter()
        .find_map(|quote| inner.strip_prefix(quote)?.strip_suffix(quote))
}

fn parse_metadata_value(value: Value) -> MetadataValue {
    if let Some(s) = value.as_str()
        && let Some(pattern) = parse_match_pattern(s)
    {
        return MetadataValue::Wildcard(WildcardPattern::new(pattern));
    }
    MetadataValue::Exact(value)
}

impl<'de> Deserialize<'de> for FunctionFilter {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct FilterVisitor;

        impl<'de> Visitor<'de> for FilterVisitor {
            type Value = FunctionFilter;

            fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
                formatter.write_str("a match(\"pattern\") string or a map with 'metadata' key")
            }

            fn visit_str<E>(self, v: &str) -> Result<Self::Value, E>
            where
                E: de::Error,
            {
                if let Some(pattern) = parse_match_pattern(v) {
                    Ok(FunctionFilter {
                        matcher: FilterMatcher::Match(WildcardPattern::new(pattern)),
                        namespace: None,
                    })
                } else {
                    Err(de::Error::custom(format!(
                        "expected match(\"pattern\"), got: {}",
                        v
                    )))
                }
            }

            fn visit_map<M>(self, mut map: M) -> Result<Self::Value, M::Error>
            where
                M: MapAccess<'de>,
            {
                let mut metadata_map: HashMap<String, MetadataValue> = HashMap::new();
                let mut match_pattern: Option<WildcardPattern> = None;
                let mut namespace: Option<String> = None;

                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "metadata" => {
                            let inner: HashMap<String, Value> = map.next_value()?;
                            for (k, v) in inner {
                                metadata_map.insert(k, parse_metadata_value(v));
                            }
                        }
                        // Map form of a wildcard rule, e.g. `{ match: "svc::*" }`.
                        // The raw pattern is taken as-is (no `match("...")` wrapper).
                        "match" => {
                            let raw: String = map.next_value()?;
                            match_pattern = Some(WildcardPattern::new(&raw));
                        }
                        "namespace" => {
                            namespace = Some(map.next_value()?);
                        }
                        // Reject unknown keys: a typo like `namesapce` would
                        // otherwise be discarded, silently leaving the rule
                        // scoped to `default` — an authz misconfiguration. Fail
                        // at parse time instead.
                        other => {
                            let _: Value = map.next_value()?;
                            return Err(de::Error::custom(format!(
                                "unknown key '{other}' in expose_functions filter; \
                                 expected 'match', 'metadata', or 'namespace'"
                            )));
                        }
                    }
                }

                let matcher = match (match_pattern, metadata_map.is_empty()) {
                    (Some(pattern), true) => FilterMatcher::Match(pattern),
                    (None, false) => FilterMatcher::Metadata(metadata_map),
                    (Some(_), false) => {
                        return Err(de::Error::custom(
                            "a filter has either a 'match' or a 'metadata' key, not both",
                        ));
                    }
                    (None, true) => {
                        return Err(de::Error::custom(
                            "expected a 'match' or 'metadata' key with filter conditions",
                        ));
                    }
                };
                Ok(FunctionFilter { matcher, namespace })
            }
        }

        deserializer.deserialize_any(FilterVisitor)
    }
}

// RBAC decision flow (post-fix):
//
//     InvokeFunction with session.config.rbac
//     │
//     ▼
//  1. function_id in forbidden_functions?   ── yes ──► DENY
//                       │ no
//                       ▼
//  2. function_id in allowed_functions?     ── yes ──► ALLOW
//                       │ no
//                       ▼
//  3. function_id in INFRASTRUCTURE_FUNCTIONS? ─ yes ─► ALLOW
//                       │ no
//                       ▼
//  4. any(expose_functions filter matches)? ── yes ──► ALLOW
//                       │ no
//                       ▼
//                     DENY (FORBIDDEN)
//
// The RBAC carve-out keys on this exact slice: only these specific builtin ids
// are always allowed regardless of `expose_functions`.
//
// The middleware bypass (see engine/src/engine/mod.rs) keys on a different,
// broader predicate — `Engine::is_engine_owned_builtin` — which lets ALL
// engine-registered `engine::*` builtins (introspection, queue ops, …) skip
// the operator's middleware, while a worker-registered `engine::foo` (which
// owns a `function_owners` entry) still goes through it. Ownership, not the
// `engine::` prefix, is what makes the bypass safe: naming a worker function
// `engine::foo` cannot evade the middleware.
//
// INFRASTRUCTURE_FUNCTIONS is part of iii's public contract. Within a
// major version, it is additive-only: IDs are never removed from the
// carve-out except for a documented security fix, which MUST be called
// out in release notes and landed alongside a deprecation/migration
// note. Renames keep both old and new IDs in the slice through at least
// one major version. Security-driven removal is the only narrow
// exception to additive-only.
const INFRASTRUCTURE_FUNCTIONS: &[&str] = &[
    "engine::channels::create",
    "engine::workers::register",
    "engine::log::info",
    "engine::log::warn",
    "engine::log::error",
    "engine::log::debug",
    "engine::log::trace",
    "engine::baggage::get",
    "engine::baggage::set",
    "engine::baggage::get_all",
];

/// Whether one scoped grant covers `function_id`.
///
/// A grant is an exact id or a wildcard. Both spellings of the wildcard are
/// accepted: bare (`svc::*`), which is what anyone writes in a list of grants,
/// and wrapped (`match("svc::*")`), which is the form `expose_functions` uses —
/// an operator who learned one should not be told the other is invalid.
fn grant_matches(grant: &str, function_id: &str) -> bool {
    // Unwrap first, so `match("svc::get")` — wrapped and with no wildcard in it
    // — is compared as the id it names rather than as the literal it is written
    // as. A grant that never matches anything is worse than a rejected one.
    // Without a star, a pattern matches the id it is.
    wildcard_match(parse_match_pattern(grant).unwrap_or(grant), function_id)
}

/// Every input here is namespace-aware except the denials, and that is
/// deliberate:
///
/// - `forbidden_functions` is **global**. A denial that held in one namespace
///   and not another is a denial nobody can reason about, and deny-wins is the
///   side to fail on. It also wins over the infrastructure carve-out.
/// - `session_namespaces` carries the auth function's scoped grants:
///   `{ "orders": ["svc::*"] }`. A grant applies in the namespace that names it
///   and nowhere else. Patterns use the same wildcard syntax as
///   `expose_functions`, so an operator writes one thing in two places.
/// - `allowed_functions` is what an auth function returns when it names no
///   namespace. It applies in [`DEFAULT_NAMESPACE`] only. It used to apply
///   everywhere, which meant a grant issued for one tenant answered for every
///   other tenant exposing the same function id — the leak this signature
///   exists to close.
/// - `expose_functions` filters are namespace-scoped already: a rule matches
///   only in the namespace it names, or `default` when it names none.
pub fn is_function_allowed(
    function_id: &str,
    namespace: &str,
    config: Option<RbacConfig>,
    session_namespaces: &HashMap<String, Vec<String>>,
    allowed_functions: &[String],
    forbidden_functions: &[String],
    function: Option<&Function>,
) -> bool {
    is_function_allowed_ref(
        function_id,
        namespace,
        config.as_ref(),
        session_namespaces,
        allowed_functions,
        forbidden_functions,
        function,
    )
}

pub(crate) fn is_function_allowed_ref(
    function_id: &str,
    namespace: &str,
    config: Option<&RbacConfig>,
    session_namespaces: &HashMap<String, Vec<String>>,
    allowed_functions: &[String],
    forbidden_functions: &[String],
    function: Option<&Function>,
) -> bool {
    if forbidden_functions.iter().any(|f| f == function_id) {
        if INFRASTRUCTURE_FUNCTIONS.contains(&function_id) {
            tracing::warn!(
                function_id = %function_id,
                "auth function forbids infrastructure function '{}' — worker may behave unpredictably (connection setup, logging, or context propagation may be blocked)",
                function_id
            );
        }
        return false;
    }

    // A grant that names this namespace, by exact id or by pattern.
    if let Some(granted) = session_namespaces.get(namespace)
        && granted
            .iter()
            .any(|grant| grant_matches(grant, function_id))
    {
        return true;
    }

    // A grant that names no namespace answers in `default` and nowhere else.
    if namespace == crate::protocol::DEFAULT_NAMESPACE
        && allowed_functions.iter().any(|f| f == function_id)
    {
        return true;
    }

    if INFRASTRUCTURE_FUNCTIONS.contains(&function_id) {
        return true;
    }

    if let Some(config) = config {
        let metadata = function.and_then(|f| f.metadata.as_ref());

        config
            .expose_functions
            .iter()
            .any(|filter| filter.matches(function_id, namespace, metadata))
    } else {
        true
    }
}

impl<'de> Deserialize<'de> for WildcardPattern {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let s = String::deserialize(deserializer)?;
        Ok(WildcardPattern::new(&s))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn wildcard_exact_match() {
        let p = WildcardPattern::new("hello::world");
        assert!(p.matches("hello::world"));
        assert!(!p.matches("hello::worl"));
        assert!(!p.matches("hello::worldx"));
    }

    #[test]
    fn wildcard_prefix() {
        let p = WildcardPattern::new("engine::*");
        assert!(p.matches("engine::foo"));
        assert!(p.matches("engine::bar::baz"));
        assert!(!p.matches("other::foo"));
    }

    #[test]
    fn wildcard_suffix() {
        let p = WildcardPattern::new("*::public");
        assert!(p.matches("api::public"));
        assert!(p.matches("x::y::public"));
        assert!(!p.matches("api::private"));
    }

    #[test]
    fn wildcard_contains() {
        let p = WildcardPattern::new("*public*");
        assert!(p.matches("public"));
        assert!(p.matches("mypublicfn"));
        assert!(p.matches("public_api"));
        assert!(!p.matches("private"));
    }

    #[test]
    fn wildcard_star_matches_all() {
        let p = WildcardPattern::new("*");
        assert!(p.matches("anything"));
        assert!(p.matches(""));
    }

    #[test]
    fn wildcard_middle() {
        let p = WildcardPattern::new("api::*::read");
        assert!(p.matches("api::users::read"));
        assert!(p.matches("api::orders::read"));
        assert!(!p.matches("api::users::write"));
    }

    #[test]
    fn metadata_exact_match() {
        let mv = MetadataValue::Exact(json!(true));
        assert!(mv.matches(&json!(true)));
        assert!(!mv.matches(&json!(false)));
    }

    #[test]
    fn metadata_wildcard_match() {
        let mv = MetadataValue::Wildcard(WildcardPattern::new("*public*"));
        assert!(mv.matches(&json!("mypublic")));
        assert!(!mv.matches(&json!("private")));
        assert!(!mv.matches(&json!(42))); // non-string
    }

    #[test]
    fn filter_match_pattern() {
        let filter = FunctionFilter::match_pattern("test::ew::*");
        assert!(filter.matches("test::ew::echo", "default", None));
        assert!(!filter.matches("test::other::echo", "default", None));
    }

    #[test]
    fn filter_metadata() {
        let mut meta = HashMap::new();
        meta.insert("public".to_string(), MetadataValue::Exact(json!(true)));
        let filter = FunctionFilter::metadata(meta);

        assert!(filter.matches("any", "default", Some(&json!({"public": true}))));
        assert!(!filter.matches("any", "default", Some(&json!({"public": false}))));
        assert!(!filter.matches("any", "default", None));
    }

    #[test]
    fn parse_match_pattern_valid() {
        assert_eq!(
            parse_match_pattern("match(\"engine::*\")"),
            Some("engine::*")
        );
        assert_eq!(parse_match_pattern("match('engine::*')"), Some("engine::*"));
    }

    #[test]
    fn parse_match_pattern_invalid() {
        assert_eq!(parse_match_pattern("engine::*"), None);
        assert_eq!(parse_match_pattern("match(engine::*)"), None);
    }

    #[test]
    fn deserialize_config_yaml() {
        let yaml = r#"
            auth_function_id: my-project::auth
            expose_functions:
              - match("test::ew::*")
              - metadata:
                  public: true
        "#;
        let config: RbacConfig = serde_yaml::from_str(yaml).unwrap();
        assert_eq!(
            config.auth_function_id,
            Some("my-project::auth".to_string())
        );
        assert_eq!(config.expose_functions.len(), 2);
        assert!(config.on_function_registration_function_id.is_none());
        assert!(config.on_observer_registration_function_id.is_none());
    }

    /// The registration hooks of earlier engines load, and are ignored: the
    /// config parses, nothing reads them, and loading it warns once per key,
    /// naming what replaces it. The warnings are checked as computed, not
    /// through a log capture: tracing's callsite interest is process-wide,
    /// and a test on another thread logging through the same callsite makes
    /// a thread-local capture miss lines.
    #[tokio::test]
    async fn removed_registration_hooks_are_ignored_with_one_warning_each() {
        let yaml = r#"
            on_trigger_registration_function_id: my-project::on-reg
            on_trigger_type_registration_function_id: my-project::on-type-reg
            on_observer_registration_function_id: my-project::on-observe
            on_function_registration_function_id: my-project::on-function
            expose_functions: []
        "#;
        let config: RbacConfig = serde_yaml::from_str(yaml).unwrap();
        assert_eq!(
            config.on_observer_registration_function_id,
            Some("my-project::on-observe".to_string())
        );
        let reencoded = serde_json::to_value(&config).unwrap();
        for (key, _, _) in REMOVED_KEYS {
            assert!(reencoded.get(key).is_none(), "{key}");
        }

        let raw: Value = serde_yaml::from_str(yaml).unwrap();
        let warnings = removed_key_warnings(&raw).expect("the replacements are set");
        let expected = [
            (
                "on_trigger_registration_function_id",
                "on_observer_registration_function_id",
            ),
            (
                "on_trigger_type_registration_function_id",
                "on_function_registration_function_id",
            ),
        ];
        assert_eq!(warnings.len(), expected.len(), "{warnings:?}");
        for ((key, message), (expected_key, replacement)) in warnings.iter().zip(expected) {
            assert_eq!(*key, expected_key);
            assert!(
                message.starts_with(&format!("rbac.{key} is ignored")),
                "{message}"
            );
            assert!(message.contains(replacement), "{message}");
        }
        let engine = std::sync::Arc::new(crate::engine::Engine::new());
        <super::super::WorkerManager as crate::workers::traits::Worker>::create(
            engine,
            Some(serde_json::json!({ "host": "127.0.0.1", "port": 0, "rbac": raw })),
        )
        .await
        .expect("the config loads");
    }

    /// A key set to `null`, as a `${VAR:}` template with the variable unset
    /// leaves it, is unset: a removed key alone is no error and no warning,
    /// and a replacement set to `null` does not count as set.
    #[test]
    fn a_null_rbac_key_counts_as_unset() {
        for removed in [
            "on_trigger_registration_function_id",
            "on_trigger_type_registration_function_id",
        ] {
            let warnings = removed_key_warnings(&serde_json::json!({ (removed): null }))
                .expect("a null removed key is unset");
            assert!(warnings.is_empty(), "{removed}: {warnings:?}");
        }
        let both_null = serde_json::json!({
            "on_trigger_registration_function_id": null,
            "on_observer_registration_function_id": null,
        });
        assert!(removed_key_warnings(&both_null).unwrap().is_empty());
        let replacement_null = serde_json::json!({
            "on_trigger_registration_function_id": "hook::x",
            "on_observer_registration_function_id": null,
        });
        let err = removed_key_warnings(&replacement_null).unwrap_err();
        assert!(
            err.to_string()
                .contains("on_observer_registration_function_id"),
            "{err}"
        );
    }

    #[test]
    fn access_resolution_forbidden_takes_precedence() {
        let config = RbacConfig {
            auth_function_id: None,
            expose_functions: vec![FunctionFilter::match_pattern("*")],
            on_function_registration_function_id: None,
            on_observer_registration_function_id: None,
        };
        let allowed = vec!["test::fn".to_string()];
        let forbidden = vec!["test::fn".to_string()];
        assert!(!is_function_allowed(
            "test::fn",
            crate::protocol::DEFAULT_NAMESPACE,
            Some(config),
            &HashMap::new(),
            &allowed,
            &forbidden,
            None
        ));
    }

    #[test]
    fn access_resolution_allowed_overrides_expose() {
        let config = RbacConfig {
            auth_function_id: None,
            expose_functions: vec![],
            on_function_registration_function_id: None,
            on_observer_registration_function_id: None,
        };
        let allowed = vec!["test::fn".to_string()];
        assert!(is_function_allowed(
            "test::fn",
            crate::protocol::DEFAULT_NAMESPACE,
            Some(config),
            &HashMap::new(),
            &allowed,
            &[],
            None
        ));
    }

    #[test]
    fn access_resolution_channel_create_always_allowed() {
        let config = RbacConfig {
            auth_function_id: None,
            expose_functions: vec![],
            on_function_registration_function_id: None,
            on_observer_registration_function_id: None,
        };
        assert!(is_function_allowed(
            "engine::channels::create",
            crate::protocol::DEFAULT_NAMESPACE,
            Some(config),
            &HashMap::new(),
            &[],
            &[],
            None
        ));
    }

    #[test]
    fn access_resolution_deny_by_default() {
        let config = RbacConfig {
            auth_function_id: None,
            expose_functions: vec![FunctionFilter::match_pattern("api::*")],
            on_function_registration_function_id: None,
            on_observer_registration_function_id: None,
        };
        assert!(!is_function_allowed(
            "internal::fn",
            crate::protocol::DEFAULT_NAMESPACE,
            Some(config),
            &HashMap::new(),
            &[],
            &[],
            None
        ));
    }

    fn rbac_config_with_expose(patterns: &[&str]) -> RbacConfig {
        RbacConfig {
            auth_function_id: None,
            expose_functions: patterns
                .iter()
                .map(|p| FunctionFilter::match_pattern(p))
                .collect(),
            on_function_registration_function_id: None,
            on_observer_registration_function_id: None,
        }
    }

    #[test]
    fn infrastructure_functions_always_allowed() {
        for id in INFRASTRUCTURE_FUNCTIONS {
            // Empty expose_functions
            let config = rbac_config_with_expose(&[]);
            assert!(
                is_function_allowed(
                    id,
                    crate::protocol::DEFAULT_NAMESPACE,
                    Some(config),
                    &HashMap::new(),
                    &[],
                    &[],
                    None
                ),
                "expected {} to be allowed with empty expose_functions",
                id
            );

            // Unrelated expose pattern
            let config = rbac_config_with_expose(&["api::*"]);
            assert!(
                is_function_allowed(
                    id,
                    crate::protocol::DEFAULT_NAMESPACE,
                    Some(config),
                    &HashMap::new(),
                    &[],
                    &[],
                    None
                ),
                "expected {} to be allowed when only api::* exposed",
                id
            );
        }
    }

    fn grants(pairs: &[(&str, &[&str])]) -> HashMap<String, Vec<String>> {
        pairs
            .iter()
            .map(|(ns, ids)| {
                (
                    ns.to_string(),
                    ids.iter().map(|id| id.to_string()).collect(),
                )
            })
            .collect()
    }

    fn rbac_denying_everything() -> RbacConfig {
        // No `expose_functions`, so nothing gets through on the operator's
        // config alone. Whatever passes below passed on the session's grants.
        rbac_config_with_expose(&["nothing::matches"])
    }

    #[test]
    fn scoped_grant_answers_in_its_own_namespace_only() {
        let scoped = grants(&[("orders", &["svc::get"])]);
        assert!(is_function_allowed(
            "svc::get",
            "orders",
            Some(rbac_denying_everything()),
            &scoped,
            &[],
            &[],
            None,
        ));
        // The same id, the same session, a namespace nobody granted.
        assert!(!is_function_allowed(
            "svc::get",
            "analytics",
            Some(rbac_denying_everything()),
            &scoped,
            &[],
            &[],
            None,
        ));
    }

    #[test]
    fn scoped_grant_accepts_a_wildcard_in_either_spelling() {
        for grant in ["svc::*", "match(\"svc::*\")"] {
            let scoped = grants(&[("orders", &[grant])]);
            assert!(
                is_function_allowed(
                    "svc::get",
                    "orders",
                    Some(rbac_denying_everything()),
                    &scoped,
                    &[],
                    &[],
                    None,
                ),
                "expected grant {grant} to cover svc::get"
            );
            assert!(
                !is_function_allowed(
                    "other::get",
                    "orders",
                    Some(rbac_denying_everything()),
                    &scoped,
                    &[],
                    &[],
                    None,
                ),
                "grant {grant} must not cover an unrelated id"
            );
        }
    }

    #[test]
    fn scoped_grant_accepts_an_exact_id_in_either_spelling() {
        for grant in ["svc::get", "match(\"svc::get\")"] {
            let scoped = grants(&[("orders", &[grant])]);
            assert!(
                is_function_allowed(
                    "svc::get",
                    "orders",
                    Some(rbac_denying_everything()),
                    &scoped,
                    &[],
                    &[],
                    None,
                ),
                "expected grant {grant} to cover svc::get"
            );
        }
    }

    #[test]
    fn a_namespace_key_alone_grants_nothing() {
        // Present with an empty list: the session may declare and address the
        // namespace, and gets no function grants inside it.
        let scoped = grants(&[("orders", &[])]);
        assert!(!is_function_allowed(
            "svc::get",
            "orders",
            Some(rbac_denying_everything()),
            &scoped,
            &[],
            &[],
            None,
        ));
    }

    #[test]
    fn unscoped_allowed_functions_apply_in_default_only() {
        let allowed = vec!["svc::get".to_string()];
        assert!(is_function_allowed(
            "svc::get",
            crate::protocol::DEFAULT_NAMESPACE,
            Some(rbac_denying_everything()),
            &HashMap::new(),
            &allowed,
            &[],
            None,
        ));
        // The leak this signature exists to close: a grant issued with no
        // namespace used to answer for every tenant exposing the same id.
        assert!(!is_function_allowed(
            "svc::get",
            "orders",
            Some(rbac_denying_everything()),
            &HashMap::new(),
            &allowed,
            &[],
            None,
        ));
    }

    #[test]
    fn forbidden_stays_global_across_namespaces() {
        let scoped = grants(&[("orders", &["svc::get"])]);
        let forbidden = vec!["svc::get".to_string()];
        for namespace in [crate::protocol::DEFAULT_NAMESPACE, "orders", "analytics"] {
            assert!(
                !is_function_allowed(
                    "svc::get",
                    namespace,
                    Some(rbac_denying_everything()),
                    &scoped,
                    &[],
                    &forbidden,
                    None,
                ),
                "a denial must hold in {namespace} too"
            );
        }
    }

    #[test]
    fn infrastructure_stays_reachable_from_a_scoped_namespace() {
        // A session scoped to `orders` still needs to log, register, and open
        // channels from there, or it cannot work at all.
        let scoped = grants(&[("orders", &[])]);
        for id in INFRASTRUCTURE_FUNCTIONS.iter() {
            assert!(
                is_function_allowed(
                    id,
                    "orders",
                    Some(rbac_denying_everything()),
                    &scoped,
                    &[],
                    &[],
                    None,
                ),
                "expected {id} to stay reachable in a scoped namespace"
            );
        }
    }

    #[test]
    fn expose_filter_without_namespace_matches_only_default() {
        let config = rbac_config_with_expose(&["svc::*"]);
        // In `default`, the namespace-less rule exposes the id.
        assert!(is_function_allowed(
            "svc::get",
            crate::protocol::DEFAULT_NAMESPACE,
            Some(config.clone()),
            &HashMap::new(),
            &[],
            &[],
            None,
        ));
        // In another namespace it does NOT — a rule without a namespace is
        // scoped to `default`.
        assert!(!is_function_allowed(
            "svc::get",
            "orders",
            Some(config),
            &HashMap::new(),
            &[],
            &[],
            None,
        ));
    }

    #[test]
    fn expose_filter_with_namespace_matches_only_that_namespace() {
        let config = RbacConfig {
            auth_function_id: None,
            expose_functions: vec![FunctionFilter::match_pattern("svc::*").in_namespace("orders")],
            on_function_registration_function_id: None,
            on_observer_registration_function_id: None,
        };
        // Exposed in the rule's namespace.
        assert!(is_function_allowed(
            "svc::get",
            "orders",
            Some(config.clone()),
            &HashMap::new(),
            &[],
            &[],
            None,
        ));
        // Not in `default`, nor in any other namespace.
        assert!(!is_function_allowed(
            "svc::get",
            crate::protocol::DEFAULT_NAMESPACE,
            Some(config.clone()),
            &HashMap::new(),
            &[],
            &[],
            None,
        ));
        assert!(!is_function_allowed(
            "svc::get",
            "analytics",
            Some(config),
            &HashMap::new(),
            &[],
            &[],
            None,
        ));
    }

    #[test]
    fn function_filter_round_trips_through_serde() {
        // A metadata filter (exact + wildcard) scoped to a namespace.
        let mut map = HashMap::new();
        map.insert(
            "public".to_string(),
            MetadataValue::Exact(Value::Bool(true)),
        );
        map.insert(
            "scope".to_string(),
            MetadataValue::Wildcard(WildcardPattern::new("team-*")),
        );
        let filter = FunctionFilter::metadata(map).in_namespace("team");

        let text = serde_json::to_string(&filter).expect("serialize");
        let back: FunctionFilter = serde_json::from_str(&text).expect("deserialize");

        // The metadata match survives the round-trip: `Exact(true)` stays `true`,
        // not `{"Exact":true}` (the derived enum form's bug).
        let meta = serde_json::json!({ "public": true, "scope": "team-alpha" });
        assert!(back.matches("svc::get", "team", Some(&meta)));
        // A wrong exact value no longer matches.
        let wrong = serde_json::json!({ "public": false, "scope": "team-alpha" });
        assert!(!back.matches("svc::get", "team", Some(&wrong)));
        // The namespace scope is preserved through the round-trip.
        assert!(!back.matches("svc::get", "default", Some(&meta)));

        // A namespace-less `match` rule round-trips as the compact string form.
        let m = FunctionFilter::match_pattern("api::*");
        let mt = serde_json::to_string(&m).expect("serialize match");
        let mb: FunctionFilter = serde_json::from_str(&mt).expect("deserialize match");
        assert!(mb.matches("api::x", crate::protocol::DEFAULT_NAMESPACE, None));
    }

    #[test]
    fn infrastructure_functions_respect_forbidden_list() {
        for id in INFRASTRUCTURE_FUNCTIONS {
            let config = rbac_config_with_expose(&[]);
            let forbidden = vec![id.to_string()];
            assert!(
                !is_function_allowed(
                    id,
                    crate::protocol::DEFAULT_NAMESPACE,
                    Some(config),
                    &HashMap::new(),
                    &[],
                    &forbidden,
                    None
                ),
                "expected {} to be denied when present in forbidden_functions",
                id
            );
        }
    }

    #[test]
    fn infrastructure_functions_respect_allowed_list() {
        for id in INFRASTRUCTURE_FUNCTIONS {
            let config = rbac_config_with_expose(&[]);
            let allowed = vec![id.to_string()];
            assert!(
                is_function_allowed(
                    id,
                    crate::protocol::DEFAULT_NAMESPACE,
                    Some(config),
                    &HashMap::new(),
                    &allowed,
                    &[],
                    None
                ),
                "expected {} to remain allowed when also in allowed_functions",
                id
            );
        }
    }

    #[test]
    fn discovery_functions_still_gated() {
        let discovery_ids = [
            "engine::functions::list",
            "engine::functions::info",
            "engine::workers::list",
            "engine::workers::info",
            "engine::traces::list",
            "engine::queue::list_topics",
            "engine::health::check",
            "engine::alerts::list",
        ];
        for id in discovery_ids {
            let config = rbac_config_with_expose(&[]);
            assert!(
                !is_function_allowed(
                    id,
                    crate::protocol::DEFAULT_NAMESPACE,
                    Some(config),
                    &HashMap::new(),
                    &[],
                    &[],
                    None
                ),
                "expected discovery id {} to be denied with empty expose_functions",
                id
            );
        }
    }

    #[test]
    fn discovery_functions_allowed_via_expose() {
        let config = rbac_config_with_expose(&["engine::functions::*"]);
        assert!(is_function_allowed(
            "engine::functions::list",
            crate::protocol::DEFAULT_NAMESPACE,
            Some(config),
            &HashMap::new(),
            &[],
            &[],
            None
        ));
    }

    /// BUG REPRODUCTION INVERTED: on this branch (with the carve-out), the
    /// reporter's config must ALLOW the infrastructure IDs that main DENIES.
    /// Run the SAME assertion block here but expect the opposite outcome.
    /// This test passing here is proof the fix works end-to-end.
    #[test]
    fn bug_repro_infra_calls_allowed_under_reporter_config_post_fix() {
        let config = RbacConfig {
            auth_function_id: None,
            expose_functions: vec![
                FunctionFilter::match_pattern("api::*"),
                FunctionFilter::match_pattern("session::*"),
                FunctionFilter::match_pattern("stream::*"),
                FunctionFilter::match_pattern("state::*"),
            ],
            on_function_registration_function_id: None,
            on_observer_registration_function_id: None,
        };

        for id in [
            "engine::log::info",
            "engine::workers::register",
            "engine::baggage::get",
            "engine::baggage::set",
        ] {
            assert!(
                is_function_allowed(
                    id,
                    crate::protocol::DEFAULT_NAMESPACE,
                    Some(config.clone()),
                    &HashMap::new(),
                    &[],
                    &[],
                    None
                ),
                "FIX REGRESSION: expected {} to be ALLOWED on the fix branch with reporter's config",
                id
            );
        }
    }

    #[test]
    fn no_rbac_config_still_allows_everything() {
        for id in INFRASTRUCTURE_FUNCTIONS.iter().chain(
            [
                "engine::functions::list",
                "engine::workers::list",
                "api::anything",
                "internal::private",
            ]
            .iter(),
        ) {
            assert!(
                is_function_allowed(
                    id,
                    crate::protocol::DEFAULT_NAMESPACE,
                    None,
                    &HashMap::new(),
                    &[],
                    &[],
                    None
                ),
                "expected {} to be allowed when config is None",
                id
            );
        }
    }

    #[test]
    fn wildcards_match_parts_in_order_and_hold_both_ends() {
        for (pattern, value, matches) in [
            ("*", "", true),
            ("svc", "svc", true),
            ("svc", "svc::a", false),
            ("svc::*", "svc::", true),
            ("svc::*", "a::svc::b", false),
            ("*::list", "a::list::b", false),
            ("*::list", "a::list::b::list", true),
            ("a*b*c", "aXbYc", true),
            ("a*b*c", "aXcYb", false),
            ("ab*ba", "aba", false),
            ("**é*", "né", true),
        ] {
            assert_eq!(wildcard_match(pattern, value), matches, "{pattern} {value}");
        }
    }

    /// A lone quote is not a wrapped pattern, and reading it must not panic:
    /// an auth function's grants reach this code as it wrote them.
    #[test]
    fn a_match_with_one_quote_is_not_a_pattern() {
        for broken in ["match(\")", "match(')", "match(\"')", "match()"] {
            assert_eq!(parse_match_pattern(broken), None, "{broken}");
            assert!(!grant_matches(broken, "svc::a"));
        }
        assert_eq!(parse_match_pattern(" match(\"\") "), Some(""));
    }
}
