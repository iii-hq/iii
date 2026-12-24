// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! iii fx: the evidence of the grade `proven`.
//!
//! Two halves, kept apart (`iii_sandbox_contract::proof_control`):
//!
//! - [`Proofs`]: what each offered proof claims, by its digest, and what the checkers said. It
//!   does not matter who offered it, or when.
//! - The programs of a run ([`Binding::programs`](super::binding::Binding::programs)): Compose
//!   vouches for them, from the build of the package.
//!
//! A registration names its proof, like it states its effects. [`Standing`] puts the parts
//! together each time that a grade is computed: a lookup, however long the check took. Nothing
//! here refuses a registration, and none waits for a check.

mod check;

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io::Read as _;
use std::sync::Arc;

use base64::Engine as _;
use iii_fx_policy::graph::{Access, OwnItems};
use iii_fx_policy::{EffectName, FunctionId};
use iii_fx_proof::{Claim, Export, ProofError};
use iii_sandbox_contract::{
    ContentDigest, FX_PROOF_PACKAGE, FX_PROOF_REFUSED, FX_SEAL_INVALID, FX_SEAL_UNBOUND,
    FunctionProof, ProofControlResponse, ProofOfferRequest, ProofOfferResponse, ProofState,
    ProofVouchRequest, ProofWithdrawRequest, ProvenClaim, SealState,
};
use serde_json::Value;
use tokio::time::Instant;
use uuid::Uuid;

use self::check::{Check, Checked, Read};
use super::{SealRegistry, SealSync, parse};
use crate::{engine::Engine, protocol::ErrorBody};

/// The most proofs that the engine remembers.
const MAX_PROOFS: usize = 4096;
/// The part of [`MAX_PROOFS`] that one connection can hold. A sealed worker can offer too, and
/// it must leave room for the others.
const MAX_OF_ONE: usize = MAX_PROOFS / 4;
/// The most proofs of one connection that wait for a checker.
const MAX_WAITING: usize = 8;
/// The most base64 of one proof.
const MAX_CONTENT: usize = iii_fx_proof::MAX_BYTES.div_ceil(3) * 4;
/// The most text in the claims of one proof.
const MAX_CLAIM_BYTES: usize = 1 << 20;

/// The proofs that workers offered.
#[derive(Default)]
pub(crate) struct Proofs {
    kept: HashMap<String, Kept>,
    withdrawn: HashSet<String>,
    /// What came so far of the proofs that come in pieces, by connection and proof.
    pieces: HashMap<(Option<Uuid>, String), String>,
    offers: u64,
    /// How to check: set by a test, or read once from the environment.
    check: Option<Arc<Check>>,
}

struct Kept {
    said: Said,
    /// The live connections that offered it. It outlives the last one, until the engine needs
    /// the room: a worker that starts again then has its proof at once.
    offered_by: HashSet<Uuid>,
    last_offer: u64,
}

#[derive(Clone)]
enum Said {
    Checking,
    Checked(Arc<Checked>),
    Refused(String),
}

impl Said {
    fn answer(&self) -> ProofOfferResponse {
        let (state, reason) = match self {
            Self::Checking => (ProofState::Checking, None),
            Self::Checked(_) => (ProofState::Checked, None),
            Self::Refused(reason) => (ProofState::Refused, Some(reason.clone())),
        };
        ProofOfferResponse { state, reason }
    }
}

impl Proofs {
    fn waiting(&self, by: Option<Uuid>) -> usize {
        let waits = |kept: &&Kept| {
            matches!(kept.said, Said::Checking) && by.is_none_or(|by| kept.offered_by.contains(&by))
        };
        self.kept.values().filter(waits).count()
    }

    /// Makes room for one more proof of `by`, and keeps it.
    fn keep(&mut self, by: Option<Uuid>, proof: &str, said: Said) -> Result<(), String> {
        if self.withdrawn.contains(proof) {
            return Err("it was withdrawn".to_owned());
        }
        if !self.kept.contains_key(proof) {
            let held = by.map_or(0, |by| {
                let of = |kept: &&Kept| kept.offered_by.contains(&by);
                self.kept.values().filter(of).count()
            });
            if held >= MAX_OF_ONE {
                return Err("this worker has too many proofs in the engine".to_owned());
            }
            if self.kept.len() >= MAX_PROOFS {
                let unused = (self.kept.iter()).filter(|(_, kept)| kept.offered_by.is_empty());
                let oldest = unused.min_by_key(|(_, kept)| kept.last_offer);
                let Some(oldest) = oldest.map(|(proof, _)| proof.clone()) else {
                    return Err("the engine has no room for another proof now".to_owned());
                };
                self.kept.remove(&oldest);
            }
        }
        self.offers += 1;
        let kept = self.kept.entry(proof.to_owned()).or_insert_with(|| Kept {
            said: said.clone(),
            offered_by: HashSet::new(),
            last_offer: 0,
        });
        kept.said = said;
        kept.offered_by.extend(by);
        kept.last_offer = self.offers;
        Ok(())
    }

    /// The whole content of `proof`, when `content` is the last of it.
    fn gather(
        &mut self,
        by: Option<Uuid>,
        proof: &str,
        content: &str,
        at: usize,
        more: bool,
    ) -> Result<Option<String>, String> {
        let of_this = |(of, _): &(Option<Uuid>, String)| *of == by;
        let others = (self.pieces.keys()).filter(|key| of_this(key) && key.1 != proof);
        if others.count() >= MAX_WAITING {
            return Err(
                "this worker sends too many proofs at once: offer the rest later".to_owned(),
            );
        }
        let held: usize = (self.pieces.iter())
            .filter(|(key, _)| of_this(key))
            .map(|(_, held)| held.len())
            .sum();
        if held + content.len() > MAX_CONTENT {
            return Err(format!("it has more than {MAX_CONTENT} bytes of base64"));
        }
        let key = (by, proof.to_owned());
        let mut whole = self.pieces.remove(&key).unwrap_or_default();
        match at.cmp(&whole.len()) {
            Ordering::Equal => whole.push_str(content),
            // The worker offers it twice at once: when it connects, and when it registers.
            Ordering::Less => {}
            Ordering::Greater => {
                return Err(
                    "the piece before this one is missing: offer it from the start".to_owned(),
                );
            }
        }
        if more {
            self.pieces.insert(key, whole);
            return Ok(None);
        }
        Ok(Some(whole))
    }

    /// The answer of the checkers, unless the proof was withdrawn or dropped meanwhile.
    fn settle(&mut self, proof: &str, said: Said) {
        if let Some(kept) = self.kept.get_mut(proof) {
            kept.said = said;
        }
    }

    fn check(&mut self) -> Arc<Check> {
        Arc::clone(
            self.check
                .get_or_insert_with(|| Arc::new(Check::from_env())),
        )
    }
}

/// Everything that decides whether the proof of one registration counts.
pub(crate) struct Standing {
    proof: String,
    withdrawn: bool,
    said: Option<Said>,
    /// What the proof says of this function.
    claim: Option<Claim>,
    /// The program that Compose vouches for.
    program: Option<ContentDigest>,
    sealed: bool,
    /// An effect of the claim that the registration does not state.
    hidden: Option<String>,
    /// The entities of the claim whose store is only assumed to do what it is asked.
    assumed: Vec<String>,
}

impl Standing {
    fn fits(&self) -> bool {
        match (&self.claim, &self.program) {
            (Some(claim), Some(program)) => claim.program == program.as_str(),
            _ => false,
        }
    }

    /// Whether the function does nothing past what it stated, as far as the proof goes. The
    /// seal and the ceiling are the other inputs of `run_grade`.
    pub fn proved(&self) -> bool {
        self.fits() && self.hidden.is_none()
    }

    /// Whether the proof shows no write and no call.
    pub fn changes_nothing(&self) -> bool {
        self.claim.as_ref().is_some_and(|claim| {
            (claim.effects.iter()).all(|(access, _)| *access == iii_fx_proof::Access::Read)
        })
    }

    pub fn laws(&self) -> BTreeSet<String> {
        self.claim
            .as_ref()
            .map(|claim| shown(claim).laws)
            .unwrap_or_default()
    }

    /// For a reader. `counts`: the grade is `proven` now.
    pub fn show(self, counts: bool) -> FunctionProof {
        let missing = match counts {
            true => Vec::new(),
            false => self.missing(),
        };
        let checked_by = match &self.said {
            Some(Said::Checked(checked)) => checked.by.keys().cloned().collect(),
            _ => Vec::new(),
        };
        FunctionProof {
            proof: self.proof,
            counts,
            missing,
            assumes: (self.assumed.iter())
                .map(|entity| format!("store {entity}"))
                .collect(),
            claim: self.claim.as_ref().map(shown),
            checked_by,
        }
    }

    fn missing(&self) -> Vec<String> {
        let mut missing = Vec::new();
        match &self.said {
            _ if self.withdrawn => missing.push("the proof was withdrawn".to_owned()),
            None => missing.push(
                "the engine does not have this proof: offer it with engine::fx::proof::offer"
                    .to_owned(),
            ),
            Some(Said::Checking) => missing.push("the checkers read the proof now".to_owned()),
            Some(Said::Refused(reason)) => {
                missing.push(format!("the proof was not accepted: {reason}"));
            }
            Some(Said::Checked(_)) if self.claim.is_none() => {
                missing.push("the proof says nothing of this function".to_owned());
            }
            Some(Said::Checked(_)) => {}
        }
        if let Some(hidden) = &self.hidden {
            missing.push(format!(
                "it can {hidden}, and its registration does not state that"
            ));
        }
        if self.program.is_none() {
            missing.push(
                "only the worker says which program it runs: that counts in a sealed run of a \
                 package whose build made the proof's program too"
                    .to_owned(),
            );
        } else if self.claim.is_some() && !self.fits() {
            missing.push(
                "the proof is about another program than the one that the build of this worker \
                 made: the code changed after it was proved"
                    .to_owned(),
            );
        } else if !self.sealed {
            missing.push("its worker has no live seal now".to_owned());
        }
        if missing.is_empty() {
            missing.push(
                "its file grade is below declared, or its worker has a ceiling or a recorded \
                 breach"
                    .to_owned(),
            );
        }
        missing
    }
}

/// `f` of the registration covers the claim, or the first effect that it does not state.
fn hidden(claim: &Claim, stated: &OwnItems) -> Option<String> {
    let covered = |access: Access, name: &str| {
        // `write` covers `read`, as in a tier, and `delete` covers both.
        let levels = Access::ALL.into_iter().filter(|level| *level >= access);
        EffectName::new(name).is_ok_and(|name| {
            levels
                .into_iter()
                .any(|level| stated.effects.contains(&(level, name.clone())))
        })
    };
    let mut effects = claim.effects.iter();
    let hidden = effects.find(|(access, name)| match access {
        iii_fx_proof::Access::Read => !covered(Access::Read, name),
        iii_fx_proof::Access::Write => !covered(Access::Write, name),
        iii_fx_proof::Access::Delete => !covered(Access::Delete, name),
        iii_fx_proof::Access::Call => {
            !FunctionId::new(name).is_ok_and(|call| stated.calls.contains(&call))
        }
    });
    hidden.map(effect)
}

/// The entities that the function works with and whose store no proof is known of here: the claim
/// has none, the worker does not say that it uses that store, or it runs another program.
fn assumed(
    claim: &Claim,
    stated: &OwnItems,
    programs: Option<&BTreeMap<String, ContentDigest>>,
) -> Vec<String> {
    let is_proven = |entity: &String| {
        let runs = programs.and_then(|programs| programs.get(entity));
        stated.stores.contains(entity)
            && claim
                .stores
                .get(entity)
                .is_some_and(|program| runs.is_some_and(|runs| runs.as_str() == program.as_str()))
    };
    let entities = claim.effects.iter().filter_map(|(access, name)| {
        let is_entity = !matches!(access, iii_fx_proof::Access::Call);
        (is_entity && !is_proven(name)).then(|| name.clone())
    });
    entities.collect::<BTreeSet<_>>().into_iter().collect()
}

fn effect((access, name): &(iii_fx_proof::Access, String)) -> String {
    let access = match access {
        iii_fx_proof::Access::Read => "read",
        iii_fx_proof::Access::Write => "write",
        iii_fx_proof::Access::Delete => "delete",
        iii_fx_proof::Access::Call => "call",
    };
    format!("{access} {name}")
}

fn shown(claim: &Claim) -> ProvenClaim {
    let laws = claim.laws.iter();
    ProvenClaim {
        program: claim.program.clone(),
        effects: claim.effects.iter().map(effect).collect(),
        laws: laws
            .filter_map(|law| serde_json::to_value(law).ok()?.as_str().map(str::to_owned))
            .collect(),
    }
}

/// Reads the content of an offer: gzip in base64, with the digest that it was offered as.
fn read(proof: &ContentDigest, content: &str) -> Result<Read, String> {
    let packed = base64::engine::general_purpose::STANDARD
        .decode(content)
        .map_err(|error| format!("it is not base64: {error}"))?;
    if ContentDigest::of(&packed) != *proof {
        return Err("its content has another digest".to_owned());
    }
    let mut bytes = Vec::new();
    flate2::read::GzDecoder::new(&packed[..])
        .take(iii_fx_proof::MAX_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| format!("it is not gzip: {error}"))?;
    if bytes.len() > iii_fx_proof::MAX_BYTES {
        return Err(ProofError::TooLarge(bytes.len()).to_string());
    }
    let export = Export::read(&bytes).map_err(|error| error.to_string())?;
    let claims = export.claims().map_err(|error| error.to_string())?;
    let text = |claim: &Claim| {
        let effects = claim.effects.iter().map(|(_, name)| name.len() + 16);
        let stores = claim
            .stores
            .iter()
            .map(|(name, program)| name.len() + program.len());
        claim.function.len() + claim.program.len() + effects.chain(stores).sum::<usize>()
    };
    if claims.iter().map(text).sum::<usize>() > MAX_CLAIM_BYTES {
        return Err("its claims are too long".to_owned());
    }
    Read::new(export, claims).map_err(|error| format!("the engine could not write it: {error}"))
}

fn refused(error: impl std::fmt::Display) -> ErrorBody {
    ErrorBody::new(
        FX_PROOF_REFUSED,
        format!("{error}. Its functions can still register."),
    )
}

impl SealRegistry {
    fn proofs(&self) -> std::sync::MutexGuard<'_, Proofs> {
        self.proofs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Where the checkers are, and where the engine keeps what they said.
    #[cfg(test)]
    pub(crate) fn set_proof_check(
        &self,
        checkers: Vec<std::path::PathBuf>,
        records: Option<std::path::PathBuf>,
    ) {
        self.proofs().check = Some(Arc::new(Check::new(checkers, records)));
    }

    /// Whether any proof was ever offered: the quick answer for a system with none.
    pub(crate) fn has_proofs(&self) -> bool {
        !self.proofs().kept.is_empty()
    }

    /// What the engine knows of the proof that `items` names, for `function` of the connection
    /// `owner`. `None`: the registration names no proof.
    pub(crate) fn standing(
        &self,
        owner: &Uuid,
        function: &FunctionId,
        items: &OwnItems,
    ) -> Option<Standing> {
        let proof = items.proof.clone()?;
        let (said, withdrawn) = {
            let proofs = self.proofs();
            (
                proofs.kept.get(&proof).map(|kept| kept.said.clone()),
                proofs.withdrawn.contains(&proof),
            )
        };
        let claim = match &said {
            Some(Said::Checked(checked)) => checked.claims.get(function.as_str()).cloned(),
            _ => None,
        };
        let (program, sealed, assumed) = {
            let bindings = self.lock();
            let mut runs = bindings.by_worker.values();
            let run = runs.find(|binding| binding.connections.contains(owner));
            let programs = run.map(|binding| &binding.programs);
            (
                programs.and_then(|programs| programs.get(function.as_str()).cloned()),
                run.is_some_and(|binding| binding.state_at(Instant::now()) == SealState::Live),
                (claim.as_ref())
                    .map(|claim| assumed(claim, items, programs))
                    .unwrap_or_default(),
            )
        };
        let hidden = claim.as_ref().and_then(|claim| hidden(claim, items));
        Some(Standing {
            proof,
            withdrawn,
            said,
            claim,
            program,
            sealed,
            hidden,
            assumed,
        })
    }

    /// A connection closed: what it offered can make room now.
    pub(super) fn forget_offers(&self, connection: &Uuid) {
        let mut proofs = self.proofs();
        (proofs.pieces).retain(|(of, _), _| of.as_ref() != Some(connection));
        for kept in proofs.kept.values_mut() {
            kept.offered_by.remove(connection);
        }
    }
}

impl Engine {
    /// `engine::fx::proof::offer`. It answers before the check: that runs in the background, in
    /// processes of its own.
    pub(crate) async fn fx_proof_offer(
        self: &Arc<Self>,
        input: Value,
    ) -> Result<ProofOfferResponse, ErrorBody> {
        let (request, caller): (ProofOfferRequest, _) = parse(input)?;
        let proof = request.proof.as_str().to_owned();
        let needed = ProofOfferResponse {
            state: ProofState::Needed,
            reason: None,
        };
        let (check, content) = {
            let mut proofs = self.fx_seal.proofs();
            if proofs.withdrawn.contains(&proof) {
                return Err(refused("this proof was withdrawn"));
            }
            let said = proofs.kept.get(&proof).map(|kept| kept.said.clone());
            // What was refused can be offered again: a checker can be there now.
            if let Some(said) = said
                && !(matches!(said, Said::Refused(_)) && request.content.is_some())
            {
                let answer = said.answer();
                proofs.keep(caller, &proof, said).map_err(refused)?;
                return Ok(answer);
            }
            let content = match &request.content {
                None => None,
                Some(content) => {
                    let at = request.at.unwrap_or(0);
                    let whole = proofs.gather(caller, &proof, content, at, request.more);
                    let Some(whole) = whole.map_err(refused)? else {
                        return Ok(needed);
                    };
                    Some(whole)
                }
            };
            (proofs.check(), content)
        };
        // What the checkers of this iii said before, also before a restart.
        let (before, records) = (Arc::clone(&check), proof.clone());
        let recorded = tokio::task::spawn_blocking(move || before.recorded(&records));
        if let Some(checked) = recorded.await.map_err(refused)? {
            let said = Said::Checked(Arc::new(checked));
            let answer = said.answer();
            self.fx_seal
                .proofs()
                .keep(caller, &proof, said)
                .map_err(refused)?;
            self.fx_sync_proof(&proof);
            return Ok(answer);
        }
        let Some(content) = content else {
            return Ok(needed);
        };
        {
            let mut proofs = self.fx_seal.proofs();
            if caller.is_some() && proofs.waiting(caller) >= MAX_WAITING {
                return Err(refused(
                    "the checkers have enough proofs of this worker: offer the rest later",
                ));
            }
            proofs
                .keep(caller, &proof, Said::Checking)
                .map_err(refused)?;
        }
        // Not tied to the call: a caller that leaves must not leave the proof half checked.
        let engine = Arc::clone(self);
        tokio::spawn(async move {
            let said = engine.fx_proof_check(check, request.proof, content).await;
            if let Said::Refused(reason) = &said {
                tracing::warn!(%proof, %reason, "fx: a proof was not accepted; its functions keep the grade that they have without it");
            }
            engine.fx_seal.proofs().settle(&proof, said);
            // The functions that already name it, wherever they run.
            engine.fx_sync_proof(&proof);
        });
        Ok(Said::Checking.answer())
    }

    async fn fx_proof_check(
        &self,
        check: Arc<Check>,
        proof: ContentDigest,
        content: String,
    ) -> Said {
        // One proof after the other. Its programs have the least priority, so a call that comes
        // meanwhile goes first.
        let _turn = check.turn().await;
        let id = proof.as_str().to_owned();
        let read = tokio::task::spawn_blocking(move || read(&proof, &content)).await;
        let read = match read {
            Ok(Ok(read)) => read,
            Ok(Err(reason)) => return Said::Refused(reason),
            Err(_) => return Said::Refused("the engine could not read it".to_owned()),
        };
        match check.run(&id, read).await {
            Ok(checked) => Said::Checked(Arc::new(checked)),
            Err(reason) => Said::Refused(reason),
        }
    }

    /// `engine::fx::proof::vouch`.
    pub(crate) fn fx_proof_vouch(&self, input: Value) -> Result<ProofControlResponse, ErrorBody> {
        self.fx_seal.authorize(&input)?;
        let (request, _): (ProofVouchRequest, _) = parse(input)?;
        let sync = {
            let mut bindings = self.fx_seal.lock();
            let key = (request.namespace.clone(), request.worker.clone());
            let binding = bindings.by_worker.get_mut(&key).ok_or_else(|| {
                ErrorBody::new(FX_SEAL_UNBOUND, "no sealed run is armed for this worker")
            })?;
            binding.refresh(Instant::now());
            // A package that changed while the worker started is not known to be the one that
            // runs. So a run that is only armed, with no identity from after the start, cannot
            // be vouched for yet.
            if binding.bond.seal_id != request.seal_id
                || !matches!(binding.state, SealState::Live | SealState::Suspended)
            {
                return Err(ErrorBody::new(
                    FX_SEAL_INVALID,
                    "seal_id is not a live sealed run of this worker: vouch after \
                     engine::fx::seal::ready",
                ));
            }
            if binding.package_pre != request.package
                || binding.package_post.as_ref() != Some(&request.package)
            {
                return Err(ErrorBody::new(
                    FX_PROOF_PACKAGE,
                    "the programs are of another package than the one that this run was sealed with",
                ));
            }
            binding.programs = request.programs;
            SealSync::of(binding, &[])
        };
        self.sync_fx_seal(&sync.namespace, &sync.owners);
        Ok(ProofControlResponse {})
    }

    /// `engine::fx::proof::withdraw`. Seals stay, so a `confirmed` function goes back to
    /// `enforced` and not lower.
    pub(crate) fn fx_proof_withdraw(
        &self,
        input: Value,
    ) -> Result<ProofControlResponse, ErrorBody> {
        self.fx_seal.authorize(&input)?;
        let (request, _): (ProofWithdrawRequest, _) = parse(input)?;
        let proof = request.proof.as_str();
        {
            let mut proofs = self.fx_seal.proofs();
            proofs.kept.remove(proof);
            proofs.withdrawn.insert(proof.to_owned());
        }
        self.fx_sync_proof(proof);
        Ok(ProofControlResponse {})
    }

    /// The proof of the handler that `function` holds, for `engine::functions::info`: with
    /// what is missing when it does not count. `None`: its registration names no proof.
    pub(crate) fn fx_info_proof(
        &self,
        namespace: &str,
        function_id: &str,
        function: &crate::function::Function,
        proven: bool,
    ) -> Option<FunctionProof> {
        let owner = self.current_handler_owner(namespace, function_id, &function.handler)??;
        let id = FunctionId::new(function_id).ok()?;
        let snapshot = self.fx_snapshot(namespace)?;
        let view = snapshot
            .function(&id)
            .filter(|view| view.owner == owner.to_string())?;
        Some(self.fx_seal.standing(&owner, &id, &view.own)?.show(proven))
    }
}
