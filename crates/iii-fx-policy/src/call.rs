//! The summary of a call that the evaluator checks: its function, the effects of
//! its chain, its connections, its `io` flag, the chain grade, and the unknown
//! functions it reaches.
//!
//! Two ways to build one. Deserializing the JSON form, for fixtures and SDKs. Or
//! `CallBuilder`, which the engine uses: it takes each function's grade and
//! ceiling in Rust, and keeps the lowest of them with the function that set it.
//!
//! The JSON grade is a file grade (`unknown` to `confirmed`): `enforced` and
//! `proven` are refused here. Only `CallBuilder::link_live`, through
//! `run_grade`, gives `enforced` or `proven`.

use serde::Deserialize;

use crate::grade::{EarnedGrade, Evidence, run_grade};
use crate::limit::Level;
use crate::names::{Connection, EffectName, FunctionId};

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RawCall {
    function_id: FunctionId,
    read: Vec<EffectName>,
    write: Vec<EffectName>,
    delete: Vec<EffectName>,
    connects: Vec<Connection>,
    #[serde(default)]
    unnamed_connections: u32,
    io: bool,
    grade: EarnedGrade,
    unknown: Vec<FunctionId>,
}

/// A call, as the evaluator reads it. Every list is sorted and each item once:
/// the order of the input never changes the result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallSummary {
    function_id: FunctionId,
    read: Vec<EffectName>,
    write: Vec<EffectName>,
    delete: Vec<EffectName>,
    connects: Vec<Connection>,
    unnamed_connections: u32,
    io: bool,
    grade: EarnedGrade,
    unknown: Vec<FunctionId>,
}

fn normalized<T: Ord>(mut items: Vec<T>) -> Vec<T> {
    items.sort();
    items.dedup();
    items
}

impl From<RawCall> for CallSummary {
    fn from(raw: RawCall) -> Self {
        CallSummary {
            function_id: raw.function_id,
            read: normalized(raw.read),
            write: normalized(raw.write),
            delete: normalized(raw.delete),
            connects: normalized(raw.connects),
            unnamed_connections: raw.unnamed_connections,
            io: raw.io,
            grade: raw.grade,
            unknown: normalized(raw.unknown),
        }
    }
}

impl<'de> Deserialize<'de> for CallSummary {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        RawCall::deserialize(deserializer).map(CallSummary::from)
    }
}

impl CallSummary {
    /// The function the call invokes.
    pub fn function_id(&self) -> &FunctionId {
        &self.function_id
    }

    /// The effects of the chain at one level, sorted.
    pub fn effects(&self, level: Level) -> &[EffectName] {
        match level {
            Level::Read => &self.read,
            Level::Write => &self.write,
            Level::Delete => &self.delete,
        }
    }

    /// The connections of the chain that have a `worker:VARIABLE` name, sorted.
    pub fn connects(&self) -> &[Connection] {
        &self.connects
    }

    /// How many connections of the chain have no name (a literal or a config value).
    /// Their values are never recorded, so they are counted only.
    pub fn unnamed_connections(&self) -> u32 {
        self.unnamed_connections
    }

    /// Whether the chain uses the `io` flag.
    pub fn io(&self) -> bool {
        self.io
    }

    /// Whether the chain names any known effect or connection. A call without one
    /// is not proof of a known pure function: it takes the lowest grade of its scope.
    pub fn has_known_effects(&self) -> bool {
        !(self.read.is_empty()
            && self.write.is_empty()
            && self.delete.is_empty()
            && self.connects.is_empty()
            && self.unnamed_connections == 0
            && !self.io)
    }

    /// The grade the chain has. Any unknown function in the chain makes it `unknown`:
    /// a grade over the known functions alone is never applied.
    pub fn effective_grade(&self) -> EarnedGrade {
        if self.unknown.is_empty() {
            self.grade
        } else {
            EarnedGrade::Unknown
        }
    }

    /// The grade as written in the summary, before unknown functions are counted.
    pub fn grade(&self) -> EarnedGrade {
        self.grade
    }

    /// The unknown functions the chain reaches, sorted.
    pub fn unknown(&self) -> &[FunctionId] {
        &self.unknown
    }

    /// Joins evidence without changing the called function's identity.
    pub(crate) fn joined<'a>(&self, parts: impl Iterator<Item = &'a Self>) -> Self {
        let mut summary = self.clone();
        for part in parts {
            summary.read.extend_from_slice(&part.read);
            summary.write.extend_from_slice(&part.write);
            summary.delete.extend_from_slice(&part.delete);
            summary.connects.extend_from_slice(&part.connects);
            summary.unnamed_connections = summary
                .unnamed_connections
                .saturating_add(part.unnamed_connections);
            summary.io |= part.io;
            summary.grade = summary.grade.min(part.grade);
            summary.unknown.extend_from_slice(&part.unknown);
        }
        summary.read = normalized(summary.read);
        summary.write = normalized(summary.write);
        summary.delete = normalized(summary.delete);
        summary.connects = normalized(summary.connects);
        summary.unknown = normalized(summary.unknown);
        summary
    }
}

/// Builds a `CallSummary` in Rust, with the ceilings applied. The chain grade is
/// the lowest of its functions' `min(earned, ceiling)`, and `build` says which
/// function set it. Without any function the grade is `unknown`.
#[derive(Debug, Clone)]
pub struct CallBuilder {
    function_id: FunctionId,
    read: Vec<EffectName>,
    write: Vec<EffectName>,
    delete: Vec<EffectName>,
    connects: Vec<Connection>,
    unnamed_connections: u32,
    io: bool,
    unknown: Vec<FunctionId>,
    lowest: Option<(EarnedGrade, FunctionId)>,
}

/// Evidence of a built grade: the function whose grade (after its ceiling) is the
/// chain's lowest. `None` when no function was linked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GradeEvidence {
    /// The function that sets the chain grade.
    pub lowest_from: Option<FunctionId>,
}

impl CallBuilder {
    /// Starts the call of `function_id`.
    pub fn new(function_id: FunctionId) -> Self {
        CallBuilder {
            function_id,
            read: Vec::new(),
            write: Vec::new(),
            delete: Vec::new(),
            connects: Vec::new(),
            unnamed_connections: 0,
            io: false,
            unknown: Vec::new(),
            lowest: None,
        }
    }

    /// Adds an effect the chain uses at `level`.
    pub fn effect(mut self, level: Level, name: EffectName) -> Self {
        match level {
            Level::Read => self.read.push(name),
            Level::Write => self.write.push(name),
            Level::Delete => self.delete.push(name),
        }
        self
    }

    /// Adds an identified connection (`worker:VARIABLE`).
    pub fn connection(mut self, name: Connection) -> Self {
        self.connects.push(name);
        self
    }

    /// Counts a connection the check cannot name (a literal or a config value).
    pub fn unnamed_connection(self) -> Self {
        self.unnamed_connections(1)
    }

    /// Adds a count of unnamed connections, saturating at `u32::MAX`.
    pub fn unnamed_connections(mut self, count: u32) -> Self {
        self.unnamed_connections = self.unnamed_connections.saturating_add(count);
        self
    }

    /// Marks the chain as using the `io` flag.
    pub fn io(mut self) -> Self {
        self.io = true;
        self
    }

    /// Adds an unknown function the chain reaches.
    pub fn unknown(mut self, function: FunctionId) -> Self {
        self = self.link(&function, EarnedGrade::Unknown, EarnedGrade::Unknown);
        self.unknown.push(function);
        self
    }

    /// Links a function of the chain with its earned grade and its ceiling. The
    /// chain keeps the lowest `min(earned, ceiling)`, and names that function.
    /// On a tie the first linked function is kept. Without live evidence the
    /// function counts at most `confirmed`.
    pub fn link(self, function: &FunctionId, earned: EarnedGrade, ceiling: EarnedGrade) -> Self {
        self.link_live(function, earned, ceiling, Evidence::NONE)
    }

    /// Links a function at its `run_grade`, with what the engine knows of it now. The
    /// boundary of the seal and the tool of the proof are not inputs.
    pub fn link_live(
        mut self,
        function: &FunctionId,
        earned: EarnedGrade,
        ceiling: EarnedGrade,
        evidence: Evidence,
    ) -> Self {
        let capped = run_grade(earned, ceiling, evidence);
        let lower = self
            .lowest
            .as_ref()
            .is_none_or(|(lowest, _)| capped < *lowest);
        if lower {
            self.lowest = Some((capped, function.clone()));
        }
        self
    }

    /// Builds the summary, with its grade evidence.
    pub fn build(self) -> (CallSummary, GradeEvidence) {
        let (grade, lowest_from) = match self.lowest {
            Some((grade, function)) => (grade, Some(function)),
            None => (EarnedGrade::Unknown, None),
        };
        let summary = CallSummary {
            function_id: self.function_id,
            read: normalized(self.read),
            write: normalized(self.write),
            delete: normalized(self.delete),
            connects: normalized(self.connects),
            unnamed_connections: self.unnamed_connections,
            io: self.io,
            grade,
            unknown: normalized(self.unknown),
        };
        (summary, GradeEvidence { lowest_from })
    }
}
