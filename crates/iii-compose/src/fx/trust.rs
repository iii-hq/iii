// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! Who compose trusts (iii fx): the ceiling of the grade of each worker it starts, which it hands
//! the worker in `III_FX`. The engine counts the lower of a function's grade in `interface.json`
//! and the ceiling of its worker.
//!
//! | Source of the container                                   | Ceiling         |
//! | --------------------------------------------------------- | --------------- |
//! | `path://`, its `interface.json` proven ([`super::proof`])  | `confirmed`     |
//! | `path://`, its `interface.json` the word of its author     | `self-declared` |
//! | default registry, lock author `iii`                       | `confirmed`     |
//! | default registry, lock author in `fx.trust.authors`       | `confirmed`     |
//! | default registry, another author or no author in the lock | `self-declared` |
//! | another registry, any author                              | `self-declared` |
//!
//! The author is the registry's word, over HTTPS, kept in the lock: compose reads no network at
//! start. A worker that replaces its SDK can send any ceiling; only a sealed VM stops that.

use std::collections::{BTreeMap, BTreeSet};

use schemars::JsonSchema;
use serde::{Deserialize, Deserializer};

use crate::config::{ComposeFile, Container, WorkerSource};
use crate::registry::DEFAULT_REGISTRY;
use crate::state::ChildRecord;

/// The author whose packages compose always trusts: iii's own organization.
pub const TRUSTED_AUTHOR: &str = "iii";

/// A worker with `fx.allowed_effects` registered, but the engine holds no effect sets for it: its SDK does not
/// read `III_FX`. Compose stops it, and no `restart:` attempt follows.
pub const EFFECT_SETS_NOT_APPLIED: &str = "FX_ALLOWED_EFFECTS_NOT_APPLIED";

/// The highest grade a worker's functions can have: what compose puts in `III_FX`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ceiling {
    /// No cap: a grade is at most `confirmed`.
    Confirmed,
    /// The grade of an untrusted worker: its own word.
    SelfDeclared,
}

impl Ceiling {
    /// The grade, as the engine spells it.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Confirmed => "confirmed",
            Self::SelfDeclared => "self-declared",
        }
    }

    /// The value of `III_FX`: `{"ceiling":"<grade>"}`.
    pub fn env_value(self) -> String {
        serde_json::json!({ "ceiling": self.as_str() }).to_string()
    }
}

/// The ceiling of `container`, from its source, the author its lock entry records, and the
/// authors of `fx.trust.authors` (`trusted`). The compare is exact: `anthony-iii` is not `iii`.
pub fn ceiling(container: &Container, trusted: &BTreeSet<String>) -> Ceiling {
    match &container.worker {
        WorkerSource::Path { .. } => Ceiling::Confirmed,
        WorkerSource::Package { .. } => match recorded_author(container) {
            Some(author) if author == TRUSTED_AUTHOR || trusted.contains(author) => {
                Ceiling::Confirmed
            }
            _ => Ceiling::SelfDeclared,
        },
    }
}

/// The author the lock records for the package of `container`, for the default registry only:
/// another registry's word on an author counts for nothing.
fn recorded_author(container: &Container) -> Option<&str> {
    let package = container.resolved_package.as_ref()?;
    if package.registry != DEFAULT_REGISTRY {
        return None;
    }
    package.author.as_deref()
}

/// Whether `container` is a package of the default registry whose lock entry records no author:
/// a lock written before iii fx, or a worker of no organization. `compose::update` records it.
pub(crate) fn unrecorded_author(container: &Container) -> bool {
    let WorkerSource::Package { reference } = &container.worker else {
        return false;
    };
    match &container.resolved_package {
        Some(package) => package.registry == DEFAULT_REGISTRY && package.author.is_none(),
        None => crate::registry::split_reference(reference).0 == DEFAULT_REGISTRY,
    }
}

/// Lays `III_FX` over `env` for container `key` of `file`, for both host and VM starts.
pub(crate) fn layer_fx_env(file: &ComposeFile, key: &str, env: &mut BTreeMap<String, String>) {
    if let Some(container) = file.containers.get(key) {
        let ceiling = super::proof::ceiling_now(file, container);
        let allowed_effects = container.fx.allowed_effects();
        let value = if allowed_effects.is_empty() {
            ceiling.env_value()
        } else {
            serde_json::json!({ "ceiling": ceiling.as_str(), "allowed_effects": allowed_effects })
                .to_string()
        };
        env.insert(crate::spawn::FX_ENV.to_string(), value);
    }
}

/// Whether the child of `record`, container `key`, started with another ceiling than `file` gives
/// it now: an author, or its trust, came or went.
pub(crate) fn is_outdated(file: &ComposeFile, key: &str, record: &ChildRecord) -> bool {
    let (Some(started), Some(container)) = (&record.ceiling, file.containers.get(key)) else {
        return false;
    };
    started != ceiling(container, &file.fx.trusted_authors).as_str()
}

/// Warns once in `operation` (else on the daemon's output) that container `key` starts with the
/// ceiling `self-declared` because its lock entry records no author.
pub(crate) async fn warn_unrecorded_author(
    key: &str,
    container: &Container,
    operation: Option<&crate::operation::Operation>,
) {
    if !unrecorded_author(container) {
        return;
    }
    let detail = format!(
        "worker-compose.lock records no author for container '{key}', so its effects count as \
         self-declared at most. Run `iii call compose::update worker={key}` to record its author, \
         then `iii call compose::restart worker={key}`."
    );
    warn(operation, "fx-author", key, detail).await;
}

/// Warns in `operation` (else on the daemon's output) that container `key` runs with an older
/// trust than the one Compose holds.
pub(crate) async fn warn_outdated(key: &str, operation: Option<&crate::operation::Operation>) {
    let detail = format!(
        "container '{key}' still runs with the trust that it started with. Run `iii compose --up` \
         or `iii call compose::restart worker={key}` to apply the trust of the file."
    );
    warn(operation, "fx-trust", key, detail).await;
}

async fn warn(
    operation: Option<&crate::operation::Operation>,
    kind: &str,
    key: &str,
    detail: String,
) {
    match operation {
        Some(operation) => {
            operation
                .warn_once(format!("{kind}/{key}"), key, detail)
                .await
        }
        None => crate::report::daemon_line(&format!("warning: {key}: {detail}"), true),
    }
}

/// Whether `handle` is a registry author's handle: `^[a-z0-9][a-z0-9-]{0,38}$`.
pub fn is_author_handle(handle: &str) -> bool {
    let bytes = handle.as_bytes();
    (1..=39).contains(&bytes.len())
        && (bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit())
        && bytes[1..]
            .iter()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || *byte == b'-')
}

/// The handle a lock records as the author of a package of `registry`: `handle`, the answer of
/// `/resolve`, for the default registry only, and only a valid handle. Anything else records no
/// author, which trusts nothing.
pub fn lock_author(registry: &str, handle: Option<&str>) -> Option<String> {
    handle
        .filter(|handle| registry == DEFAULT_REGISTRY && is_author_handle(handle))
        .map(str::to_string)
}

/// One handle of `fx.trust.authors`, checked as it is read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AuthorHandle(pub String);

impl<'de> Deserialize<'de> for AuthorHandle {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let handle = String::deserialize(deserializer)?;
        if !is_author_handle(&handle) {
            return Err(serde::de::Error::custom(format!(
                "'{handle}' is not a registry author handle: it must match \
                 ^[a-z0-9][a-z0-9-]{{0,38}}$"
            )));
        }
        Ok(Self(handle))
    }
}

impl JsonSchema for AuthorHandle {
    fn schema_name() -> String {
        "AuthorHandle".to_string()
    }

    fn is_referenceable() -> bool {
        false
    }

    fn json_schema(_: &mut schemars::r#gen::SchemaGenerator) -> schemars::schema::Schema {
        schemars::schema::SchemaObject {
            instance_type: Some(schemars::schema::InstanceType::String.into()),
            string: Some(Box::new(schemars::schema::StringValidation {
                pattern: Some("^[a-z0-9][a-z0-9-]{0,38}$".to_string()),
                ..Default::default()
            })),
            ..Default::default()
        }
        .into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PROJECT: &str = r#"
fx: {trust: {authors: [acme]}}
containers:
  local: {worker: path://./local}
  iii: {worker: package://state, version: 1.0.0}
  listed: {worker: package://@acme/orders, version: 1.0.0}
  other: {worker: package://tabstack, version: 1.0.0}
  lookalike: {worker: package://lookalike, version: 1.0.0}
  missing: {worker: package://queue, version: 1.0.0}
  unlocked: {worker: package://cron, version: 1.0.0}
  elsewhere: {worker: package://registry.example.test/tool, version: 1.0.0}
  elsewhere-listed: {worker: package://registry.example.test/acme-tool, version: 1.0.0}
"#;

    /// The project of [`PROJECT`], each package locked with the author of its name.
    fn project() -> ComposeFile {
        let mut file = ComposeFile::parse(PROJECT, "/srv/app/worker-compose.yaml").unwrap();
        for (key, registry, author) in [
            ("iii", DEFAULT_REGISTRY, Some("iii")),
            ("listed", DEFAULT_REGISTRY, Some("acme")),
            ("other", DEFAULT_REGISTRY, Some("mozilla")),
            ("lookalike", DEFAULT_REGISTRY, Some("anthony-iii")),
            ("missing", DEFAULT_REGISTRY, None),
            ("elsewhere", "https://registry.example.test", Some("iii")),
            (
                "elsewhere-listed",
                "https://registry.example.test",
                Some("acme"),
            ),
        ] {
            let mut package: crate::registry::ResolvedPackage =
                serde_yaml::from_str("{name: x, version: 1.0.0, type: binary, artifacts: {}}")
                    .unwrap();
            package.registry = registry.to_string();
            package.author = author.map(str::to_string);
            file.containers[key].resolved_package = Some(package);
        }
        file
    }

    #[test]
    fn the_trust_rule_gives_each_source_its_ceiling() {
        let file = project();
        let ceiling = |key: &str| ceiling(&file.containers[key], &file.fx.trusted_authors);
        for (key, expected) in [
            ("local", Ceiling::Confirmed),
            ("iii", Ceiling::Confirmed),
            ("listed", Ceiling::Confirmed),
            ("other", Ceiling::SelfDeclared),
            ("lookalike", Ceiling::SelfDeclared),
            ("missing", Ceiling::SelfDeclared),
            ("unlocked", Ceiling::SelfDeclared),
            ("elsewhere", Ceiling::SelfDeclared),
            ("elsewhere-listed", Ceiling::SelfDeclared),
        ] {
            assert_eq!(ceiling(key), expected, "{key}");
        }
        // Without the list, only `iii` and the project's own workers are trusted.
        let none = BTreeSet::new();
        assert_eq!(
            super::ceiling(&file.containers["listed"], &none),
            Ceiling::SelfDeclared
        );
        assert_eq!(
            super::ceiling(&file.containers["iii"], &none),
            Ceiling::Confirmed
        );
    }

    #[test]
    fn iii_fx_is_a_json_object_with_the_ceiling() {
        assert_eq!(Ceiling::Confirmed.env_value(), r#"{"ceiling":"confirmed"}"#);
        assert_eq!(
            Ceiling::SelfDeclared.env_value(),
            r#"{"ceiling":"self-declared"}"#
        );
        let file = project();
        let mut env = BTreeMap::new();
        layer_fx_env(&file, "other", &mut env);
        assert_eq!(env[crate::spawn::FX_ENV], r#"{"ceiling":"self-declared"}"#);
        layer_fx_env(&file, "iii", &mut env);
        assert_eq!(env[crate::spawn::FX_ENV], r#"{"ceiling":"confirmed"}"#);
        // A worker of the project has no proof of what its interface says.
        layer_fx_env(&file, "local", &mut env);
        assert_eq!(env[crate::spawn::FX_ENV], r#"{"ceiling":"self-declared"}"#);
    }

    #[test]
    fn compose_fx_policy_replaces_any_existing_environment_value() {
        let file = ComposeFile::parse(
            "containers: {api: {worker: path://./api, fx: {allowed_effects: [read-only]}}}",
            "/srv/app/worker-compose.yaml",
        )
        .unwrap();
        let key = crate::spawn::FX_ENV.to_string();
        let mut env = BTreeMap::from([(
            key.clone(),
            r#"{"ceiling":"confirmed","allowed_effects":[]}"#.to_owned(),
        )]);
        layer_fx_env(&file, "api", &mut env);
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&env[&key]).unwrap(),
            serde_json::json!({"ceiling": "self-declared", "allowed_effects": [iii_fx_policy::builtin::read_only()]})
        );
    }

    /// Only a package of the default registry with no author in its lock entry is warned about:
    /// `compose::update` can record its author. Another registry records none.
    #[test]
    fn a_default_registry_package_without_an_author_is_the_one_to_warn_about() {
        let file = project();
        for (key, warned) in [
            ("local", false),
            ("iii", false),
            ("other", false),
            ("missing", true),
            ("unlocked", true),
            ("elsewhere", false),
        ] {
            assert_eq!(unrecorded_author(&file.containers[key]), warned, "{key}");
        }
    }

    #[test]
    fn a_handle_is_the_registrys() {
        for good in ["iii", "acme", "anthony-iii", "0day", "a-", &"a".repeat(39)] {
            assert!(is_author_handle(good), "{good}");
        }
        for bad in [
            "",
            "Acme",
            "-acme",
            "acme_corp",
            "acme corp",
            "@acme",
            "acme/x",
            "ácme",
            &"a".repeat(40),
        ] {
            assert!(!is_author_handle(bad), "{bad}");
        }
    }

    #[test]
    fn a_lock_records_an_author_of_the_default_registry_only() {
        assert_eq!(
            lock_author(DEFAULT_REGISTRY, Some("acme")),
            Some("acme".to_string())
        );
        assert_eq!(lock_author(DEFAULT_REGISTRY, None), None);
        assert_eq!(lock_author(DEFAULT_REGISTRY, Some("Acme")), None);
        assert_eq!(
            lock_author("https://registry.example.test", Some("iii")),
            None
        );
    }
}
