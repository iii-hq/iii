//! Scopes of a call path. A path is ordered from the outermost origin (the one
//! that started the call tree) to the innermost. Each scope holds the tiers of one
//! origin. The evaluator intersects the scopes and never lets a scope without a
//! limit clear an ancestor's restriction: such a scope is simply not in the path.

use std::collections::BTreeMap;

use serde::Deserialize;
use serde::ser::{Serialize, SerializeMap, Serializer};

use crate::error::PolicyError;
use crate::limit::NamedTier;
use crate::names::{FunctionId, Name, SessionId};

/// Where a scope's limit comes from. Written as one key: `{"worker": "support"}`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(try_from = "BTreeMap<String, String>")]
pub enum Origin {
    /// A worker, through the tiers of its container.
    Worker(Name),
    /// An authenticated session, through the function that authenticated it.
    Session(SessionId),
    /// An entry point: one observer of an event source.
    EntryPoint(FunctionId),
    /// A bound function: a function that narrows the call.
    Bound(FunctionId),
}

impl TryFrom<BTreeMap<String, String>> for Origin {
    type Error = PolicyError;

    fn try_from(map: BTreeMap<String, String>) -> Result<Self, PolicyError> {
        if map.len() != 1 {
            return Err(PolicyError::Malformed(
                "an origin has exactly one key: worker, session, entry_point or bound".to_owned(),
            ));
        }
        let Some((key, value)) = map.into_iter().next() else {
            return Err(PolicyError::Malformed("an origin has no key".to_owned()));
        };
        match key.as_str() {
            "worker" => Ok(Origin::Worker(Name::new(&value)?)),
            "session" => Ok(Origin::Session(SessionId::new(&value)?)),
            "entry_point" => Ok(Origin::EntryPoint(FunctionId::new(&value)?)),
            "bound" => Ok(Origin::Bound(FunctionId::new(&value)?)),
            other => Err(PolicyError::Malformed(format!(
                "unknown origin key {other:?}"
            ))),
        }
    }
}

impl Serialize for Origin {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let (key, value) = match self {
            Origin::Worker(name) => ("worker", name.as_str()),
            Origin::Session(id) => ("session", id.as_str()),
            Origin::EntryPoint(id) => ("entry_point", id.as_str()),
            Origin::Bound(id) => ("bound", id.as_str()),
        };
        let mut map = serializer.serialize_map(Some(1))?;
        map.serialize_entry(key, value)?;
        map.end()
    }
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
        for (index, tier) in tiers.iter().enumerate() {
            if tiers[..index]
                .iter()
                .any(|earlier| earlier.name() == tier.name())
            {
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
