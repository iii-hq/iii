//! iii fx tier policy (R6, PR 1): the pure evaluator shared by the engine and by
//! compose. It reads a policy and a call summary, and answers allow or one
//! structured refusal. It does no I/O, no network and no runtime integration.
//!
//! Public types: `NamedTier` and `ScopeLimit` (validated policy), `CallSummary`
//! (the normalized call), `PolicyGrade` and `EarnedGrade` (the two grade scales),
//! `evaluate` (the function), `Denial` and `Reason` (the refusal).
//!
//! Fixtures and how to run them: see `README.md` in this crate.

#![forbid(unsafe_code)]

pub mod builtin;
mod call;
mod error;
mod evaluate;
mod grade;
mod limit;
mod names;
mod scope;

pub use call::{CallBuilder, CallSummary, GradeEvidence};
pub use error::PolicyError;
pub use evaluate::{Denial, GradeSource, Reason, evaluate};
pub use grade::{EarnedGrade, PolicyGrade};
pub use limit::{Grant, Level, Limit, NamedTier};
pub use names::{Connection, EffectName, FunctionId, Name, Selector, SessionId};
pub use scope::{Origin, ScopeLimit};
