//! A verified model of `iii-fx-policy`: the grades and the allow/deny
//! decision of `evaluate(path, call)`, with Verus proofs of their laws.
//!
//! - `grade`: `run_grade`, `is_met_by` and the chain grade.
//! - `policy`: limits, tiers, scopes and the decision.
//!
//! Names are interned as `u32`. The model answers allow or deny; which denial
//! the real crate reports is out of scope. `tests/` checks that the model and
//! `iii-fx-policy` decide the same on the shared fixtures and on random cases.
//!
//! Verify: `cargo verus verify -p iii-fx-core`. Build and test as usual with cargo.

// Verus verifies `&Vec` and `len() == 0` better than slices and `is_empty`.
#![allow(
    clippy::ptr_arg,
    clippy::len_zero,
    clippy::match_like_matches_macro,
    clippy::single_match
)]

pub mod grade;
pub mod policy;
