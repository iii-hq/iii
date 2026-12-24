// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! Fingerprints: SHA-256 over the structure of a declaration, not over its text.

use std::collections::{BTreeSet, HashSet};

use sha2::{Digest, Sha256};

use crate::export::{Export, Expr};

pub(crate) type Hash = [u8; 32];

/// Every part has a length or a fixed size, so no two structures give the same bytes.
pub(crate) struct Hasher(Sha256);

impl Hasher {
    pub fn new(tag: &str) -> Self {
        let mut hasher = Self(Sha256::new());
        hasher.tag(tag);
        hasher
    }

    pub fn tag(&mut self, tag: &str) -> &mut Self {
        self.text(tag)
    }

    pub fn text(&mut self, text: &str) -> &mut Self {
        self.number(text.len() as u64);
        self.0.update(text.as_bytes());
        self
    }

    pub fn number(&mut self, number: u64) -> &mut Self {
        self.0.update(number.to_le_bytes());
        self
    }

    pub fn hash(&mut self, hash: &Hash) -> &mut Self {
        self.0.update(hash);
        self
    }

    pub fn hashes(&mut self, hashes: &[Hash]) -> &mut Self {
        self.number(hashes.len() as u64);
        for hash in hashes {
            self.hash(hash);
        }
        self
    }

    pub fn done(&mut self) -> Hash {
        std::mem::take(&mut self.0).finalize().into()
    }
}

/// The hash of a dotted name whose parts are all text.
pub(crate) fn name(dotted: &str) -> Hash {
    dotted
        .split('.')
        .fold(Hasher::new("name").done(), |before, part| {
            Hasher::new("name-str").hash(&before).text(part).done()
        })
}

pub(crate) fn shown(hash: &Hash) -> String {
    format!("sha256:{}", hex::encode(hash))
}

impl Export {
    /// The fingerprint of a declaration with everything that it means: each declaration that
    /// it uses, and that those use. The proof of a theorem is not in it, because which proof
    /// it is changes nothing.
    pub(crate) fn fingerprint(&self, decl: usize) -> String {
        let mut reached = BTreeSet::from([self.decls[decl].hash]);
        let mut seen_decls = HashSet::from([decl]);
        let mut seen_terms = HashSet::new();
        let mut terms = self.decls[decl].means.clone();
        while let Some(term) = terms.pop() {
            if !seen_terms.insert(term) {
                continue;
            }
            let named = match &self.exprs[term] {
                Expr::Const(name, _) => Some(name),
                Expr::App(function, arg) => {
                    terms.extend([*function, *arg]);
                    None
                }
                Expr::Nat(_) => None,
                Expr::Other(parts, name) => {
                    terms.extend(parts);
                    name.as_ref()
                }
            };
            let Some(used) = named.and_then(|name| self.declared.get(name)) else {
                continue;
            };
            if seen_decls.insert(*used) {
                let decl = &self.decls[*used];
                reached.insert(decl.hash);
                terms.extend(&decl.means);
            }
        }
        let reached: Vec<Hash> = reached.into_iter().collect();
        shown(&Hasher::new("iii.fx.proof/1").hashes(&reached).done())
    }
}
