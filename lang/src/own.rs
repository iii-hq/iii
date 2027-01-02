//! Where a list or a map is copied. In iii a value is a value: what changes one never changes another. Most of the time
//! two names can look at the same memory all the same, because nothing changes it afterwards. This finds the places where
//! something does, and leaves out the copy where the old name is not used any more.
use crate::check::*;
use std::collections::{HashMap, HashSet};

const END: usize = usize::MAX;
/// The memory that a value looks at: of which local, how many elements deep, and whether the local is gone when the value is there.
#[derive(Clone, Copy)]
struct Root { v: Option<usize>, deep: usize, inner: bool }
struct Store {
    at: usize,
    pos: usize,
    roots: Vec<Root>,
    /// The local that has it from now on, and how deep in it.
    to: Option<(usize, usize)>,
    /// A name for it, which goes when its block ends.
    name: bool,
    /// The local that is not read after this.
    last: Option<usize>,
    /// It leaves the function.
    gives: bool,
}
#[derive(Clone, Copy)]
enum To { None, Name(usize), Into(usize, usize) }

struct Own<'a> {
    c: &'a Checker<'a>,
    gives: &'a [bool],
    reads: &'a [bool],
    std: bool,
    pos: usize,
    loops: Vec<(usize, usize)>,
    muts: HashMap<usize, Vec<(usize, usize)>>,
    life: HashMap<usize, (usize, usize)>,
    seen: HashMap<usize, Vec<usize>>,
    stores: Vec<Store>,
    sure: HashSet<usize>,
    lam: usize,
    /// The locals of the innermost block, and of its last statement those that nothing reads later.
    here: Vec<Vec<usize>>,
    dead: HashSet<usize>,
    mutable: HashSet<usize>,
    /// The loops by where they start, each with the one around it, when all are known.
    nest: Vec<(usize, usize, usize)>,
}

pub fn lists(c: &Checker, t: &Ty) -> bool {
    match t {
        Ty::List(_) | Ty::Map(..) => true,
        Ty::Opt(t) => lists(c, t),
        Ty::Fall(t, _) => lists(c, t),
        Ty::Own(_, t) => lists(c, t),
        Ty::Rec(i) => c.recs[*i].fields.iter().any(|f| lists(c, &f.ty)),
        Ty::Enum(i) => c.enums[*i].variants.iter().any(|v| v.fields.iter().any(|f| !c.boxed(*i, &f.ty) && lists(c, &f.ty))),
        _ => false,
    }
}
fn id(e: &E) -> usize { e as *const E as usize }
fn root(e: &E) -> Option<(usize, usize)> {
    let (mut e, mut deep) = (e, 0);
    loop { match &e.k { K::Field(a, _) | K::Mut(a) => e = a, K::Index(a, _) => { deep += 1; e = a } K::Var(v) => return Some((*v, deep)), _ => return None } }
}
/// How often a block reads or changes this local, and the same for a statement.
fn named(b: &[S], v: usize) -> usize {
    let n = std::cell::Cell::new(0);
    crate::fx::walk_block(b, &mut |e| if matches!(e.k, K::Var(w) if w == v) { n.set(n.get() + 1) }, &mut |_| {});
    n.get()
}

/// The places, by their address, whose value is copied.
pub fn copies(c: &Checker, reads: &[bool]) -> HashSet<usize> {
    let n = c.funs.len();
    let mut out = HashSet::new();
    let mut gives = vec![false; n];
    // What gives a list of its own is known after a few rounds. Until then it is taken not to.
    for round in 0..4 {
        out.clear();
        let mut next = vec![false; n];
        for i in 0..n {
            let Some(f) = c.funs[i].as_ref() else { continue };
            let mut o = Own { c, gives: &gives, reads, std: f.x.line == 0, pos: 1, loops: vec![], muts: HashMap::new(), life: HashMap::new(), seen: HashMap::new(), stores: vec![], sure: HashSet::new(), lam: 0, here: vec![], dead: HashSet::new(), mutable: HashSet::new(), nest: vec![] };
            for (j, p) in f.params.iter().enumerate() {
                o.life.insert(j, (0, END));
                if p.mutable { o.mutable.insert(j); }
            }
            o.block(&f.body);
            let (all, g) = o.end();
            out.extend(all);
            next[i] = g;
        }
        if next == gives || round == 3 { break }
        gives = next;
    }
    out
}

impl Own<'_> {
    fn roots(&self, e: &E) -> Vec<Root> {
        if !lists(self.c, &e.t) { return vec![] }
        let deeper = |v: Vec<Root>, n: usize| v.into_iter().map(|r| Root { deep: r.deep + n, ..r }).collect::<Vec<_>>();
        let foreign = vec![Root { v: None, deep: 0, inner: false }];
        let lam = |l: &Lam| {
            let mut all = vec![];
            fn rets(b: &[S], f: &mut dyn FnMut(&E)) { for s in b { match s { S::Ret(e) => f(e), S::If(_, a, b) => { rets(a, f); rets(b, f) } S::For(_, _, b) | S::While(_, b) => rets(b, f), _ => {} } } }
            // A `return` in a `match` is found by going through all of it.
            rets(&l.body, &mut |e| all.extend(self.roots(e)));
            let found = std::cell::RefCell::new(vec![]);
            crate::fx::walk_block(&l.body, &mut |e| if let K::Match(_, arms) = &e.k { for a in arms { rets(&a.body, &mut |e| found.borrow_mut().extend(self.roots(e))) } }, &mut |_| {});
            all.extend(found.into_inner());
            all.into_iter().map(|r| Root { inner: true, ..r }).collect::<Vec<_>>()
        };
        match &e.k {
            K::Var(v) => vec![Root { v: Some(*v), deep: 0, inner: false }],
            K::Field(a, _) => self.part(a, 0),
            K::Index(a, _) => self.part(a, 1),
            K::List(v) | K::Variant(_, v) => v.iter().flat_map(|x| self.roots(x)).collect(),
            K::Rec(v) => v.iter().flat_map(|x| self.roots(&x.1)).collect(),
            K::Some(a) | K::Try(a) | K::Mut(a) => self.roots(a),
            K::None | K::Range(..) | K::Mesh(..) => vec![],
            K::Match(_, arms) => arms.iter().filter_map(|a| a.value.as_ref()).flat_map(|v| self.roots(v)).map(|r| Root { inner: true, ..r }).collect(),
            K::Call(i, v) => {
                if self.gives[*i] { return vec![] }
                let mut all: Vec<Root> = v.iter().filter(|a| !matches!(a.k, K::Mut(_))).flat_map(|a| self.roots(a)).collect();
                if self.reads[*i] || all.is_empty() { all.extend(foreign) }
                all
            }
            K::Op("map_new" | "map_keys" | "list" | "json_read" | "json_misread" | "given" | "as_record", ..) => vec![],
            K::Op("map" | "at_once", _, Some(l)) => deeper(lam(l), 1),
            K::Op("apply", _, Some(l)) => lam(l),
            K::Op("map_get" | "first" | "filter", v, _) => deeper(self.part(&v[0], 0), 1),
            K::Op("fold", v, Some(l)) => { let mut all = lam(l); all.extend(v.iter().flat_map(|a| self.roots(a))); all }
            K::Op("or" | "slice" | "rule" | "rule_of" | "after", v, _) => v.iter().flat_map(|a| self.roots(a)).collect(),
            K::Op(_, v, l) => { let mut all: Vec<Root> = v.iter().flat_map(|a| self.roots(a)).collect(); if let Some(l) = l { all.extend(lam(l)) } all.extend(foreign); all }
            _ => foreign,
        }
    }
    /// Of a place, whether or not all of it has lists.
    fn part(&self, e: &E, deep: usize) -> Vec<Root> {
        self.roots(e).into_iter().map(|r| Root { deep: r.deep + deep, ..r }).collect()
    }
    /// This value is kept: under a name, in another one, or by who called.
    fn store(&mut self, e: &E, to: To) {
        if !lists(self.c, &e.t) { return }
        match &e.k {
            K::List(v) | K::Variant(_, v) => return v.iter().for_each(|x| self.store(x, into(to))),
            K::Rec(v) => return v.iter().for_each(|x| self.store(&x.1, into(to))),
            K::Some(a) => return self.store(a, to),
            _ => {}
        }
        fn into(t: To) -> To { if let To::Name(v) = t { To::Into(v, 0) } else { t } }
        let roots = self.roots(e);
        let last = if let K::Var(v) = e.k { Some(v).filter(|v| self.dead.contains(v)) } else { None };
        let (to, name) = match to { To::None => (None, false), To::Name(v) => (Some((v, 0)), true), To::Into(v, d) => (Some((v, d)), false) };
        self.stores.push(Store { at: id(e), pos: self.pos, roots, to, name, last, gives: false });
    }
    fn gives(&mut self, e: &E) {
        let n = self.stores.len();
        self.store(e, To::None);
        for s in &mut self.stores[n..] { s.gives = true }
    }
    fn change(&mut self, e: &E, more: usize) {
        if let Some((v, d)) = root(e) { self.muts.entry(v).or_default().push((self.pos, d + more)) }
    }
    fn born(&mut self, v: usize, now: usize) {
        self.life.insert(v, (now, END));
        if let Some(h) = self.here.last_mut() { h.push(v) }
    }
    fn open(&mut self) { self.here.push(vec![]) }
    fn shut(&mut self) { for v in self.here.pop().unwrap() { self.life.get_mut(&v).unwrap().1 = self.pos } }

    fn block(&mut self, b: &[S]) {
        self.open();
        for (i, s) in b.iter().enumerate() {
            self.pos += 1;
            // What this statement names once, and nothing reads before it is a new value or gone.
            self.dead.clear();
            let simple = matches!(s, S::Let(..) | S::Assign(..) | S::Ret(_) | S::Ex(_));
            if simple {
                let mut all = HashSet::new();
                let it = std::cell::RefCell::new(&mut all);
                crate::fx::walk_block(&b[i..=i], &mut |e| if let K::Var(v) = e.k { if lists(self.c, &e.t) { it.borrow_mut().insert(v); } }, &mut |_| {});
                for v in all {
                    if named(&b[i..=i], v) != 1 { continue }
                    let next = b[i + 1..].iter().find(|s| named(std::slice::from_ref(*s), v) > 0);
                    let gone = match next {
                        Some(S::Assign(a, e)) => matches!(a.k, K::Var(w) if w == v) && { let n = std::cell::Cell::new(0); crate::fx::walk(e, &mut |e| if matches!(e.k, K::Var(w) if w == v) { n.set(1) }, &mut |_| {}); n.get() == 0 } && !b[i..].iter().any(leaves),
                        Some(_) => false,
                        None => self.here.last().unwrap().contains(&v) || matches!(s, S::Ret(_)) && self.lam == 0 && !self.mutable.contains(&v),
                    };
                    if gone { self.dead.insert(v); }
                }
            }
            self.stmt(s);
        }
        self.pos += 1;
        self.shut();
    }
    fn stmt(&mut self, s: &S) {
        let dead = std::mem::take(&mut self.dead);
        match s {
            S::Let(v, e) | S::Open(v, e, _) => {
                self.visit(e, &dead);
                let now = self.pos;
                self.dead = dead;
                self.store(e, To::Name(*v));
                self.born(*v, now);
                if let S::Open(_, _, close) = s { self.visit(close, &HashSet::new()) }
            }
            S::Assign(a, e) => {
                self.visit(e, &dead);
                // The place is not a use of the value, but it needs what it goes through.
                let mut p = a;
                loop { match &p.k { K::Field(x, _) => p = x, K::Index(x, i) => { self.visit(i, &HashSet::new()); p = x } _ => break } }
                if let K::Var(v) = p.k { if !matches!(a.k, K::Var(_)) { self.seen.entry(v).or_default().push(self.pos) } }
                self.dead = dead;
                if let Some((v, d)) = root(a) { self.store(e, if matches!(a.k, K::Var(_)) { To::Into(v, 0) } else { To::Into(v, d) }); }
                self.pos += 1;
                // A new value under a name changes nothing that was there; a new element does.
                if let K::Index(x, _) = &a.k { self.change(x, 0) } else if let Some((v, d)) = root(a).filter(|r| r.1 > 0) { self.muts.entry(v).or_default().push((self.pos, d - 1)) }
            }
            S::If(c, a, b) => { self.visit(c, &dead); self.block(a); self.block(b) }
            S::For(v, e, b) => {
                self.visit(e, &dead);
                self.pos += 1;
                self.open();
                self.born(*v, self.pos);
                if matches!(e.t.bare(), Ty::List(t) if lists(self.c, t)) { let (roots, at) = (self.part(e, 1), id(e)); self.stores.push(Store { at, pos: self.pos, roots, to: Some((*v, 0)), name: true, last: None, gives: false }); }
                let start = self.pos;
                self.block(b);
                self.shut();
                self.loops.push((start, self.pos));
                // The loop goes over the list as it was at its start.
                let now = self.pos;
                for r in self.part(e, 0) { if let Some(v) = r.v { if self.muts.get(&v).is_some_and(|m| m.iter().any(|m| m.0 > start && m.0 <= now && m.1 >= r.deep)) { self.sure.insert(id(e)); } } }
            }
            S::While(c, b) => {
                self.pos += 1;
                let start = self.pos;
                self.visit(c, &HashSet::new());
                self.block(b);
                self.loops.push((start, self.pos));
            }
            S::Ret(e) => { self.visit(e, &dead); self.dead = dead; if self.lam == 0 { self.gives(e) } else { self.store(e, To::None) } }
            S::Throw(_, e) => { self.visit(e, &dead); self.store(e, To::None) }
            S::Ex(e) => self.visit(e, &dead),
            S::Break | S::Continue => {}
        }
        self.dead.clear();
    }
    fn lambda(&mut self, l: &Lam, from: &[(Vec<Root>, usize)]) {
        self.pos += 1;
        let start = self.pos;
        self.open();
        for v in &l.params { self.born(*v, start) }
        for ((roots, at), v) in from.iter().zip(&l.params) { if *at != 0 { self.stores.push(Store { at: *at, pos: start, roots: roots.clone(), to: Some((*v, 0)), name: true, last: None, gives: false }) } }
        self.lam += 1;
        self.block(&l.body);
        self.lam -= 1;
        self.shut();
        self.loops.push((start, self.pos));
    }
    fn visit(&mut self, e: &E, dead: &HashSet<usize>) {
        let none = HashSet::new();
        match &e.k {
            K::Var(v) => self.seen.entry(*v).or_default().push(self.pos),
            K::Some(a) | K::Field(a, _) | K::Not(a) | K::Neg(a) | K::Mut(a) | K::Try(a) => self.visit(a, dead),
            K::Concat(v) | K::Variant(_, v) | K::List(v) | K::Res(_, _, v) => v.iter().for_each(|x| self.visit(x, dead)),
            K::Rec(v) => v.iter().for_each(|x| self.visit(&x.1, dead)),
            K::Index(a, b) | K::Bin(_, a, b) | K::Range(a, b) => { self.visit(a, dead); self.visit(b, dead) }
            K::Mesh(_, _, a) => if let Some(a) = a { self.visit(a, dead) },
            K::Call(i, v) => {
                v.iter().for_each(|x| self.visit(x, dead));
                let muts: Vec<&E> = v.iter().filter(|a| matches!(a.k, K::Mut(_))).collect();
                let std = self.c.funs[*i].as_ref().is_some_and(|f| f.x.line == 0);
                for a in v.iter().filter(|a| !matches!(a.k, K::Mut(_)) && lists(self.c, &a.t)) {
                    for m in &muts {
                        let Some((v, d)) = root(m) else { continue };
                        // Both in one call: it sees the value as it was before.
                        if self.roots(a).iter().any(|r| r.v == Some(v)) { self.sure.insert(id(a)); }
                        // A function of the language puts it there as it is. One of the program copies where it has to.
                        else if std && lists(self.c, &m.t) { self.dead = dead.clone(); self.store(a, To::Into(v, d)); self.dead.clear() }
                    }
                }
                self.pos += 1;
                for m in muts {
                    let deep = if !std { END / 2 } else { match self.c.funs[*i].as_ref().unwrap().x.name.split('<').next().unwrap() { "List.pop" | "List.clear" | "List.insert" | "List.remove" | "List.shuffle" => 0, _ => END / 2 } };
                    if let Some((v, d)) = root(m) { self.muts.entry(v).or_default().push((self.pos, d.saturating_add(deep).min(END / 2))) }
                }
            }
            K::Match(a, arms) => {
                self.visit(a, dead);
                self.pos += 1;
                let (at, now) = (id(a), self.pos);
                for m in arms {
                    self.open();
                    let mut vars = vec![];
                    binds(&m.pat, &mut vars);
                    for v in vars {
                        self.born(v, now);
                        let roots = self.roots(a);
                        if !roots.is_empty() { self.stores.push(Store { at, pos: now, roots, to: Some((v, 0)), name: true, last: None, gives: false }) }
                    }
                    if let Some(g) = &m.guard { self.visit(g, &none) }
                    self.block(&m.body);
                    if let Some(v) = &m.value { self.pos += 1; self.visit(v, &none); self.store(v, To::None) }
                    self.shut();
                }
            }
            K::Op(o, v, l) => {
                v.iter().for_each(|x| self.visit(x, dead));
                match *o {
                    "push" => if let Some((r, d)) = root(&v[0]) { self.dead = dead.clone(); self.store(&v[1], To::Into(r, d + 1)); self.dead.clear() },
                    "map_set" => { if let Some((r, d)) = root(&v[0]) { self.dead = dead.clone(); self.store(&v[2], To::Into(r, d + 1)); self.dead.clear() } self.pos += 1; self.change(&v[0], 0) }
                    "map_delete" | "cut" => { self.pos += 1; self.change(&v[0], 0) }
                    "list_bytes" => self.stores.push(Store { at: id(&v[0]), pos: self.pos, roots: self.part(&v[0], 0), to: None, name: false, last: None, gives: false }),
                    _ => {}
                }
                if let Some(l) = l {
                    let from: Vec<(Vec<Root>, usize)> = match *o {
                        "apply" => v.iter().map(|a| (self.roots(a), if lists(self.c, &a.t) { id(a) } else { 0 })).collect(),
                        "map" | "at_once" | "filter" | "any" | "all" | "sort_by" => vec![(self.part(&v[0], 1), if l.params.first().is_some_and(|_| matches!(v[0].t.bare(), Ty::List(t) if lists(self.c, t))) { id(&v[0]) } else { 0 })],
                        _ => vec![],
                    };
                    self.lambda(l, if *o == "sort_by" { &[] } else { &from });
                    // It goes over the list as it was at its start.
                    if matches!(*o, "map" | "at_once" | "filter" | "any" | "all" | "fold") {
                        let (start, now) = *self.loops.last().unwrap();
                        for r in self.part(&v[0], 0) { if let Some(x) = r.v { if self.muts.get(&x).is_some_and(|m| m.iter().any(|m| m.0 >= start && m.0 <= now && m.1 >= r.deep)) { self.sure.insert(id(&v[0])); } } }
                    }
                }
                if *o == "sort_by" { self.pos += 1; self.change(&v[0], 0) }
            }
            _ => {}
        }
    }

    fn nested(&mut self) {
        let mut all = self.loops.clone();
        all.sort_by_key(|l| (l.0, END - l.1));
        let mut open: Vec<usize> = vec![];
        for (i, l) in all.iter().enumerate() {
            while open.last().is_some_and(|o| all[*o].1 < l.1) { open.pop(); }
            self.nest.push((l.0, l.1, open.last().copied().unwrap_or(END)));
            open.push(i);
        }
    }
    /// The loops around this place, from the inside out.
    fn around(&self, p: usize) -> impl Iterator<Item = (usize, usize)> + '_ {
        let mut at = self.nest.partition_point(|l| l.0 <= p).wrapping_sub(1);
        std::iter::from_fn(move || loop {
            let l = self.nest.get(at)?;
            at = l.2;
            if p <= l.1 { return Some((l.0, l.1)) }
        })
    }
    /// Something changes this after the place, before `until`.
    fn changed(&self, v: usize, pos: usize, deep: usize, until: usize) -> bool {
        let life = self.life.get(&v).copied().unwrap_or((0, END));
        if until == END && self.mutable.contains(&v) && !self.std { return true }
        let Some(m) = self.muts.get(&v) else { return false };
        m.iter().any(|m| m.1 >= deep && m.0 <= until && (m.0 > pos || until == END && self.around(pos).any(|l| !(l.0 <= life.0 && life.0 <= l.1) && l.0 <= m.0 && m.0 <= l.1)))
    }
    /// The last place that reads this name, with the whole of a loop around it.
    fn reach(&self, v: usize) -> usize {
        let life = self.life[&v];
        let Some(s) = self.seen.get(&v) else { return life.0 };
        s.iter().map(|p| self.around(*p).filter(|l| !(l.0 <= life.0 && life.0 <= l.1)).map(|l| l.1).max().unwrap_or(*p).max(*p)).max().unwrap_or(life.0)
    }
    fn end(mut self) -> (HashSet<usize>, bool) {
        self.nested();
        let mut reached: HashMap<usize, usize> = HashMap::new();
        let (mut from, mut onward) = (HashMap::<usize, usize>::new(), HashSet::new());
        for s in &self.stores { for r in &s.roots { if let Some(v) = r.v { if !r.inner { *from.entry(v).or_default() += 1; } onward.insert(v); } } }
        // A local has its lists for itself when all that was put there was new, copied, or taken over.
        let mut owned: HashSet<usize> = HashSet::new();
        let mut out = HashSet::new();
        for _ in 0..4 {
            out = self.sure.clone();
            let mut own: HashMap<usize, bool> = HashMap::new();
            for s in &self.stores {
                let roots: Vec<&Root> = s.roots.iter().filter(|r| !(r.inner && r.v.is_some_and(|v| owned.contains(&v) && from.get(&v) == Some(&1) && self.life.get(&v).is_some_and(|l| l.1 <= s.pos)))).collect();
                let moved = s.last.is_some_and(|v| owned.contains(&v) && from.get(&v) == Some(&1));
                let until = if s.name && !onward.contains(&s.to.unwrap().0) { let v = s.to.unwrap().0; *reached.entry(v).or_insert_with(|| self.reach(v)) } else { END };
                let copy = !moved && !roots.is_empty() && (roots.iter().any(|r| r.v.is_some_and(|v| self.changed(v, s.pos, r.deep, until))) || s.to.is_some_and(|(v, d)| self.changed(v, s.pos, d, END)));
                if copy { out.insert(s.at); }
                if let Some((v, _)) = s.to { *own.entry(v).or_insert(true) &= copy || moved || roots.is_empty(); }
            }
            let params: HashSet<usize> = self.life.iter().filter(|l| l.1.0 == 0).map(|l| *l.0).collect();
            let next: HashSet<usize> = self.life.keys().copied().filter(|v| own.get(v).copied().unwrap_or(true) && (!params.contains(v) || self.mutable.contains(v))).collect();
            if next == owned { break }
            owned = next;
        }
        let gives = self.stores.iter().filter(|s| s.gives).all(|s| out.contains(&s.at) || s.roots.is_empty() || s.last.is_some_and(|v| owned.contains(&v) && from.get(&v) == Some(&1)));
        (out, gives)
    }
}
fn binds(p: &P, out: &mut Vec<usize>) {
    match p {
        P::Bind(v) | P::Failure(Some(v)) => out.push(*v),
        P::Variant(_, _, v) | P::Record(_, v) => v.iter().for_each(|p| binds(&p.1, out)),
        P::Some(p) | P::Ok(p) | P::Err(p) => binds(p, out),
        _ => {}
    }
}
/// A way out of the block before its end.
fn leaves(s: &S) -> bool {
    let out = std::cell::Cell::new(false);
    crate::fx::walk_block(std::slice::from_ref(s), &mut |_| {}, &mut |s| if matches!(s, S::Break | S::Continue | S::Ret(_)) { out.set(true) });
    out.get()
}
