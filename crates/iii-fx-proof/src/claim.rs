// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.
//! The claims of a proof, read out of its theorems.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::{
    Export, ProofError,
    export::{Expr, Kind},
    fingerprint::name,
};

/// The fingerprint of `Iii.Proven` in `proofs/lean`: what `proven` means to this iii. A change of
/// that library changes it, and every proof is then made again.
pub const LIBRARY: &str = "sha256:d555bfd61f27409c08f5b89174057e7b658a8df7cb862598bc8159e66f33b975";

/// The fingerprint of `Iii.Stands`: what it means that the store of a Function is proven too.
pub const STORE: &str = "sha256:89052c098f779bc303a785147a2d57bf90dd0bff985a8e50c2856e2027d9d934";

/// Lean's own axioms, and the fingerprints of what they say.
pub const AXIOMS: [(&str, &str); 3] = [
    (
        "propext",
        "sha256:7fd4dde7577c948cca71c82991dc6ab7fed00f9345f7183b53c50168080c474a",
    ),
    (
        "Quot.sound",
        "sha256:29a9a0e9cebfe20c34388b6772e7d8e5cb881a56c2cb73cfb5931a4aafe97fac",
    ),
    (
        "Classical.choice",
        "sha256:f481fa163314044df008177387fbb8c4d20ef58131e7604e39df9685d62e9f44",
    ),
];

/// What a Function does with something outside itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Access {
    Read,
    /// It can not remove anything: that is `delete`.
    Write,
    Delete,
    Call,
}

/// `Iii.Law`, in `proofs/lean/Iii/Laws.lean`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Law {
    /// It is safe to try again, whatever failed: the entries are as after no call or after one.
    Retry,
    /// A second call, with nothing between the two, replies the same.
    SameReply,
    /// A second call, with nothing between the two, calls nothing new.
    Silent,
}

/// One theorem `Iii.Proven handler effects laws`: true only when the checkers accept the proof.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Claim {
    /// The id that the handler has.
    pub function: String,
    /// The fingerprint of the handler: the code, and all that it uses.
    pub program: String,
    /// All that it can do, whatever it is answered.
    pub effects: BTreeSet<(Access, String)>,
    pub laws: BTreeSet<Law>,
    /// The entities whose store is proven too (`Iii.Stands handler keeper`), and the fingerprint of
    /// the program of that store. Of any other entity it is assumed that its store does what the
    /// Function asks of it.
    pub stores: BTreeMap<String, String>,
}

impl Export {
    /// All claims, when the proof stands on nothing but Lean and the library of this iii.
    pub fn claims(&self) -> Result<Vec<Claim>, ProofError> {
        self.stands_on(LIBRARY, STORE, &AXIOMS)?;
        let theorems = self.decls.iter().filter(|decl| decl.kind == Kind::Theorem);
        let of = |statement: &str| {
            let statement = name(statement);
            theorems.clone().filter_map(move |decl| {
                let (head, args) = self.applied(decl.means[0]);
                let is = matches!(&self.exprs[head], Expr::Const(found, 0) if *found == statement);
                is.then_some((decl, args))
            })
        };
        let unread = |theorem: &str, reason| ProofError::Claim {
            theorem: theorem.to_owned(),
            reason,
        };
        let mut claims = Vec::new();
        let mut handlers = Vec::new();
        for (decl, args) in of("Iii.Proven") {
            let claim = match args[..] {
                [handler, effects, laws] => {
                    handlers.push(handler);
                    self.claim(handler, effects, laws)
                }
                _ => Err("it does not have a handler, effects and laws".to_owned()),
            };
            claims.push(claim.map_err(|reason| unread(self.text(&decl.names[0]), reason))?);
        }
        for (decl, args) in of("Iii.Stands") {
            let read = || -> Result<(usize, (String, String)), String> {
                let [handler, keeper] = args[..] else {
                    return Err("it does not have a handler and a keeper".to_owned());
                };
                let of = |known: &usize| {
                    matches!((&self.exprs[*known], &self.exprs[handler]),
                        (Expr::Const(a, 0), Expr::Const(b, 0)) if a == b)
                };
                let at = handlers.iter().position(of);
                let at = at.ok_or("no theorem Iii.Proven is about its handler")?;
                Ok((at, self.keeper(keeper)?))
            };
            let (at, (entity, program)) =
                read().map_err(|reason| unread(self.text(&decl.names[0]), reason))?;
            claims[at].stores.insert(entity, program);
        }
        match claims.is_empty() {
            true => Err(ProofError::NoClaim),
            false => Ok(claims),
        }
    }

    /// The fingerprint of the library in this proof, and of each axiom that it uses.
    pub fn foundations(&self) -> (Option<String>, Vec<(String, String)>) {
        let library = self.declared.get(&name("Iii.Proven"));
        let axioms = self.decls.iter().filter(|decl| decl.kind == Kind::Axiom);
        let axioms = axioms.map(|decl| {
            let at = self.declared[&decl.names[0]];
            (self.text(&decl.names[0]).to_owned(), self.fingerprint(at))
        });
        (library.map(|at| self.fingerprint(*at)), axioms.collect())
    }

    fn stands_on(
        &self,
        library: &str,
        store: &str,
        axioms: &[(&str, &str)],
    ) -> Result<(), ProofError> {
        let (found, used) = self.foundations();
        for (axiom, says) in used {
            if !axioms.contains(&(axiom.as_str(), says.as_str())) {
                return Err(ProofError::Axiom(axiom));
            }
        }
        match found {
            None => return Err(ProofError::NoClaim),
            Some(found) if found == library => {}
            Some(found) => return Err(ProofError::Library { found }),
        }
        match self.store_library() {
            Some(found) if found != store => Err(ProofError::Library { found }),
            _ => Ok(()),
        }
    }

    /// The fingerprint of what this proof means by a store that is proven, if it speaks of one.
    pub fn store_library(&self) -> Option<String> {
        let at = self.declared.get(&name("Iii.Stands"))?;
        Some(self.fingerprint(*at))
    }

    /// `f a b c` as `f` and its arguments.
    fn applied(&self, mut term: usize) -> (usize, Vec<usize>) {
        let mut args = Vec::new();
        while let Expr::App(function, arg) = &self.exprs[term] {
            args.push(*arg);
            term = *function;
        }
        args.reverse();
        (term, args)
    }

    /// The arguments of `term`, when it is `constructor` applied to `count` of them. Its name is
    /// enough: a name is declared once, and the fingerprint of the library holds this one.
    fn made_by(&self, term: usize, constructor: &str, count: usize) -> Option<Vec<usize>> {
        let (head, args) = self.applied(term);
        let is = matches!(&self.exprs[head], Expr::Const(found, _) if *found == name(constructor));
        (is && args.len() == count).then_some(args)
    }

    /// What a definition that is written out with `constructor` is called, and its fingerprint.
    fn written(
        &self,
        term: usize,
        what: &str,
        constructor: &str,
    ) -> Result<(String, String), String> {
        let Expr::Const(named, 0) = &self.exprs[term] else {
            return Err(format!("its {what} has no name"));
        };
        let at = self.declared[named];
        let decl = &self.decls[at];
        let made = (decl.kind == Kind::Def)
            .then(|| self.made_by(decl.means[1], constructor, 6))
            .flatten();
        let made = made.ok_or_else(|| {
            let written = constructor.trim_end_matches(".mk");
            format!("its {what} is not written out as an {written}")
        })?;
        Ok((self.words(made[0])?, self.fingerprint(at)))
    }

    fn keeper(&self, keeper: usize) -> Result<(String, String), String> {
        self.written(keeper, "keeper", "Iii.Keeper.mk")
    }

    fn claim(&self, handler: usize, effects: usize, laws: usize) -> Result<Claim, String> {
        let (function, program) = self.written(handler, "handler", "Iii.Handler.mk")?;
        let mut claim = Claim {
            function,
            program,
            effects: BTreeSet::new(),
            laws: BTreeSet::new(),
            stores: BTreeMap::new(),
        };
        for effect in self.items(effects)? {
            let kinds = [
                ("Iii.Effect.read", Access::Read),
                ("Iii.Effect.write", Access::Write),
                ("Iii.Effect.delete", Access::Delete),
                ("Iii.Effect.call", Access::Call),
            ];
            let mut found = kinds.iter().filter_map(|(constructor, access)| {
                Some((*access, self.made_by(effect, constructor, 1)?[0]))
            });
            let (access, on) = found.next().ok_or("an effect is not written out")?;
            claim.effects.insert((access, self.words(on)?));
        }
        for law in self.items(laws)? {
            let kinds = [
                ("Iii.Law.retry", Law::Retry),
                ("Iii.Law.sameReply", Law::SameReply),
                ("Iii.Law.silent", Law::Silent),
            ];
            let mut found = kinds
                .iter()
                .filter(|(constructor, _)| self.made_by(law, constructor, 0).is_some());
            let (_, law) = found.next().ok_or("a law is not written out")?;
            claim.laws.insert(*law);
        }
        Ok(claim)
    }

    /// The items of a `List` that is written out.
    fn items(&self, mut list: usize) -> Result<Vec<usize>, String> {
        let mut items = Vec::new();
        loop {
            if self.made_by(list, "List.nil", 1).is_some() {
                return Ok(items);
            }
            let made = self.made_by(list, "List.cons", 3);
            let [_, item, rest] = made.ok_or("a list is not written out")?[..] else {
                return Err("a list is not written out".to_owned());
            };
            items.push(item);
            list = rest;
        }
    }

    /// The text of an `Iii.Name` that is written out.
    fn words(&self, mut name: usize) -> Result<String, String> {
        let mut text = String::new();
        loop {
            if self.made_by(name, "Iii.Name.nil", 0).is_some() {
                return Ok(text);
            }
            let made = self.made_by(name, "Iii.Name.cons", 2);
            let [point, rest] = made.ok_or("a name is not written out")?[..] else {
                return Err("a name is not written out".to_owned());
            };
            let Expr::Nat(point) = &self.exprs[point] else {
                return Err("a name has a character that is not written out".to_owned());
            };
            let point = point.parse().ok().and_then(char::from_u32);
            text.push(point.ok_or("a name has a character that does not exist")?);
            name = rest;
        }
    }
}
