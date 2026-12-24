// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The Lean export format 3, read strictly: each line has exactly the fields of its kind, each
//! index is the next one, and each name is declared once.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

use crate::{
    MAX_BYTES, ProofError,
    fingerprint::{Hash, Hasher},
};

/// One line. The order of the fields is the one of the exporter.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Line {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub meta: Option<serde_json::Value>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub r#in: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub str: Option<Str>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub num: Option<Num>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub il: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub succ: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max: Option<[usize; 2]>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub imax: Option<[usize; 2]>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub param: Option<usize>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ie: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bvar: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sort: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub r#const: Option<Const>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app: Option<App>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lam: Option<Binder>,
    #[serde(default, rename = "forallE", skip_serializing_if = "Option::is_none")]
    pub forall: Option<Binder>,
    #[serde(default, rename = "letE", skip_serializing_if = "Option::is_none")]
    pub r#let: Option<Let>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proj: Option<Proj>,
    #[serde(default, rename = "natVal", skip_serializing_if = "Option::is_none")]
    pub nat: Option<String>,
    #[serde(default, rename = "strVal", skip_serializing_if = "Option::is_none")]
    pub string: Option<String>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub axiom: Option<Axiom>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub def: Option<Def>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thm: Option<Thm>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub opaque: Option<Opaque>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quot: Option<Quot>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inductive: Option<Inductive>,
}

macro_rules! record {
    ($($(#[$of:meta])* $name:ident { $($(#[$on:meta])* $field:ident: $type:ty,)* })*) => {$(
        $(#[$of])*
        #[derive(Debug, Clone, Serialize, Deserialize)]
        #[serde(deny_unknown_fields, rename_all = "camelCase")]
        pub(crate) struct $name { $($(#[$on])* pub $field: $type,)* }
    )*};
}

record! {
    Str { pre: usize, str: String, }
    Num { i: u64, pre: usize, }
    Const { name: usize, us: Vec<usize>, }
    App { arg: usize, r#fn: usize, }
    Binder { binder_info: BinderInfo, body: usize, name: usize, r#type: usize, }
    Let { body: usize, name: usize, nondep: bool, r#type: usize, value: usize, }
    Proj { idx: u32, r#struct: usize, type_name: usize, }
    Axiom { is_unsafe: bool, level_params: Vec<usize>, name: usize, r#type: usize, }
    Def {
        all: Vec<usize>, hints: Hints, level_params: Vec<usize>, name: usize, safety: Safety,
        r#type: usize, value: usize,
    }
    Thm { all: Vec<usize>, level_params: Vec<usize>, name: usize, r#type: usize, value: usize, }
    Opaque {
        all: Vec<usize>, is_unsafe: bool, level_params: Vec<usize>, name: usize, r#type: usize,
        value: usize,
    }
    Quot { kind: QuotKind, level_params: Vec<usize>, name: usize, r#type: usize, }
    Inductive { ctors: Vec<Ctor>, recs: Vec<Rec>, types: Vec<Type>, }
    Type {
        all: Vec<usize>, ctors: Vec<usize>, is_rec: bool, is_reflexive: bool, is_unsafe: bool,
        level_params: Vec<usize>, name: usize, num_indices: u32, num_nested: u32, num_params: u32,
        r#type: usize,
    }
    Ctor {
        cidx: u32, induct: usize, is_unsafe: bool, level_params: Vec<usize>, name: usize,
        num_fields: u32, num_params: u32, r#type: usize,
    }
    Rec {
        all: Vec<usize>, is_unsafe: bool, k: bool, level_params: Vec<usize>, name: usize,
        num_indices: u32, num_minors: u32, num_motives: u32, num_params: u32, rules: Vec<Rule>,
        r#type: usize,
    }
    Rule { ctor: usize, nfields: u32, rhs: usize, }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum BinderInfo {
    Default,
    Implicit,
    StrictImplicit,
    InstImplicit,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum Hints {
    Abbrev,
    Opaque,
    Regular(u32),
}

/// Lean's `unsafe` and `partial` are not part of its logic, so a file with one does not read.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum Safety {
    Safe,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum QuotKind {
    Type,
    Ctor,
    Lift,
    Ind,
}

/// A term. The hash of each one is in [`Export::hashes`], at the same place.
#[derive(Debug, Clone)]
pub(crate) enum Expr {
    /// A constant, and how many universe levels it gets.
    Const(Hash, usize),
    App(usize, usize),
    Nat(String),
    /// Other terms: what they are made of, and the constants that they name.
    Other(Vec<usize>, Option<Hash>),
}

#[derive(Debug)]
pub(crate) struct Decl {
    pub hash: Hash,
    pub kind: Kind,
    /// The types, and for a definition the value: what a use of the declaration means. The
    /// proof of a theorem is not in it.
    pub means: Vec<usize>,
    /// The names that it declares.
    pub names: Vec<Hash>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    Axiom,
    /// The value is the last of `means`.
    Def,
    Theorem,
    Quotient,
    Other,
}

/// A proof, as it was read. It says nothing about whether the proof is right.
#[derive(Debug)]
pub struct Export {
    canonical: Vec<u8>,
    /// Hash and text of each name; the first is the empty name.
    names: Vec<(Hash, String)>,
    pub(crate) exprs: Vec<Expr>,
    pub(crate) hashes: Vec<Hash>,
    pub(crate) decls: Vec<Decl>,
    /// Where a name is declared.
    pub(crate) declared: HashMap<Hash, usize>,
    texts: HashMap<Hash, usize>,
}

/// What comes before a line, for the checks of its indices.
#[derive(Default)]
struct Levels(Vec<Hash>);

type Read<T> = Result<T, String>;

impl Export {
    /// Reads a whole export.
    pub fn read(bytes: &[u8]) -> Result<Self, ProofError> {
        if bytes.len() > MAX_BYTES {
            return Err(ProofError::TooLarge(bytes.len()));
        }
        let empty = Hasher::new("name").done();
        let mut export = Self {
            canonical: Vec::with_capacity(bytes.len()),
            names: vec![(empty, String::new())],
            exprs: Vec::new(),
            hashes: Vec::new(),
            decls: Vec::new(),
            declared: HashMap::new(),
            texts: HashMap::from([(empty, 0)]),
        };
        let mut levels = Levels(vec![Hasher::new("level-zero").done()]);
        let text = bytes.strip_suffix(b"\n").unwrap_or(bytes);
        for (at, line) in text.split(|byte| *byte == b'\n').enumerate() {
            let wrong = |reason: String| ProofError::Line {
                line: at + 1,
                reason,
            };
            let line: Line =
                serde_json::from_slice(line).map_err(|error| wrong(error.to_string()))?;
            export.line(&mut levels, &line, at).map_err(wrong)?;
            serde_json::to_writer(&mut export.canonical, &line)
                .map_err(|error| wrong(error.to_string()))?;
            export.canonical.push(b'\n');
        }
        // A type names itself in its own constructors, so this can only be seen at the end.
        for expr in &export.exprs {
            if let Expr::Const(name, _) | Expr::Other(_, Some(name)) = expr
                && !export.declared.contains_key(name)
            {
                return Err(ProofError::Undeclared(export.text(name).to_owned()));
            }
        }
        Ok(export)
    }

    /// The same proof, written from what was read: what the checkers get.
    pub fn canonical(&self) -> &[u8] {
        &self.canonical
    }

    /// The same, without what was read.
    pub fn into_canonical(self) -> Vec<u8> {
        self.canonical
    }

    /// How many declarations it has, as the checkers count them: the quotients are part of
    /// Lean, so a file only says that it uses them.
    pub fn declarations(&self) -> usize {
        let checked = self.decls.iter().filter(|decl| decl.kind != Kind::Quotient);
        checked.count()
    }

    pub(crate) fn text(&self, name: &Hash) -> &str {
        self.texts
            .get(name)
            .map_or("?", |at| self.names[*at].1.as_str())
    }

    fn line(&mut self, levels: &mut Levels, line: &Line, at: usize) -> Read<()> {
        // Exactly one kind: a line with the fields of two would read as either.
        let kinds = [
            line.meta.is_some(),
            line.r#in.is_some(),
            line.il.is_some(),
            line.ie.is_some(),
            line.axiom.is_some(),
            line.def.is_some(),
            line.thm.is_some(),
            line.opaque.is_some(),
            line.quot.is_some(),
            line.inductive.is_some(),
        ];
        let bodies = [
            line.str.is_some(),
            line.num.is_some(),
            line.succ.is_some(),
            line.max.is_some(),
            line.imax.is_some(),
            line.param.is_some(),
            line.bvar.is_some(),
            line.sort.is_some(),
            line.r#const.is_some(),
            line.app.is_some(),
            line.lam.is_some(),
            line.forall.is_some(),
            line.r#let.is_some(),
            line.proj.is_some(),
            line.nat.is_some(),
            line.string.is_some(),
        ];
        let count = |of: &[bool]| of.iter().filter(|there| **there).count();
        let indexed = line.r#in.is_some() || line.il.is_some() || line.ie.is_some();
        if count(&kinds) != 1 || count(&bodies) != usize::from(indexed) {
            return Err("it is not one record".to_owned());
        }
        if line.meta.is_some() != (at == 0) {
            return Err("the first line, and only that one, says what made the file".to_owned());
        }
        if let Some(index) = line.r#in {
            next(index, self.names.len())?;
            return self.name(line);
        }
        if let Some(index) = line.il {
            next(index, levels.0.len())?;
            let level = self.level(levels, line)?;
            levels.0.push(level);
            return Ok(());
        }
        if let Some(index) = line.ie {
            next(index, self.exprs.len())?;
            let (expr, hash) = self.expr(levels, line)?;
            self.exprs.push(expr);
            self.hashes.push(hash);
            return Ok(());
        }
        if line.meta.is_some() {
            return Ok(());
        }
        let decl = self.decl(line)?;
        for name in &decl.names {
            if self.declared.insert(*name, self.decls.len()).is_some() {
                return Err(format!("{} is declared twice", self.text(name)));
            }
        }
        self.decls.push(decl);
        Ok(())
    }

    fn name(&mut self, line: &Line) -> Read<()> {
        let (hash, text) = match (&line.str, &line.num) {
            (Some(part), _) => {
                let (before, text) = self.names.get(part.pre).ok_or("no such name")?;
                let hash = Hasher::new("name-str").hash(before).text(&part.str).done();
                (hash, joined(text, &part.str))
            }
            (None, Some(part)) => {
                let (before, text) = self.names.get(part.pre).ok_or("no such name")?;
                let hash = Hasher::new("name-num").hash(before).number(part.i).done();
                (hash, joined(text, &part.i.to_string()))
            }
            (None, None) => return Err("it is not a name".to_owned()),
        };
        if self.texts.insert(hash, self.names.len()).is_some() {
            return Err(format!("the name {text} is there twice"));
        }
        self.names.push((hash, text));
        Ok(())
    }

    fn named(&self, name: usize) -> Read<Hash> {
        let (hash, _) = self.names.get(name).ok_or("no such name")?;
        Ok(*hash)
    }

    fn names_of(&self, names: &[usize]) -> Read<Vec<Hash>> {
        names.iter().map(|name| self.named(*name)).collect()
    }

    fn level(&self, levels: &Levels, line: &Line) -> Read<Hash> {
        let get = |at: usize| levels.0.get(at).ok_or("no such level");
        Ok(if let Some(of) = line.succ {
            Hasher::new("level-succ").hash(get(of)?).done()
        } else if let Some([a, b]) = line.max {
            Hasher::new("level-max").hash(get(a)?).hash(get(b)?).done()
        } else if let Some([a, b]) = line.imax {
            Hasher::new("level-imax").hash(get(a)?).hash(get(b)?).done()
        } else if let Some(name) = line.param {
            Hasher::new("level-param").hash(&self.named(name)?).done()
        } else {
            return Err("it is not a level".to_owned());
        })
    }

    fn term(&self, at: usize) -> Read<&Hash> {
        Ok(self.hashes.get(at).ok_or("no such term")?)
    }

    /// The names of bound variables and the kinds of binders are not in the hash: they change
    /// nothing in what a term means.
    fn expr(&self, levels: &Levels, line: &Line) -> Read<(Expr, Hash)> {
        let level = |at: usize| levels.0.get(at).ok_or("no such level");
        let binder = |tag: &str, of: &Binder| -> Read<(Expr, Hash)> {
            let (r#type, body) = (self.term(of.r#type)?, self.term(of.body)?);
            self.named(of.name)?;
            let hash = Hasher::new(tag).hash(r#type).hash(body).done();
            Ok((Expr::Other(vec![of.r#type, of.body], None), hash))
        };
        Ok(if let Some(at) = line.bvar {
            let hash = Hasher::new("bvar").number(at.into()).done();
            (Expr::Other(Vec::new(), None), hash)
        } else if let Some(at) = line.sort {
            let hash = Hasher::new("sort").hash(level(at)?).done();
            (Expr::Other(Vec::new(), None), hash)
        } else if let Some(of) = &line.r#const {
            let name = self.named(of.name)?;
            let mut hash = Hasher::new("const");
            hash.hash(&name);
            for at in &of.us {
                hash.hash(level(*at)?);
            }
            (Expr::Const(name, of.us.len()), hash.done())
        } else if let Some(of) = &line.app {
            let (function, arg) = (self.term(of.r#fn)?, self.term(of.arg)?);
            let hash = Hasher::new("app").hash(function).hash(arg).done();
            (Expr::App(of.r#fn, of.arg), hash)
        } else if let Some(of) = &line.lam {
            binder("lam", of)?
        } else if let Some(of) = &line.forall {
            binder("forall", of)?
        } else if let Some(of) = &line.r#let {
            self.named(of.name)?;
            let mut hash = Hasher::new("let");
            for at in [of.r#type, of.value, of.body] {
                hash.hash(self.term(at)?);
            }
            let parts = vec![of.r#type, of.value, of.body];
            (Expr::Other(parts, None), hash.done())
        } else if let Some(of) = &line.proj {
            let name = self.named(of.type_name)?;
            let mut hash = Hasher::new("proj");
            hash.hash(&name).number(of.idx.into());
            hash.hash(self.term(of.r#struct)?);
            (Expr::Other(vec![of.r#struct], Some(name)), hash.done())
        } else if let Some(value) = &line.nat {
            if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
                return Err("a number has a character that is no digit".to_owned());
            }
            let value = match value.trim_start_matches('0') {
                "" => "0",
                digits => digits,
            };
            let hash = Hasher::new("nat").text(value).done();
            (Expr::Nat(value.to_owned()), hash)
        } else if let Some(value) = &line.string {
            let hash = Hasher::new("string").text(value).done();
            (Expr::Other(Vec::new(), None), hash)
        } else {
            return Err("it is not a term".to_owned());
        })
    }

    fn decl(&self, line: &Line) -> Read<Decl> {
        let one = |tag, kind, name, params: &[usize], means: Vec<usize>| -> Read<Decl> {
            let name = self.named(name)?;
            let mut hash = Hasher::new(tag);
            hash.hash(&name).hashes(&self.names_of(params)?);
            for at in &means {
                hash.hash(self.term(*at)?);
            }
            Ok(Decl {
                hash: hash.done(),
                kind,
                means,
                names: vec![name],
            })
        };
        let safe = |is_unsafe: bool| match is_unsafe {
            true => Err("unsafe code is not part of a proof".to_owned()),
            false => Ok(()),
        };
        if let Some(of) = &line.axiom {
            safe(of.is_unsafe)?;
            let params = &of.level_params;
            one("axiom", Kind::Axiom, of.name, params, vec![of.r#type])
        } else if let Some(of) = &line.def {
            self.names_of(&of.all)?;
            let means = vec![of.r#type, of.value];
            one("def", Kind::Def, of.name, &of.level_params, means)
        } else if let Some(of) = &line.thm {
            self.names_of(&of.all)?;
            self.term(of.value)?;
            let params = &of.level_params;
            one("thm", Kind::Theorem, of.name, params, vec![of.r#type])
        } else if let Some(of) = &line.opaque {
            safe(of.is_unsafe)?;
            self.names_of(&of.all)?;
            let means = vec![of.r#type, of.value];
            one("opaque", Kind::Other, of.name, &of.level_params, means)
        } else if let Some(of) = &line.quot {
            let tag = match of.kind {
                QuotKind::Type => "quot-type",
                QuotKind::Ctor => "quot-ctor",
                QuotKind::Lift => "quot-lift",
                QuotKind::Ind => "quot-ind",
            };
            one(
                tag,
                Kind::Quotient,
                of.name,
                &of.level_params,
                vec![of.r#type],
            )
        } else if let Some(of) = &line.inductive {
            self.inductive(of)
        } else {
            Err("it is not a declaration".to_owned())
        }
    }

    /// The types that are declared together, with their constructors and recursors.
    fn inductive(&self, of: &Inductive) -> Read<Decl> {
        let mut hash = Hasher::new("inductive");
        let (mut means, mut names) = (Vec::new(), Vec::new());
        let mut head = |hash: &mut Hasher, name, params: &[usize], r#type, is_unsafe| -> Read<()> {
            if is_unsafe {
                return Err("unsafe code is not part of a proof".to_owned());
            }
            let name = self.named(name)?;
            hash.hash(&name).hashes(&self.names_of(params)?);
            hash.hash(self.term(r#type)?);
            means.push(r#type);
            names.push(name);
            Ok(())
        };
        for each in &of.types {
            hash.tag("type");
            let params = &each.level_params;
            head(&mut hash, each.name, params, each.r#type, each.is_unsafe)?;
            hash.hashes(&self.names_of(&each.all)?);
            hash.hashes(&self.names_of(&each.ctors)?);
            for count in [each.num_params, each.num_indices, each.num_nested] {
                hash.number(count.into());
            }
            hash.number(each.is_rec.into());
            hash.number(each.is_reflexive.into());
        }
        for each in &of.ctors {
            hash.tag("ctor");
            let params = &each.level_params;
            head(&mut hash, each.name, params, each.r#type, each.is_unsafe)?;
            hash.hash(&self.named(each.induct)?);
            for count in [each.cidx, each.num_params, each.num_fields] {
                hash.number(count.into());
            }
        }
        let mut results = Vec::new();
        for each in &of.recs {
            hash.tag("rec");
            let params = &each.level_params;
            head(&mut hash, each.name, params, each.r#type, each.is_unsafe)?;
            hash.hashes(&self.names_of(&each.all)?);
            hash.number(each.k.into());
            let counts = [
                each.num_params,
                each.num_indices,
                each.num_motives,
                each.num_minors,
            ];
            for count in counts {
                hash.number(count.into());
            }
            for rule in &each.rules {
                hash.tag("rule").hash(&self.named(rule.ctor)?);
                hash.number(rule.nfields.into());
                hash.hash(self.term(rule.rhs)?);
                results.push(rule.rhs);
            }
        }
        means.extend(results);
        Ok(Decl {
            hash: hash.done(),
            kind: Kind::Other,
            means,
            names,
        })
    }
}

fn next(index: usize, expected: usize) -> Read<()> {
    match index == expected {
        true => Ok(()),
        false => Err(format!(
            "its index is {index}, and the next one is {expected}"
        )),
    }
}

fn joined(before: &str, part: &str) -> String {
    match before {
        "" => part.to_owned(),
        _ => format!("{before}.{part}"),
    }
}
