// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! Portable call-graph evidence for one namespace.
//!
//! Each namespace has its own `NamespaceGraph`, identified by its `Namespace`.
//! A function's entry is the closure of its effects over the calls it makes
//! and the calls the engine learned, so the effects of a chain are current when
//! a function changes. Nothing here authorizes a call: the graph gives each
//! function its own items, its current hop, its entry and its liveness. The
//! policy evaluator decides on the summaries built from them.
//!
//! Snapshots are immutable and versioned by SHA-256 over a length-prefixed
//! binary encoding. No timestamp, counter or random hasher takes part in a version.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::Arc;

use crate::{
    CallSummary, Connection, Denial, EarnedGrade, EffectName, Evidence, FunctionId, Level,
    ScopeLimit,
};

/// The namespace an iii graph belongs to. It is always given explicitly: the
/// graph never looks another namespace up.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Namespace(String);

impl Namespace {
    /// Preserves the explicit namespace verbatim, rejecting blank text as in the handshake.
    pub fn new(value: &str) -> Result<Self, GraphError> {
        if value.trim().is_empty() {
            return Err(GraphError::InvalidName {
                kind: "namespace",
                value: value.to_owned(),
            });
        }
        Ok(Self(value.to_owned()))
    }

    /// The text of the namespace.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Why the graph refused a change.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GraphError {
    /// A name that the graph cannot hold.
    InvalidName { kind: &'static str, value: String },
    /// The change names a function that the namespace does not have.
    UnknownFunction(FunctionId),
}

impl fmt::Display for GraphError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            GraphError::InvalidName { kind, value } => write!(f, "invalid {kind}: {value:?}"),
            GraphError::UnknownFunction(id) => write!(f, "unknown function {id}"),
        }
    }
}

/// The access of an effect, ordered and usable in sets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Access {
    Read,
    Write,
    Delete,
}

impl Access {
    /// Every access, in order.
    pub const ALL: [Access; 3] = [Access::Read, Access::Write, Access::Delete];

    /// The level that `iii_fx_policy` reads.
    pub fn level(self) -> Level {
        match self {
            Access::Read => Level::Read,
            Access::Write => Level::Write,
            Access::Delete => Level::Delete,
        }
    }

    /// The word that the canonical encoding uses.
    pub fn tag(self) -> &'static str {
        match self {
            Access::Read => "read",
            Access::Write => "write",
            Access::Delete => "delete",
        }
    }
}

/// Normalized effect evidence. A connection never stores a literal address.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Fact {
    Resource(Access, EffectName),
    Connection(Connection),
    UnnamedConnection,
    Io,
    Call(FunctionId),
    Unknown(FunctionId),
}

/// A `from` item: inherited evidence. It can only add restrictions at entry,
/// at the grade the file declares for `from` (`enforced` or `proven` only while `from` is).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CopyItem {
    pub from: FunctionId,
    pub grade: EarnedGrade,
    pub fact: Fact,
}

/// The own items of a function, as its declaration gives them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OwnItems {
    pub effects: BTreeSet<(Access, EffectName)>,
    pub connections: BTreeSet<Connection>,
    /// Connections without a name. Only their count is kept: the value of a
    /// literal or a config entry is never recorded.
    pub unnamed_connections: u32,
    pub io: bool,
    pub calls: BTreeSet<FunctionId>,
    pub unknown: BTreeSet<FunctionId>,
    pub copies: BTreeSet<CopyItem>,
    /// The proof that the worker names for this function, by digest. Its word: the engine
    /// decides what it is worth (`Evidence::proved`).
    pub proof: Option<String>,
    /// The entities that the worker keeps in the store that the proof is about: its word too.
    pub stores: BTreeSet<String>,
}

/// Where a registration comes from. Engine-hosted functions join nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    Worker,
    EngineHosted,
}

/// A registration of one function, as the worker that owns it sent it.
#[derive(Debug, Clone)]
pub struct Registration {
    pub function_id: FunctionId,
    pub source: Source,
    /// The worker that registers the function.
    pub owner: String,
    /// The grade of the entry the worker sent.
    pub grade: EarnedGrade,
    /// The ceiling of the worker that registers it (`fx.ceiling`).
    pub ceiling: EarnedGrade,
    /// The live seal of the registering connection and the checked proof of this
    /// function. Only the engine sets it, from its own records; the boundary of the seal
    /// is not an input.
    pub evidence: Evidence,
    pub items: OwnItems,
}

/// What a registration or a change did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Registered,
    Replaced,
    /// An engine-hosted function, which the graph does not hold.
    Ignored,
}

/// A copy that a function's entry carries as a restriction, with the function
/// whose own items carry it.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Restriction {
    /// The function that supplied this inherited evidence.
    pub function: FunctionId,
    pub copy: CopyItem,
}

/// The facts of one function in one snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FunctionView {
    pub function_id: FunctionId,
    pub owner: String,
    /// `false` after a disconnect: the facts stay for callers, but the function
    /// is not routable.
    pub live: bool,
    /// The declaration as registered.
    pub own: OwnItems,
    pub grade: EarnedGrade,
    pub ceiling: EarnedGrade,
    /// The seal and the proof it had. They count only while `live`.
    pub evidence: Evidence,
    /// The local calls the engine learned from this function's routed calls.
    pub learned: BTreeSet<FunctionId>,
    /// Calls to other namespaces, kept as evidence of an unknown target. They
    /// never resolve to a local function with the same id.
    pub foreign: BTreeSet<(Namespace, FunctionId)>,
    /// This caller reached a worker function outside the policy id grammar.
    pub opaque_target: bool,
    /// Hosted functions reached by the closure, local or of the engine's set.
    /// They join no sum.
    pub hosted: BTreeSet<FunctionId>,
    /// Own items and own grade only: no grade of a downstream target.
    pub hop: CallSummary,
    /// The closure over calls and learned edges, with the lowest grade on it.
    pub entry: CallSummary,
    /// Each effect of the entry, with the functions whose own items give it.
    pub provenance: BTreeMap<EffectName, BTreeSet<FunctionId>>,
    /// The functions of the closure that are not live.
    pub retained: BTreeSet<FunctionId>,
    pub restrictions: BTreeSet<Restriction>,
    /// The entry with every copy added. It can only deny: see `evaluate_entry`.
    guard: CallSummary,
    /// The function that sets the grade of each summary.
    lowest: Lowest,
    /// `sha256:` of the canonical encoding of this view.
    pub version: String,
}

/// The function that sets the grade of `hop`, `entry` and `guard` (`GradeEvidence`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Lowest {
    hop: Option<FunctionId>,
    entry: Option<FunctionId>,
    guard: Option<FunctionId>,
}

/// The evidence that counts: a function that is not live has none.
fn live(live: bool, evidence: Evidence) -> Evidence {
    if live { evidence } else { Evidence::NONE }
}

/// Selects the called function's base evidence for summary composition.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SummaryMode {
    /// Use the called function's full entry closure.
    Entry,
    /// Use the called function's current hop, without its entry copies.
    Hop,
}

impl FunctionView {
    /// The function's own grade now: its entry under its ceiling, and `enforced` or
    /// `proven` only while it is live with that evidence.
    pub fn run_grade(&self) -> EarnedGrade {
        crate::run_grade(self.grade, self.ceiling, live(self.live, self.evidence))
    }

    /// Composes `(effective, restriction_guard)` for the called function.
    /// Every resolved reference contributes its full entry in either mode.
    /// The guard also carries the references' entry copies, and in entry mode
    /// the called function's entry copies. Always check the effective summary
    /// first; the guard can only veto an otherwise allowed call.
    ///
    /// Reference validation and scope limits are the caller's responsibility.
    /// With no references, both summaries are borrowed from this view.
    #[must_use]
    pub fn summaries_with_refs(
        &self,
        mode: SummaryMode,
        references: &[&FunctionView],
    ) -> (Cow<'_, CallSummary>, Cow<'_, CallSummary>) {
        let (effective, guard) = match mode {
            SummaryMode::Entry => (&self.entry, &self.guard),
            SummaryMode::Hop => (&self.hop, &self.hop),
        };
        if references.is_empty() {
            return (Cow::Borrowed(effective), Cow::Borrowed(guard));
        }
        (
            Cow::Owned(effective.joined(references.iter().map(|view| &view.entry))),
            Cow::Owned(guard.joined(references.iter().map(|view| &view.guard))),
        )
    }

    /// The function that sets the grade of one summary of `summaries_with_refs`:
    /// the effective one, or the guard when `guard`. On a tie, this view's own.
    pub fn lowest_from<'a>(
        &'a self,
        mode: SummaryMode,
        guard: bool,
        references: &[&'a FunctionView],
    ) -> Option<&'a FunctionId> {
        let (summary, lowest) = match (mode, guard) {
            (SummaryMode::Hop, _) => (&self.hop, &self.lowest.hop),
            (SummaryMode::Entry, false) => (&self.entry, &self.lowest.entry),
            (SummaryMode::Entry, true) => (&self.guard, &self.lowest.guard),
        };
        let mut best = (summary.grade(), lowest.as_ref());
        for view in references {
            let (summary, lowest) = if guard {
                (&view.guard, &view.lowest.guard)
            } else {
                (&view.entry, &view.lowest.entry)
            };
            if summary.grade() < best.0 {
                best = (summary.grade(), lowest.as_ref());
            }
        }
        best.1
    }

    /// Decides the entry of this function. The first answer is the real entry
    /// summary; the copies then add restrictions only. The call is allowed only
    /// when both allow it, so no copy can grant, and no grant is merged in.
    pub fn evaluate_entry(&self, path: &[ScopeLimit]) -> Result<(), Box<Denial>> {
        crate::evaluate(path, &self.entry)?;
        crate::evaluate(path, &self.guard)
    }
}

mod find;
mod state;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_entry;
#[cfg(test)]
mod tests_flow;
#[cfg(test)]
mod tests_proof;
#[cfg(test)]
mod tests_seal;
mod view;
mod wire;

pub use find::{Act, Findings, Found, Gap, Query, Reader};
pub use state::{NamespaceGraph, NamespaceGraphs};
pub use wire::project_registration;

/// An immutable picture of one namespace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Snapshot {
    namespace: Namespace,
    version: String,
    functions: BTreeMap<FunctionId, Arc<FunctionView>>,
    hosted: BTreeSet<FunctionId>,
}

impl Snapshot {
    /// The namespace of the snapshot.
    pub fn namespace(&self) -> &Namespace {
        &self.namespace
    }

    /// `sha256:` of the namespace, the hosted marks, each function version and
    /// the engine's hosted ids that the namespace calls.
    pub fn version(&self) -> &str {
        &self.version
    }

    /// The view of one function, if the namespace holds it.
    pub fn function(&self, id: &FunctionId) -> Option<&Arc<FunctionView>> {
        self.functions.get(id)
    }

    /// Whether the origin of `id` in this namespace is proven to be the engine.
    /// A missing id is not hosted: it is unknown. A call to an id of the
    /// engine's set is in the caller's `FunctionView::hosted`, not here.
    pub fn is_hosted(&self, id: &FunctionId) -> bool {
        self.hosted.contains(id)
    }

    /// Every function of the snapshot, in id order.
    pub fn functions(&self) -> impl Iterator<Item = (&FunctionId, &Arc<FunctionView>)> {
        self.functions.iter()
    }
}
