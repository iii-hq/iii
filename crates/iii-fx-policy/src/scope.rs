//! Scopes of a call path. A path is ordered from the outermost origin (the one
//! that started the call tree) to the innermost. Each scope holds the effect sets of one
//! origin. The evaluator intersects the scopes and never lets a scope without a
//! limit clear an ancestor's restriction: such a scope is simply not in the path.

use std::collections::HashSet;

use serde::{Deserialize, Serialize};

use crate::error::PolicyError;
use crate::limit::NamedEffectSet;
use crate::names::Name;

/// The worker whose container gives a scope its effect sets. Written `{"worker": "support"}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Origin {
    pub worker: Name,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RawScope {
    origin: Origin,
    allowed_effects: Vec<NamedEffectSet>,
}

/// One origin of a call path, with the effect sets it carries (at least one, each name once).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScopeLimit {
    origin: Origin,
    allowed_effects: Vec<NamedEffectSet>,
}

impl ScopeLimit {
    /// Builds a scope. Refuses an empty effect set list, and two effect sets with one name.
    pub fn new(origin: Origin, allowed_effects: Vec<NamedEffectSet>) -> Result<Self, PolicyError> {
        Self::validate_effect_sets(&allowed_effects)?;
        Ok(ScopeLimit {
            origin,
            allowed_effects,
        })
    }

    /// Checks effect set cardinality and name uniqueness before the origin is known.
    pub fn validate_effect_sets(allowed_effects: &[NamedEffectSet]) -> Result<(), PolicyError> {
        if allowed_effects.is_empty() {
            return Err(PolicyError::Empty {
                what: "allowed_effects",
            });
        }
        let mut names = HashSet::with_capacity(allowed_effects.len());
        for effect_set in allowed_effects {
            if !names.insert(effect_set.name()) {
                return Err(PolicyError::Repeated {
                    what: "effect set name",
                    value: effect_set.name().to_string(),
                });
            }
        }
        Ok(())
    }

    /// Where this scope's limit comes from.
    pub fn origin(&self) -> &Origin {
        &self.origin
    }

    /// The effect sets of this origin, in the order they were written.
    pub fn allowed_effects(&self) -> &[NamedEffectSet] {
        &self.allowed_effects
    }
}

impl TryFrom<RawScope> for ScopeLimit {
    type Error = PolicyError;

    fn try_from(raw: RawScope) -> Result<Self, PolicyError> {
        ScopeLimit::new(raw.origin, raw.allowed_effects)
    }
}

impl<'de> Deserialize<'de> for ScopeLimit {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = RawScope::deserialize(deserializer)?;
        ScopeLimit::try_from(raw).map_err(serde::de::Error::custom)
    }
}
