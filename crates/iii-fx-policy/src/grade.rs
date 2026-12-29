//! Grades. Two different types, so an earned grade can never be mistaken for a
//! policy requirement. `enforced` is earned only through `run_grade`, from a live
//! seal; no JSON value carries it. `proven` is never earned.

use serde::{Deserialize, Deserializer, Serialize};

/// The grade a function or a chain earns: the highest it meets.
/// Ordered `unknown < self-declared < declared < confirmed < enforced`.
///
/// Its JSON form is the grade of a file (`unknown` to `confirmed`): deserializing
/// refuses `enforced`, so a worker, a fixture or a call summary can never claim it.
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

/// The grade of one function at run time: its entry grade under its ceiling, and
/// `enforced` only when that is `confirmed` and its worker has a live seal now.
///
/// No other input gives `enforced`: an `enforced` entry or ceiling counts as
/// `confirmed`. An untrusted, breached or other capped function stays below.
pub fn run_grade(entry: EarnedGrade, ceiling: EarnedGrade, sealed: bool) -> EarnedGrade {
    let capped = entry.min(ceiling).min(EarnedGrade::Confirmed);
    if sealed && capped == EarnedGrade::Confirmed {
        EarnedGrade::Enforced
    } else {
        capped
    }
}

/// The grade a tier requires. `proven` may be written in a policy, but no chain
/// reaches it, so a tier that requires it refuses every call.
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
    /// Reserved: never reached.
    Proven = 5,
}

impl PolicyGrade {
    /// Whether a chain that earned `found` meets this requirement.
    pub fn is_met_by(self, found: EarnedGrade) -> bool {
        // Both enums have explicit, aligned discriminants (1..=4 match), so this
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

    #[test]
    fn enforced_meets_enforced_and_lower_but_never_proven() {
        for required in [
            PolicyGrade::SelfDeclared,
            PolicyGrade::Declared,
            PolicyGrade::Confirmed,
            PolicyGrade::Enforced,
        ] {
            assert!(required.is_met_by(G::Enforced), "{required:?}");
        }
        assert!(!PolicyGrade::Proven.is_met_by(G::Enforced));
        assert!(!PolicyGrade::Enforced.is_met_by(G::Confirmed));
    }

    #[test]
    fn run_grade_promotes_only_a_confirmed_uncapped_sealed_function() {
        let all = [
            G::Unknown,
            G::SelfDeclared,
            G::Declared,
            G::Confirmed,
            G::Enforced,
        ];
        for entry in all {
            for ceiling in all {
                let capped = entry.min(ceiling).min(G::Confirmed);
                assert_eq!(
                    run_grade(entry, ceiling, false),
                    capped,
                    "{entry:?} {ceiling:?}"
                );
                let sealed = run_grade(entry, ceiling, true);
                if entry >= G::Confirmed && ceiling >= G::Confirmed {
                    assert_eq!(sealed, G::Enforced, "{entry:?} {ceiling:?}");
                } else {
                    assert_eq!(sealed, capped, "{entry:?} {ceiling:?}");
                }
            }
        }
    }
}
