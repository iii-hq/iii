//! Grades. Two different types, so an earned grade can never be mistaken for a
//! policy requirement, and R6 can never earn `enforced` or `proven`.

use serde::{Deserialize, Serialize};

/// The grade that R6 can earn for a chain of functions: the highest it meets.
/// Ordered `unknown < self-declared < declared < confirmed`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[repr(u8)]
pub enum EarnedGrade {
    /// The check could not read the function.
    Unknown = 0,
    /// The author of the worker says so.
    SelfDeclared = 1,
    /// The check read every effect of the function in its code.
    Declared = 2,
    /// Declared, and a test ran every line of the function.
    Confirmed = 3,
}

/// The grade a tier requires. `enforced` and `proven` may be written in a policy,
/// but no R6 chain reaches them, so a tier that requires them refuses every call.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[repr(u8)]
pub enum PolicyGrade {
    /// The author of the worker says so.
    SelfDeclared = 1,
    /// The check read every effect of the function in its code.
    Declared = 2,
    /// Declared, and a test ran every line of the function.
    Confirmed = 3,
    /// Sealed at run time: not reachable in R6.
    Enforced = 4,
    /// Reserved: not reachable in R6.
    Proven = 5,
}

impl PolicyGrade {
    /// Whether a chain that earned `found` meets this requirement.
    pub fn is_met_by(self, found: EarnedGrade) -> bool {
        // Both enums have explicit, aligned discriminants (1..=3 match), so this
        // compares the same scale. `unknown` (0) meets no requirement.
        found as u8 >= self as u8
    }
}
