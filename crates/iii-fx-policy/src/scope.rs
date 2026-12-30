//! Scopes of a call path. A path is ordered from the outermost origin (the one
//! that started the call tree) to the innermost. Each scope holds the tiers of one
//! origin. The evaluator intersects the scopes and never lets a scope without a
//! limit clear an ancestor's restriction: such a scope is simply not in the path.

use std::collections::HashSet;

use serde::{Deserialize, Serialize};

use crate::error::PolicyError;
use crate::limit::NamedTier;
use crate::names::Name;

/// The worker whose container gives a scope its tiers. Written `{"worker": "support"}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Origin {
    pub worker: Name,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RawScope {
    origin: Origin,
    tiers: Vec<NamedTier>,
}

/// One origin of a call path, with the tiers it carries (at least one, each name once).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScopeLimit {
    origin: Origin,
    tiers: Vec<NamedTier>,
}

impl ScopeLimit {
    /// Builds a scope. Refuses an empty tier list, and two tiers with one name.
    pub fn new(origin: Origin, tiers: Vec<NamedTier>) -> Result<Self, PolicyError> {
        Self::validate_tiers(&tiers)?;
        Ok(ScopeLimit { origin, tiers })
    }

    /// Checks tier cardinality and name uniqueness before the origin is known.
    pub fn validate_tiers(tiers: &[NamedTier]) -> Result<(), PolicyError> {
        if tiers.is_empty() {
            return Err(PolicyError::Empty { what: "tiers" });
        }
        let mut names = HashSet::with_capacity(tiers.len());
        for tier in tiers {
            if !names.insert(tier.name()) {
                return Err(PolicyError::Repeated {
                    what: "tier name",
                    value: tier.name().to_string(),
                });
            }
        }
        Ok(())
    }

    /// Where this scope's limit comes from.
    pub fn origin(&self) -> &Origin {
        &self.origin
    }

    /// The tiers of this origin, in the order they were written.
    pub fn tiers(&self) -> &[NamedTier] {
        &self.tiers
    }
}

impl TryFrom<RawScope> for ScopeLimit {
    type Error = PolicyError;

    fn try_from(raw: RawScope) -> Result<Self, PolicyError> {
        ScopeLimit::new(raw.origin, raw.tiers)
    }
}

impl<'de> Deserialize<'de> for ScopeLimit {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = RawScope::deserialize(deserializer)?;
        ScopeLimit::try_from(raw).map_err(serde::de::Error::custom)
    }
}
