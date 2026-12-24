//! Grades. Two different types, so an earned grade can never be mistaken for a
//! policy requirement. `enforced` and `proven` are earned only through `run_grade`,
//! from the engine's live evidence; no JSON value carries them.

use serde::{Deserialize, Deserializer, Serialize};

/// The grade a function or a chain earns: the highest it meets.
/// Ordered `unknown < self-declared < declared < confirmed < enforced < proven`.
///
/// Its JSON form is the grade of a file (`unknown` to `confirmed`): deserializing
/// refuses `enforced` and `proven`, so a worker, a fixture or a call summary can never
/// claim them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(rename_all = "kebab-case")]
#[repr(u8)]
pub enum EarnedGrade {
    /// The check could not read the function.
    Unknown = 0,
    /// The author of the worker says so.
    SelfDeclared = 1,
    /// The check read the code of the function: each thing that a line that ran
    /// did has a type, and a line that did not run has the types of its worker
    /// (a function with no item, or of a worker that states none, gets `unknown`
    /// for it).
    Declared = 2,
    /// Declared, and a test ran every line of the function.
    Confirmed = 3,
    /// Confirmed, from a trusted package, and its worker runs under a live seal now.
    Enforced = 4,
    /// From a trusted package, under a live seal now, and the engine checked a proof
    /// for the exact module that runs: no execution of it, for any input, has an effect
    /// that the function does not state.
    Proven = 5,
}

/// The grades a file can state (earned-effects.md `FileGrade`).
#[derive(Deserialize)]
#[serde(rename_all = "kebab-case")]
enum FileGrade {
    Unknown,
    SelfDeclared,
    Declared,
    Confirmed,
}

impl<'de> Deserialize<'de> for EarnedGrade {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Ok(match FileGrade::deserialize(deserializer)? {
            FileGrade::Unknown => Self::Unknown,
            FileGrade::SelfDeclared => Self::SelfDeclared,
            FileGrade::Declared => Self::Declared,
            FileGrade::Confirmed => Self::Confirmed,
        })
    }
}

/// What the engine knows of a function now, from its own records. Never from the worker,
/// a file or a message. Both are `false` for a function that is not live.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Evidence {
    /// The connection that registered it has a live seal.
    pub sealed: bool,
    /// The checkers accepted the proof that it names, the build of the sealed run made the
    /// program that the proof is about, and the effects that it registered cover everything
    /// that the program can do.
    pub proved: bool,
}

impl Evidence {
    /// No live evidence: the function counts at most `confirmed`.
    pub const NONE: Self = Self {
        sealed: false,
        proved: false,
    };
    /// A live seal and no proof.
    pub const SEALED: Self = Self {
        sealed: true,
        proved: false,
    };
}

/// The grade of one function at run time: its entry grade under its ceiling, raised only
/// by live evidence.
///
/// - `enforced`: that is `confirmed`, and its worker has a live seal now.
/// - `proven`: it is at least `declared`, no ceiling caps it, and it has a live seal
///   **and** a proof. The proof stands in for the lines that no case ran: `confirmed`
///   asks what the cases showed, and the proof holds for every execution. The seal is
///   still needed, because only the seal says that the program of the proof is what runs.
///
/// No other input gives either: an `enforced` or `proven` entry or ceiling counts as
/// `confirmed`. An untrusted, breached or other capped function stays below, and so does
/// one that the check could not read. `proofs/coq/Grade.v` has the theorems, and a test
/// compares every input of this function with the table that Coq computes.
pub fn run_grade(entry: EarnedGrade, ceiling: EarnedGrade, evidence: Evidence) -> EarnedGrade {
    let capped = entry.min(ceiling).min(EarnedGrade::Confirmed);
    if !evidence.sealed {
        return capped;
    }
    if evidence.proved && entry >= EarnedGrade::Declared && ceiling >= EarnedGrade::Confirmed {
        EarnedGrade::Proven
    } else if capped == EarnedGrade::Confirmed {
        EarnedGrade::Enforced
    } else {
        capped
    }
}

/// The grade a tier requires.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[repr(u8)]
pub enum PolicyGrade {
    /// The author of the worker says so.
    SelfDeclared = 1,
    /// The check read the code of the function: each thing that a line that ran
    /// did has a type, and a line that did not run has the types of its worker
    /// (a function with no item, or of a worker that states none, gets `unknown`
    /// for it).
    Declared = 2,
    /// Declared, and a test ran every line of the function.
    Confirmed = 3,
    /// Confirmed, and sealed at run time.
    Enforced = 4,
    /// Sealed at run time, with a proof that the engine checked for what runs.
    Proven = 5,
}

impl PolicyGrade {
    /// Whether a chain that earned `found` meets this requirement.
    pub fn is_met_by(self, found: EarnedGrade) -> bool {
        // Both enums have explicit, aligned discriminants (1..=5 match), so this
        // compares the same scale. `unknown` (0) meets no requirement.
        found as u8 >= self as u8
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use EarnedGrade as G;

    #[test]
    fn earned_grade_json_never_accepts_enforced_or_proven() {
        for text in ["enforced", "proven"] {
            let error = serde_json::from_value::<EarnedGrade>(serde_json::json!(text))
                .expect_err("not a file grade");
            assert!(error.to_string().contains(text), "{error}");
        }
        for (text, grade) in [
            ("unknown", G::Unknown),
            ("self-declared", G::SelfDeclared),
            ("declared", G::Declared),
            ("confirmed", G::Confirmed),
        ] {
            assert_eq!(
                serde_json::from_value::<EarnedGrade>(serde_json::json!(text)).unwrap(),
                grade
            );
        }
        assert_eq!(serde_json::to_value(G::Enforced).unwrap(), "enforced");
    }

    const ALL: [G; 6] = [
        G::Unknown,
        G::SelfDeclared,
        G::Declared,
        G::Confirmed,
        G::Enforced,
        G::Proven,
    ];

    #[test]
    fn a_grade_meets_itself_and_lower_only() {
        for (required, level) in [
            (PolicyGrade::SelfDeclared, 1),
            (PolicyGrade::Declared, 2),
            (PolicyGrade::Confirmed, 3),
            (PolicyGrade::Enforced, 4),
            (PolicyGrade::Proven, 5),
        ] {
            for found in ALL {
                assert_eq!(
                    required.is_met_by(found),
                    found as u8 >= level,
                    "{required:?} {found:?}"
                );
            }
        }
        assert!(!PolicyGrade::Proven.is_met_by(G::Enforced));
    }

    /// The whole domain, against the table that `proofs/coq/Grade.v` computes from the
    /// function its theorems are about. The two agree on every input, so the theorems
    /// hold for this function.
    #[test]
    fn run_grade_is_the_function_of_the_coq_proof() {
        let table: Vec<[u8; 5]> = include_str!("../../../proofs/coq/grade-table.csv")
            .lines()
            .map(|line| {
                let row: Vec<u8> = line.split(',').map(|cell| cell.parse().unwrap()).collect();
                row.try_into().unwrap()
            })
            .collect();
        let mut rows = table.iter();
        for entry in ALL {
            for ceiling in ALL {
                for (sealed, proved) in [(false, false), (false, true), (true, false), (true, true)]
                {
                    let found = run_grade(entry, ceiling, Evidence { sealed, proved });
                    assert_eq!(
                        rows.next(),
                        Some(&[
                            entry as u8,
                            ceiling as u8,
                            sealed.into(),
                            proved.into(),
                            found as u8
                        ]),
                        "{entry:?} {ceiling:?} sealed {sealed} proved {proved}"
                    );
                }
            }
        }
        assert_eq!(rows.next(), None);
    }
}
