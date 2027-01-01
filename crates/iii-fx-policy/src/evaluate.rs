//! The pure evaluator. It reads a call path and a call summary, and answers allow
//! or one structured refusal. It does no I/O and holds no state.
//!
//! Checks inside one scope; the first failure refuses the call:
//! 1. unknown functions: each must be admitted by an effect set of the scope;
//! 2. effects, read then write then delete, each item in sorted order, covered by
//!    an effect set at its level or a higher one;
//! 3. `io`: some effect set of the scope allows it;
//! 4. connections, in sorted order, each covered by an effect set; a connection without a
//!    `worker:VARIABLE` name is allowed only where some effect set allows all connections;
//! 5. grades. Each covered item adds a requirement: the cheapest covering effect set
//!    sets it (a list of connections needs at least `confirmed`). A restricted
//!    connection limit adds the proof-of-absence requirement (`confirmed`), even
//!    when no connection is reported. A call with no known effect takes the lowest
//!    grade of the scope as its floor. The chain grade is `unknown` when any
//!    unknown function is reached.
//!
//! The scopes are checked outermost first, and the first refusing scope is named.
//! Among effect sets that tie on the grade, the first one written is named.

use serde::Serialize;

use crate::call::CallSummary;
use crate::grade::{EarnedGrade, PolicyGrade};
use crate::limit::{Level, NamedEffectSet};
use crate::names::{Connection, EffectName, FunctionId, Name};
use crate::scope::{Origin, ScopeLimit};

/// A refused call: the first scope that refuses it, the effect set that names the
/// refusal, and why. The same path and call always give the same denial.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Denial {
    /// The function the call invokes.
    pub function_id: FunctionId,
    /// The scope that refused the call.
    pub origin: Origin,
    /// The effect set of that scope that names the refusal.
    pub effect_set: Name,
    /// The named effect set's configured grade, which may be lower than the grade
    /// required by the refusal reason. Kept out of the serialized denial.
    #[serde(skip_serializing)]
    pub effect_set_grade: PolicyGrade,
    /// What the refusal is about.
    pub reason: Reason,
}

/// What a refusal is about.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Reason {
    /// No effect set of the scope allows this effect at this level.
    Effect { level: Level, name: EffectName },
    /// No effect set of the scope allows this connection.
    Connection { name: Connection },
    /// A connection with no `worker:VARIABLE` name, and no effect set of the scope allows all connections.
    UnnamedConnection,
    /// No effect set of the scope allows the `io` flag.
    Io,
    /// No effect set of the scope admits this unknown function.
    UnknownFunction { function_id: FunctionId },
    /// The chain does not meet the grade the cheapest covering effect set requires.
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
        if let Some((effect_set, reason)) = check_scope(scope.allowed_effects(), call) {
            return Err(Box::new(Denial {
                function_id: call.function_id().clone(),
                origin: scope.origin().clone(),
                effect_set: effect_set.name().clone(),
                effect_set_grade: effect_set.grade(),
                reason,
            }));
        }
    }
    Ok(())
}

/// A refusal inside one scope: the effect set that names it, and the reason.
type Refusal<'a> = (&'a NamedEffectSet, Reason);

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

fn check_scope<'a>(
    allowed_effects: &'a [NamedEffectSet],
    call: &CallSummary,
) -> Option<Refusal<'a>> {
    // A scope always holds at least one effect set (checked when it is built).
    let first = allowed_effects.first()?;
    let refuse = |reason: Reason| Some((first, reason));

    for function in call.unknown() {
        if !allowed_effects
            .iter()
            .any(|effect_set| effect_set.admits_unknown(function))
        {
            return refuse(Reason::UnknownFunction {
                function_id: function.clone(),
            });
        }
    }

    // Requirements of the covered items, in check order.
    let mut requirements: Vec<(PolicyGrade, &NamedEffectSet, Source)> = Vec::new();

    for level in Level::ALL {
        for effect in call.effects(level) {
            let covering = allowed_effects
                .iter()
                .filter(|effect_set| effect_set.limit().covers(level, effect));
            match cheapest(covering, NamedEffectSet::grade) {
                Some((grade, effect_set)) => {
                    requirements.push((grade, effect_set, Source::Effect(level, effect)));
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
            allowed_effects
                .iter()
                .filter(|effect_set| effect_set.limit().io()),
            NamedEffectSet::grade,
        ) {
            Some((grade, effect_set)) => requirements.push((grade, effect_set, Source::Io)),
            None => return refuse(Reason::Io),
        }
    }

    for connection in call.connects() {
        let covering = allowed_effects
            .iter()
            .filter(|effect_set| effect_set.limit().admits_connection(connection));
        match cheapest(covering, NamedEffectSet::connection_grade) {
            Some((grade, effect_set)) => {
                requirements.push((grade, effect_set, Source::Connection(connection)));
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
        allowed_effects.iter().filter(|t| t.limit().connects_all()),
        NamedEffectSet::grade,
    );
    if call.unnamed_connections() > 0 {
        let Some((grade, effect_set)) = open else {
            return refuse(Reason::UnnamedConnection);
        };
        requirements.push((grade, effect_set, Source::UnnamedConnection));
    }

    // An explicit exception admits the target, not the known effects of its chain.
    // An unidentified lack of evidence is not a named exception.
    let explicit_target = call.unknown().binary_search(call.function_id()).is_ok();
    if !call.has_known_effects() && !explicit_target {
        let (grade, effect_set) = cheapest(allowed_effects.iter(), NamedEffectSet::grade)?;
        requirements.push((grade, effect_set, Source::ChainFloor));
    }

    if call.connects().is_empty() && call.unnamed_connections() == 0 {
        // A listed policy needs evidence that no other connection is possible.
        // An unrestricted grant from another block only discharges that proof at its grade.
        let unknown_open = explicit_target
            && allowed_effects
                .iter()
                .any(|t| t.limit().connects_all() && t.admits_unknown(call.function_id()));
        if !unknown_open && !open.is_some_and(|(grade, _)| grade.is_met_by(found)) {
            let (grade, effect_set) =
                cheapest(allowed_effects.iter(), NamedEffectSet::connection_grade)?;
            requirements.push((grade, effect_set, Source::ConnectionAbsence));
        }
    }

    for (required, effect_set, source) in requirements {
        if !required.is_met_by(found) {
            return Some((
                effect_set,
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

/// The lowest requirement among the effect sets, with the first effect set that holds it.
/// Ties keep the first effect set, so the result follows the written order.
fn cheapest<'a>(
    allowed_effects: impl Iterator<Item = &'a NamedEffectSet>,
    requirement: impl Fn(&NamedEffectSet) -> PolicyGrade,
) -> Option<(PolicyGrade, &'a NamedEffectSet)> {
    let mut best: Option<(PolicyGrade, &'a NamedEffectSet)> = None;
    for effect_set in allowed_effects {
        let grade = requirement(effect_set);
        if best.as_ref().is_none_or(|(lowest, _)| grade < *lowest) {
            best = Some((grade, effect_set));
        }
    }
    best
}
