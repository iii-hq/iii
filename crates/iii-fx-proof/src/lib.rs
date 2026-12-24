// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! What a proof claims, and of which program (iii fx, the grade `proven`).
//!
//! A proof is a Lean export (`leanexport`, format 3): a list of declarations, each made of the
//! ones before it. Anyone can write one, so nothing in it is believed. [`Export::read`] is one
//! of the two halves of a check:
//!
//! - **What is claimed.** A claim is a theorem of the form `Iii.Proven handler effects laws`.
//!   This crate reads the effects and the laws out of the theorem itself. `Iii.Proven`, with
//!   everything that it means, must be the one of this iii, by fingerprint ([`LIBRARY`]): a
//!   proof cannot bring a weaker meaning, or a world of its own. Lean's three axioms are the
//!   only ones allowed, by fingerprint too.
//!   A second form, `Iii.Stands handler keeper`, says that the store under a handler is proven too.
//! - **Whether it is true.** That is for the checkers ([`Checker`]), which are programs that
//!   others wrote. They get [`Export::canonical`]: what this crate read, written again. So a
//!   file cannot say one thing here and another thing there.
//!
//! The [`Claim::program`] is the fingerprint of the handler: the code of the Function in Lean,
//! with everything that it uses. A proof is worth something only for a worker that runs this
//! program, and nothing in the proof can show that. Compose vouches for it, from the build.

mod checker;
mod claim;
mod export;
mod fingerprint;

pub use checker::{Checker, Verdict, WORKERS};
pub use claim::{AXIOMS, Access, Claim, LIBRARY, Law, STORE};
pub use export::Export;

/// The most bytes of an export. The one of `state::compare-and-set` has 6 million.
pub const MAX_BYTES: usize = 64 << 20;

/// Why a file is no proof of anything.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ProofError {
    #[error("the proof has {0} bytes, more than the limit of {MAX_BYTES}")]
    TooLarge(usize),
    #[error("line {line} of the proof does not read: {reason}")]
    Line { line: usize, reason: String },
    #[error("the proof uses {0} and does not declare it")]
    Undeclared(String),
    #[error("the proof has no theorem of the form Iii.Proven handler effects laws")]
    NoClaim,
    #[error("the proof uses the axiom {0}, which is not one of Lean's three")]
    Axiom(String),
    #[error(
        "the proof was made with another iii library than the one of this iii: it has {found}, \
         and this iii has {LIBRARY}, or {STORE} for a store"
    )]
    Library { found: String },
    #[error("{theorem} is no claim that this iii can read: {reason}")]
    Claim { theorem: String, reason: String },
}
