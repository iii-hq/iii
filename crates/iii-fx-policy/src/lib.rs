//! Pure iii fx effect set policy shared by the engine and Compose. The graph projects
//! normalized effects into call summaries, and the evaluator answers allow or
//! one structured refusal. This crate does no I/O or runtime integration.
//!
//! Public types: `NamedEffectSet` and `ScopeLimit` (validated policy), `CallSummary`
//! (the normalized call), `PolicyGrade` and `EarnedGrade` (the two grade scales),
//! `evaluate` (the function), `Denial` and `Reason` (the refusal).
//!
//! Fixtures and how to run them: see `README.md` in this crate.

#![forbid(unsafe_code)]

pub mod builtin;
mod call;
mod denial;
mod earned;
mod error;
mod evaluate;
mod grade;
pub mod graph;
mod limit;
mod names;
mod needs;
mod scope;

pub use call::{CallBuilder, CallSummary, GradeEvidence};
pub use denial::denial_details;
pub use earned::{Cases, EarnedBy, Lines, Method, earned_grade};
pub use error::PolicyError;
pub use evaluate::{Denial, GradeSource, Reason, evaluate};
pub use grade::{EarnedGrade, PolicyGrade, run_grade};
pub use limit::{Grant, Level, Limit, NamedEffectSet};
pub use names::{Connection, EffectName, FunctionId, Name, Selector};
pub use needs::{Needs, needs};
pub use scope::{Origin, ScopeLimit};
