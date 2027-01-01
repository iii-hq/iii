//! A named effect set: the limit an operator sets, with the grade it requires.
//!
//! Rules this module enforces at construction:
//! - A key that the effect set leaves out is closed. An omitted list and an empty known
//!   list both allow nothing, but they are different values (`None` and
//!   `Some(Grant::Named(vec![]))`), and `null` is refused.
//! - `io` is `true` when present. `io: false` is refused, because the format
//!   only writes the flag when it allows it.
//! - `connects` is `all` or a list of `worker:VARIABLE`. It is separate from `io`.
//! - A list holds each name once. `unknown` is `all` or a list of function ids.
//! - The grade is a policy grade (`self-declared` to `proven`), never `unknown`.

use serde::de::{Deserializer, MapAccess, Visitor, value::MapAccessDeserializer};
use serde::{Deserialize, Serialize};
use std::{fmt, marker::PhantomData};

use crate::error::PolicyError;
use crate::grade::PolicyGrade;
use crate::names::{Connection, EffectName, FunctionId, Name, Selector};

/// The level of an effect. A permission on a higher level covers a lower one:
/// `delete` covers `write` and `read`, and `write` covers `read`, never the reverse.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Level {
    /// Reads a resource.
    Read,
    /// Creates or changes a resource.
    Write,
    /// Removes a resource.
    Delete,
}

impl Level {
    /// Every level, lowest first.
    pub const ALL: [Level; 3] = [Level::Read, Level::Write, Level::Delete];
}

/// A list of a limit: every item, or exactly the listed items. An empty list is
/// a known list that allows nothing; the absence of the key is `None` in `Limit`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Grant<T> {
    /// `all`.
    All,
    /// Exactly these, sorted and each once.
    Named(Vec<T>),
}

impl<T: Serialize> Serialize for Grant<T> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::All => serializer.serialize_str("all"),
            Self::Named(names) => names.serialize(serializer),
        }
    }
}

impl<T> Grant<T> {
    /// Whether the grant admits an item for which `matches` holds.
    pub fn admits(&self, matches: impl Fn(&T) -> bool) -> bool {
        match self {
            Grant::All => true,
            Grant::Named(list) => list.iter().any(matches),
        }
    }
}

/// Raw JSON form of a list: `"all"` or an array of names.
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub(crate) enum RawGrant {
    Word(String),
    Names(Vec<String>),
}

/// Turns a raw list into a validated grant: each entry parsed, no repeats.
pub(crate) fn parse_grant<T>(raw: RawGrant) -> Result<Grant<T>, PolicyError>
where
    T: TryFrom<String, Error = PolicyError> + Ord + std::fmt::Display,
{
    match raw {
        RawGrant::Word(word) if word == "all" => Ok(Grant::All),
        RawGrant::Word(_) => Err(PolicyError::Malformed(
            "a grant must be the string \"all\" or a list of names".to_owned(),
        )),
        RawGrant::Names(names) => {
            let mut items = names
                .into_iter()
                .map(T::try_from)
                .collect::<Result<Vec<T>, PolicyError>>()?;
            items.sort();
            if let Some(pair) = items.windows(2).find(|pair| pair[0] == pair[1]) {
                return Err(PolicyError::Repeated {
                    what: "list entry",
                    value: pair[0].to_string(),
                });
            }
            Ok(Grant::Named(items))
        }
    }
}

/// Keeps a key that is present (even when it is `null`, which then fails to
/// parse), and reads a missing key as `None`.
fn present<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    T::deserialize(deserializer).map(Some)
}

// A derived struct visitor can also accept arrays in field order. On the
// policy wire, named effect set blocks and their effects must both be objects.
fn object<'de, D: Deserializer<'de>, T: Deserialize<'de>>(d: D) -> Result<T, D::Error> {
    struct Object<T>(PhantomData<T>);

    impl<'de, T: Deserialize<'de>> Visitor<'de> for Object<T> {
        type Value = T;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("an object")
        }

        fn visit_map<M: MapAccess<'de>>(self, map: M) -> Result<T, M::Error> {
            T::deserialize(MapAccessDeserializer::new(map))
        }
    }

    d.deserialize_map(Object(PhantomData))
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RawLimit {
    #[serde(default, deserialize_with = "present")]
    read: Option<RawGrant>,
    #[serde(default, deserialize_with = "present")]
    write: Option<RawGrant>,
    #[serde(default, deserialize_with = "present")]
    delete: Option<RawGrant>,
    #[serde(default, deserialize_with = "present")]
    io: Option<bool>,
    #[serde(default, deserialize_with = "present")]
    connects: Option<RawGrant>,
}

/// The effects an effect set allows. `None` is a key that was left out (closed).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Limit {
    #[serde(skip_serializing_if = "Option::is_none")]
    read: Option<Grant<Selector>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    write: Option<Grant<Selector>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    delete: Option<Grant<Selector>>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    io: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    connects: Option<Grant<Connection>>,
}

impl TryFrom<RawLimit> for Limit {
    type Error = PolicyError;

    fn try_from(raw: RawLimit) -> Result<Self, PolicyError> {
        if raw.io == Some(false) {
            return Err(PolicyError::Malformed(
                "io is written only as true: leave it out to allow no io".to_owned(),
            ));
        }
        Ok(Limit {
            read: raw.read.map(parse_grant).transpose()?,
            write: raw.write.map(parse_grant).transpose()?,
            delete: raw.delete.map(parse_grant).transpose()?,
            io: raw.io.unwrap_or(false),
            connects: raw.connects.map(parse_grant).transpose()?,
        })
    }
}

impl Limit {
    /// Whether this limit allows `effect` at `level`, directly or through a higher level.
    pub fn covers(&self, level: Level, effect: &EffectName) -> bool {
        let fields: &[&Option<Grant<Selector>>] = match level {
            Level::Read => &[&self.read, &self.write, &self.delete],
            Level::Write => &[&self.write, &self.delete],
            Level::Delete => &[&self.delete],
        };
        fields.iter().any(|field| {
            field
                .as_ref()
                .is_some_and(|grant| grant.admits(|selector| selector.matches(effect)))
        })
    }

    /// An observer reads the source worker, not just one of its resource types.
    /// Higher grants cover read, but a named type does not cover the worker.
    pub fn covers_worker_read(&self, worker: &Name) -> bool {
        [&self.read, &self.write, &self.delete]
            .into_iter()
            .flatten()
            .any(|grant| grant.admits(|selector| selector.as_str() == worker.as_str()))
    }

    /// Whether this limit allows the `io` flag.
    pub fn io(&self) -> bool {
        self.io
    }

    /// Whether this limit allows the connection.
    pub fn admits_connection(&self, connection: &Connection) -> bool {
        self.connects
            .as_ref()
            .is_some_and(|grant| grant.admits(|listed| listed == connection))
    }

    /// Whether the connections are `all`. A list, even an empty one, is limited.
    pub fn connects_all(&self) -> bool {
        matches!(self.connects, Some(Grant::All))
    }
}

/// A named effect set: a limit with the grade the chain must meet, and the unknown
/// functions it admits.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct NamedEffectSet {
    name: Name,
    #[serde(rename = "effects")]
    limit: Limit,
    grade: PolicyGrade,
    #[serde(skip_serializing_if = "Option::is_none")]
    unknown: Option<Grant<FunctionId>>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RawNamedEffectSet {
    name: Name,
    #[serde(deserialize_with = "object")]
    effects: RawLimit,
    grade: PolicyGrade,
    #[serde(default, deserialize_with = "present")]
    unknown: Option<RawGrant>,
}

impl TryFrom<RawNamedEffectSet> for NamedEffectSet {
    type Error = PolicyError;

    fn try_from(raw: RawNamedEffectSet) -> Result<Self, PolicyError> {
        Ok(NamedEffectSet {
            name: raw.name,
            limit: Limit::try_from(raw.effects)?,
            grade: raw.grade,
            unknown: raw.unknown.map(parse_grant).transpose()?,
        })
    }
}

impl<'de> Deserialize<'de> for NamedEffectSet {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw: RawNamedEffectSet = object(deserializer)?;
        NamedEffectSet::try_from(raw).map_err(serde::de::Error::custom)
    }
}

impl NamedEffectSet {
    /// The name of the effect set, unique in its scope.
    pub fn name(&self) -> &Name {
        &self.name
    }

    /// The grade a chain must meet to pass this effect set.
    pub fn grade(&self) -> PolicyGrade {
        self.grade
    }

    /// The effects this effect set allows.
    pub fn limit(&self) -> &Limit {
        &self.limit
    }

    /// Whether this effect set admits an unknown function. An omitted key admits none.
    pub fn admits_unknown(&self, function: &FunctionId) -> bool {
        self.unknown
            .as_ref()
            .is_some_and(|grant| grant.admits(|listed| listed == function))
    }

    /// The grade this effect set requires of a connection: its grade, and `confirmed`
    /// at least when its connections are a list.
    pub(crate) fn connection_grade(&self) -> PolicyGrade {
        if self.limit.connects_all() {
            self.grade
        } else {
            self.grade.max(PolicyGrade::Confirmed)
        }
    }
}
