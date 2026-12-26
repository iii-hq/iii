//! The pure evaluator. It reads a call path and a call summary, and answers allow
//! or one structured refusal. It does no I/O and holds no state.
//!
//! Checks inside one scope; the first failure refuses the call:
//! 1. unknown functions: each must be admitted by a tier of the scope;
//! 2. effects, read then write then delete, each item in sorted order, covered by
//!    a tier at its level or a higher one;
//! 3. `io`: some tier of the scope allows it;
//! 4. connections, in sorted order, each covered by a tier; a connection without a
//!    `worker:VARIABLE` name is allowed only where some tier allows all connections;
//! 5. grades. Each covered item adds a requirement: the cheapest covering tier
//!    sets it (a list of connections needs at least `confirmed`). A restricted
//!    connection limit adds the proof-of-absence requirement (`confirmed`), even
//!    when no connection is reported. A call with no known effect takes the lowest
//!    grade of the scope as its floor. The chain grade is `unknown` when any
//!    unknown function is reached.
//!
//! The scopes are checked outermost first, and the first refusing scope is named.
//! Among tiers that tie on the grade, the first one written is named.

use serde::Serialize;

use crate::call::CallSummary;
use crate::grade::{EarnedGrade, PolicyGrade};
use crate::limit::{Level, NamedTier};
use crate::names::{Connection, EffectName, FunctionId, Name};
use crate::scope::{Origin, ScopeLimit};

/// A refused call: the first scope that refuses it, the tier that names the
/// refusal, and why. The same path and call always give the same denial.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Denial {
    /// The function the call invokes.
    pub function_id: FunctionId,
    /// The scope that refused the call.
    pub origin: Origin,
    /// The tier of that scope that names the refusal.
    pub tier: Name,
    /// The named tier's configured grade, which may be lower than the grade
    /// required by the refusal reason. Kept out of the serialized denial.
    #[serde(skip_serializing)]
    pub tier_grade: PolicyGrade,
    /// What the refusal is about.
    pub reason: Reason,
}

/// What a refusal is about.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Reason {
    /// No tier of the scope allows this effect at this level.
    Effect { level: Level, name: EffectName },
    /// No tier of the scope allows this connection.
    Connection { name: Connection },
    /// A connection with no `worker:VARIABLE` name, and no tier of the scope allows all connections.
    UnnamedConnection,
    /// No tier of the scope allows the `io` flag.
    Io,
    /// No tier of the scope admits this unknown function.
    UnknownFunction { function_id: FunctionId },
    /// The chain does not meet the grade the cheapest covering tier requires.
    Grade {
        required: PolicyGrade,
        found: EarnedGrade,
        source: GradeSource,
    },
}

/// The item that set a grade requirement that the chain does not meet.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum GradeSource {
    /// An effect at one level.
    Effect { level: Level, name: EffectName },
    /// The `io` flag.
    Io,
    /// An identified connection.
    Connection { name: Connection },
    /// A connection whose address is not an identifier in the policy.
    UnnamedConnection,
    /// A restricted connection limit with no proof of absence (no connection needed).
    ConnectionAbsence,
    /// A call with no known effect: the lowest grade of the scope.
    ChainFloor,
}

/// Allows the call, or refuses it with the first refusal in path order. The
/// denial is boxed: it is large, and the allowed path is the common one.
pub fn evaluate(path: &[ScopeLimit], call: &CallSummary) -> Result<(), Box<Denial>> {
    for scope in path {
        if let Some((tier, reason)) = check_scope(scope.tiers(), call) {
            return Err(Box::new(Denial {
                function_id: call.function_id().clone(),
                origin: scope.origin().clone(),
                tier: tier.name().clone(),
                tier_grade: tier.grade(),
                reason,
            }));
        }
    }
    Ok(())
}

/// A refusal inside one scope: the tier that names it, and the reason.
type Refusal<'a> = (&'a NamedTier, Reason);

/// A requirement, borrowing the item it guards until a refusal needs to own it.
enum Source<'a> {
    Effect(Level, &'a EffectName),
    Io,
    Connection(&'a Connection),
    UnnamedConnection,
    ConnectionAbsence,
    ChainFloor,
}

impl Source<'_> {
    fn to_owned_source(&self) -> GradeSource {
        match self {
            Source::Effect(level, name) => GradeSource::Effect {
                level: *level,
                name: (*name).clone(),
            },
            Source::Io => GradeSource::Io,
            Source::Connection(name) => GradeSource::Connection {
                name: (*name).clone(),
            },
            Source::UnnamedConnection => GradeSource::UnnamedConnection,
            Source::ConnectionAbsence => GradeSource::ConnectionAbsence,
            Source::ChainFloor => GradeSource::ChainFloor,
        }
    }
}

fn check_scope<'a>(tiers: &'a [NamedTier], call: &CallSummary) -> Option<Refusal<'a>> {
    // A scope always holds at least one tier (checked when it is built).
    let first = tiers.first()?;
    let refuse = |reason: Reason| Some((first, reason));

    for function in call.unknown() {
        if !tiers.iter().any(|tier| tier.admits_unknown(function)) {
            return refuse(Reason::UnknownFunction {
                function_id: function.clone(),
            });
        }
    }

    // Requirements of the covered items, in check order.
    let mut requirements: Vec<(PolicyGrade, &NamedTier, Source)> = Vec::new();

    for level in Level::ALL {
        for effect in call.effects(level) {
            let covering = tiers
                .iter()
                .filter(|tier| tier.limit().covers(level, effect));
            match cheapest(covering, NamedTier::grade) {
                Some((grade, tier)) => {
                    requirements.push((grade, tier, Source::Effect(level, effect)));
                }
                None => {
                    return refuse(Reason::Effect {
                        level,
                        name: effect.clone(),
                    });
                }
            }
        }
    }

    if call.io() {
        match cheapest(
            tiers.iter().filter(|tier| tier.limit().io()),
            NamedTier::grade,
        ) {
            Some((grade, tier)) => requirements.push((grade, tier, Source::Io)),
            None => return refuse(Reason::Io),
        }
    }

    for connection in call.connects() {
        let covering = tiers
            .iter()
            .filter(|tier| tier.limit().admits_connection(connection));
        match cheapest(covering, NamedTier::connection_grade) {
            Some((grade, tier)) => {
                requirements.push((grade, tier, Source::Connection(connection)));
            }
            None => {
                return refuse(Reason::Connection {
                    name: connection.clone(),
                });
            }
        }
    }

    let found = call.effective_grade();
    let open = cheapest(
        tiers.iter().filter(|t| t.limit().connects_all()),
        NamedTier::grade,
    );
    if call.unnamed_connections() > 0 {
        let Some((grade, tier)) = open else {
            return refuse(Reason::UnnamedConnection);
        };
        requirements.push((grade, tier, Source::UnnamedConnection));
    }

    // An explicit exception admits the target, not the known effects of its chain.
    // An unidentified lack of evidence is not a named exception.
    let explicit_target = call.unknown().binary_search(call.function_id()).is_ok();
    if !call.has_known_effects() && !explicit_target {
        let (grade, tier) = cheapest(tiers.iter(), NamedTier::grade)?;
        requirements.push((grade, tier, Source::ChainFloor));
    }

    if call.connects().is_empty() && call.unnamed_connections() == 0 {
        // A listed policy needs evidence that no other connection is possible.
        // An unrestricted grant from another block only discharges that proof at its grade.
        let unknown_open = explicit_target
            && tiers
                .iter()
                .any(|t| t.limit().connects_all() && t.admits_unknown(call.function_id()));
        if !unknown_open && !open.is_some_and(|(grade, _)| grade.is_met_by(found)) {
            let (grade, tier) = cheapest(tiers.iter(), NamedTier::connection_grade)?;
            requirements.push((grade, tier, Source::ConnectionAbsence));
        }
    }

    for (required, tier, source) in requirements {
        if !required.is_met_by(found) {
            return Some((
                tier,
                Reason::Grade {
                    required,
                    found,
                    source: source.to_owned_source(),
                },
            ));
        }
    }
    None
}

/// The lowest requirement among the tiers, with the first tier that holds it.
/// Ties keep the first tier, so the result follows the written order.
fn cheapest<'a>(
    tiers: impl Iterator<Item = &'a NamedTier>,
    requirement: impl Fn(&NamedTier) -> PolicyGrade,
) -> Option<(PolicyGrade, &'a NamedTier)> {
    let mut best: Option<(PolicyGrade, &'a NamedTier)> = None;
    for tier in tiers {
        let grade = requirement(tier);
        if best.as_ref().is_none_or(|(lowest, _)| grade < *lowest) {
            best = Some((grade, tier));
        }
    }
    best
}
