// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0.

//! Proofs (iii fx): the evidence behind the grade `proven`, in two halves that never mix.
//!
//! - **What a program does** is a theorem, and anyone can check the proof of it. A worker offers
//!   the proof with [`PROOF_OFFER`]. The engine reads what it claims, two checkers decide in the
//!   background whether it is right, and the engine keeps the answer by the digest of the proof.
//! - **Which program a worker runs** is something that nobody can read from outside. A
//!   registration names its proof, and that is the worker's word. It counts only for a sealed
//!   run whose programs Compose vouches for with [`PROOF_VOUCH`], from the build that made them,
//!   under the same root of trust as the seal control: the [`ControlSecret`](crate::ControlSecret).
//!
//! No half refuses a registration, and no registration waits for one. A function without one of
//! them has the grade that the rest of its evidence gives, and `engine::functions::info` says
//! what is missing.

use std::collections::{BTreeMap, BTreeSet};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::{ContentDigest, ControlSecret, SealId};

/// Gives the engine a proof to check. For any worker, at any time.
pub const PROOF_OFFER: &str = "engine::fx::proof::offer";
/// Compose only: the programs of a sealed run, from the build of its package.
pub const PROOF_VOUCH: &str = "engine::fx::proof::vouch";
/// With the control secret: a proof no longer counts, whoever names it.
pub const PROOF_WITHDRAW: &str = "engine::fx::proof::withdraw";

/// The proof does not read, or it was withdrawn.
pub const FX_PROOF_REFUSED: &str = "FX_PROOF_REFUSED";
/// The programs are not of the package that the run was sealed with.
pub const FX_PROOF_PACKAGE: &str = "FX_PROOF_PACKAGE";

/// [`PROOF_OFFER`]. A worker asks first with the digest alone: an engine that knows the proof
/// needs no more, also after a restart.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
pub struct ProofOfferRequest {
    /// `sha256:` of the proof file, which is the gzip of a Lean export: what a registration names.
    pub proof: ContentDigest,
    /// The file, in base64: whole, or the next piece of it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    /// Where the piece starts, in characters of the base64. One that the engine has already
    /// changes nothing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at: Option<usize>,
    /// More pieces follow, each one in an offer of its own, after the answer to this one. A file
    /// that goes in one message holds up all that its worker says meanwhile.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub more: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ProofOfferResponse {
    pub state: ProofState,
    /// Why it is `refused`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum ProofState {
    /// The engine does not have it, or not all of it: offer it again with `content`.
    Needed,
    /// The checkers read it now. The grades rise when they are done.
    Checking,
    /// Two checkers accepted it.
    Checked,
    /// A checker did not accept it, or the engine has no two checkers.
    Refused,
}

/// What a proof says of one function.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ProvenClaim {
    /// The fingerprint of the program that it is about.
    pub program: String,
    /// All that it can do, whatever it is answered, as `write state:Entry`.
    pub effects: BTreeSet<String>,
    /// `retry`, `same-reply` and `silent`: `proofs/lean/Iii/Laws.lean` says what each one means.
    pub laws: BTreeSet<String>,
}

/// [`PROOF_VOUCH`]. It lives as long as the run: a new `arm` starts without it.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ProofVouchRequest {
    pub control_token: ControlSecret,
    pub namespace: String,
    pub worker: String,
    pub seal_id: SealId,
    /// The identity of the package that the programs were built from: the one of `arm` and of
    /// `ready`.
    pub package: ContentDigest,
    /// The fingerprint of the program of each function, and of each store by its entity, such as
    /// `state:Entry`.
    pub programs: BTreeMap<String, ContentDigest>,
}

/// [`PROOF_WITHDRAW`].
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ProofWithdrawRequest {
    pub control_token: ControlSecret,
    pub proof: ContentDigest,
}

/// The answer of [`PROOF_VOUCH`] and [`PROOF_WITHDRAW`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ProofControlResponse {}

/// The proof of one registered function, for a reader.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct FunctionProof {
    /// The digest of the proof that the registration names.
    pub proof: String,
    /// Whether it counts now: the grade is `proven`.
    pub counts: bool,
    /// What keeps it from counting.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub missing: Vec<String>,
    /// What it says of this function, once it is checked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claim: Option<ProvenClaim>,
    /// What is taken for granted in it: `store state:Entry` when that store is not proven too, or
    /// not known to be the one that runs. Of a function that it calls, it says nothing: that one
    /// has a grade of its own.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub assumes: Vec<String>,
    /// The checkers that accepted it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub checked_by: Vec<String>,
}
