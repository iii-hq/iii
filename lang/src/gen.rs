//! The checked program to C. The effects decide three things here: which functions get a stack,
//! which calls start early, and which loops run at the same time.
use crate::check::*;
use crate::fx::*;
use serde_json::{json, Map, Value};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::fmt::Write;

macro_rules! p { ($s:expr, $($a:tt)*) => { { $s.out.push_str(&format!($($a)*)); $s.out.push('\n'); } } }

type Known = HashMap<usize, (i128, i128)>;

/// Between which bounds a whole number of this type is.
fn whole(t: &Ty) -> (i128, i128) {
    match t { Ty::U8 => (0, 255), Ty::U32 => (0, u32::MAX as i128), Ty::U64 => (0, u64::MAX as i128), _ => (i64::MIN as i128, i64::MAX as i128) }
}
/// What `a op b` gives before the type cuts it off.
fn exact(op: &str, a: (i128, i128), b: (i128, i128)) -> Option<(i128, i128)> {
    Some(match op {
        "+" => (a.0 + b.0, a.1 + b.1),
        "-" => (a.0 - b.1, a.1 - b.0),
        "*" => { let v = [a.0.checked_mul(b.0)?, a.0.checked_mul(b.1)?, a.1.checked_mul(b.0)?, a.1.checked_mul(b.1)?]; (*v.iter().min()?, *v.iter().max()?) }
        _ => return None,
    })
}
fn within(a: (i128, i128), b: (i128, i128)) -> bool { a.0 >= b.0 && a.1 <= b.1 }
fn range(known: &Known, e: &E) -> (i128, i128) {
    let full = whole(&e.t);
    let cut = |r: (i128, i128)| if r.0 > full.1 || r.1 < full.0 { full } else { (r.0.max(full.0), r.1.min(full.1)) };
    match &e.k {
        K::Int(n) => { let n = if e.t == Ty::U64 { *n as u64 as i128 } else { *n as i128 }; (n, n) }
        K::Var(v) => known.get(v).copied().unwrap_or(full),
        K::Op("len", ..) => (0, 1 << 40),
        K::Op("number", v, _) if v[0].t.whole() => cut(range(known, &v[0])),
        K::Op(o @ ("min" | "max"), v, _) if e.t.whole() => {
            let (a, b) = (range(known, &v[0]), range(known, &v[1]));
            if *o == "min" { (a.0.min(b.0), a.1.min(b.1)) } else { (a.0.max(b.0), a.1.max(b.1)) }
        }
        K::Bin(op, a, b) if e.t.whole() => {
            let (a, b) = (range(known, a), range(known, b));
            match *op {
                "/" if b.0 > 0 => (if a.0 >= 0 { a.0 / b.1 } else { a.0 / b.0 }, if a.1 >= 0 { a.1 / b.0 } else { a.1 / b.1 }),
                "%" if b.0 > 0 => (if a.0 >= 0 { 0 } else { -(b.1 - 1) }, if a.1 <= 0 { 0 } else { a.1.min(b.1 - 1) }),
                ">>" if a.0 >= 0 && b.0 >= 0 && b.1 < 64 => (a.0 >> b.1, a.1 >> b.0),
                "&" if a.0 >= 0 && b.0 >= 0 => (0, a.1.min(b.1)),
                "|" | "^" if a.0 >= 0 && b.0 >= 0 => (0, ((a.1.max(b.1) + 1) as u128).next_power_of_two() as i128 - 1),
                "+" | "-" | "*" => exact(op, a, b).map_or(full, cut),
                _ => full,
            }
        }
        _ => full,
    }
}
/// The arithmetic can not go over the end of its type.
fn proved(known: &Known, op: &str, a: &E, b: &E) -> bool {
    a.t.whole() && exact(op, range(known, a), range(known, b)).is_some_and(|r| within(r, whole(&a.t)))
}
/// The bounds that a `let` or a loop gives to its name.
fn learn(known: &mut Known, s: &S, constant: impl Fn(usize) -> bool) {
    match s {
        S::Let(v, e) if e.t.whole() && constant(*v) => { let r = range(known, e); known.insert(*v, r); }
        S::For(v, e, _) => if let K::Range(a, z) = &e.k { let (a, z) = (range(known, a).0, range(known, z).1 - 1); known.insert(*v, (a, z.max(a))); }
        _ => {}
    }
}
/// How many checks fall away with these bounds.
fn proofs(c: &Checker, f: usize, b: &[S], known: &Known, depth: usize) -> usize {
    let known = std::cell::RefCell::new(known.clone());
    let mut n = 0;
    walk_block(b, &mut |e| match &e.k {
        K::Bin(op, a, b) => n += proved(&known.borrow(), op, a, b) as usize,
        K::Call(i, v) if depth < 3 => if let Some(k) = bounds(c, *i, v, &known.borrow()) { n += proofs(c, *i, &c.funs[*i].as_ref().unwrap().body, &k, depth + 1) },
        _ => {}
    }, &mut |s| learn(&mut known.borrow_mut(), s, |v| !c.funs[f].as_ref().unwrap().locals[v].mutable));
    n
}
/// What a call tells about the numbers it passes, in a few steps so that few versions of a function come of it.
fn bounds(c: &Checker, i: usize, v: &[E], known: &Known) -> Option<Known> {
    let mut k = Known::new();
    for (j, (a, p)) in v.iter().zip(&c.funs[i].as_ref().unwrap().params).enumerate() {
        if p.mutable || !p.ty.bare().whole() { continue }
        let r = range(known, a);
        if r.0 < 0 { continue }
        if let Some(m) = [8, 16, 20, 31, 40].iter().map(|m| 1i128 << m).find(|m| r.1 <= *m && *m < whole(p.ty.bare()).1) { k.insert(j, (0, m)); }
    }
    (!k.is_empty()).then_some(k)
}

#[derive(Clone)]
enum Ret {
    Fn(Ty),
    /// Into a variable, then to a label.
    To(String, usize),
    /// The element of a list that is made by many at once.
    Slot(String),
}
pub struct Gen<'a> {
    c: &'a Checker<'a>,
    fx: &'a [Fx],
    out: String,
    /// How deep in a type `need` is, and what it makes at the end.
    deep: u32,
    behind: Vec<Ty>,
    /// The functions out of which the failure of a call comes that is not in their `throws`.
    lets: HashSet<usize>,
    /// The `e` of an `Err(e)` that can be such a failure.
    of_call: HashSet<usize>,
    /// Some function looks at who called it.
    asks: bool,
    /// Types with their functions, in the order they need.
    types: String,
    /// What is offered while it runs: which function, and which parameters are known then.
    offers: Vec<(usize, Vec<String>)>,
    helpers: String,
    each: String,
    made: HashSet<String>,
    n: usize,
    f: usize,
    ret: Vec<Ret>,
    /// Where an error goes in the body of a function that is written out at its call, and how deep that is.
    catch: Vec<(usize, usize)>,
    started: HashMap<u32, String>,
    /// Calls of functions of this worker that run already, by where they stand: the value, and where the error of it is kept.
    beside: HashMap<usize, (String, Option<String>)>,
    bound: HashSet<usize>,
    /// What `Err(e)` gave: the failure, whether it is one of a call to another worker, and what can be in it.
    failures: HashMap<usize, (String, bool, Vec<(usize, Vec<usize>)>)>,
    /// Locals that are pointers in the C function at hand.
    /// The `mut` parameters that get a list of one length from every call.
    long: HashMap<(usize, usize), Option<usize>>,
    /// The parameters that came as a pointer. `true`: this function has a copy of the list, `q3`, for its elements.
    ptr: HashMap<usize, bool>,
    allocs: Vec<bool>,
    /// The places whose value is copied, because something changes it afterwards.
    copies: HashSet<usize>,
    patterns: HashMap<String, String>,
    in_turn: bool,
    /// Whole numbers that are known to lie between two bounds.
    known: Known,
    /// The loops around this place whose turns have memory of their own: the name of the region outside, and how deep in lambdas.
    steps: Vec<(String, usize)>,
    step: Option<String>,
    pub early: u32,
    pub many: u32,
    /// The program runs one `test`, not the worker.
    test: bool,
}

/// The end of the program: which workers are in it, and where its code lies.
pub fn ending(workers: &[&str]) -> String {
    let all: Vec<String> = workers.iter().map(|w| cid(w)).collect();
    let head: String = all[1..].iter().map(|w| format!("extern const Part part_{w};\n")).collect();
    let list = all.iter().map(|w| format!("&part_{w}")).collect::<Vec<_>>().join(", ");
    format!("{head}const Part *const parts[] = {{{list}}};\nconst int parts_n = {};\nstatic __attribute__((used)) void none_(void) {{ }}\nconst void *const code_from = __start_iii_prog, *const code_to = __stop_iii_prog;\n", all.len())
}
pub fn quote(s: &str) -> String {
    let mut o = String::from("\"");
    for b in s.bytes() {
        match b {
            b'"' => o.push_str("\\\""),
            b'\\' => o.push_str("\\\\"),
            b'?' => o.push_str("\\?"),
            32..=126 => o.push(b as char),
            _ => write!(o, "\\{b:03o}").unwrap(),
        }
    }
    o + "\""
}
/// The locals of a function whose length something there can change, and those that go on to another function as `mut`.
type Lists = (HashSet<usize>, HashMap<usize, Vec<(usize, usize)>>);
fn lists(c: &Checker, f: usize) -> Lists {
    let var = |e: &E| if let K::Var(v) = e.k { Some(v) } else { None };
    // Each place where one stands is one of these, or it is not known what happens to it there.
    let left: std::cell::RefCell<HashMap<usize, i64>> = Default::default();
    let fine = |v: Option<usize>| if let Some(v) = v { *left.borrow_mut().entry(v).or_insert(0) -= 1 };
    let mut on: HashMap<usize, Vec<(usize, usize)>> = HashMap::new();
    walk_block(&c.funs[f].as_ref().unwrap().body, &mut |e| match &e.k {
        K::Var(v) => *left.borrow_mut().entry(*v).or_insert(0) += 1,
        K::Index(a, _) => fine(var(a)),
        K::Op("len" | "sort_by", a, _) => fine(var(&a[0])),
        K::Call(i, a) => for (j, a) in a.iter().enumerate() {
            fine(var(a));
            if let K::Mut(a) = &a.k { if let Some(v) = var(a) { fine(Some(v)); on.entry(v).or_default().push((*i, j)) } }
        },
        _ => {}
    }, &mut |s| if let S::For(_, e, _) = s { fine(var(e)) });
    (left.into_inner().into_iter().filter(|l| l.1 != 0).map(|l| l.0).collect(), on)
}
/// Nothing in the function gives this list another length: its elements can change, and that is all.
fn steady(c: &Checker, all: &mut HashMap<usize, Lists>, f: usize, v: usize) -> bool {
    let (mut seen, mut next) = (HashSet::from([(f, v)]), vec![(f, v)]);
    while let Some((f, v)) = next.pop() {
        let (changed, on) = all.entry(f).or_insert_with(|| lists(c, f));
        if changed.contains(&v) { return false }
        for g in on.get(&v).into_iter().flatten() { if seen.insert(*g) { next.push(*g) } }
    }
    true
}
/// How many elements are in the list, when its text says so.
fn count(c: &Checker, known: &mut HashMap<(usize, u32), Option<usize>>, e: &E, deep: u32) -> Option<usize> {
    match &e.k {
        K::List(v) => Some(v.len()),
        K::Call(i, _) if deep < 8 => {
            if let Some(n) = known.get(&(*i, deep)) { return *n }
            let f = c.funs[*i].as_ref().unwrap();
            if f.x.yields { return None }
            let mut all: Vec<Option<usize>> = vec![];
            walk_block(&f.body, &mut |_| {}, &mut |s| if let S::Ret(e) = s { all.push(count(c, known, e, deep + 1)) });
            let n = all.first().copied().flatten().filter(|n| all.iter().all(|m| *m == Some(*n)));
            known.insert((*i, deep), n);
            n
        }
        _ => None,
    }
}
/// For each `mut` list parameter, the one length that it has in every call, if there is one.
fn lengths(c: &Checker) -> HashMap<(usize, usize), Option<usize>> {
    let mut out: HashMap<(usize, usize), Option<usize>> = HashMap::new();
    let (mut all, mut counts) = (HashMap::new(), HashMap::new());
    for (i, f) in c.funs.iter().enumerate().filter_map(|(i, f)| Some((i, f.as_ref()?))) {
        let mut known: HashMap<usize, usize> = HashMap::new();
        walk_block(&f.body, &mut |_| {}, &mut |s| if let S::Let(v, e) = s { if f.locals[*v].mutable { if let Some(n) = count(c, &mut counts, e, 0).filter(|_| steady(c, &mut all, i, *v)) { known.insert(*v, n); } } });
        walk_block(&f.body, &mut |e| if let K::Call(g, a) = &e.k {
            for (j, a) in a.iter().enumerate() {
                let K::Mut(p) = &a.k else { continue };
                let n = if let K::Var(v) = p.k { known.get(&v).copied() } else { None };
                let old = out.entry((*g, j)).or_insert(n);
                if *old != n { *old = None }
            }
        }, &mut |_| {});
    }
    out
}
/// The functions in which a call can fail without `?>` around it, also further in.
fn lets_out(c: &Checker) -> HashSet<usize> {
    let mut out: HashSet<usize> = HashSet::new();
    loop {
        let was = out.len();
        for (i, f) in c.funs.iter().enumerate().filter_map(|(i, f)| Some((i, f.as_ref()?))) {
            if out.contains(&i) { continue }
            let any = std::cell::Cell::new(false);
            walk_block(&f.body, &mut |e| match &e.k { K::Mesh(..) => any.set(true), K::Call(g, _) if out.contains(g) => any.set(true), _ => {} }, &mut |_| {});
            if any.get() { out.insert(i); }
        }
        if out.len() == was { return out }
    }
}
/// It can change a local that something before it reads.
fn changes(e: &E) -> bool {
    let mut any = false;
    walk(e, &mut |e| any |= matches!(e.k, K::Mut(_) | K::Op("push" | "cut" | "sort_by" | "map_set" | "map_delete", ..) | K::Match(..)), &mut |_| {});
    any
}
/// An element of a list, to read.
/// The type of its value, and whether it can throw.
fn falls(t: &Ty) -> (&Ty, bool) { if let Ty::Fall(t, _) = t { (t, true) } else { (t, false) } }
/// Which place of the program it is.
fn stands(e: &E) -> usize { e as *const E as usize }
fn at(t: &Ty, l: &str, i: &str) -> String {
    if *t == Ty::Bool { format!("bit_at({l}.p, {i})") } else { format!("{l}.p[{i}]") }
}
fn put(t: &Ty, l: &str, i: &str, x: &str) -> String {
    if *t == Ty::Bool { format!("bit_put({l}.p, {i}, {x});") } else { format!("{l}.p[{i}] = {x};") }
}
fn cid(s: &str) -> String {
    s.chars().map(|c| if c.is_ascii_alphanumeric() { c.to_string() } else { format!("_{:x}_", c as u32) }).collect()
}
/// `Page<Int>` outside: `PageOfInt`. In other languages a type has such a name.
fn title(s: &str) -> String {
    if !s.contains('<') { return s.into() }
    let s = s.replace("[]", "List").replace('<', "Of").replace(", ", "And");
    if s.contains(|c: char| !c.is_alphanumeric() && c != '_') { s.chars().filter(|c| c.is_alphanumeric() || *c == '_').collect() } else { s }
}
fn simple(s: &str) -> bool {
    let s = s.strip_prefix("(*").map_or(s.to_string(), |r| r.replacen(')', "", 1));
    s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'.')
}
pub fn tag(t: &Ty) -> String {
    match t {
        Ty::Int => "Int".into(),
        Ty::U8 => "U8".into(),
        Ty::U32 => "U32".into(),
        Ty::U64 => "U64".into(),
        Ty::Map(k, v) => format!("M_{}_{}", tag(k), tag(v)),
        Ty::Float => "Float".into(),
        Ty::Bool => "Bool".into(),
        Ty::Str => "Str".into(),
        Ty::Bytes => "Bytes".into(),
        Ty::Dec => "Dec".into(),
        Ty::Unit | Ty::Never => "Unit".into(),
        Ty::Json => "Json".into(),
        Ty::List(t) => format!("L_{}", tag(t)),
        Ty::Opt(t) => format!("O_{}", tag(t)),
        Ty::Rec(i) => format!("R{i}"),
        Ty::Enum(i) => format!("E{i}"),
        Ty::Task(..) => "Task".into(),
        Ty::Stream(..) => "Stream".into(),
        Ty::Fall(t, _) | Ty::Own(_, t) => tag(t),
    }
}
/// For what looks at the names of numbers and texts: two types of one shape have a function each.
fn full(t: &Ty) -> String {
    match t {
        Ty::Own(i, _) => format!("N{i}"),
        Ty::Map(k, v) => format!("M_{}_{}", full(k), full(v)),
        Ty::List(t) => format!("L_{}", full(t)),
        Ty::Opt(t) => format!("O_{}", full(t)),
        Ty::Fall(t, _) => full(t),
        t => tag(t),
    }
}
fn cty(t: &Ty) -> String {
    match t {
        Ty::Int => "int64_t".into(),
        Ty::U8 => "uint8_t".into(),
        Ty::U32 => "uint32_t".into(),
        Ty::U64 => "uint64_t".into(),
        Ty::Float => "double".into(),
        Ty::Bool => "bool".into(),
        Ty::Str | Ty::Json | Ty::Bytes => "Str".into(),
        Ty::Unit | Ty::Never => "char".into(),
        Ty::Task(..) => "Task *".into(),
        Ty::Stream(..) => "StreamP".into(),
        Ty::Fall(t, _) | Ty::Own(_, t) => cty(t),
        _ => tag(t),
    }
}

/// `continue;` of this loop, not of one inside of it, as a jump to its end.
fn own_continues(body: &str, l: usize) -> String {
    let (mut depth, mut inner, mut out) = (0i32, vec![], String::new());
    for line in body.lines() {
        if line.starts_with("for (") { inner.push(depth) }
        if line == "continue;" && inner.is_empty() { writeln!(out, "goto L{l};").unwrap(); } else { out.push_str(line); out.push('\n'); }
        let mut text = false;
        let mut b = line.bytes();
        while let Some(c) = b.next() {
            match c { b'\\' => { b.next(); } b'"' => text = !text, b'{' if !text => depth += 1, b'}' if !text => { depth -= 1; if inner.last() == Some(&depth) { inner.pop(); } } _ => {} }
        }
    }
    out
}
/// What a loop may make before the first move. Many that wait can be there at the same time.
fn least(waits: bool) -> &'static str { if waits { "CARRY / 8" } else { "CARRY" } }
/// A loop that carries values from one turn to the next.
struct Carry { mark: String, most: String, up: Option<String>, vars: Vec<(String, String, String)> }
/// What a field is called outside: its name, the one of before, and `..` when others can come after it.
fn known_as(f: &Field) -> String {
    let also = f.also.as_ref().map_or(String::new(), |a| format!("\0{a}"));
    format!("{}{also}{}", f.name, if f.rest { "\0.." } else { "" })
}
impl<'a> Gen<'a> {
    pub fn new(c: &'a Checker<'a>, fx: &'a [Fx], test: bool) -> Self {
        Gen { deep: 0, behind: vec![], lets: lets_out(c), of_call: HashSet::new(), offers: vec![], asks: false, long: lengths(c), c, fx, out: String::new(), types: String::new(), helpers: String::new(), each: String::new(), made: HashSet::new(), n: 0, f: 0, ret: vec![], catch: vec![], started: HashMap::new(), beside: HashMap::new(), bound: HashSet::new(), failures: HashMap::new(), ptr: HashMap::new(), allocs: vec![], copies: crate::own::copies(c, &fx.iter().map(|f| f.items.iter().any(|x| x.kind == "read")).collect::<Vec<_>>()), patterns: HashMap::new(), in_turn: false, known: Known::new(), steps: vec![], step: None, early: 0, many: 0, test }
    }
    fn tmp(&mut self) -> String {
        self.n += 1;
        format!("t{}", self.n)
    }
    fn local(&self, v: usize) -> &Local {
        &self.c.funs[self.f].as_ref().unwrap().locals[v]
    }

    fn name(&self, v: usize) -> String {
        match self.ptr.get(&v) { Some(true) => format!("q{v}"), Some(false) => format!("(*v{v})"), None => format!("v{v}") }
    }
    /// What goes to a function as a pointer: more than two words.
    fn wide(&self, t: &Ty) -> bool {
        fn words(c: &Checker, t: &Ty) -> usize {
            match t.bare() {
                Ty::Str | Ty::Json | Ty::Bytes => 2,
                Ty::List(_) | Ty::Dec => 3,
                Ty::Map(..) => 5,
                Ty::Opt(t) => 1 + words(c, t),
                Ty::Rec(i) => c.recs[*i].fields.iter().map(|f| words(c, &f.ty)).sum(),
                Ty::Enum(i) => 1 + c.enums[*i].variants.iter().map(|v| v.fields.iter().map(|f| if c.boxed(*i, &f.ty) { 1 } else { words(c, &f.ty) }).sum()).max().unwrap_or(0),
                _ => 1,
            }
        }
        matches!(t, Ty::Rec(_) | Ty::Enum(_)) && words(self.c, t) > 2
    }
    /// A field of a variant, through its reference if it has one.
    fn part(&self, en: usize, k: usize, j: usize, at: &str) -> String {
        let p = format!("{at}.u.v{k}.a{j}");
        if self.c.boxed(en, &self.c.enums[en].variants[k].fields[j].ty) { format!("(*{p})") } else { p }
    }
    // ── types
    /// The type in C, which comes before what has it in it. What only a list of it is needed for comes after that.
    fn need(&mut self, t: &Ty) -> String {
        self.deep += 1;
        let n = self.need_in(t);
        self.deep -= 1;
        while self.deep == 0 { let Some(t) = self.behind.pop() else { break }; self.need(&t); }
        n
    }
    fn need_in(&mut self, t: &Ty) -> String {
        let mut t = &t.plain();
        while let Ty::Fall(x, _) | Ty::Own(_, x) = t { t = x }
        let n = tag(t);
        if !self.made.insert(format!("type {n}")) {
            if let (Ty::Map(k, v), 1) = (t, self.deep) { if self.c.winds(t) && self.made.contains(&format!("type {}", tag(v))) && self.made.insert(format!("works {n}")) {
                let how = if **k == Ty::Str { "hash_str, KEY_STR, FREE_STR" } else { "hash_int, KEY_INT, FREE_INT" };
                self.types += &format!("MAP_WORKS({n}, {}, {}, {how})\n", cty(k), cty(v));
            } }
            return cty(t);
        }
        match t {
            Ty::List(e) => {
                // A record can be in a list of itself, so the list comes first.
                if let Ty::Rec(_) | Ty::Enum(_) = **e {
                    self.types += &format!("typedef struct {0} {0};\n", cty(e));
                }
                let e2 = if let Ty::Rec(_) | Ty::Enum(_) = **e { cty(e) } else if **e == Ty::Bool { "uint8_t".into() } else { self.need(e) };
                self.types += &format!("typedef struct {{ {e2} *p; int64_t n, cap; }} {n};\n");
                self.behind.push((**e).clone());
            }
            // The values have such a map in them, so they come after it, and then what works with both.
            Ty::Map(k, v) if self.c.winds(t) => {
                let (kt, vt) = (self.need(k), cty(v));
                self.types += &format!("typedef struct {vt} {vt};\ntypedef struct {n} {n};\nMAP_TYPE({n}, {kt}, {vt})\n");
                self.behind.push(t.clone());
                self.behind.push((**v).clone());
            }
            Ty::Map(k, v) => {
                let (kt, vt) = (self.need(k), self.need(v));
                let how = if **k == Ty::Str { "hash_str, KEY_STR, FREE_STR" } else { "(uint64_t)hash_int, KEY_INT, FREE_INT" }.replace("(uint64_t)", "");
                self.types += &format!("typedef struct {n} {n};\nMAP({n}, {kt}, {vt}, {how})\n");
            }
            Ty::Opt(e) => {
                let e = self.need(e);
                self.types += &format!("typedef struct {n} {n};\nstruct {n} {{ bool some; {e} v; }};\n");
            }
            Ty::Rec(i) => {
                let f = &self.c.recs[*i].fields;
                let mut s = format!("typedef struct {n} {n};\nstruct {n} {{ ");
                for g in f {
                    let t = self.need(&g.ty);
                    write!(s, "{t} f_{}; ", cid(&g.name)).unwrap();
                }
                if f.is_empty() { s += "char none; " }
                self.types += &(s + "};\n");
            }
            Ty::Enum(i) => {
                let mut later = vec![];
                let mut s = format!("typedef struct {n} {n};\nstruct {n} {{ int32_t tag; union {{ char none; ");
                for (k, v) in self.c.enums[*i].variants.iter().enumerate() {
                    if v.fields.is_empty() { continue }
                    s += "struct { ";
                    for (j, g) in v.fields.iter().enumerate() {
                        let boxed = self.c.boxed(*i, &g.ty);
                        if boxed && g.ty != *t { self.types += &format!("typedef struct {0} {0};\n", cty(&g.ty)); later.push(g.ty.clone()); }
                        let t = if boxed { format!("struct {} *", cty(&g.ty)) } else { self.need(&g.ty) };
                        write!(s, "{t} a{j}; ").unwrap();
                    }
                    write!(s, "}} v{k}; ").unwrap();
                }
                s += "} u; };\n";
                // An error of another worker, as it is thrown: with what that worker said.
                if self.c.enums[*i].foreign { s += &format!("typedef struct {{ {n} e; Str said; }} {n}m;\n") }
                self.types += &s;
                self.behind.extend(later);
            }
            _ => {}
        }
        cty(t)
    }
    fn new_list(&mut self, e: &Ty) -> String {
        let e = &e.plain();
        let l = Ty::List(Box::new(e.clone()));
        let (n, et) = (self.need(&l), self.need(e));
        // Truth values take one bit each.
        let (pt, set) = if *e == Ty::Bool { ("uint8_t".into(), "bit_put(l->p, l->n, v); l->n++") } else { (et.clone(), "l->p[l->n++] = v") };
        let size = |n: &str| if *e == Ty::Bool { format!("((size_t)({n}) + 7) / 8") } else { format!("(size_t){n} * sizeof({et})") };
        let (new, old) = (size("cap"), size("l->n"));
        if self.made.insert(format!("new {n}")) {
            // The word before the elements counts how many are taken: a copy of the list that is as long as that can grow in place.
            self.helpers += &format!(
                "static inline {n} new_{n}(Ctx *c, int64_t cap) {{ int64_t *h = alloc(c, 8 + {new}); *h = 0; return ({n}){{({pt} *)(h + 1), 0, cap}}; }}\n\
                 #define TAKEN(l) ((int64_t *)(void *)(l).p)[-1]\n\
                 static inline void push_{n}(Ctx *c, {n} *l, {et} v) {{\n  if (UNLIKELY(l->n == l->cap || TAKEN(*l) != l->n)) {{ {n} m = new_{n}(c, l->n < 4 ? 8 : {old} < 1 << 19 ? l->n * 2 : {old} < 1 << 22 ? l->n * 64 : l->n * 4); if ({old} >= 1 << 19) c->rg->got -= {old} * ({old} < 1 << 22 ? 62 : 2); if (l->n) memcpy(m.p, l->p, {old}); m.n = l->n; *l = m; }}\n  {set}; TAKEN(*l) = l->n;\n}}\n");
        }
        n
    }
    /// `enc_T(Buf *, const T *)`
    fn enc(&mut self, t: &Ty) -> String {
        let t = &t.plain();
        let (n, ct) = (tag(t), self.need(t));
        if !self.made.insert(format!("enc {n}")) {
            return format!("enc_{n}");
        }
        self.helpers += &format!("static void enc_{n}(Buf *b, const {ct} *v);\n");
        let body = match t {
            Ty::Int | Ty::U8 | Ty::U32 => "put_int(b, (int64_t)*v);".into(),
            Ty::U64 => "put_uint(b, *v);".into(),
            Ty::Map(k, x) if **x == Ty::Unit => {
                let (keys, ek, kl) = (self.map_keys(t), self.enc(k), self.new_list(k));
                format!("Region r = {{0}}; Ctx c = {{.rg = &r}}; {kl} l = {keys}(&c, v); put_c(b, '['); for (int64_t i = 0; i < l.n; i++) {{ if (i) put_c(b, ','); {ek}(b, &l.p[i]); }} put_c(b, ']'); region_drop(&r);")
            }
            Ty::Bytes => "put_b64(b, *v);".into(),
            Ty::Dec => "put_dec(b, *v);".into(),
            Ty::Map(k, x) => {
                let (keys, ek, ev, kl) = (self.map_keys(t), self.enc(k), self.enc(x), self.new_list(k));
                let q = if **k == Ty::Str { "" } else { "put_c(b, '\"'); " };
                format!("Region r = {{0}}; Ctx c = {{.rg = &r}}; {kl} l = {keys}(&c, v); put_c(b, '{{'); for (int64_t i = 0; i < l.n; i++) {{ if (i) put_c(b, ','); {q}{ek}(b, &l.p[i]); {q}put_c(b, ':'); {ev}(b, {n}_at(v, l.p[i])); }} put_c(b, '}}'); region_drop(&r);")
            }
            Ty::Float => "put_float(b, *v);".into(),
            Ty::Bool => "if (*v) put_lit(b, \"true\"); else put_lit(b, \"false\");".into(),
            Ty::Str => "put_str(b, *v);".into(),
            Ty::Json => "put_raw(b, v->p, (size_t)v->n);".into(),
            Ty::Stream(_) => "put_stream(b, *v);".into(),
            Ty::List(e) if **e == Ty::Bool => "put_c(b, '['); for (int64_t i = 0; i < v->n; i++) { if (i) put_c(b, ','); if (bit_at(v->p, i)) put_lit(b, \"true\"); else put_lit(b, \"false\"); } put_c(b, ']');".into(),
            Ty::List(e) => { let e = self.enc(e); format!("put_c(b, '['); for (int64_t i = 0; i < v->n; i++) {{ if (i) put_c(b, ','); {e}(b, &v->p[i]); }} put_c(b, ']');") }
            Ty::Opt(e) => { let e = self.enc(e); format!("if (v->some) {e}(b, &v->v); else put_lit(b, \"null\");") }
            Ty::Rec(i) => { let f = self.c.recs[*i].fields.clone(); let g: Vec<_> = f.iter().map(|f| (f.name.clone(), format!("v->f_{}", cid(&f.name)), f.ty.clone())).collect(); self.enc_fields(&g) }
            Ty::Enum(i) if self.c.enums[*i].tag.is_some() => {
                let d = self.c.enums[*i].clone();
                let bare = d.tag.as_deref() == Some("");
                let mut s = "switch (v->tag) {\n".to_string();
                for (k, w) in d.variants.iter().enumerate() {
                    let g: Vec<_> = w.fields.iter().enumerate().map(|(j, f)| (f.name.clone(), self.part(*i, k, j, "(*v)"), f.ty.clone())).collect();
                    // The fields as ever, and the name in front of them.
                    let head = json!(d.tag).to_string() + ":" + &json!(w.wire).to_string();
                    let rest = if bare && !w.named { let e = self.enc(&w.fields[0].ty); format!("{e}(b, &{});", self.part(*i, k, 0, "(*v)")) } else if bare { self.enc_fields(&g) } else if g.is_empty() { format!("put_lit(b, {}); put_c(b, '}}');", quote(&format!("{{{head}"))) } else {
                        format!("size_t at = b->n; {} if (b->n == at + 2) b->n--, b->p[at] = '}}'; else b->p[at] = ','; buf_insert(b, at, {}, {});", self.enc_fields(&g), quote(&format!("{{{head}")), head.len() + 1)
                    };
                    writeln!(s, "  case {k}: {{ {rest} break; }}").unwrap();
                }
                s + "  }"
            }
            Ty::Enum(i) => {
                let mut s = "switch (v->tag) {\n".to_string();
                for (k, w) in self.c.enums[*i].variants.clone().iter().enumerate() {
                    if w.fields.is_empty() { writeln!(s, "  case {k}: put_lit(b, {}); break;", quote(&format!("\"{}\"", w.wire))).unwrap(); continue }
                    let inner = self.enc_variant(*i, k, w);
                    writeln!(s, "  case {k}: put_lit(b, {}); {inner} put_c(b, '}}'); break;", quote(&format!("{{\"{}\":", w.wire))).unwrap();
                }
                s + "  }"
            }
            _ => "(void)v; put_lit(b, \"null\");".into(),
        };
        self.helpers += &format!("static void enc_{n}(Buf *b, const {ct} *v) {{ {body} }}\n");
        format!("enc_{n}")
    }
    fn enc_variant(&mut self, en: usize, k: usize, w: &Variant) -> String {
        if w.named {
            let g: Vec<_> = w.fields.iter().enumerate().map(|(j, f)| (f.name.clone(), self.part(en, k, j, "(*v)"), f.ty.clone())).collect();
            return self.enc_fields(&g);
        }
        if w.fields.len() == 1 { let e = self.enc(&w.fields[0].ty); let at = self.part(en, k, 0, "(*v)"); return format!("{e}(b, &{at});") }
        let mut s = "put_c(b, '[');".to_string();
        for (j, f) in w.fields.iter().enumerate() {
            let e = self.enc(&f.ty);
            let at = self.part(en, k, j, "(*v)");
            write!(s, " {}{e}(b, &{at});", if j > 0 { "put_c(b, ','); " } else { "" }).unwrap();
        }
        s + " put_c(b, ']');"
    }
    fn enc_fields(&mut self, f: &[(String, String, Ty)]) -> String {
        let any = f.iter().any(|f| matches!(f.2, Ty::Opt(_)));
        let mut s = String::new();
        if any { s += "bool more = false; put_c(b, '{');" }
        for (i, (n, at, t)) in f.iter().enumerate() {
            let key = json!(n).to_string() + ":";
            if any {
                let sep = "if (more) put_c(b, ','); more = true;";
                // A field that is None is left out.
                if let Ty::Opt(e) = t { let e = self.enc(e); write!(s, " if ({at}.some) {{ {sep} put_lit(b, {}); {e}(b, &{at}.v); }}", quote(&key)).unwrap(); }
                else { let e = self.enc(t); write!(s, " {sep} put_lit(b, {}); {e}(b, &{at});", quote(&key)).unwrap(); }
            } else {
                let e = self.enc(t);
                write!(s, " put_lit(b, {}); {e}(b, &{at});", quote(&format!("{}{key}", if i == 0 { "{" } else { "," }))).unwrap();
            }
        }
        if !any && f.is_empty() { s += "(void)v; put_c(b, '{');" }
        s + " put_c(b, '}');"
    }
    /// `bool dec_T(In *, T *)`
    /// Any value of a type, for a test that takes one. It is made of small choices, where 0 is the plainest.
    fn any(&mut self, t: &Ty) -> String {
        let (n, ct) = (full(t), self.need(t));
        if !self.made.insert(format!("any {n}")) { return format!("any_{n}") }
        self.helpers += &format!("static void any_{n}(Ctx *c, {ct} *v);\n");
        let body = match t {
            Ty::Own(i, b) => {
                let (f, own, l) = (self.any(b), self.c.owns[*i].clone(), self.c.limits(*i));
                match own.rule {
                    None => format!("{f}(c, v);"),
                    Some((rule, text)) => {
                        let (lo, hi) = (l.min.or(l.above), l.max.or(l.below));
                        let one = match (&**b, lo, hi) {
                            (Ty::Str, ..) => format!("*v = any_text_of(c, {}, {}, {});", l.starts.map_or("S(\"\")".into(), |s| format!("S({})", quote(&s))), l.short.unwrap_or(0), l.long.unwrap_or(1 << 40)),
                            (Ty::Float, Some(a), Some(z)) => format!("*v = {a:?} + ({z:?} - {a:?}) * (double)draw(c, 101) / 100;"),
                            (Ty::Float, Some(a), _) => format!("{f}(c, v); *v = {a:?} + fabs(*v);"),
                            (Ty::Float, _, Some(z)) => format!("{f}(c, v); *v = {z:?} - fabs(*v);"),
                            (_, Some(a), Some(z)) if z - a < 9e15 => format!("*v = ({ct})({}LL + draw(c, {}LL));", a as i64, (z - a) as i64 + 1),
                            (_, Some(a), _) => format!("{f}(c, v); *v = ({ct})({}LL + (int64_t)(*v < 0 ? 0 - *v : *v));", a as i64),
                            (_, _, Some(z)) => format!("{f}(c, v); *v = ({ct})({}LL - (int64_t)(*v < 0 ? 0 - *v : *v));", z as i64),
                            _ => format!("{f}(c, v);"),
                        };
                        self.ask(rule, &ct);
                        format!("for (int i = 0; i < 500; i++) {{ {one} if (fn{rule}(c, *v)) return; }} iii_fail(c, S(\"expect\"), S({}));", quote(&format!("0\nno value was found of which `{text}` is true, for the type {}", own.name)))
                    }
                }
            }
            Ty::Int => "*v = any_int(c);".into(),
            Ty::U8 | Ty::U32 | Ty::U64 => format!("*v = ({ct})draw(c, 200);"),
            Ty::Float => "*v = (double)any_int(c) / 4;".into(),
            Ty::Bool => "*v = draw(c, 2);".into(),
            Ty::Str | Ty::Bytes => "*v = any_text(c);".into(),
            Ty::Dec => "*v = dec_mul(c, dec_int(c, any_int(c), 0), dec_lit(S(\"0.01\")), 0);".into(),
            Ty::Json => "*v = S(\"null\");".into(),
            Ty::List(e) if **e != Ty::Bool => { let (f, l) = (self.any(e), self.new_list(e)); format!("int64_t n = draw(c, 4); *v = new_{l}(c, n + 1); for (int64_t i = 0; i < n; i++) {f}(c, &v->p[i]); v->n = TAKEN(*v) = n;") }
            Ty::Opt(e) => { let f = self.any(e); format!("memset(v, 0, sizeof *v); if (draw(c, 2)) {{ v->some = true; {f}(c, &v->v); }}") }
            Ty::Rec(i) => {
                let fields = self.c.recs[*i].fields.clone();
                fields.iter().map(|f| { let g = self.any(&f.ty); format!("{g}(c, &v->f_{}); ", cid(&f.name)) }).collect()
            }
            Ty::Enum(i) => {
                let vs = self.c.enums[*i].variants.clone();
                let mut s = format!("memset(v, 0, sizeof *v); v->tag = draw(c, {}); switch (v->tag) {{", vs.len());
                for (k, w) in vs.iter().enumerate() {
                    write!(s, " case {k}: {{").unwrap();
                    for (j, f) in w.fields.iter().enumerate() {
                        let (g, ft) = (self.any(&f.ty), self.need(&f.ty));
                        if self.c.boxed(*i, &f.ty) { write!(s, " v->u.v{k}.a{j} = alloc(c, sizeof({ft}));").unwrap(); }
                        write!(s, " {g}(c, {});", if self.c.boxed(*i, &f.ty) { format!("({ft} *)v->u.v{k}.a{j}") } else { format!("&v->u.v{k}.a{j}") }).unwrap();
                    }
                    s += " break; }";
                }
                s + " }"
            }
            Ty::Map(k, x) => {
                let (fk, fx, kt, vt, tn) = (self.any(k), self.any(x), self.need(k), self.need(x), tag(t));
                format!("memset(v, 0, sizeof *v); for (int64_t n = draw(c, 4); n > 0; n--) {{ {kt} k; {vt} x; {fk}(c, &k); {fx}(c, &x); {tn}_set(c->rg, v, k, x); }}")
            }
            _ => "memset(v, 0, sizeof *v);".into(),
        };
        self.helpers += &format!("static void any_{n}(Ctx *c, {ct} *v) {{ (void)c; {body} }}\n");
        format!("any_{n}")
    }
    /// Whether an element of a stream can be nothing but bytes.
    fn can_be_bytes(&self, t: &Ty) -> bool {
        match t { Ty::Bytes => true, Ty::Enum(i) => { let d = &self.c.enums[*i]; d.tag.as_deref() == Some("") && d.variants.iter().any(|w| !w.named && w.fields.len() == 1 && *w.fields[0].ty.bare() == Ty::Bytes) } _ => false }
    }
    fn dec(&mut self, t: &Ty) -> String {
        let (n, ct) = (full(t), self.need(t));
        if !self.made.insert(format!("dec {n}")) {
            return format!("dec_{n}");
        }
        self.helpers += &format!("static bool dec_{n}(In *in, {ct} *v);\n");
        let body = match t {
            Ty::Own(i, b) => {
                let d = self.dec(b);
                let own = &self.c.owns[*i];
                if let Some(r) = &own.rule { self.ask(r.0, &ct) }
                match &own.rule {
                    None => format!("return {d}(in, v);"),
                    Some((rule, text)) => format!("if (!{d}(in, v)) return false; Ctx c = {{.rg = in->rg}}; return LIKELY(fn{rule}(&c, *v)) || bad(in, {});", quote(&format!("this is no {}: `{text}` is not true", own.name))),
                }
            }
            Ty::Int => "return get_int(in, v);".into(),
            Ty::U8 | Ty::U32 | Ty::U64 => format!("int64_t x; if (!get_int(in, &x)) return false; if (x < 0 || (uint64_t)x > ({ct})-1) return bad(in, \"this number does not fit\"); *v = ({ct})x; return true;"),
            Ty::Map(k, x) if **x == Ty::Unit => {
                let (d, kt, tn) = (self.dec(k), self.need(k), tag(t));
                format!("memset(v, 0, sizeof *v); if (in->depth > 128) return bad(in, \"this is nested too deep\"); if (!take(in, '[')) return bad(in, \"a list is needed\"); if (take(in, ']')) return true; do {{ {kt} k; if (!{d}(in, &k)) return false; {tn}_set(in->rg, v, k, 0); }} while (take(in, ',')); return take(in, ']') || bad(in, \"a list does not end\");")
            }
            Ty::Bytes => "return get_b64(in, v);".into(),
            Ty::Dec => "return get_dec(in, v);".into(),
            Ty::Map(k, x) => {
                let (dv, vt, kt, tn) = (self.dec(x), self.need(x), self.need(k), tag(t));
                let key = if *k.bare() == Ty::Str && matches!(**k, Ty::Str) { "k = t;".to_string() } else { let d = self.dec(k); format!("In q = {{t.p, t.p + t.n, in->rg, NULL, 0}}; if (!{d}(&q, &k) || q.p != q.e) return bad(in, \"this key is not a number\");") };
                format!("memset(v, 0, sizeof *v); if (!take(in, '{{')) return bad(in, \"an object is needed\"); if (take(in, '}}')) return true; do {{ Str t; {kt} k; {vt} x; if (!get_str(in, &t) || !take(in, ':')) return bad(in, \"a key is needed\"); {key} if (!{dv}(in, &x)) return false; {tn}_set(in->rg, v, k, x); }} while (take(in, ',')); return take(in, '}}') || bad(in, \"an object does not end\");")
            }
            Ty::Float => "return get_float(in, v);".into(),
            Ty::Bool => "return get_bool(in, v);".into(),
            Ty::Str => "return get_str(in, v);".into(),
            Ty::Json => "return get_skip(in, v);".into(),
            Ty::Stream(_) => "return get_stream(in, v);".into(),
            Ty::List(e) => {
                let (d, e2, l) = (self.dec(e), self.need(e), self.new_list(e));
                let _ = e2;
                format!("Ctx c = {{.rg = in->rg}}; if (in->depth > 128) return bad(in, \"this is nested too deep\"); if (!take(in, '[')) return bad(in, \"a list is needed\"); *v = new_{l}(&c, 8); if (take(in, ']')) return true; in->depth++;\n  do {{ {} x; if (!{d}(in, &x)) return false; push_{l}(&c, v, x); }} while (take(in, ',')); in->depth--; return take(in, ']') || bad(in, \"a list does not end\");", cty(e))
            }
            // `T??`: what is there can be null, and that is not the same as nothing there.
            Ty::Opt(e) if matches!(**e, Ty::Opt(_)) => { let d = self.dec(e); format!("v->some = true; return {d}(in, &v->v);") }
            Ty::Opt(e) => { let d = self.dec(e); format!("if (get_null(in)) {{ v->some = false; return true; }} v->some = true; return {d}(in, &v->v);") }
            Ty::Rec(i) => { let f = self.c.recs[*i].fields.clone(); let g: Vec<_> = f.iter().map(|f| (known_as(f), format!("v->f_{}", cid(&f.name)), f.ty.clone())).collect();
                let missing: Vec<_> = f.iter().map(|f| f.default.as_ref().map(|d| d.0.to_string())).collect();
                self.dec_fields_or(&g, None, &missing) + " return true;" }
            // Which one it is, its fields say: the first of which all are there that it needs, or else the first of which one is.
            Ty::Enum(i) if self.c.enums[*i].tag.as_deref() == Some("") => {
                let d = self.c.enums[*i].clone();
                // A plain value is the variant that holds one of its kind.
                let mut plain = String::new();
                for (k, w) in d.variants.iter().enumerate().filter(|w| !w.1.named) {
                    let t = &w.fields[0].ty;
                    let kind = match t.bare() { Ty::Str | Ty::Bytes => "*in->p == '\"'", Ty::Bool => "*in->p == 't' || *in->p == 'f'", Ty::List(_) => "*in->p == '['", _ => "*in->p == '-' || (*in->p >= '0' && *in->p <= '9')" };
                    let (d, at) = (self.dec(t), self.part(*i, k, 0, "(*v)"));
                    write!(plain, " if (in->p < in->e && ({kind})) {{ v->tag = {k}; return {d}(in, &{at}); }}").unwrap();
                }
                if !plain.is_empty() { plain = format!("ws(in);{plain} ") }
                let need = |w: &Variant| if !w.named { vec![] } else { w.fields.iter().enumerate().filter(|f| !matches!(f.1.ty, Ty::Opt(_))).map(|(j, f)| (j, f.name.clone())).collect::<Vec<_>>() };
                let mut all: Vec<String> = vec![];
                for w in &d.variants { for (_, n) in need(w) { if !all.contains(&n) { all.push(n) } } }
                let bit = |n: &str| 1u64 << all.iter().position(|a| a == n).unwrap().min(63);
                let mut s = "if (in->depth > 128) return bad(in, \"this is nested too deep\"); Str all, k; uint64_t has = 0; int at = -1; if (!take(in, '{')) return bad(in, \"an object is needed\"); in->p--; if (!get_skip(in, &all)) return false; In one = {all.p, all.p + all.n, in->rg, NULL, 0};\n  if (take(&one, '{') && !take(&one, '}')) do { if (!get_str(&one, &k) || !take(&one, ':')) break;".to_string();
                for n in &all { write!(s, " if (str_eq(k, S({}))) has |= {}ull;", quote(n), bit(n)).unwrap() }
                s += " if (!get_skip(&one, NULL)) break; } while (take(&one, ','));\n";
                let bits: Vec<u64> = d.variants.iter().map(|w| need(w).iter().fold(0, |b, n| b | bit(&n.1))).collect();
                for (k, b) in bits.iter().enumerate().filter(|b| d.variants[b.0].named) { writeln!(s, "  if (at < 0 && (has & {b}ull) == {b}ull) at = {k};").unwrap() }
                for (k, b) in bits.iter().enumerate() { writeln!(s, "  if (at < 0 && (has & {b}ull)) at = {k};").unwrap() }
                let each: Vec<String> = d.variants.iter().filter(|w| w.named).map(|w| need(w).iter().map(|n| format!("`{}`", n.1)).collect::<Vec<_>>().join(" and ")).collect();
                writeln!(s, "  if (at < 0) return bad(in, {}); In sub = {{all.p, all.p + all.n, in->rg, NULL, in->depth + 1, false, in->strict}}, *out = in; in = &sub; bool ok = false;", quote(&format!("{} is needed", each.join(" or ")))).unwrap();
                for (k, w) in d.variants.iter().enumerate() {
                    let boxes: String = w.fields.iter().enumerate().filter(|f| self.c.boxed(*i, &f.1.ty)).map(|(j, f)| format!("v->u.v{k}.a{j} = region_alloc(in->rg, sizeof({})); ", cty(&f.ty))).collect();
                    let g: Vec<_> = w.fields.iter().enumerate().map(|(j, f)| (known_as(f), self.part(*i, k, j, "(*v)"), f.ty.clone())).collect();
                    let inner = if w.named { self.dec_fields(&g) } else { "(void)in; return false;".into() };
                    self.helpers += &format!("static bool dec_{n}_{k}(In *in, {ct} *v) {{ {boxes}{inner} return true; }}\n");
                    writeln!(s, "  if (at == {k}) {{ v->tag = {k}; ok = dec_{n}_{k}(in, v); }}").unwrap();
                }
                plain + &s + "  if (!ok) { bad(out, sub.why); out->at = sub.at; } return ok;"
            }
            Ty::Enum(i) if self.c.enums[*i].tag.is_some() => {
                let d = self.c.enums[*i].clone();
                let mut s = format!("if (in->depth > 128) return bad(in, \"this is nested too deep\"); Str all, k, x; if (!take(in, '{{')) return bad(in, \"an object is needed\"); in->p--; if (!get_skip(in, &all)) return false; In one = {{all.p, all.p + all.n, in->rg, NULL, 0}}; bool found = false;\n  if (take(&one, '{{') && !take(&one, '}}')) do {{ if (!get_str(&one, &k) || !take(&one, ':')) break; if (str_eq(k, S({}))) {{ found = get_str(&one, &x); break; }} if (!get_skip(&one, NULL)) break; }} while (take(&one, ','));\n  if (!found) return bad(in, {}); In sub = {{all.p, all.p + all.n, in->rg, NULL, in->depth + 1, false, in->strict}}, *out = in; in = &sub; bool ok = false;\n", quote(d.tag.as_ref().unwrap()), quote(&format!("`{}` is missing", d.tag.as_ref().unwrap())));
                let mut each = String::new();
                for (k, w) in d.variants.iter().enumerate() {
                    let boxes: String = w.fields.iter().enumerate().filter(|f| self.c.boxed(*i, &f.1.ty)).map(|(j, f)| format!("v->u.v{k}.a{j} = region_alloc(in->rg, sizeof({})); ", cty(&f.ty))).collect();
                    let g: Vec<_> = w.fields.iter().enumerate().map(|(j, f)| (known_as(f), self.part(*i, k, j, "(*v)"), f.ty.clone())).collect();
                    let inner = if g.is_empty() { "(void)in;".into() } else { self.dec_fields_of(&g, d.tag.as_deref()) };
                    self.helpers += &format!("static bool dec_{n}_{k}(In *in, {ct} *v) {{ {boxes}{inner} return true; }}\n");
                    writeln!(each, "  if (str_eq(x, S({}))) {{ v->tag = {k}; ok = dec_{n}_{k}(in, v); if (!ok) {{ bad(out, sub.why); out->at = sub.at; }} return ok; }}", quote(&w.wire)).unwrap();
                }
                s += &each;
                s + "  return bad(out, \"no such variant\");"
            }
            Ty::Enum(i) => {
                let vs = self.c.enums[*i].variants.clone();
                let mut s = "if (in->depth > 128) return bad(in, \"this is nested too deep\"); in->depth++; Str k; bool open = take(in, '{'); if (!get_str(in, &k)) return bad(in, \"a variant is needed\"); if (open && !take(in, ':')) return bad(in, \"`:` is missing\");\n".to_string();
                for (k, w) in vs.iter().enumerate() {
                    if w.fields.is_empty() { writeln!(s, "  if (!open && str_eq(k, S({}))) {{ v->tag = {k}; in->depth--; return true; }}", quote(&w.wire)).unwrap(); continue }
                    let boxes: String = w.fields.iter().enumerate().filter(|f| self.c.boxed(*i, &f.1.ty)).map(|(j, f)| format!("v->u.v{k}.a{j} = region_alloc(in->rg, sizeof({})); ", cty(&f.ty))).collect();
                    let inner = boxes.clone() + &if w.named {
                        let g: Vec<_> = w.fields.iter().enumerate().map(|(j, f)| (known_as(f), self.part(*i, k, j, "(*v)"), f.ty.clone())).collect();
                        self.dec_fields(&g)
                    } else if w.fields.len() == 1 { let d = self.dec(&w.fields[0].ty); let at = self.part(*i, k, 0, "(*v)"); format!("if (!{d}(in, &{at})) return false;") }
                    else {
                        let mut s = "if (!take(in, '[')) return bad(in, \"a list is needed\");".to_string();
                        for (j, f) in w.fields.iter().enumerate() { let d = self.dec(&f.ty); let at = self.part(*i, k, j, "(*v)"); write!(s, " if ({}!{d}(in, &{at})) return bad(in, \"a value is missing\");", if j > 0 { "!take(in, ',') || " } else { "" }).unwrap(); }
                        s + " if (!take(in, ']')) return bad(in, \"a list is too long\");"
                    };
                    writeln!(s, "  if (open && str_eq(k, S({}))) {{ v->tag = {k}; {inner} in->depth--; return take(in, '}}') || bad(in, \"one variant is needed\"); }}", quote(&w.wire)).unwrap();
                }
                s + "  return bad(in, \"no such variant\");"
            }
            _ => "*v = 0; return get_skip(in, NULL);".into(),
        };
        self.helpers += &format!("static bool dec_{n}(In *in, {ct} *v) {{ {body} }}\n");
        format!("dec_{n}")
    }
    fn dec_fields(&mut self, f: &[(String, String, Ty)]) -> String { self.dec_fields_of(f, None) }
    /// `tag`: the name of a variant is among them, under this.
    fn dec_fields_of(&mut self, f: &[(String, String, Ty)], tag: Option<&str>) -> String { self.dec_fields_or(f, tag, &[]) }
    /// `missing`: what a field is when it is not there.
    fn dec_fields_or(&mut self, f: &[(String, String, Ty)], tag: Option<&str>, missing: &[Option<String>]) -> String {
        let mut s = "uint64_t seen = 0; if (!take(in, '{')) return bad(in, \"an object is needed\");\n  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, \"a key is needed\"); switch (k.n) {\n".to_string();
        for (_, at, t) in f { if let Ty::Opt(_) = t { s = format!("{at}.some = false; ") + &s } }
        // A field can have a name of before: `name`, a zero, the other one.
        let all: Vec<(&str, usize)> = f.iter().enumerate().flat_map(|(i, f)| f.0.split('\0').filter(|n| *n != "..").map(move |n| (n, i))).collect();
        let open = f.iter().any(|f| f.0.ends_with("\0.."));
        let lens: BTreeSet<usize> = all.iter().map(|f| f.0.len()).collect();
        for l in lens {
            write!(s, "    case {l}:").unwrap();
            for (n, i) in all.iter().copied().filter(|f| f.0.len() == l) {
                let (_, at, t) = &f[i];
                let d = self.dec(t);
                let why = quote(&format!("`{n}`: a value of the type {} is needed", self.c.show(if let Ty::Opt(t) = t { t } else { t })));
                write!(s, " if (!memcmp(k.p, {}, {l})) {{ const char *from = in->p; if (!{d}(in, &{at})) return bad_is(in, from, {why}); seen |= 1ull << {}; continue; }}", quote(n), i.min(63)).unwrap();
            }
            s += " break;\n";
        }
        let names: String = all.iter().map(|f| format!("{}\\0", f.0)).collect();
        if open { s += "    }" } else { write!(s, "    }} if ({}!other_field(in, k, \"{names}\")) return false;", tag.map_or(String::new(), |t| format!("!str_eq(k, S({})) && ", quote(t)))).unwrap(); }
        s += " if (!get_skip(in, NULL)) return bad(in, \"this is not JSON\"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, \"an object does not end\"); }\n ";
        for (i, (n, at, t)) in f.iter().enumerate() {
            let n = n.split('\0').next().unwrap();
            if let Some(Some(m)) = missing.get(i) { let d = self.dec(t); write!(s, " if (!(seen >> {} & 1)) {{ Str m = S({}); In is = {{m.p, m.p + m.n, in->rg, NULL, 0}}; if (!{d}(&is, &{at})) return bad_at(in, {}); }}", i.min(63), quote(m), quote(&format!("the value that `{n}` starts with does not fit"))).unwrap(); continue }
            if !matches!(t, Ty::Opt(_)) { write!(s, " if (!(seen >> {} & 1)) return bad_at(in, {});", i.min(63), quote(&format!("`{n}` is missing"))).unwrap(); }
        }
        if f.iter().all(|f| matches!(f.2, Ty::Opt(_))) { s += " (void)seen; (void)v;" }
        s
    }
    fn flat(&self, t: &Ty) -> bool {
        match t.bare() {
            Ty::Str | Ty::Json | Ty::Bytes | Ty::List(_) | Ty::Map(..) | Ty::Task(..) | Ty::Stream(..) => false,
            Ty::Opt(t) => self.flat(t),
            Ty::Rec(i) => self.c.recs[*i].fields.iter().all(|f| self.flat(&f.ty)),
            Ty::Enum(i) => self.c.enums[*i].variants.iter().all(|v| v.fields.iter().all(|f| !self.c.boxed(*i, &f.ty) && self.flat(&f.ty))),
            _ => true,
        }
    }
    fn lists(&self, t: &Ty) -> bool { crate::own::lists(self.c, t) }
    /// The parts of a value that lie elsewhere: `size_T` counts their bytes, up to `most` or a little
    /// more, so that a small question about something large has a quick answer. `move_T` puts them at `*at` and points at them.
    fn mover(&mut self, t: &Ty) {
        let t = &t.plain();
        let (n, ct) = (tag(t), self.need(t));
        if !self.made.insert(format!("move {n}")) { return }
        self.helpers += &format!("static size_t size_{n}(const {ct} *v, size_t most); static void move_{n}({ct} *v, char **at);\n");
        let mut parts: Vec<(String, String, Ty)> = vec![]; // guard, place, type
        let (mut size, mut mv) = (String::from("size_t s = 0; (void)v; (void)most;"), String::from("(void)v; (void)at;"));
        match t {
            Ty::Str | Ty::Json | Ty::Bytes => { size += " s = ((size_t)v->n + 7) & ~(size_t)7;"; mv += " memcpy(*at, v->p, (size_t)v->n); v->p = *at; *at += ((size_t)v->n + 7) & ~(size_t)7;"; }
            Ty::List(e) => {
                let ec = self.need(e);
                let flat = self.flat(e);
                if !flat { self.mover(e) }
                let (ec, bytes) = if **e == Ty::Bool { ("uint8_t".to_string(), "((size_t)v->n + 7) / 8".to_string()) } else { let b = format!("(size_t)v->n * sizeof({ec})"); (ec, b) };
                let e = tag(e);
                size += &format!(" s = 8 + (({bytes} + 7) & ~(size_t)7);{}", if flat { String::new() } else { format!(" for (int64_t i = 0; i < v->n && s < most; i++) s += size_{e}(&v->p[i], LESS(most, s));") });
                mv += &format!(" *(int64_t *)(void *)*at = v->n; {ec} *p = ({ec} *)(void *)(*at + 8); if (v->n) memcpy(p, v->p, {bytes}); v->p = p; v->cap = v->n; *at += 8 + (({bytes} + 7) & ~(size_t)7);{}", if flat { String::new() } else { format!(" for (int64_t i = 0; i < v->n; i++) move_{e}(&v->p[i], at);") });
            }
            Ty::Map(k, x) => {
                let (v0, zsize, zmove) = if self.c.winds(t) { let x = cty(x); ("(*v->z)", format!(" if (v->zero) s += (sizeof({x}) + 7) & ~(size_t)7;"), format!(" if (v->zero) {{ {x} *z = ({x} *)(void *)*at; *z = *v->z; v->z = z; *at += (sizeof({x}) + 7) & ~(size_t)7; }}")) } else { ("v->v0", String::new(), String::new()) };
                let (fk, fx) = (self.flat(k), self.flat(x));
                if !fk { self.mover(k) }
                if !fx { self.mover(x) }
                let (kn, xn) = (tag(k), tag(x));
                let sum = format!("{}{}", if fk { String::new() } else { format!("s += size_{kn}(&v->s[i].k, LESS(most, s)); ") }, if fx { String::new() } else { format!("s += size_{xn}(&v->s[i].v, LESS(most, s)); ") });
                let each = format!("{}{}", if fk { String::new() } else { format!("move_{kn}(&p[i].k, at); ") }, if fx { String::new() } else { format!("move_{xn}(&p[i].v, at); ") });
                let free = if **k == Ty::Str { "FREE_STR" } else { "FREE_INT" };
                size += &format!(" s = ((size_t)v->cap * sizeof *v->s + 7) & ~(size_t)7; for (int64_t i = 0; i < v->cap && s < most; i++) if (!{free}(v->s[i].k)) {{ {sum} }}{}", if fx { String::new() } else { format!(" if (v->zero) s += size_{xn}(&{v0}, LESS(most, s));") });
                mv += &format!(" {n}_slot *p = ({n}_slot *)(void *)*at; memcpy(p, v->s, (size_t)v->cap * sizeof *p); v->s = p; *at += ((size_t)v->cap * sizeof *p + 7) & ~(size_t)7; for (int64_t i = 0; i < v->cap; i++) if (!{free}(p[i].k)) {{ {each} }}{}", if fx { String::new() } else { format!(" if (v->zero) move_{xn}(&{v0}, at);") });
                size += &zsize; if !zmove.is_empty() { mv = mv.replacen(" if (v->zero) ", &format!("{zmove} if (v->zero) "), 1) }
            }
            Ty::Opt(e) => parts.push(("if (v->some) ".into(), "v->v".into(), (**e).clone())),
            Ty::Rec(i) => for f in &self.c.recs[*i].fields { parts.push((String::new(), format!("v->f_{}", cid(&f.name)), f.ty.clone())) },
            Ty::Enum(i) => for (k, w) in self.c.enums[*i].variants.iter().enumerate() { for (j, f) in w.fields.iter().enumerate() {
                if self.c.boxed(*i, &f.ty) {
                    self.mover(&f.ty);
                    let (b, bt) = (tag(&f.ty), cty(&f.ty));
                    write!(size, " if (v->tag == {k}) s += ((sizeof({bt}) + 7) & ~(size_t)7) + size_{b}(v->u.v{k}.a{j}, LESS(most, s));").unwrap();
                    write!(mv, " if (v->tag == {k}) {{ {bt} *p = ({bt} *)(void *)*at; *p = *v->u.v{k}.a{j}; v->u.v{k}.a{j} = p; *at += (sizeof({bt}) + 7) & ~(size_t)7; move_{b}(p, at); }}").unwrap();
                } else { parts.push((format!("if (v->tag == {k}) "), format!("v->u.v{k}.a{j}"), f.ty.clone())) }
            } },
            _ => {}
        }
        for (g, at, t) in parts {
            if self.flat(&t) { continue }
            self.mover(&t);
            let n = tag(&t);
            write!(size, " {g}s += size_{n}(&{at}, LESS(most, s));").unwrap();
            write!(mv, " {g}move_{n}(&{at}, at);").unwrap();
        }
        self.helpers += &format!("static size_t size_{n}(const {ct} *v, size_t most) {{ {size} return s; }}\nstatic void move_{n}({ct} *v, char **at) {{ {mv} }}\n");
    }
    /// The function of a rule is needed before the others are.
    fn ask(&mut self, rule: usize, ct: &str) {
        if self.made.insert(format!("ask {rule}")) { self.helpers += &format!("static bool fn{rule}(Ctx *c, {ct} v0);\n") }
    }
    /// `bool same_T(const T *, const T *)`
    fn same(&mut self, t: &Ty) -> String {
        let t = &t.plain();
        let (n, ct) = (tag(t), self.need(t));
        if !self.made.insert(format!("same {n}")) { return format!("same_{n}") }
        self.helpers += &format!("static bool same_{n}(const {ct} *a, const {ct} *b);\n");
        let body = match t {
            Ty::Str | Ty::Bytes => "return str_eq(*a, *b);".to_string(),
            Ty::Dec => "return dec_cmp(*a, *b) == 0;".to_string(),
            Ty::Map(k, x) => {
                let (f, l) = (self.same(x), self.need(t));
                let free = if **k == Ty::Str { "FREE_STR" } else { "FREE_INT" };
                let (p, q, x) = if self.c.winds(t) { ("*a->z", "*b->z", cty(x)) } else { ("a->v0", "b->v0", "__typeof__(a->v0)".into()) };
                format!("if (a->n != b->n || a->zero != b->zero || (a->zero && !{f}(&{p}, &{q}))) return false; for (int64_t i = 0; i < a->cap; i++) if (!{free}(a->s[i].k)) {{ const {x} *o = {l}_at(b, a->s[i].k); if (!o || !{f}(&a->s[i].v, o)) return false; }} return true;")
            }
            Ty::Json => "return json_same(*a, *b);".to_string(),
            Ty::Opt(e) => { let f = self.same(e); format!("return a->some == b->some && (!a->some || {f}(&a->v, &b->v));") }
            Ty::List(e) if **e == Ty::Bool => "if (a->n != b->n) return false; for (int64_t i = 0; i < a->n; i++) if (bit_at(a->p, i) != bit_at(b->p, i)) return false; return true;".into(),
            Ty::List(e) => { let f = self.same(e); format!("if (a->n != b->n) return false; for (int64_t i = 0; i < a->n; i++) if (!{f}(&a->p[i], &b->p[i])) return false; return true;") }
            Ty::Rec(i) => {
                let mut f = self.c.recs[*i].fields.clone();
                // What is quick to look at comes first.
                f.sort_by_key(|f| (!self.flat(&f.ty), matches!(f.ty, Ty::List(_))));
                let all: Vec<String> = f.iter().map(|f| { let g = self.same(&f.ty); format!("{g}(&a->f_{0}, &b->f_{0})", cid(&f.name)) }).collect();
                format!("(void)a; (void)b; return {};", if all.is_empty() { "true".into() } else { all.join(" && ") })
            }
            Ty::Enum(i) => {
                let mut s = "if (a->tag != b->tag) return false; switch (a->tag) {".to_string();
                for (k, w) in self.c.enums[*i].variants.clone().iter().enumerate() {
                    if w.fields.is_empty() { continue }
                    let all: Vec<String> = w.fields.iter().enumerate().map(|(j, f)| { let (g, x, y) = (self.same(&f.ty), self.part(*i, k, j, "(*a)"), self.part(*i, k, j, "(*b)")); format!("{g}(&{x}, &{y})") }).collect();
                    write!(s, " case {k}: return {};", all.join(" && ")).unwrap();
                }
                s + " default: return true; }"
            }
            _ => "return *a == *b;".into(),
        };
        self.helpers += &format!("static bool same_{n}(const {ct} *a, const {ct} *b) {{ {body} }}\n");
        format!("same_{n}")
    }
    fn clone(&mut self, t: &Ty, v: String) -> String {
        self.mover(t);
        let (n, ct, x) = (tag(t), cty(t), self.tmp());
        p!(self, "{ct} {x} = {v}; {{ char *at = alloc(c, size_{n}(&{x}, (size_t)-1)); move_{n}(&{x}, &at); }}");
        x
    }

    fn map_keys(&mut self, t: &Ty) -> String {
        let t = &t.plain();
        let Ty::Map(k, _) = t else { unreachable!() };
        let (n, kl, kt) = (self.need(t), self.new_list(k), self.need(k));
        if self.made.insert(format!("keys {n}")) {
            let (free, cmp) = if **k == Ty::Str { ("FREE_STR", "return str_cmp(x, y);") } else { ("FREE_INT", "return (x > y) - (x < y);") };
            let zero = if **k == Ty::Str { "(Str){\"\", 0}" } else { "0" };
            self.helpers += &format!("static int order_{n}(const void *a, const void *b) {{ {kt} x = *(const {kt} *)a, y = *(const {kt} *)b; {cmp} }}\nstatic {kl} keys_{n}(Ctx *c, const {n} *m) {{ {kl} l = new_{kl}(c, m->n + 1); if (m->zero) l.p[l.n++] = ({kt}){zero}; for (int64_t i = 0; i < m->cap; i++) if (!{free}(m->s[i].k)) l.p[l.n++] = m->s[i].k; TAKEN(l) = l.n; qsort(l.p, (size_t)l.n, sizeof *l.p, order_{n}); return l; }}\n");
        }
        format!("keys_{n}")
    }
    // ── functions
    fn sig(&mut self, i: usize) -> String {
        let f = self.c.funs[i].as_ref().unwrap();
        let ret = self.need(&f.ret);
        let mut s = format!("static {ret} fn{i}(Ctx *c");
        for (j, p) in f.params.iter().enumerate() {
            let t = self.need(&p.ty);
            if p.mutable { write!(s, ", {t} *restrict v{j}").unwrap() } else if self.wide(&p.ty) { write!(s, ", const {t} *v{j}").unwrap() } else { write!(s, ", {t} v{j}").unwrap() }
        }
        s + ")"
    }
    /// The function, or a version of it for numbers within bounds, where that saves checks.
    fn version(&mut self, i: usize, v: &[E]) -> String {
        let plain = format!("fn{i}");
        let Some(k) = bounds(self.c, i, v, &self.known) else { return plain };
        let c = self.c;
        let body = &c.funs[i].as_ref().unwrap().body;
        let mut own = self.fx[i].waits;
        walk_block(body, &mut |e| own |= matches!(e.k, K::Call(j, _) if i == j) || matches!(&e.k, K::Op(_, _, Some(_))), &mut |_| {});
        if own || proofs(c, i, body, &k, 0) <= proofs(c, i, body, &Known::new(), 0) { return plain }
        let mut at: Vec<_> = k.iter().collect();
        at.sort();
        let name = at.iter().fold(plain, |n, (j, r)| format!("{n}_{j}b{}", r.1.ilog2()));
        if self.made.insert(name.clone()) {
            let (steps, catch) = (std::mem::take(&mut self.steps), std::mem::take(&mut self.catch));
            let was = (std::mem::take(&mut self.out), std::mem::take(&mut self.ret), std::mem::take(&mut self.bound), std::mem::take(&mut self.started), std::mem::take(&mut self.ptr), self.f, self.in_turn, std::mem::replace(&mut self.known, k));
            self.function(i, &name);
            let text = std::mem::replace(&mut self.out, was.0);
            (self.ret, self.bound, self.started, self.ptr, self.f, self.in_turn, self.known) = (was.1, was.2, was.3, was.4, was.5, was.6, was.7);
            (self.steps, self.catch) = (steps, catch);
            self.each += &text;
        }
        name
    }
    /// A loop whose checks fall away when the numbers it starts with are small is there twice; one look before it says which.
    fn small(&mut self, v: usize, body: &[S]) -> Option<(i128, Vec<usize>)> {
        let (mut nodes, fixed, mut outer) = (0, std::cell::Cell::new(true), BTreeSet::new());
        let set = std::cell::RefCell::new(BTreeSet::from([v]));
        walk_block(body, &mut |e| {
            nodes += 1;
            match &e.k {
                K::Var(v) if e.t == Ty::Int => { outer.insert(*v); }
                K::Mut(a) => if let K::Var(v) = a.k { set.borrow_mut().insert(v); },
                K::Mesh(..) | K::Res(..) | K::Op(_, _, Some(_)) => fixed.set(false),
                K::Call(i, _) => fixed.set(fixed.get() && !self.fx[*i].waits),
                _ => {}
            }
        }, &mut |s| match s { S::For(..) | S::While(..) => fixed.set(false), S::Let(v, _) => { set.borrow_mut().insert(*v); } S::Assign(a, _) => if let K::Var(v) = a.k { set.borrow_mut().insert(v); }, _ => {} });
        if !fixed.get() || nodes > 300 { return None }
        let outer: Vec<usize> = outer.difference(&set.borrow()).copied().filter(|v| self.bound.contains(v)).collect();
        let (c, f) = (self.c, self.f);
        let count = |m: i128, only: &[usize]| {
            let mut k = self.known.clone();
            for v in only { let r = range(&k, &E { t: Ty::Int, k: K::Var(*v), line: 0 }); k.insert(*v, if m == 0 { r } else { (r.0.max(0), r.1.min(m)) }); }
            if m > 0 { k.insert(v, (0, m)); }
            proofs(c, f, body, &k, 0)
        };
        let (base, mut best) = (count(0, &outer), (0, 0));
        for m in [31, 20] { let n = count(1 << m, &outer); if n > best.0 { best = (n, 1i128 << m) } }
        if best.0 <= base { return None }
        // Only the numbers that matter are looked at.
        let mut need = outer.clone();
        for v in &outer { let less: Vec<usize> = need.iter().copied().filter(|x| x != v).collect(); if count(best.1, &less) == best.0 { need = less } }
        Some((best.1, need))
    }
    fn function(&mut self, i: usize, name: &str) {
        self.f = i;
        self.started.clear();
        let f = self.c.funs[i].as_ref().unwrap();
        self.bound = (0..f.params.len()).collect();
        self.ptr = (0..f.params.len()).filter(|j| f.params[*j].mutable || self.wide(&f.params[*j].ty)).map(|j| (j, false)).collect();
        self.in_turn = false;
        self.ret = vec![Ret::Fn(f.ret.clone())];
        let sig = self.sig(i).replacen(&format!(" fn{i}("), &format!(" {name}("), 1);
        // What `using` opened is given back however the function ends, so its body is a function of its own.
        let (mut opens, watches) = (false, std::cell::Cell::new(false));
        walk_block(&f.body, &mut |e| if matches!(e.k, K::Op("watch" | "with", ..)) { watches.set(true) }, &mut |s| opens |= matches!(s, S::Open(..)));
        opens |= watches.get();
        if opens {
            p!(self, "{};", sig.replacen(&format!(" {name}("), &format!(" {name}_in("), 1));
            let args: String = (0..f.params.len()).map(|j| format!(", v{j}")).collect();
            p!(self, "{sig} {{ Clean *was = c->clean; {} r = {name}_in(c{args}); clean_to(c, was); return r; }}", cty(&f.ret));
        }
        let sig = if opens { sig.replacen(&format!(" {name}("), &format!(" {name}_in("), 1) } else { sig };
        p!(self, "// {}\n{sig} {{", f.x.name);
        for j in 0..f.params.len() { p!(self, "(void)v{j};") }
        // A `mut` list that gets no longer, no shorter and no other memory here: only its elements change. The C compiler
        // can not see that through a pointer, and would read its length and its place again after each of them.
        for (j, p) in f.params.iter().enumerate() {
            if !p.mutable || !matches!(p.ty.bare(), Ty::List(_)) || f.x.yields { continue }
            let (all, fine) = (std::cell::Cell::new(0), std::cell::Cell::new(0));
            let is = |e: &E| matches!(e.k, K::Var(v) if v == j) as usize;
            walk_block(&f.body, &mut |e| {
                all.set(all.get() + is(e));
                if let K::Index(a, _) = &e.k { fine.set(fine.get() + is(a)) }
                if let K::Op("len", v, _) = &e.k { fine.set(fine.get() + is(&v[0])) }
            }, &mut |s| if let S::For(_, e, _) = s { fine.set(fine.get() + is(e)) });
            if all.get() == 0 || all.get() != fine.get() { continue }
            let t = self.need(&p.ty);
            p!(self, "{t} q{j} = *v{j};");
            // A loop over a length that the C compiler knows is better than one over any length.
            if let Some(n) = self.long.get(&(i, j)).copied().flatten() { p!(self, "q{j}.n = {n};") }
            self.ptr.insert(j, true);
        }
        // A value of a type with a rule is there only where the rule is true.
        for (j, p) in f.params.iter().enumerate() {
            let Ty::Own(i, b) = &p.ty else { continue };
            if p.mutable || !b.whole() { continue }
            let (l, w) = (self.c.limits(*i), whole(b));
            if l.min.is_none() && l.max.is_none() { continue }
            let (a, z) = self.known.get(&j).copied().unwrap_or(w);
            self.known.insert(j, (a.max(l.min.map_or(w.0, |v| v as i128)), z.min(l.max.map_or(w.1, |v| v as i128))));
        }
        self.block(&f.body);
        if f.ret == Ty::Unit { p!(self, "return 0;") } else { let t = self.need(&f.ret); p!(self, "NEVER({t});") }
        p!(self, "}}");
    }
    /// Leaves the function with an error on its way.
    fn leave(&self) -> String {
        if let Some((l, deep)) = self.catch.last() {
            let keep = self.steps.iter().find(|s| s.1 >= *deep).map_or(String::new(), |s| format!("step_keep(c, {}); ", s.0));
            return format!("{{ {keep}goto L{l}; }}");
        }
        let keep = self.keep_steps(true);
        match &self.ret[0] {
            Ret::Fn(t) => format!("{{ {keep}{} x_ = {{0}}; return x_; }}", cty(t)),
            _ => format!("{{ {keep}return; }}"),
        }
    }
    /// Before a loop is left from inside of it: what its turn made goes to the region outside.
    fn keep_steps(&self, all: bool) -> String {
        self.steps.iter().find(|s| all || s.1 >= self.ret.len()).map_or(String::new(), |s| format!("step_keep(c, {}); ", s.0))
    }
    /// Each turn waits for something and leaves nothing behind but numbers: its memory goes when it ends, so a loop
    /// that runs for a year needs no more than one turn does.
    fn stepped(&self, b: &[S], reads: bool) -> bool {
        let (mut waits, mut keeps) = (reads, false);
        let outer = |e: &E| { let mut e = e; while let K::Field(a, _) | K::Index(a, _) = &e.k { e = a } if let K::Var(v) = e.k { self.bound.contains(&v) } else { false } };
        let kept = std::cell::Cell::new(false);
        walk_block(b, &mut |e| match &e.k {
            K::Mesh(..) | K::Op("sleep" | "retry" | "at_once" | "yield" | "read", ..) => waits = true,
            K::Op("extern", v, _) if crate::fx::rt_waits(v) => waits = true,
            K::Call(i, _) => waits |= self.fx[*i].waits,
            K::Op("spawn" | "after" | "with" | "watch" | "clean" | "task_join", ..) => keeps = true,
            K::Op("push" | "map_set" | "sort_by", a, _) => keeps |= outer(&a[0]),
            K::Mut(a) => keeps |= !self.flat(&a.t) && outer(a),
            _ => {}
        }, &mut |s| if let S::Assign(a, e) = s { if !self.flat(&e.t) && outer(a) { kept.set(true) } });
        waits && !keeps && !kept.get() && !self.tasks(b)
    }
    /// The values from outside that each turn of a loop makes anew or longer. They are all that is left of a turn, so what
    /// else the turns made can go: now and then these move to a new place, and the old one is given back.
    fn carried(&self, b: &[S], reads: bool) -> Option<(bool, Vec<usize>)> {
        let (mut waits, mut keeps, mut makes) = (reads, false, self.closed_makes(b));
        let vars = std::cell::RefCell::new(vec![]);
        let add = |e: &E| {
            let mut e = e;
            while let K::Field(a, _) | K::Index(a, _) = &e.k { e = a }
            if let K::Var(v) = e.k { if self.bound.contains(&v) && !vars.borrow().contains(&v) { vars.borrow_mut().push(v) } }
        };
        walk_block(b, &mut |e| match &e.k {
            K::Mesh(_, _, a) => { waits = true; keeps |= self.streams(&e.t) || a.as_ref().is_some_and(|a| self.streams(&a.t)) }
            K::Op("sleep" | "retry" | "at_once" | "read", ..) => waits = true,
            K::Call(i, _) => waits |= self.fx[*i].waits,
            K::Op("extern", v, _) if crate::fx::rt_waits(v) => waits = true,
            K::Op("yield" | "stream" | "spawn" | "after" | "with" | "watch" | "clean" | "task_join" | "stream_stop" | "given", ..) => keeps = true,
            K::Op("push" | "map_set" | "sort_by", a, _) => { makes = true; add(&a[0]) }
            K::Mut(a) => if !self.flat(&a.t) { add(a) },
            _ => {}
        }, &mut |s| if let S::Assign(a, e) = s { if !self.flat(&e.t) { add(a) } });
        let vars = vars.into_inner();
        // A list whose place is held in a local of its own stays where it is.
        keeps |= vars.iter().any(|v| self.ptr.get(v) == Some(&true) || self.streams(&self.local(*v).ty));
        if keeps || !makes || vars.is_empty() || self.tasks(b) { return None }
        Some((waits, vars))
    }
    fn streams(&self, t: &Ty) -> bool {
        fn go(c: &Checker, t: &Ty, seen: &mut HashSet<(bool, usize)>) -> bool {
            match t {
                Ty::Task(..) | Ty::Stream(_) => true,
                Ty::List(t) | Ty::Opt(t) | Ty::Fall(t, _) | Ty::Own(_, t) => go(c, t, seen),
                Ty::Map(k, v) => go(c, k, seen) || go(c, v, seen),
                Ty::Rec(i) => seen.insert((false, *i)) && c.recs[*i].fields.iter().any(|f| go(c, &f.ty, seen)),
                Ty::Enum(i) => seen.insert((true, *i)) && c.enums[*i].variants.iter().any(|v| v.fields.iter().any(|f| go(c, &f.ty, seen))),
                _ => false,
            }
        }
        go(self.c, t, &mut HashSet::new())
    }
    /// A function that this calls can start a task that goes on.
    fn tasks(&self, b: &[S]) -> bool {
        let mut tasks = false;
        let (mut seen, mut next) = (HashSet::new(), vec![]);
        walk_block(b, &mut |e| if let K::Call(i, _) = e.k { next.push(i) }, &mut |_| {});
        while let Some(i) = next.pop() {
            if !seen.insert(i) { continue }
            walk_block(&self.c.funs[i].as_ref().unwrap().body, &mut |e| match &e.k { K::Call(i, _) => next.push(*i), K::Op("stream" | "spawn" | "after" | "with" | "watch", ..) => tasks = true, _ => {} }, &mut |_| {});
        }
        tasks
    }
    fn carry(&mut self, b: &[S], reads: bool) -> Option<Carry> {
        let (waits, vars) = self.carried(b, reads)?;
        let (mark, most) = (self.tmp(), self.tmp());
        // While a loop waits, others make things in the same region, so it has one of its own.
        let up = waits.then(|| self.tmp());
        if let Some(up) = &up { p!(self, "Region *{up} = c->rg; step(c, {up});"); self.steps.push((up.clone(), self.ret.len())); }
        p!(self, "Mark {mark} = *c->rg; size_t {most} = {mark}.got + {};", least(waits));
        let vars = vars.into_iter().map(|v| { let t = self.local(v).ty.clone(); self.mover(&t); (self.name(v), tag(&t.plain()), self.need(&t)) }).collect();
        Some(Carry { mark, most, up, vars })
    }
    /// The code that runs when there is much to give back. It works on copies: a local whose address is taken could not stay in a register.
    fn moves(&self, k: &Carry) -> [String; 4] {
        let each = |f: &dyn Fn(usize, &str, &str) -> String| k.vars.iter().enumerate().map(|(i, (v, t, _))| f(i, v, t)).collect::<String>();
        [
            k.vars.iter().enumerate().map(|(i, (v, _, ct))| format!("{ct} k{i} = {v}; ")).collect(),
            format!("size_t size = 0;{}", each(&|i, _, t| format!(" size += size_{t}(&k{i}, LESS(most, size));"))),
            each(&|i, _, t| format!("move_{t}(&k{i}, &at); ")),
            each(&|i, v, _| format!("{v} = k{i}; ")),
        ]
    }
    /// At the end of a turn.
    fn carry_on(&mut self, k: &Carry) {
        let [copy, size, moves, back] = self.moves(k);
        let (m, most, least) = (&k.mark, &k.most, least(k.up.is_some()));
        p!(self, "if (UNLIKELY(c->rg->got > {most})) {{ {copy}size_t made = c->rg->got - {m}.got, most = made / (made < CARRY * 64 ? 8 : 3); {size}");
        // A value that is there many times takes more room after the move. Then everything stays.
        p!(self, "if (size < most) {{ Region old; region_cut(c->rg, &{m}, &old); char *at = alloc(c, size); {moves}region_free(&old, &{m}); {back}made = size * 4; }}");
        p!(self, "{most} = c->rg->got + (made > {least} ? made : {least}); }}");
    }
    /// After the loop.
    fn carried_out(&mut self, k: Carry) {
        let Some(up) = &k.up else { return };
        self.steps.pop();
        let [copy, size, moves, back] = self.moves(&k);
        p!(self, "{{ {copy}size_t most = c->rg->got / 2; {size} if (size < most) {{ char *at = region_alloc({up}, size); {moves}step_end(c, {up}); {back}}} else step_keep(c, {up}); }}");
    }
    fn block(&mut self, b: &[S]) {
        let was = self.bound.clone();
        for i in 0..b.len() {
            self.start_early(&b[i..]);
            let numbers = match &b[i] { S::Let(_, e) | S::Assign(_, e) | S::Ex(e) => self.flat(&e.t) && e.t != Ty::Never, S::For(..) | S::While(..) => true, _ => false };
            if !self.in_turn && numbers && self.closed(&b[i..i + 1]) {
                let m = self.tmp();
                p!(self, "Mark {m} = *c->rg;");
                self.stmt(&b[i]);
                p!(self, "region_reset(c->rg, &{m});");
            } else { self.stmt(&b[i]) }
        }
        self.bound = was;
    }

    fn closed_makes(&self, b: &[S]) -> bool {
        let mut makes = false;
        walk_block(b, &mut |e| makes |= self.copies.contains(&(e as *const E as usize)) || match &e.k {
            K::Concat(_) | K::List(_) | K::Res(..) | K::Mesh(..) | K::Range(..) => true,
            K::Variant(v, _) => if let Ty::Enum(i) = e.t { self.c.enums[i].variants[*v].fields.iter().any(|f| self.c.boxed(i, &f.ty)) } else { false },
            K::Op(o, ..) => !matches!(*o, "number" | "sqrt" | "abs" | "min" | "max" | "wrap_add" | "wrap_mul" | "len" | "map_get" | "map_delete" | "or" | "print" | "now" | "random" | "map_new"),
            K::Call(i, _) => self.allocs[*i],
            _ => false,
        }, &mut |s| if let S::Throw(..) = s { });
        makes
    }
    /// It makes memory, and none of that can be seen after it: nothing from outside of it gets a part of a new value.
    fn closed(&self, b: &[S]) -> bool {
        let (mut makes, mut keeps, mut out) = (false, false, false);
        let outer = |e: &E| { let mut e = e; while let K::Field(a, _) | K::Index(a, _) = &e.k { e = a } if let K::Var(v) = e.k { self.bound.contains(&v) } else { false } };
        walk_block(b, &mut |e| match &e.k {
            K::Concat(_) | K::List(_) | K::Res(..) => makes = true,
            K::Variant(v, _) => if let Ty::Enum(i) = e.t { makes |= self.c.enums[i].variants[*v].fields.iter().any(|f| self.c.boxed(i, &f.ty)) },
            K::Op("push" | "map_set", a, _) => { makes = true; keeps |= outer(&a[0]) }
            K::Op("given" | "state" | "sort_by" | "map" | "at_once" | "filter" | "list" | "map_keys" | "join" | "lower" | "upper" | "split" | "replace" | "uuid" | "iso" | "fixed" | "to_json", ..) => makes = true,
            K::Mut(a) => keeps |= !self.flat(&a.t) && outer(a),
            K::Call(i, _) => { makes |= self.allocs[*i]; keeps |= self.fx[*i].waits }
            K::Op("extern", v, _) if crate::fx::rt_waits(v) => keeps = true,
            K::Mesh(..) | K::Op("stream" | "yield" | "read" | "spawn" | "after" | "with" | "watch" | "task_join" | "stream_stop" | "clean" | "sleep" | "retry", ..) => keeps = true,
            _ => {}
        }, &mut |s| match s {
            S::Assign(a, e) => out |= !self.flat(&e.t) && outer(a),
            _ => {}
        });
        makes && !keeps && !out
    }
    // ── calls that start before their turn
    fn remote_reads(&self, id: &str) -> bool {
        if let Some(n) = id.strip_prefix(&format!("{}::", self.c.space)) {
            return self.c.funs.iter().position(|f| f.as_ref().unwrap().x.mesh_name() == n).is_some_and(|i| self.fx[i].only_reads());
        }
        self.c.mesh.functions.get(id).is_some_and(|f| f.only_reads())
    }
    /// Its value is known now and to find it does nothing.
    fn ready(&self, e: &E, later: bool) -> bool {
        let mut ok = true;
        walk(e, &mut |x| match &x.k {
            K::Var(v) => ok &= self.bound.contains(v) && !(later && self.local(*v).mutable),
            K::Call(..) | K::Mesh(..) | K::Res(..) | K::Try(_) | K::Match(..) | K::Op("now" | "uuid" | "random" | "push" | "task_join" | "sleep", ..) => ok = false,
            K::Op(_, _, Some(_)) => ok = false,
            _ => {}
        }, &mut |_| {});
        ok
    }
    /// The calls of an expression that run whatever happens, in order.
    fn sure<'b>(&self, e: &'b E, out: &mut Vec<&'b E>) {
        match &e.k {
            K::Call(_, v) => { v.iter().for_each(|x| self.sure(x, out)); out.push(e) }
            K::Mesh(_, _, a) => { if let Some(a) = a { self.sure(a, out) } out.push(e) }
            K::Some(a) | K::Field(a, _) | K::Not(a) | K::Neg(a) | K::Try(a) | K::Match(a, _) | K::Bin("&&" | "||", a, _) => self.sure(a, out),
            K::Concat(v) | K::Variant(_, v) | K::List(v) | K::Res(_, _, v) | K::Op(_, v, _) => v.iter().for_each(|x| self.sure(x, out)),
            K::Rec(v) => v.iter().for_each(|x| self.sure(&x.1, out)),
            K::Index(a, b) | K::Bin(_, a, b) | K::Range(a, b) => { self.sure(a, out); self.sure(b, out) }
            _ => {}
        }
    }
    /// `execution { in_order }`: no call starts before its turn.
    fn in_order(&self) -> bool {
        self.c.funs[self.f].as_ref().unwrap().x.execution.iter().any(|l| l == "in_order")
    }
    fn start_early(&mut self, rest: &[S]) {
        if self.in_order() { return }
        let (mut found, mut beside) = (vec![], vec![]);
        for (j, s) in rest.iter().enumerate() {
            let e = match s {
                S::Let(_, e) | S::Open(_, e, _) | S::Ret(e) | S::Throw(_, e) | S::Ex(e) | S::Assign(_, e) | S::If(e, ..) | S::For(_, e, _) => e,
                _ => break,
            };
            let (mut changes, mut stops) = (false, false);
            {
                let mut look = |e: &E| {
                    let mut x = Fx::default();
                    of_expr(self.c, self.fx, e, &mut x);
                    changes |= !x.only_reads() || matches!(e.k, K::Op("push", ..));
                    // A call that can refuse is over before what comes after it starts.
                    if let K::Try(a) = &e.k { if let Ty::Fall(_, t) = &a.t { stops |= !t.is_empty() } }
                };
                walk(e, &mut look, &mut |_| {});
            }
            if let (true, S::Let(..) | S::Ex(_) | S::Assign(..) | S::Ret(_)) = (changes, s) { if j > 0 || changes { break } }
            let mut calls = vec![];
            self.sure(e, &mut calls);
            for m in calls {
                if let K::Call(i, v) = &m.k {
                    // A function of this worker that waits for others and changes nothing, on a stack of its own.
                    let f = &self.fx[*i];
                    if f.waits && f.only_reads() && !f.varies && !f.tied && !matches!(falls(&m.t).0, Ty::Unit | Ty::Never) && !self.streams(&m.t) && !self.beside.contains_key(&stands(m)) && v.iter().all(|a| !matches!(a.k, K::Mut(_)) && !self.streams(&a.t) && self.ready(a, j > 0)) { beside.push(m) }
                    continue;
                }
                let K::Mesh(n, id, a) = &m.k else { continue };
                if matches!(a.as_deref(), Some(E { t: Ty::Rec(i), .. }) if self.c.recs[*i].fields.iter().any(|f| matches!(f.ty, Ty::Stream(_)))) { continue }
                if self.started.contains_key(n) || !self.remote_reads(id) || !a.as_ref().is_none_or(|a| self.ready(a, j > 0)) { continue }
                found.push((*n, id.clone(), a.as_deref()));
            }
            let mut leaves = stops || changes || !matches!(s, S::Let(..) | S::Ex(_));
            let mut out = false;
            walk(e, &mut |x| leaves |= matches!(x.k, K::Match(..)) && x.t == Ty::Never, &mut |s| out |= matches!(s, S::Ret(_) | S::Throw(..) | S::Break | S::Continue));
            leaves |= out;
            if leaves { break }
        }
        if found.len() + beside.len() < 2 { return } // one alone starts in its own place
        self.early += (found.len() + beside.len()) as u32;
        for (n, id, a) in found {
            let at = self.begin(&id, a);
            self.started.insert(n, at);
        }
        if beside.is_empty() { return }
        let (mut jobs, name) = (vec![], self.tmp());
        for (i, e) in beside.into_iter().enumerate() {
            let (ret, falls) = falls(&e.t);
            let call = if falls { E { k: K::Try(Box::new(e.clone())), t: ret.clone(), line: e.line } } else { e.clone() };
            let (n, init) = self.closure(&Lam { params: vec![], body: vec![S::Ret(call)], ret: ret.clone() });
            p!(self, "{n}env {n}e = {init};");
            jobs.push(format!("{{{n}f, &{n}e, 0, 0}}"));
            self.beside.insert(stands(e), (format!("{n}e.out"), falls.then(|| format!("{name}[{i}]"))));
        }
        p!(self, "Job {name}[] = {{{}}}; together(c, {}, {name});", jobs.join(", "), jobs.len());
    }
    /// A function that the runtime starts, and that no one outside can call.
    fn own(&mut self, i: usize) { if self.made.insert(format!("own {i}")) { self.helpers += &format!("static const Function own{i};\n"); } }
    fn begin(&mut self, id: &str, a: Option<&E>) -> String {
        let (name, mut a, mut set, mut id) = (id, a, String::new(), format!("S({})", quote(id)));
        if let Some(E { k: K::Op("under", v, _), .. }) = a {
            a = Some(&v[0]).filter(|a| a.t != Ty::Unit);
            let x: Vec<Option<String>> = v[1..].iter().map(|x| if let K::None = x.k { None } else { Some(self.spill(x)) }).collect();
            let of = |i: usize| x[i].clone().unwrap_or("{0}".into());
            if let Some(Some(to)) = x.get(8) { id = to.clone() }
            let n = self.tmp();
            p!(self, "Under {n} = {{.metadata = {}, .space = {}, .queue = {}, .queued = {}, .timeout = {}, .alone = {}, .trace = {}, .bag = {}, .through = {}}};", of(0), of(1), of(2), x[2].is_some(), of(3), matches!(v[5].k, K::Bool(false)), of(5), of(6), of(7));
            set = format!("under = &{n}; ");
        }
        let v = a.map(|a| (self.spill(a), a.t.clone()));
        // The other worker reads a stream by its name, so it gets one before it goes there.
        if let Some((v, Ty::Rec(i))) = &v { for f in &self.c.recs[*i].fields { if let Ty::Stream(_) = f.ty { p!(self, "stream_share(c, {v}.f_{});", cid(&f.name)) } } }
        // Two that are the same at one moment have one answer.
        if set.is_empty() && self.c.mesh.functions.get(name).is_some_and(|f| f.only_reads() && f.alike) { set = "shared = true; ".into() }
        let (w, fr) = (self.tmp(), self.tmp());
        p!(self, "Pending {w}; {{ {set}size_t {fr} = call_begin(c, {id}, &{w});");
        match v {
            Some((v, t)) => { let e = self.enc(&t); p!(self, "{e}(&tx, &{v});") }
            None => p!(self, "put_lit(&tx, \"{{}}\");"),
        }
        p!(self, "call_end({fr}); }}");
        w
    }

    // ── statements
    fn stmt(&mut self, s: &S) {
        match s {
            S::Let(v, e) | S::Open(v, e, _) => {
                let l = self.local(*v).clone();
                let t = self.need(&l.ty);
                let x = self.ex(e);
                p!(self, "{t} v{v} = {x}; (void)v{v};");
                self.bound.insert(*v);
                let constant = !l.mutable;
                learn(&mut self.known, s, |_| constant);
                if let S::Open(_, _, close) = s { self.ex(close); }
            }
            S::Assign(a, e) if self.longer(a, e) => {
                let K::Concat(v) = &e.k else { unreachable!() };
                self.scratch(&v[1..]);
                let to = self.place(a);
                p!(self, "str_add(c, &{to}, scratch.p, scratch.n);");
            }
            S::Assign(a, e) => {
                let x = self.ex(e);
                if let (K::Index(l, i), Ty::Bool) = (&a.k, &a.t) {
                    let i = self.spill(i);
                    let l = self.place(l);
                    p!(self, "{}", put(&a.t, &l, &format!("idx(c, {i}, {l}.n, {})", a.line), &x));
                    return;
                }
                let to = self.place(a);
                p!(self, "{to} = {x};");
            }
            S::If(c, a, b) => {
                let c = self.ex(c);
                p!(self, "if ({c}) {{");
                self.block(a);
                if !b.is_empty() { p!(self, "}} else {{"); self.block(b); }
                p!(self, "}}");
            }
            S::For(_, _, b) | S::While(_, b) if !self.in_turn && self.step.is_none() && self.stepped(b, matches!(s, S::For(_, E { k: K::Op("read", ..), .. }, _))) => {
                let n = self.tmp();
                p!(self, "Region *{n} = c->rg;");
                self.step = Some(n.clone());
                self.stmt(s);
                p!(self, "step_end(c, {n});");
            }
            S::For(v, e, b) => {
                let step = self.step.take();
                if let (K::Op("read", o, _), Ty::Stream(t)) = (&e.k, &e.t) {
                    let (x, n, t) = (self.spill(&o[0]), self.tmp(), (**t).clone());
                    let ct = self.need(&t);
                    let get = if t == Ty::Str { format!("stream_text(c, {n}, &v{v})") } else { let (d, how) = (self.dec(&t), if self.can_be_bytes(&t) { "stream_mixed" } else { "stream_next" }); format!("{how}(c, {n}, (bool (*)(In *, void *)){d}, &v{v})") };
                    // The next element is made in the memory of its turn.
                    let begin = step.as_ref().map_or(String::new(), |r| format!("step(c, {r}); "));
                    p!(self, "Stream *{n} = {x};");
                    let carry = if step.is_none() { self.carry(b, true) } else { None };
                    if let Some(r) = &step { self.steps.push((r.clone(), self.ret.len())); }
                    self.looped(*v, b, None, carry.as_ref(), &format!("for (;;) {{ {begin}{ct} v{v}; if (!{get}) break; (void)v{v};"));
                    if step.is_some() { self.steps.pop(); }
                    if let Some(k) = carry { self.carried_out(k) }
                    p!(self, "stream_close(c, {n});");
                    return;
                }
                let carry = if let K::Range(a, z) = &e.k {
                    let (a, z) = (self.ex(a), self.ex(z));
                    let (i, end) = (self.tmp(), self.tmp());
                    let carry = if step.is_none() { self.carry(b, false) } else { None };
                    if let Some((m, need)) = self.small(*v, b) {
                        let (was, n) = (self.known.clone(), self.tmp());
                        let guard: String = need.iter().map(|v| format!(" && (uint64_t){} <= {m}", self.name(*v))).collect();
                        p!(self, "int64_t {n} = {a}, {end} = {z};\nif ((uint64_t){n} <= {m} && (uint64_t){end} <= {m}{guard}) {{");
                        for v in &need { let r = self.known.get(v).copied().unwrap_or((i128::MIN, i128::MAX)); self.known.insert(*v, (r.0.max(0), r.1.min(m))); }
                        self.known.insert(*v, (0, m));
                        self.looped(*v, b, step.clone(), carry.as_ref(), &format!("for (int64_t {i} = {n}; {i} < {end}; {i}++) {{ int64_t v{v} = {i}; (void)v{v};"));
                        self.known = was;
                        p!(self, "}} else {{");
                        self.looped(*v, b, step.clone(), carry.as_ref(), &format!("for (int64_t {i} = {n}; {i} < {end}; {i}++) {{ int64_t v{v} = {i}; (void)v{v};"));
                        p!(self, "}}");
                        if let Some(k) = carry { self.carried_out(k) }
                        return;
                    }
                    p!(self, "for (int64_t {i} = {a}, {end} = {z}; {i} < {end}; {i}++) {{ int64_t v{v} = {i}; (void)v{v};");
                    learn(&mut self.known, s, |_| true);
                    carry
                } else {
                    // The list as it is now: the loop can give it more elements, or the name another list.
                    let (x, t, l) = (self.ex(e), self.need(&e.t), self.tmp());
                    p!(self, "{t} {l} = {x};");
                    let i = self.tmp();
                    let t = cty(&self.local(*v).ty);
                    let carry = if step.is_none() { self.carry(b, false) } else { None };
                    p!(self, "for (int64_t {i} = 0; {i} < {l}.n; {i}++) {{ {t} v{v} = {}; (void)v{v};", at(&self.local(*v).ty, &l, &i));
                    carry
                };
                self.looped(*v, b, step, carry.as_ref(), "");
                if let Some(k) = carry { self.carried_out(k) }
            }
            S::While(c, b) => {
                let step = self.step.take();
                let turn = self.closed(b);
                let carry = if step.is_none() { self.carry(b, false) } else { None };
                p!(self, "for (;;) {{");
                if let Some(n) = &step { p!(self, "step(c, {n});"); self.steps.push((n.clone(), self.ret.len())); }
                let c = self.ex(c);
                p!(self, "if (!({c})) break;");
                self.turn(b, turn, carry.as_ref());
                if step.is_some() { self.steps.pop(); }
                p!(self, "}}");
                if let Some(k) = carry { self.carried_out(k) }
            }
            S::Break => p!(self, "break;"),
            S::Continue => p!(self, "continue;"),
            S::Ret(e) => {
                let x = self.ex(e);
                if e.t == Ty::Never { return }
                let to = self.ret.last().unwrap().clone();
                let keep = self.keep_steps(!matches!(to, Ret::To(..)));
                if !keep.is_empty() {
                    // The value is read before the region changes: an element of a list is there after it too.
                    p!(self, "{keep}");
                }
                match to {
                    Ret::Fn(_) => p!(self, "return {x};"),
                    Ret::To(v, l) => p!(self, "{v} = {x}; goto L{l};"),
                    Ret::Slot(v) if v.is_empty() => p!(self, "bit_put(env->out.p, i, {x}); return;"),
                    Ret::Slot(v) => p!(self, "{v} = {x}; return;"),
                }
            }
            S::Throw(AGAIN, e) => {
                let K::Var(v) = e.k else { unreachable!() };
                let (x, reply, throws) = self.failures[&v].clone();
                let l = self.leave();
                if !reply { if self.of_call.contains(&v) { p!(self, "if ({x} == -1) reply_fail(c, *(Reply *){x}v);") } p!(self, "c->err = {x}; c->errv = {x}v; {l}"); return }
                for (en, tags) in &throws {
                    let (f, t) = (self.typed_error(*en, tags), cty(&Ty::Enum(*en)));
                    let (m, said) = if self.c.enums[*en].foreign { ("m", format!("(({t}m *)e_)->said = {x}.msg; ")) } else { ("", String::new()) };
                    p!(self, "{{ {t} *e_ = alloc(c, sizeof({t}{m})); if ({f}(c, {x}, e_)) {{ {said} c->err = {}; c->errv = e_; {l} }} }}", en + 1);
                }
                p!(self, "reply_fail(c, {x});");
            }
            S::Throw(en, e) => {
                let x = self.spill(e);
                let (t, l) = (cty(&e.t), self.leave());
                let n = self.tmp();
                let m = if self.c.enums[*en].foreign { "m" } else { "" };
                p!(self, "{t} *{n} = alloc(c, sizeof({t}{m})); memset({n}, 0, sizeof({t}{m})); *{n} = {x}; c->err = {}; c->errv = {n}; {l}", en + 1);
            }
            S::Ex(e) => {
                let x = self.ex(e);
                if x != "0" { p!(self, "(void)({x});") }
            }
        }
    }
    fn units(&mut self, t: &Ty) {
        let t = &t.plain();
        let (Ty::Enum(i), n) = (t, self.need(t)) else { unreachable!() };
        if !self.made.insert(format!("units {n}")) { return }
        let v = &self.c.enums[*i].variants;
        let none: Vec<String> = v.iter().enumerate().filter(|v| v.1.fields.is_empty()).map(|v| format!("t == {}", v.0)).collect();
        self.helpers += &format!("static const {n} units_{n}[] = {{ {} }};\nstatic inline bool unit_{n}(int32_t t) {{ return {}; }}\n", (0..v.len()).map(|k| format!("{{.tag = {k}}}")).collect::<Vec<_>>().join(", "), if none.is_empty() { "false".into() } else { none.join(" || ") });
    }
    fn looped(&mut self, v: usize, b: &[S], step: Option<String>, carry: Option<&Carry>, head: &str) {
        p!(self, "{head}");
        if let Some(n) = &step { p!(self, "step(c, {n});"); self.steps.push((n.clone(), self.ret.len())); }
        let was = self.bound.clone();
        let turn = self.closed(b);
        self.bound.insert(v);
        self.turn(b, turn, carry);
        if step.is_some() { self.steps.pop(); }
        self.bound = was;
        p!(self, "}}");
    }
    fn turn(&mut self, b: &[S], closed: bool, carry: Option<&Carry>) {
        if let Some(k) = carry {
            self.turn_body(b);
            return self.carry_on(k);
        }
        if !closed { return self.block(b) }
        let was = std::mem::replace(&mut self.in_turn, true);
        let m = self.tmp();
        // `continue` leaves without giving back, so a label is the one way to the end.
        p!(self, "Mark {m} = *c->rg;");
        self.turn_body(b);
        p!(self, "region_reset(c->rg, &{m});");
        self.in_turn = was;
    }
    fn turn_body(&mut self, b: &[S]) {
        let at = self.out.len();
        self.block(b);
        self.n += 1;
        let l = self.n;
        let body = self.out.split_off(at);
        let own = own_continues(&body, l);
        self.out += &own;
        if own.contains(&format!("goto L{l};")) { p!(self, "L{l}:;") }
    }
    fn place(&mut self, e: &E) -> String {
        match &e.k {
            K::Var(v) => self.name(*v),
            K::Field(a, i) => { let a2 = self.place(a); let Ty::Rec(r) = a.t else { unreachable!() }; format!("{a2}.f_{}", cid(&self.c.recs[r].fields[*i].name)) }
            K::Index(a, i) => { let i2 = self.spill(i); let a = self.place(a); at(&e.t, &a, &format!("idx(c, {i2}, {a}.n, {})", e.line)) }
            _ => self.spill(e),
        }
    }

    // ── expressions: what has to happen goes to `out`, the C expression comes back
    fn spill(&mut self, e: &E) -> String {
        let x = self.ex(e);
        if simple(&x) && !x.as_bytes()[0].is_ascii_digit() && !matches!(&*x, "true" | "false") { return x }
        let (t, n) = (self.need(&e.t), self.tmp());
        p!(self, "{t} {n} = {x};");
        n
    }
    /// Writes the parts of a text one after the other to `scratch`.
    fn scratch(&mut self, v: &[E]) {
        let xs: Vec<(String, &E)> = v.iter().map(|a| (if let K::Str(_) = a.k { String::new() } else { self.spill(a) }, a)).collect();
        p!(self, "scratch.n = 0;");
        for (x, a) in xs {
            match (&a.k, &a.t) {
                (K::Str(s), _) => p!(self, "put_lit(&scratch, {});", quote(s)),
                (_, t) if *t.bare() == Ty::Str => p!(self, "put_raw(&scratch, {x}.p, (size_t){x}.n);"),
                // A name is a text, and a text in a text has no quotes.
                (_, t) if matches!(t.bare(), Ty::Enum(i) if self.c.enums[*i].variants.iter().all(|v| v.fields.is_empty())) => { let f = self.enc(t); p!(self, "{f}(&scratch, &{x}); unquote(&scratch);") }
                (_, Ty::Dec) => p!(self, "put_dec_raw(&scratch, {x});"),
                (_, t) => { let f = self.enc(t); p!(self, "{f}(&scratch, &{x});") }
            }
        }
    }
    /// `s = "${s}more"`: the text gets longer where it is.
    fn longer(&self, a: &E, e: &E) -> bool {
        fn same(a: &E, b: &E) -> bool { match (&a.k, &b.k) { (K::Var(a), K::Var(b)) => a == b, (K::Field(a, i), K::Field(b, j)) => i == j && same(a, b), _ => false } }
        let K::Concat(v) = &e.k else { return false };
        if v.len() < 2 || !matches!(v[0].t.bare(), Ty::Str) || !same(a, &v[0]) { return false }
        let changes = std::cell::Cell::new(false);
        for x in &v[1..] { walk(x, &mut |e| if let K::Mut(_) = e.k { changes.set(true) }, &mut |s| if let S::Assign(..) = s { changes.set(true) }) }
        !changes.get()
    }
    fn args(&mut self, i: usize, v: &[E]) -> String { self.args_of(i, v).iter().map(|a| format!(", {a}")).collect() }
    fn args_of(&mut self, i: usize, v: &[E]) -> Vec<String> {
        let f = self.c.funs[i].as_ref().unwrap();
        let root = |e: &E| { let mut e = e; while let K::Field(a, _) | K::Index(a, _) | K::Mut(a) = &e.k { e = a } if let K::Var(v) = e.k { Some(v) } else { None } };
        let mut changed: Vec<usize> = vec![];
        for a in v { walk(a, &mut |e| if let K::Mut(_) | K::Op("push" | "cut" | "sort_by" | "map_set" | "map_delete", ..) = &e.k { changed.extend(match &e.k { K::Op(_, a, _) => root(&a[0]), _ => root(e) }) }, &mut |_| {}) }
        // A local with elements somewhere in it, down to the element.
        fn element(e: &E) -> bool {
            let (mut e, mut any) = (e, false);
            loop { match &e.k { K::Field(a, _) => e = a, K::Index(a, _) => { any = true; e = a } K::Var(_) => return any, _ => return false } }
        }
        // What it gives back can not hold a list that it got.
        let closed = !self.lists(&f.ret) && f.throws.is_empty() && f.params.iter().all(|p| !p.mutable || !self.lists(&p.ty));
        let mut s = vec![];
        for (a, p) in v.iter().zip(&f.params) {
            let clash = root(a).is_some_and(|r| changed.contains(&r)) && !matches!(a.k, K::Mut(_));
            // An element of a list goes by its address, when nothing in the call can change the list.
            if self.wide(&p.ty) && !p.mutable && !clash && (closed || !self.lists(&p.ty)) && element(a) && !self.copies.contains(&(a as *const E as usize)) {
                let x = self.place(a);
                let (t, n) = (self.need(&a.t), self.tmp());
                p!(self, "const {t} *{n} = &{x};");
                s.push(n);
                continue;
            }
            let mut x = if matches!(a.k, K::Mut(_) | K::Int(_) | K::Float(_) | K::Bool(_) | K::Str(_)) { self.ex(a) } else { self.spill(a) };
            if clash || (matches!(root(a), Some(r) if self.local(r).mutable) && !p.mutable && !self.wide(&p.ty) && !self.lists(&p.ty)) {
                let (t, n) = (self.need(&a.t), self.tmp());
                p!(self, "{t} {n} = {x};");
                x = n;
            }
            s.push(format!("{}{x}", if self.wide(&p.ty) && !p.mutable { "&" } else { "" }));
        }
        s
    }
    /// All of them, so that a later one can not change what an earlier one saw.
    fn all(&mut self, v: &[E]) -> Vec<String> { self.all_of(&v.iter().collect::<Vec<_>>()) }
    fn all_of(&mut self, v: &[&E]) -> Vec<String> {
        v.iter().enumerate().map(|(i, e)| {
            if matches!(e.k, K::Int(_) | K::Float(_) | K::Bool(_) | K::Str(_)) { return self.ex(e) }
            let x = self.spill(e);
            if v[i + 1..].iter().any(|e| changes(e)) { self.now(&e.t, x) } else { x }
        }).collect()
    }
    fn now(&mut self, t: &Ty, x: String) -> String {
        let (t, n) = (self.need(t), self.tmp());
        p!(self, "{t} {n} = {x};");
        n
    }
    /// What this gives. Where something changes the list afterwards, a copy of it.
    fn ex(&mut self, e: &E) -> String {
        let x = self.value(e);
        if self.copies.contains(&(e as *const E as usize)) { self.clone(&e.t, x) } else { x }
    }
    fn value(&mut self, e: &E) -> String {
        match &e.k {
            K::Int(n) if e.t == Ty::U64 => format!("{}ULL", *n as u64),
            K::Int(n) if e.t == Ty::U32 => format!("{n}u"),
            K::Int(n) if e.t == Ty::U8 => format!("((uint8_t){n})"),
            K::Mut(a) => { let x = self.place(a); format!("&{x}") }
            K::Int(n) => if *n == i64::MIN { "INT64_MIN".into() } else { format!("{n}LL") },
            K::Float(n) => format!("{n:?}").replace("inf", "INFINITY").replace("NaN", "NAN"),
            K::Bool(b) => b.to_string(),
            K::Str(s) => format!("S({})", quote(s)),
            K::Unit => "0".into(),
            K::None => format!("({}){{0}}", self.need(&e.t)),
            K::Some(a) => { let x = self.spill(a); let t = self.need(&e.t); let n = self.tmp(); p!(self, "{t} {n} = {{true, {x}}};"); n }
            K::Var(v) => self.name(*v),
            K::Concat(v) => {
                self.scratch(v);
                let n = self.tmp();
                p!(self, "Str {n} = str_of_buf(c, scratch.p, scratch.n);");
                n
            }
            K::Rec(f) => {
                let Ty::Rec(r) = e.t else { unreachable!() };
                let xs: Vec<&E> = f.iter().map(|f| &f.1).collect();
                let xs = self.all_of(&xs);
                let (t, n) = (self.need(&e.t), self.tmp());
                let init: Vec<String> = f.iter().zip(xs).map(|(f, x)| format!(".f_{} = {x}", cid(&self.c.recs[r].fields[f.0].name))).collect();
                p!(self, "{t} {n} = {{{}}};", init.join(", "));
                n
            }
            K::Variant(tag, v) => {
                let Ty::Enum(en) = e.t else { unreachable!() };
                for f in &self.c.enums[en].variants[*tag].fields { if let (true, Ty::Enum(_)) = (self.c.boxed(en, &f.ty), &f.ty) { self.units(&f.ty) } }
                let xs = self.all(v);
                let (t, n) = (self.need(&e.t), self.tmp());
                p!(self, "{t} {n}; {n}.tag = {tag};{}", xs.iter().enumerate().map(|(i, x)| {
                    let ft = &self.c.enums[en].variants[*tag].fields[i].ty;
                    if !self.c.boxed(en, ft) { return format!(" {n}.u.v{tag}.a{i} = {x};") }
                    // A variant without values is the same everywhere, so it needs no memory of its own.
                    let one = match ft { Ty::Enum(f) => self.c.enums[*f].variants.iter().any(|v| v.fields.is_empty()), _ => false };
                    let bt = cty(ft);
                    let new = format!("{{ {bt} *b = alloc(c, sizeof *b); *b = {x}; {n}.u.v{tag}.a{i} = b; }}");
                    if one { format!(" if (unit_{bt}({x}.tag)) {n}.u.v{tag}.a{i} = ({bt} *)&units_{bt}[{x}.tag]; else {new}") } else { format!(" {new}") }
                }).collect::<String>());
                n
            }
            K::List(v) => {
                let Ty::List(t) = &e.t else { unreachable!() };
                let xs = self.all(v);
                let (l, n) = (self.new_list(t), self.tmp());
                p!(self, "{l} {n} = new_{l}(c, {});", v.len().max(1));
                for (i, x) in xs.iter().enumerate() { p!(self, "{}", put(t, &n, &i.to_string(), x)) }
                p!(self, "{n}.n = TAKEN({n}) = {};", v.len());
                n
            }
            K::Field(a, i) => { let Ty::Rec(r) = a.t else { unreachable!() }; let x = if matches!(a.k, K::Index(..)) { self.ex(a) } else { self.spill(a) }; format!("{x}.f_{}", cid(&self.c.recs[r].fields[*i].name)) }
            K::Index(a, i) => { let a = self.spill(a); let i = self.ex(i); at(&e.t, &a, &format!("idx(c, {i}, {a}.n, {})", e.line)) }
            K::Not(a) => format!("!({})", self.ex(a)),
            K::Neg(a) => { let x = self.ex(a); if a.t == Ty::Float { format!("(-({x}))") } else { format!("i_sub(c, 0, {x}, {})", e.line) } }
            K::Bin(op @ ("&&" | "||"), a, b) => {
                let a = self.ex(a);
                let was = std::mem::take(&mut self.out);
                let b = self.ex(b);
                let inner = std::mem::replace(&mut self.out, was);
                if inner.is_empty() { return format!("({a} {op} {b})") }
                let n = self.tmp();
                p!(self, "bool {n} = {a}; if ({}{n}) {{ {inner} {n} = {b}; }}", if *op == "&&" { "" } else { "!" });
                n
            }
            K::Bin(op, a, b) => {
                let mut x = self.ex(a);
                if changes(b) { x = self.now(&a.t, x) }
                let y = self.ex(b);
                if proved(&self.known, op, a, b) { return if matches!(a.t, Ty::U8 | Ty::U32) { format!("(({})({x} {op} {y}))", cty(&a.t)) } else { format!("({x} {op} {y})") } }
                let pre = match a.t { Ty::U8 => "u8", Ty::U32 => "u32", Ty::U64 => "u64", _ => "i" };
                if matches!(*op, "&" | "|" | "^") { return format!("({x} {op} {y})") }
                if matches!(*op, "<<" | ">>") {
                    let (ct, bits) = (cty(&a.t), match a.t { Ty::U8 => 8, Ty::U32 => 32, _ => 64 });
                    let y = if within(range(&self.known, b), (0, bits - 1)) { y } else { format!("shift(c, {y}, {bits}, {})", e.line) };
                    return if *op == "<<" && a.t == Ty::Int { format!("(int64_t)((uint64_t){x} << {y})") } else { format!("(({ct})({x} {op} {y}))") };
                }
                if let (true, Some(w)) = (a.t.whole() && a.t != Ty::Int, match *op { "+" => Some("add"), "-" => Some("sub"), "*" => Some("mul"), "/" => Some("div"), "%" => Some("rem"), _ => None }) {
                    // The remainder and the quotient by a number that is there to read need no check.
                    if matches!(*op, "/" | "%") && matches!(b.k, K::Int(n) if n != 0) { return format!("((({}){x}) {op} {y})", cty(&a.t)) }
                    return format!("{pre}_{w}(c, {x}, {y}, {})", e.line);
                }
                let f = match (&a.t, *op) {
                    (Ty::Int, "+") => "i_add", (Ty::Int, "-") => "i_sub", (Ty::Int, "*") => "i_mul", (Ty::Int, "/") => "i_div", (Ty::Int, "%") => "i_rem",
                    (Ty::Str, "==") => return format!("str_eq({x}, {y})"),
                    (Ty::Str, "!=") => return format!("!str_eq({x}, {y})"),
                    (Ty::Str, _) => return format!("(str_cmp({x}, {y}) {op} 0)"),
                    (Ty::Enum(_), _) => { let (x, y) = (self.spill(a), self.spill(b)); return format!("({x}.tag {op} {y}.tag)") }
                    _ => return format!("({x} {op} {y})"),
                };
                format!("{f}(c, {x}, {y}, {})", e.line)
            }
            K::Call(..) if self.beside.contains_key(&stands(e)) => {
                let (v, err) = self.beside.remove(&stands(e)).unwrap();
                if let Some(x) = err { p!(self, "if (UNLIKELY({x}.err)) {{ c->err = {x}.err; c->errv = {x}.errv; }}"); }
                v
            }
            K::Call(i, v) => {
                let args = self.args(*i, v);
                let f = self.version(*i, v);
                if e.t == Ty::Unit { p!(self, "{f}(c{args});"); return "0".into() }
                let (t, n) = (self.need(&e.t), self.tmp());
                p!(self, "{t} {n} = {f}(c{args});");
                n
            }
            K::Try(a) => match &a.k {
                K::Mesh(..) => {
                    let r = self.reply(a);
                    let l = self.leave();
                    let Ty::Fall(_, throws) = &a.t else { unreachable!() };
                    p!(self, "if (UNLIKELY(!{r}.ok)) {{");
                    for (en, tags) in throws {
                        let f = self.typed_error(*en, tags);
                        let t = cty(&Ty::Enum(*en));
                        let (m, said) = if self.c.enums[*en].foreign { ("m", format!("(({t}m *)x)->said = {r}.msg; ")) } else { ("", String::new()) };
                        p!(self, "{t} *x = alloc(c, sizeof({t}{m})); if ({f}(c, {r}, x)) {{ {said} c->err = {}; c->errv = x; {l} }}", en + 1);
                    }
                    p!(self, "reply_fail(c, {r}); }}");
                    self.reply_value(&r, &e.t)
                }
                _ => { let x = self.ex(a); let l = self.leave(); p!(self, "if (UNLIKELY(c->err)) {l}"); x }
            },
            K::Mesh(..) => unreachable!("the checker lets a call out only through `?` and `?>`"),
            K::Range(a, b) => {
                let (a, b) = (self.spill(a), self.spill(b));
                let (l, n) = (self.new_list(&Ty::Int), self.tmp());
                p!(self, "int64_t {n}n = {b} > {a} ? i_sub(c, {b}, {a}, {}) : 0; {l} {n} = new_{l}(c, {n}n + 1); for (int64_t i = 0; i < {n}n; i++) {n}.p[i] = {a} + i; {n}.n = TAKEN({n}) = {n}n;", e.line);
                n
            }
            K::Res(op, r, v) => self.resource(op, *r, v, e),
            K::Match(a, arms) => self.matches(a, arms, e),
            K::Op(op, v, l) => self.op(op, v, l.as_ref(), e),
        }
    }
    fn reply(&mut self, m: &E) -> String {
        let K::Mesh(n, id, a) = &m.k else { unreachable!() };
        let w = match self.started.remove(n) { Some(w) => w, None => self.begin(id, a.as_deref()) };
        let r = self.tmp();
        p!(self, "Reply {r} = call_wait(c, {w});");
        r
    }
    fn reply_value(&mut self, r: &str, t: &Ty) -> String {
        if *t == Ty::Unit || *t == Ty::Never { return "0".into() }
        let (d, ct, n) = (self.dec(t), self.need(t), self.tmp());
        p!(self, "{ct} {n}; {{ In in = {{{r}.value.p, {r}.value.p + {r}.value.n, c->rg, NULL, 0}}; if (UNLIKELY(!{d}(&in, &{n}))) iii_fail(c, S(\"invalid_response\"), S(\"the answer does not have the type that its worker says\")); }}");
        n
    }
    /// The typed error that is in a failed reply, if there is one.
    fn typed_error(&mut self, en: usize, tags: &[usize]) -> String {
        let t = self.need(&Ty::Enum(en));
        let mut name = format!("error_{en}");
        for t in tags { write!(name, "_{t}").unwrap() }
        if !self.made.insert(name.clone()) { return name }
        let mut s = format!("static COLD bool {name}(Ctx *c, Reply r, {t} *v) {{ In in_ = {{r.details.p, r.details.p + r.details.n, c->rg, NULL, 0}}, *in = &in_; (void)in;\n");
        for k in tags {
            let w = self.c.enums[en].variants[*k].clone();
            let g: Vec<_> = w.fields.iter().enumerate().map(|(j, f)| (f.name.clone(), format!("v->u.v{k}.a{j}"), f.ty.clone())).collect();
            let d = if g.is_empty() { String::new() } else { self.dec_fields(&g) };
            writeln!(s, "  if (str_eq(r.code, S({}))) {{ v->tag = {k}; {d} return true; }}", quote(&w.code)).unwrap();
        }
        self.helpers += &(s + "  return false;\n}\n");
        name
    }
    /// Starts an observer of one call beside the rest, with the answer of the call.
    fn observer(&mut self, l: &Lam, x: &str) {
        let v = l.params[0];
        let t = self.need(&self.local(v).ty.clone());
        p!(self, "{{ {t} v{v} = {x}; (void)v{v};");
        self.bound.insert(v);
        let (f, init) = self.closure(&Lam { params: vec![], ..l.clone() });
        p!(self, "{f}env *{f}e = alloc(c, sizeof *{f}e); *{f}e = ({f}env){init}; task_quiet(task_start(c, {f}f, {f}e)); }}");
    }
    /// A call of an own function, with -1 as the error when a call in it failed.
    fn attempt(&mut self, i: usize, v: &[E], t: &Ty) -> String {
        let args = self.args_of(i, v);
        let f = self.c.funs[i].as_ref().unwrap();
        let (ct, n, unit) = (self.need(t), self.tmp(), matches!(f.ret, Ty::Unit | Ty::Never));
        if self.made.insert(format!("attempt {i}")) {
            let (mut env, mut give) = (format!("typedef struct {{ {ct} out;"), String::new());
            for (j, p) in f.params.iter().enumerate() {
                let t = self.need(&p.ty);
                write!(env, " {}{t} {}a{j};", if self.wide(&p.ty) && !p.mutable { "const " } else { "" }, if p.mutable || self.wide(&p.ty) { "*" } else { "" }).unwrap();
                write!(give, ", env->a{j}").unwrap();
            }
            let sig = self.sig(i);
            self.each += &format!("{env} }} attempt{i}env;\n{sig};\nstatic void attempt{i}f(Ctx *c, void *env_, int64_t i_) {{ attempt{i}env *env = env_; (void)i_; {}fn{i}(c{give}); }}\n", if unit { "(void)env; " } else { "env->out = " });
        }
        let init: String = args.iter().enumerate().map(|(j, a)| format!(", .a{j} = {a}")).collect();
        p!(self, "attempt{i}env {n}e = {{.out = {{0}}{init}}}; Reply {n}r; bool {n}k = attempt(c, attempt{i}f, &{n}e, &{n}r); {ct} {n}x = {n}e.out; int32_t {n} = {n}k ? c->err : -1; void *{n}v = {n}k ? c->errv : &{n}r; c->err = 0; (void){n}v; (void){n}x;");
        n
    }
    fn matches(&mut self, a: &E, arms: &[MArm], e: &E) -> String {
        // The observers of a call that is matched here start when it went well.
        let (mut a, mut seen) = (a, vec![]);
        if matches!(a.t, Ty::Fall(..)) { while let K::Op("after", v, Some(l)) = &a.k { seen.push(l.clone()); a = &v[0]; } }
        seen.reverse();
        let mut of_call = false;
        // What is matched: a value, or `ok` with a value, the error and the reply.
        let (x, ok, reply) = match (&a.t, &a.k) {
            (Ty::Fall(t, _), K::Mesh(..)) => {
                let r = self.reply(a);
                let (ct, n) = (self.need(t), self.tmp());
                p!(self, "{ct} {n}; memset(&{n}, 0, sizeof {n}); if ({r}.ok) {{");
                let v = self.reply_value(&r, t);
                p!(self, "{n} = {v};");
                for l in &seen { self.observer(l, &n); }
                p!(self, "}}");
                (n, format!("{r}.ok"), Some(r))
            }
            (Ty::Fall(t, _), K::Call(i, v)) if self.lets.contains(i) && !self.beside.contains_key(&stands(a)) => {
                let n = self.attempt(*i, v, t);
                if !seen.is_empty() { p!(self, "if (!{n}) {{"); for l in &seen { self.observer(l, &format!("{n}x")); } p!(self, "}}"); }
                of_call = true;
                (n.clone(), format!("!{n}"), None)
            }
            (Ty::Fall(t, _), _) => {
                let v = self.ex(a);
                let n = self.tmp();
                let ct = self.need(t);
                p!(self, "{ct} {n}x = {v}; int32_t {n} = c->err; void *{n}v = c->errv; c->err = 0; (void){n}v;");
                if !seen.is_empty() { p!(self, "if (!{n}) {{"); for l in &seen { self.observer(l, &format!("{n}x")); } p!(self, "}}"); }
                (n.clone(), format!("!{n}"), None)
            }
            _ => (self.spill(a), String::new(), None),
        };
        let gives = !matches!(e.t, Ty::Unit | Ty::Never);
        let (t, n) = (self.need(&e.t), self.tmp());
        self.n += 1;
        let label = self.n;
        if gives { p!(self, "{t} {n};") }
        let mut used = false;
        for m in arms {
            let (mut test, mut bind) = (vec![], String::new());
            match (&m.pat, &a.t) {
                (P::Ok(p), Ty::Fall(t, _)) => { test.push(ok.clone()); let v = if reply.is_some() { x.clone() } else { format!("{x}x") }; self.pat(p, &v, t, &mut test, &mut bind) }
                (P::Err(p), Ty::Fall(_, throws)) => {
                    let P::Variant(en, k, _) = **p else { unreachable!() };
                    let ct = self.need(&Ty::Enum(en));
                    let ev = self.tmp();
                    if let Some(r) = &reply {
                        let tags = &throws.iter().find(|t| t.0 == en).unwrap().1;
                        let f = self.typed_error(en, tags);
                        p!(self, "{ct} {ev}; {ev}.tag = -1; if (!{r}.ok && !{f}(c, {r}, &{ev})) {ev}.tag = -1;");
                        test.push(format!("!{r}.ok && {ev}.tag == {k}"));
                    } else {
                        p!(self, "{ct} {ev}; if ({x} == {}) {ev} = *({ct} *){x}v;", en + 1);
                        test.push(format!("{x} == {}", en + 1));
                    }
                    self.pat(p, &ev, &Ty::Enum(en), &mut test, &mut bind)
                }
                (P::Failure(b), Ty::Fall(_, throws)) => {
                    test.push(format!("!({ok})"));
                    if let Some(v) = b {
                        self.bound.insert(*v);
                        self.failures.insert(*v, (reply.clone().unwrap_or_else(|| x.clone()), reply.is_some(), throws.clone()));
                        let ft = self.need(&Ty::Rec(self.c.failure));
                        if let Some(r) = &reply { write!(bind, "{ft} v{v} = {{{r}.code, {r}.msg}}; ").unwrap() }
                        else {
                            write!(bind, "{ft} v{v} = {{0}}; ").unwrap();
                            if of_call { write!(bind, "if ({x} == -1) v{v} = ({ft}){{((Reply *){x}v)->code, ((Reply *){x}v)->msg}}; ").unwrap(); self.of_call.insert(*v); }
                            for (en, tags) in throws { for k in tags {
                                let w = self.c.enums[*en].variants[*k].clone();
                                let et = self.need(&Ty::Enum(*en));
                                let said = match w.says { None if self.c.enums[*en].foreign => format!("said_or((({et}m *){x}v)->said, S({}))", quote(&w.name)), None => format!("S({})", quote(&w.name)), Some(f) => format!("fn{f}(c{})", w.fields.iter().enumerate().map(|(j, x_)| format!(", {}(({et} *){x}v)->u.v{k}.a{j}", if self.wide(&x_.ty) { "&" } else { "" })).collect::<String>()) };
                                write!(bind, "if ({x} == {} && *(int32_t *){x}v == {k}) v{v} = ({ft}){{S({}), {said}}}; ", en + 1, quote(&w.code)).unwrap();
                            } }
                        }
                        write!(bind, "(void)v{v};").unwrap();
                    }
                }
                (p, t) => self.pat(p, &x, t, &mut test, &mut bind),
            }
            let test = if test.is_empty() { "1".into() } else { test.join(" && ") };
            p!(self, "if ({test}) {{ {bind}");
            if let Some(g) = &m.guard { let g = self.ex(g); p!(self, "if ({g}) {{") }
            // A label takes one way out, so what starts in an arm ends in it.
            self.block(&m.body);
            if let Some(v) = &m.value {
                let y = if gives { self.ex(v) } else { self.ex(v) };
                if gives && v.t != Ty::Never { p!(self, "{n} = {y};") } else if y != "0" { p!(self, "(void)({y});") }
            }
            if !diverges(&m.body) { p!(self, "goto L{label};"); used = true }
            p!(self, "{}}}", if m.guard.is_some() { "}" } else { "" });
        }
        match &reply {
            // Only failures without a type get here.
            Some(r) => p!(self, "reply_fail(c, {r});"),
            None if of_call => p!(self, "reply_fail(c, *(Reply *){x}v);"),
            None => p!(self, "__builtin_unreachable();"),
        }
        if used { p!(self, "L{label}:;") }
        if gives { n } else { "0".into() }
    }
    fn pat(&mut self, p: &P, x: &str, t: &Ty, test: &mut Vec<String>, bind: &mut String) {
        let t = &t.plain();
        match p {
            P::Any => {}
            P::Bind(v) => { self.bound.insert(*v); let t = self.need(t); write!(bind, "{t} v{v} = {x}; (void)v{v}; ").unwrap() }
            P::Int(n) => test.push(format!("{x} == {n}")),
            P::Bool(b) => test.push(format!("{x} == {b}")),
            P::Str(s) => test.push(format!("str_eq({x}, S({}))", quote(s))),
            P::None => test.push(format!("!{x}.some")),
            P::Some(q) => { test.push(format!("{x}.some")); let Ty::Opt(t) = t else { unreachable!() }; self.pat(q, &format!("{x}.v"), t, test, bind) }
            P::Variant(en, k, f) => {
                test.push(format!("{x}.tag == {k}"));
                for (j, q) in f { let t = self.c.enums[*en].variants[*k].fields[*j].ty.clone(); let at = self.part(*en, *k, *j, x); self.pat(q, &at, &t, test, bind) }
            }
            P::Record(r, f) => for (j, q) in f { let f = &self.c.recs[*r].fields[*j]; let (t, at) = (f.ty.clone(), format!("{x}.f_{}", cid(&f.name))); self.pat(q, &at, &t, test, bind) },
            _ => unreachable!(),
        }
    }
    fn resource(&mut self, op: &str, r: usize, v: &[E], e: &E) -> String {
        let n = self.resource_(op, r, v, e);
        if !self.c.resources[r].folder && !matches!(op, "set" | "delete" | "len") && !self.flat(&e.t) {
            self.mover(&e.t);
            let m = tag(&e.t);
            p!(self, "if (UNLIKELY(copies(c))) {{ char *rest = alloc(c, (size_t)size_{m}(&{n}, (size_t)-1)); move_{m}(&{n}, &rest); }}");
        }
        n
    }
    fn resource_(&mut self, op: &str, r: usize, v: &[E], e: &E) -> String {
        let res = self.c.resources[r].clone();
        let xs = self.all(v);
        let (t, n) = (self.need(&res.ty), self.tmp());
        let stays = res.env.is_some() || res.place.is_some();
        if res.folder {
            let dir = format!("folder{r}()");
            match op {
                "get" => {
                    let (d, o) = (self.dec(&res.ty), self.need(&e.t));
                    p!(self, "{o} {n}; {{ Str text; {n}.some = folder_get(c, {dir}, {}, &text); if ({n}.some) {{ In in = {{text.p, text.p + text.n, c->rg, NULL, 0}}; if (!{d}(&in, &{n}.v)) iii_fail(c, S(\"invalid_file\"), S(\"a file of the folder does not have the type of the resource\")); }} }}", xs[0]);
                    n
                }
                "set" => { let f = self.enc(&res.ty); p!(self, "{t} {n} = {}; scratch.n = 0; {f}(&scratch, &{n}); folder_set(c, {dir}, {}, (Str){{scratch.p, (int64_t)scratch.n}});", xs[1], xs[0]); "0".into() }
                "delete" => { p!(self, "bool {n} = folder_delete(c, {dir}, {});", xs[0]); n }
                _ => {
                    let (d, l) = (self.dec(&res.ty), self.new_list(&res.ty));
                    p!(self, "int64_t {n}n; Str *{n}k = folder_all(c, {dir}, &{n}n); {l} {n} = new_{l}(c, {n}n + 1); for (int64_t i = 0; i < {n}n; i++) {{ Str text; {t} v; if (!folder_get(c, {dir}, {n}k[i], &text)) continue; In in = {{text.p, text.p + text.n, c->rg, NULL, 0}}; if (!{d}(&in, &v)) iii_fail(c, S(\"invalid_file\"), S(\"a file of the folder does not have the type of the resource\")); push_{l}(c, &{n}, v); }}");
                    n
                }
            }
        } else {
            // In groups, the table is that of the group.
            let (tb, logged, xs) = if res.groups && op != "groups" {
                let g = self.tmp();
                p!(self, "Str {g}g = {}; Table *{g} = group_at(&table{r}, {g}g, {});", xs[0], op == "set");
                (g.clone(), format!("group_key(c, {g}g, {})", xs.get(1).cloned().unwrap_or_default()), xs[1..].to_vec())
            } else { (format!("(&table{r})"), xs.first().cloned().unwrap_or_default(), xs) };
            match op {
                "get" => { let o = self.need(&e.t); p!(self, "{o} {n}; {{ {t} *at = table_get({tb}, {}); {n}.some = at != NULL; if (at) {n}.v = *at; }}", xs[0]); n }
                "set" => {
                    let flat = self.flat(&res.ty);
                    if !flat { self.mover(&res.ty) }
                    let m = tag(&res.ty);
                    let note = if stays { let f = self.enc(&res.ty); format!(" scratch.n = 0; {f}(&scratch, &v); table_note(&table{r}, {logged}, &scratch);") } else { String::new() };
                    p!(self, "{{ {t} v = {};{note} {t} *at = malloc((sizeof(v) + 7 & ~(size_t)7){}); *at = v;{} table_set({tb}, {}, at); }}", xs[1],
                        if flat { String::new() } else { format!(" + size_{m}(&v, (size_t)-1)") },
                        if flat { String::new() } else { format!(" char *rest = (char *)at + ((sizeof(v) + 7) & ~(size_t)7); move_{m}(at, &rest);") }, xs[0]);
                    "0".into()
                }
                "delete" if stays => { p!(self, "Str {n}k = {}; bool {n} = table_drop({tb}, {n}k); if ({n}) table_note(&table{r}, {}, NULL);", xs[0], if res.groups { logged } else { format!("{n}k") }); if res.groups { p!(self, "group_tidy(&table{r}, {tb}g);") } n }
                "delete" => { p!(self, "bool {n} = table_delete({tb}, {});", xs[0]); if res.groups { p!(self, "group_tidy(&table{r}, {tb}g);") } n }
                "len" => format!("table_len({tb})"),
                "keys" | "groups" => { let l = self.new_list(&Ty::Str); let tb = if op == "groups" { format!("&table{r}") } else { tb }; p!(self, "int64_t {n}n; Entry **{n}e = table_all(c, {tb}, &{n}n); {l} {n} = new_{l}(c, {n}n + 1); for (int64_t i = 0; i < {n}n; i++) {n}.p[i] = {n}e[i]->key; {n}.n = TAKEN({n}) = {n}n;"); n }
                _ => { let l = self.new_list(&res.ty); p!(self, "int64_t {n}n; Entry **{n}e = table_all(c, {tb}, &{n}n); {l} {n} = new_{l}(c, {n}n + 1); for (int64_t i = 0; i < {n}n; i++) {} {n}.n = TAKEN({n}) = {n}n;", put(&res.ty, &n, "i", &format!("*({t} *){n}e[i]->value"))); n }
            }
        }
    }

    // ── lists, texts, options
    /// The body of a lambda in place: its value ends up in the variable that comes back.
    fn inline(&mut self, l: &Lam, args: &[String]) -> String {
        for (v, a) in l.params.iter().zip(args) {
            let t = self.need(&self.local(*v).ty.clone());
            p!(self, "{t} v{v} = {a}; (void)v{v};");
            self.bound.insert(*v);
        }
        if let [S::Ret(e)] = &l.body[..] { if e.t != Ty::Never { self.start_early(&l.body); return self.ex(e) } }
        let (t, n) = (self.need(&l.ret), self.tmp());
        self.n += 1;
        let (label, from) = (self.n, self.out.len());
        p!(self, "{t} {n} = {{0}}; (void){n};");
        self.ret.push(Ret::To(n.clone(), label));
        self.block(&l.body);
        self.ret.pop();
        if self.out[from.min(self.out.len())..].contains(&format!("goto L{label};")) { p!(self, "L{label}:;") }
        n
    }
    /// A function that takes functions, with its body here. Its errors are those of the call.
    fn apply(&mut self, l: &Lam, v: &[E], e: &E) -> String {
        let args: Vec<String> = self.all(v);
        let (fails, mut opens) = (matches!(e.t, Ty::Fall(..)), false);
        fn opened(b: &[S]) -> bool { b.iter().any(|s| match s { S::Open(..) => true, S::Ex(E { k: K::Op("watch" | "with", ..), .. }) => true, S::If(_, a, b) => opened(a) || opened(b), _ => false }) }
        opens |= opened(&l.body);
        if !fails && !opens { return self.inline(l, &args) }
        for (v, a) in l.params.iter().zip(&args) {
            let t = self.need(&self.local(*v).ty.clone());
            p!(self, "{t} v{v} = {a}; (void)v{v};");
            self.bound.insert(*v);
        }
        let (t, n) = (self.need(&l.ret), self.tmp());
        self.n += 1;
        let (label, from) = (self.n, self.out.len());
        p!(self, "{t} {n}; memset(&{n}, 0, sizeof {n}); (void){n};");
        if opens { p!(self, "Clean *{n}w = c->clean;") }
        self.ret.push(Ret::To(n.clone(), label));
        // Without errors of its own nothing leaves it so, and what it opened is given back on the one way out.
        self.catch.push((label, self.ret.len()));
        self.block(&l.body);
        self.catch.pop();
        self.ret.pop();
        if self.out[from.min(self.out.len())..].contains(&format!("goto L{label};")) { p!(self, "L{label}:;") }
        if opens { p!(self, "clean_to(c, {n}w);") }
        n
    }
    /// A lambda that calls the mesh, changes nothing, and so does not care about the order of its elements.
    fn at_once(&self, l: &Lam) -> bool {
        let (mut fx, mut ok) = (Fx::default(), true);
        let mut inner: HashSet<usize> = l.params.iter().copied().collect();
        walk_block(&l.body, &mut |_| {}, &mut |s| if let S::Let(v, _) = s { inner.insert(*v); });
        let root = |e: &E| { let mut e = e.clone(); while let K::Field(a, _) | K::Index(a, _) = e.k { e = *a } if let K::Var(v) = e.k { Some(v) } else { None } };
        let (mut a, mut b) = (true, true);
        walk_block(&l.body, &mut |e| { of_expr(self.c, self.fx, e, &mut fx); if let K::Op("push", v, _) = &e.k { a &= root(&v[0]).is_some_and(|v| inner.contains(&v)) } },
            &mut |s| if let S::Assign(to, _) = s { b &= root(to).is_some_and(|v| inner.contains(&v)) });
        ok &= a && b;
        ok && fx.waits && fx.only_reads() && !self.in_order()
    }
    /// A lambda as a C function, and `name` for the struct with what it takes from around it, by value. Its value goes to `out`, the first field.
    fn closure(&mut self, l: &Lam) -> (String, String) {
        let n = self.tmp();
        let mut free = BTreeSet::new();
        walk_block(&l.body, &mut |y| if let K::Var(v) = y.k { if self.bound.contains(&v) { free.insert(v); } }, &mut |_| {});
        for v in &l.params { free.remove(v); }
        let ot = self.need(&l.ret);
        let (mut env, mut load, mut init) = (format!("typedef struct {{ {ot} out;"), String::new(), String::new());
        for v in &free {
            let local = self.local(*v).clone();
            let t = self.need(&local.ty);
            write!(env, " {t} v{v};").unwrap();
            writeln!(load, "{t} v{v} = env->v{v}; (void)v{v};").unwrap();
            // What can still change around it is copied: the closure has it as it is now.
            let x = self.name(*v);
            let x = if (local.mutable || local.elements) && self.lists(&local.ty) { self.clone(&local.ty, x) } else { x };
            write!(init, ", .v{v} = {x}").unwrap();
        }
        let slot = if matches!(l.ret, Ty::Unit | Ty::Never) { "env->out".into() } else { "env->out".to_string() };
        let (steps, catch) = (std::mem::take(&mut self.steps), std::mem::take(&mut self.catch));
        let was = (std::mem::take(&mut self.out), std::mem::replace(&mut self.ret, vec![Ret::Slot(slot)]), self.bound.clone(), std::mem::take(&mut self.started), std::mem::take(&mut self.ptr), std::mem::replace(&mut self.in_turn, false));
        p!(self, "static void {n}f(Ctx *c, void *env_, int64_t i_) {{ {n}env *env = env_; (void)i_; (void)env; {load}");
        self.block(&l.body);
        p!(self, "}}");
        let body = std::mem::replace(&mut self.out, was.0);
        (self.ret, self.bound, self.started, self.ptr, self.in_turn) = (was.1, was.2, was.3, was.4, was.5);
        (self.steps, self.catch) = (steps, catch);
        self.each += &format!("{env} }} {n}env;\n{body}");
        (n, format!("{{.out = {{0}}{init}}}"))
    }
    fn map_at_once(&mut self, x: &str, from: &Ty, l: &Lam, e: &E) -> String {
        self.many += 1;
        let Ty::List(rt) = &e.t else { unreachable!() };
        let (lt, n) = (self.new_list(rt), self.tmp());
        // What the lambda takes from around it goes along by value.
        let mut free = BTreeSet::new();
        walk_block(&l.body, &mut |y| if let K::Var(v) = y.k { if self.bound.contains(&v) { free.insert(v); } }, &mut |_| {});
        for v in &l.params { free.remove(v); }
        let ft = self.need(from);
        let mut env = format!("typedef struct {{ {ft} in; {lt} out;");
        let mut load = String::new();
        for v in &free { let t = self.need(&self.local(*v).ty.clone()); write!(env, " {t} v{v};").unwrap(); writeln!(load, "{t} v{v} = env->v{v}; (void)v{v};").unwrap(); }
        let (steps, catch) = (std::mem::take(&mut self.steps), std::mem::take(&mut self.catch));
        let was = (std::mem::take(&mut self.out), std::mem::replace(&mut self.ret, vec![Ret::Slot(if **rt == Ty::Bool { String::new() } else { "env->out.p[i]".into() })]), self.bound.clone(), std::mem::take(&mut self.started), std::mem::take(&mut self.ptr));
        let pt = self.need(&self.local(l.params[0]).ty.clone());
        p!(self, "static void {n}f(Ctx *c, void *env_, int64_t i) {{ {n}env *env = env_; {load} {pt} v{0} = {1}; (void)v{0};", l.params[0], at(from, "env->in", "i"));
        self.bound.insert(l.params[0]);
        self.block(&l.body);
        p!(self, "}}");
        let body = std::mem::replace(&mut self.out, was.0);
        self.ret = was.1;
        self.bound = was.2;
        self.started = was.3;
        self.ptr = was.4;
        (self.steps, self.catch) = (steps, catch);
        self.each += &format!("{env} }} {n}env;\n{body}");
        let init: String = free.iter().map(|v| format!(", .v{v} = {}", self.name(*v))).collect();
        p!(self, "{n}env {n}e = {{.in = {x}, .out = new_{lt}(c, {x}.n + 1){init}}}; {n}e.out.n = TAKEN({n}e.out) = {x}.n; each(c, {x}.n, 256, {n}f, &{n}e); if (UNLIKELY(c->err)) {}", self.leave());
        format!("{n}e.out")
    }
    fn op(&mut self, op: &str, v: &[E], l: Option<&Lam>, e: &E) -> String {
        match op {
            "apply" => self.apply(l.unwrap(), v, e),
            "spawn" => {
                let (n, init) = self.closure(l.unwrap());
                if let Some(b) = v.first() { let b = self.spill(b); p!(self, "task_bag(c, {b});"); }
                p!(self, "{n}env *{n}e = alloc(c, sizeof *{n}e); *{n}e = ({n}env){init}; Task *{n} = task_start(c, {n}f, {n}e);");
                n
            }
            "given" => { let (t, f, n) = (self.need(&e.t), self.any(&e.t), self.tmp()); p!(self, "{t} {n}; {f}(c, &{n});"); n }
            "draw" => { let x = self.spill(&v[0]); format!("draw(c, {x})") }
            "rewind" => { for (i, r) in self.c.resources.iter().enumerate() { if !r.folder { p!(self, "{}(&table{i});", if r.groups { "groups_clear" } else { "table_clear" }) } } p!(self, "draw_again();"); "0".into() }
            "state" => {
                let n = self.tmp();
                p!(self, "Buf {n}b = {{0}};");
                for (i, r) in self.c.resources.iter().enumerate().filter(|r| !r.1.folder && !r.1.aside) {
                    if r.groups {
                        let (t, f) = (self.need(&r.ty), self.enc(&r.ty));
                        p!(self, "{{ int64_t m; Entry **g = table_said(c, &table{i}, &m); for (int64_t j = 0; j < m; j++) {{ int64_t n; Entry **l = table_said(c, g[j]->value, &n); for (int64_t i = 0; i < n; i++) {{ if ({n}b.n) put_lit(&{n}b, \", \"); put_raw(&{n}b, {}, {}); put_str(&{n}b, g[j]->key); put_c(&{n}b, ' '); put_str(&{n}b, l[i]->key); put_c(&{n}b, ' '); {f}(&{n}b, ({t} *)l[i]->value); }} }} }}", quote(&format!("{} ", r.name)), r.name.len() + 1);
                        continue;
                    }
                    let (t, f) = (self.need(&r.ty), self.enc(&r.ty));
                    p!(self, "{{ int64_t n; Entry **l = table_said(c, &table{i}, &n); for (int64_t i = 0; i < n; i++) {{ if ({n}b.n) put_lit(&{n}b, \", \"); put_raw(&{n}b, {}, {}); put_str(&{n}b, l[i]->key); put_c(&{n}b, ' '); {f}(&{n}b, ({t} *)l[i]->value); }} }}", quote(&format!("{} ", r.name)), r.name.len() + 1);
                }
                p!(self, "Str {n} = {n}b.n ? str_of_buf(c, {n}b.p, {n}b.n) : S(\"nothing\"); free({n}b.p);");
                n
            }
            "stream" => {
                let (n, init) = self.closure(l.unwrap());
                p!(self, "{n}env *{n}e = alloc(c, sizeof *{n}e); *{n}e = ({n}env){init}; Stream *{n} = stream_start(c, {n}f, {n}e); if (UNLIKELY(c->err)) {}", self.leave());
                n
            }
            "yield" => {
                let (x, d) = (self.spill(&v[0]), self.enc(&v[0].t));
                let n = self.tmp();
                p!(self, "{{ Buf *{n} = yield_begin(c); {d}({n}, &{x}); yield_end(c); }}");
                "0".into()
            }
            "after" => {
                let (x, whole, n) = (self.spill(&v[0]), self.need(&e.t), self.tmp());
                p!(self, "{whole} {n} = {x}; if (LIKELY(!c->err)) {{");
                self.observer(l.unwrap(), &n);
                p!(self, "}}");
                n
            }
            "watch" => {
                let l = l.unwrap();
                let (K::Str(id), v) = (&v[0].k, l.params[0]) else { unreachable!() };
                let ty = self.local(v).ty.clone();
                let (t, d) = (self.need(&ty), if ty == Ty::Unit { String::new() } else { self.dec(&ty) });
                p!(self, "{{ {t} v{v} = {{0}}; (void)v{v};");
                self.bound.insert(v);
                let (n, init) = self.closure(&Lam { params: vec![], ..l.clone() });
                let mut used = false;
                walk_block(&l.body, &mut |e| used |= matches!(e.k, K::Var(x) if x == v), &mut |_| {});
                let load = if used && ty != Ty::Unit { format!("return {d}(in, &(({n}env *)env)->v{v});") } else { "(void)env; return get_skip(in, NULL);".into() };
                write!(self.each, "static bool {n}load(In *in, void *env) {{ {load} }}\n").unwrap();
                p!(self, "{n}env *{n}e = alloc(c, sizeof *{n}e); *{n}e = ({n}env){init}; watch_start(c, {}, {n}f, {n}load, {n}e, sizeof *{n}e, NULL); }}", quote(id));
                "0".into()
            }
            "with" => {
                let l = l.unwrap();
                let (K::Str(id), K::List(places)) = (&v[0].k, &v[1].k) else { unreachable!() };
                p!(self, "{{");
                for v in &l.params { let t = self.need(&self.local(*v).ty.clone()); p!(self, "{t} v{v}; memset(&v{v}, 0, sizeof v{v});"); self.bound.insert(*v); }
                let (n, init) = self.closure(&Lam { params: vec![], ..l.clone() });
                let mut load = String::from("(void)env; return get_skip(in, NULL);");
                if let Ty::Rec(i) = &v[1].t {
                    let (rt, d) = (self.need(&v[1].t), self.dec(&v[1].t));
                    load = format!("{rt} r; if (!{d}(in, &r)) return false; {n}env *e = env; (void)e;");
                    for (v, at) in l.params.iter().zip(places) {
                        let K::Int(at) = at.k else { unreachable!() };
                        let mut used = false;
                        walk_block(&l.body, &mut |e| used |= matches!(e.k, K::Var(x) if x == *v), &mut |_| {});
                        if used { write!(load, " e->v{v} = r.f_{};", cid(&self.c.recs[*i].fields[at as usize].name)).unwrap(); }
                    }
                    load += " return true;";
                }
                let enc = if l.ret == Ty::Unit { "(void)env; put_lit(b, \"null\");".into() } else { let d = self.enc(&l.ret); format!("{d}(b, &(({n}env *)env)->out);") };
                write!(self.each, "static bool {n}load(In *in, void *env) {{ {load} }}\nstatic void {n}save(Buf *b, void *env) {{ {enc} }}\n").unwrap();
                p!(self, "{n}env *{n}e = alloc(c, sizeof *{n}e); *{n}e = ({n}env){init}; watch_start(c, {}, {n}f, {n}load, {n}e, sizeof *{n}e, {n}save); }}", quote(id));
                "0".into()
            }
            "clean" => {
                let (n, init) = self.closure(l.unwrap());
                p!(self, "{n}env *{n}e = alloc(c, sizeof *{n}e); *{n}e = ({n}env){init}; clean_later(c, {n}f, {n}e);");
                "0".into()
            }
            "retry" => {
                let times = self.spill(&v[0]);
                let (n, init) = self.closure(l.unwrap());
                p!(self, "{n}env {n}e = {init}; again_until(c, {times}, {n}f, &{n}e); if (UNLIKELY(c->err)) {}", self.leave());
                if e.t == Ty::Unit { "0".into() } else { format!("{n}e.out") }
            }
            "stream_stop" => { let x = self.ex(&v[0]); p!(self, "stream_stop(c, {x});"); return "0".into() }
            "task_join" => {
                let x = self.spill(&v[0]);
                let t = if let Ty::Fall(t, _) = &e.t { (**t).clone() } else { e.t.clone() };
                if t == Ty::Unit { p!(self, "task_join(c, {x});"); return "0".into() }
                let (t, n) = (self.need(&t), self.tmp());
                p!(self, "{t} {n} = *({t} *)task_join(c, {x});");
                n
            }
            "map" | "at_once" | "filter" | "any" | "all" | "fold" => {
                let l = l.unwrap();
                let waits = op == "at_once" && { let mut fx = Fx::default(); walk_block(&l.body, &mut |e| { of_expr(self.c, self.fx, e, &mut fx); }, &mut |_| {}); fx.waits };
                let op = if op == "at_once" { "map" } else { op };
                let x = self.spill(&v[0]);
                if waits || op == "map" && self.at_once(l) { return self.map_at_once(&x, &v[0].t, l, e) }
                let (t, n, i) = (self.need(&e.t), self.tmp(), self.tmp());
                match op {
                    "map" | "filter" => { let Ty::List(r) = &e.t else { unreachable!() }; let nl = self.new_list(r); p!(self, "{t} {n} = new_{nl}(c, {x}.n + 1);") }
                    "fold" => { let a = self.ex(&v[1]); p!(self, "{t} {n} = {a};") }
                    _ => p!(self, "bool {n} = {};", op == "all"),
                }
                let was = self.bound.clone();
                p!(self, "for (int64_t {i} = 0; {i} < {x}.n; {i}++) {{");
                let Ty::List(from) = &v[0].t else { unreachable!() };
                let el = at(from, &x, &i);
                let args = if op == "fold" { vec![n.clone(), el.clone()] } else { vec![el.clone()] };
                let y = self.inline(l, &args);
                match op {
                    "map" => { let Ty::List(r) = &e.t else { unreachable!() }; p!(self, "{} {n}.n++; }} TAKEN({n}) = {n}.n;", put(r, &n, &format!("{n}.n"), &y)) }
                    "filter" => p!(self, "if ({y}) {{ {} {n}.n++; }} }} TAKEN({n}) = {n}.n;", put(from, &n, &format!("{n}.n"), &el)),
                    "fold" => p!(self, "{n} = {y}; }}"),
                    "any" => p!(self, "if ({y}) {{ {n} = true; break; }} }}"),
                    _ => p!(self, "if (!({y})) {{ {n} = false; break; }} }}"),
                }
                self.bound = was;
                n
            }
            "push" => {
                let y = self.spill(&v[1]);
                let at = self.place(&v[0]);
                let Ty::List(t) = &v[0].t else { unreachable!() };
                let l = self.new_list(t);
                p!(self, "push_{l}(c, &{at}, {y});");
                "0".into()
            }
            "is_none" => { let x = self.spill(&v[0]); format!("(!{x}.some)") }
            "json_kind" => {
                let (of, maybe) = match &e.t { Ty::Opt(t) => ((**t).clone(), true), t => (t.clone(), false) };
                let Ty::Enum(i) = of else { unreachable!() };
                let vs = self.c.enums[i].variants.clone();
                let (x, t) = (self.spill(&v[0]), self.need(&of));
                let (l, m) = (self.dec(&vs[5].fields[0].ty), self.dec(&vs[6].fields[0].ty));
                if self.made.insert("json_kind".into()) {
                    self.helpers += &format!("static {t} json_kind(Ctx *c, Str s, bool deep) {{\n  {t} v; memset(&v, 0, sizeof v); In in_ = {{s.p, s.p + s.n, c->rg, NULL, 0}}, *in = &in_; ws(in); char h = in->p < in->e ? *in->p : 'n';\n  switch (h) {{\n  case 'n': return v; case 't': case 'f': v.tag = 1; v.u.v1.a0 = h == 't'; return v;\n  case '\"': v.tag = 4; if (deep) get_str(in, &v.u.v4.a0); return v;\n  case '[': v.tag = 5; if (deep && !{l}(in, &v.u.v5.a0)) break; return v;\n  case '{{': v.tag = 6; if (deep && !{m}(in, &v.u.v6.a0)) break; return v;\n  default: for (const char *p = in->p; p < in->e; p++) if (*p == '.' || *p == 'e' || *p == 'E') goto f;\n    v.tag = 2; if (get_int(in, &v.u.v2.a0)) return v;\n    in->p = s.p; in->why = NULL;\n    f: v.tag = 3; if (get_float(in, &v.u.v3.a0)) return v;\n  }}\n  iii_fail(c, S(\"trap\"), S(\"this JSON can not be read\")); return v;\n}}\n");
                }
                let K::Int(deep) = v[1].k else { unreachable!() };
                for (e, of) in v[2..].iter().zip([&x, &format!("{x}.v")]) { let K::Int(w) = e.k else { unreachable!() }; let t = self.need(&self.local(w as usize).ty.clone()); self.bound.insert(w as usize); p!(self, "{t} v{w} = {of}; (void)v{w};"); }
                let n = self.tmp();
                if maybe {
                    let o = self.need(&e.t);
                    p!(self, "{o} {n}; memset(&{n}, 0, sizeof {n}); if ({x}.some) {{ {n}.some = true; {n}.v = json_kind(c, {x}.v, true); }}");
                } else { p!(self, "{t} {n} = json_kind(c, {x}, {});", deep == 1); }
                n
            }
            "json_depth" => { let x = self.spill(&v[0]); format!("json_depth({x})") }
            "offer" => {
                let K::Int(i) = v[0].k else { unreachable!() };
                let (id, given, enc) = (self.spill(&v[1]), self.spill(&v[2]), self.enc(&v[2].t));
                let (about, meta) = (self.spill(&v[3]), self.spill(&v[4]));
                let Ty::Rec(r) = v[2].t else { unreachable!() };
                let have: Vec<String> = self.c.recs[r].fields.iter().map(|f| f.name.clone()).collect();
                let n = self.offers.iter().position(|o| o.0 == i as usize && o.1 == have).unwrap_or_else(|| { self.offers.push((i as usize, have)); self.offers.len() - 1 });
                if self.made.insert(format!("offer {n}")) { self.helpers += &format!("static const Function offer{n};\n"); }
                p!(self, "{{ Buf *b = offer_begin(); {enc}(b, &{given}); offer_end(c, &offer{n}, {id}, {about}, {meta}); }}");
                "0".into()
            }
            "apart" => {
                let K::Int(i) = v[0].k else { unreachable!() };
                let (given, enc) = (self.spill(&v[1]), self.enc(&v[1].t));
                let (meta, trace) = (self.spill(&v[2]), self.spill(&v[3]));
                self.own(i as usize);
                if let Some(b) = v.get(4) { let b = self.spill(b); p!(self, "task_bag(c, {b});"); }
                p!(self, "{{ Buf *b = offer_begin(); {enc}(b, &{given}); apart(c, &own{i}, {meta}, {trace}); }}");
                "0".into()
            }
            "observe" => {
                let K::Int(news) = &v[1].k else { unreachable!() };
                let other = match &v[0].k { K::Int(_) => None, _ => Some(self.spill(&v[0])) };
                let x: Vec<String> = v[2..].iter().map(|x| self.spill(x)).collect();
                let list = self.enc(&if let Ty::Opt(t) = &v[7].t { (**t).clone() } else { unreachable!() });
                let n = self.tmp();
                p!(self, "Buf {n} = {{0}}; if ({0}.some) {list}(&{n}, &{0}.v);", x[5]);
                if *news >= 0 { self.own(*news as usize) }
                let target = match (&v[0].k, other) { (K::Int(to), _) => format!("S({})", quote(&format!("{}::{}", self.c.space, self.c.funs[*to as usize].as_ref().unwrap().x.mesh_name()))), (_, o) => o.unwrap() };
                let or = |x: &str, other: &str| format!("({x}.some ? {x}.v : {other})");
                p!(self, "observe_start(c, {}, {}, {}, {}, {}, {}, {}, {n}, {}, {}, {}, {});", x[0], x[1], target, x[9], or(&x[2], "S(\"\")"), or(&x[3], "S(\"\")"), or(&x[4], "S(\"\")"), or(&x[6], "S(\"\")"), or(&x[7], "0"), or(&x[8], "0"), if *news >= 0 { format!("&own{news}") } else { "NULL".into() });
                "0".into()
            }
            "withdraw" => { let id = self.spill(&v[0]); format!("offer_over(c, {id})") }
            "emit" => {
                let K::Int(i) = v[0].k else { unreachable!() };
                let id = quote(&format!("{}::{}", self.c.space, self.c.funs[i as usize].as_ref().unwrap().x.mesh_name()));
                let (x, f) = (self.spill(&v[1]), self.enc(&v[1].t));
                let only = v.get(2).map(|o| self.spill(o)).map_or(String::new(), |o| format!("emit_only({o}); "));
                p!(self, "{{ static void *who; if (emit_heard(S({id}), &who)) {{ {only}size_t at = emit_begin(c, S({id})); {f}(&tx, &{x}); emit_end(at); }} }}");
                "0".into()
            }
            "same" => { let (x, y) = (self.spill(&v[0]), self.spill(&v[1])); let f = self.same(&v[0].t); format!("{f}(&{x}, &{y})") }
            "rule" | "rule_of" => {
                let K::Int(i) = v[1].k else { unreachable!() };
                let own = &self.c.owns[i as usize];
                let (rule, text) = own.rule.clone().unwrap();
                let (x, t, n) = (self.spill(&v[0]), self.need(&e.t), self.tmp());
                if op == "rule_of" { p!(self, "{t} {n} = {{.v = {x}}}; {n}.some = fn{rule}(c, {x});"); return n }
                p!(self, "{t} {n} = {x}; if (UNLIKELY(!fn{rule}(c, {n}))) iii_trap(c, {}, {});", quote(&format!("this is no {}: `{text}` is not true", own.name)), e.line);
                n
            }
            "map_new" => format!("({}){{0}}", self.need(&e.t)),
            "map_get" => {
                let m = self.spill(&v[0]);
                let k = self.spill(&v[1]);
                let (o, n, mt) = (self.need(&e.t), self.tmp(), tag(&v[0].t));
                let Ty::Opt(x) = &e.t else { unreachable!() };
                let xt = self.need(x);
                p!(self, "{o} {n}; {{ {xt} *at = {mt}_at(&{m}, {k}); {n}.some = at != NULL; if (at) {n}.v = *at; }}");
                n
            }
            "map_set" => {
                let (k, x) = (self.spill(&v[1]), self.spill(&v[2]));
                let (m, mt) = (self.place(&v[0]), tag(&v[0].t));
                let k = if v[1].t == Ty::Str { format!("({k}.p ? {k} : S(\"\"))") } else { k };
                p!(self, "{mt}_set(c->rg, &{m}, {k}, {x});");
                "0".into()
            }
            "map_delete" => {
                let k = self.spill(&v[1]);
                let (m, mt, n) = (self.place(&v[0]), tag(&v[0].t), self.tmp());
                p!(self, "bool {n} = {mt}_delete(&{m}, {k});");
                n
            }
            "map_has" => { let (m, k) = (self.spill(&v[0]), self.spill(&v[1])); format!("({}_at(&{m}, {k}) != NULL)", tag(&v[0].t)) }
            "re_is" | "re_find" | "re_all" => {
                let K::Str(p) = &v[1].k else { unreachable!() };
                let x = self.spill(&v[0]);
                let re = crate::re::read(p).unwrap_or_else(|_| unreachable!("the checker read it"));
                let name = match self.patterns.get(p) { Some(n) => n.clone(), None => { let n = format!("re{}", self.patterns.len()); self.helpers += &re.tables(p, &n); self.patterns.insert(p.clone(), n.clone()); n } };
                if op == "re_is" { return format!("re_is(c, &{name}, {x})") }
                let rt = match &e.t { Ty::Opt(t) | Ty::List(t) => (**t).clone(), _ => unreachable!() };
                let Ty::Rec(r) = rt else { unreachable!() };
                let (o, t, n) = (self.need(&e.t), self.need(&rt), self.tmp());
                // A group that took no part has no text.
                let part = |g: usize| format!("((Str){{{x}.p + m[{}], m[{}] - m[{}]}})", g * 2, g * 2 + 1, g * 2);
                let (mut groups, mut set) = (String::new(), format!("{{ const int64_t *m = {n}m + i * {}; memset(r, 0, sizeof *r); ", (re.groups.len() + 1) * 2));
                let fields = self.c.recs[r].fields.clone();
                for f in &fields {
                    let to = format!("r->f_{}", cid(&f.name));
                    match f.name.as_str() {
                        "text" => write!(set, "{to} = {}; ", part(0)).unwrap(),
                        "start" => write!(set, "{to} = m[0]; ").unwrap(),
                        "end" => write!(set, "{to} = m[1]; ").unwrap(),
                        "groups" => {
                            let Ty::List(gt) = &f.ty else { unreachable!() };
                            let l = self.new_list(gt);
                            write!(groups, "{to} = new_{l}(c, {}); {to}.n = TAKEN({to}) = {0};", re.groups.len()).unwrap();
                            for g in 0..re.groups.len() { write!(groups, " {to}.p[{g}].some = m[{}] >= 0; if (m[{0}] >= 0) {to}.p[{g}].v = {};", g * 2 + 2, part(g + 1)).unwrap() }
                        }
                        name => {
                            let g = re.groups.iter().position(|g| g.0.as_deref() == Some(name)).unwrap() + 1;
                            if matches!(f.ty, Ty::Opt(_)) { write!(set, "if (m[{}] >= 0) {{ {to}.some = true; {to}.v = {}; }} ", g * 2, part(g)).unwrap() } else { write!(set, "{to} = {}; ", part(g)).unwrap() }
                        }
                    }
                }
                let set = format!("{set}{groups} }}");
                if op == "re_find" {
                    p!(self, "{o} {n}; memset(&{n}, 0, sizeof {n}); {{ int64_t {n}n, i = 0, *{n}m = re_scan(c, &{name}, {x}, false, &{n}n); if ({n}n) {{ {n}.some = true; {t} *r = &{n}.v; {set} }} }}");
                } else {
                    let l = self.new_list(&rt);
                    p!(self, "int64_t {n}n, *{n}m = re_scan(c, &{name}, {x}, true, &{n}n); {o} {n} = new_{l}(c, {n}n + 1); {n}.n = TAKEN({n}) = {n}n; for (int64_t i = 0; i < {n}n; i++) {{ {t} *r = &{n}.p[i]; {set} }}");
                }
                n
            }
            "list_bytes" => { let x = self.spill(&v[0]); format!("((Str){{(const char *){x}.p, {x}.n}})") }
            "log" => { let x: Vec<String> = v[1..].iter().map(|x| if let K::None = x.k { "(Str){0}".into() } else { self.spill(x) }).collect(); let K::Int(n) = v[0].k else { unreachable!() }; p!(self, "log_say({n}, {}, {});", x[0], x[1]); "0".into() }
            "entry" => { let w = self.ex(&v[0]); format!("({{ Str w = {w}; env_or(\"III_CONFIG_NAME\", (const char *)w.p); }})") }
            "schema" => { let mut s = self.schema(&v[0].t); if let Some(o) = s.as_object_mut() { o.remove("required"); } let s = s.to_string(); format!("S({})", quote(&s)) }
            "observer" => { let (n, t) = (self.tmp(), self.need(&e.t)); p!(self, "{t} {n}; memset(&{n}, 0, sizeof {n}); {n}.some = call_observer(c, &{n}.v);"); n }
            "baggage" => { let (k, n, t) = (self.spill(&v[0]), self.tmp(), self.need(&e.t)); p!(self, "{t} {n}; memset(&{n}, 0, sizeof {n}); {n}.some = call_baggage(c, {k}, &{n}.v);"); n }
            "caller" | "metadata" => { self.asks = true; format!("call_{op}(c)") }
            "text_json" => {
                let (x, n, t) = (self.spill(&v[0]), self.tmp(), self.need(&e.t));
                p!(self, "{t} {n}; memset(&{n}, 0, sizeof {n}); {{ In in = {{{x}.p, {x}.p + {x}.n, c->rg, NULL, 0}}; {n}.some = get_whole(&in, &{n}.v); }}");
                n
            }
            "map_keys" => { let m = self.spill(&v[0]); let f = self.map_keys(&v[0].t); let (t, n) = (self.need(&e.t), self.tmp()); p!(self, "{t} {n} = {f}(c, &{m});"); n }
            "sort_by" => { self.sort(&v[0], l.unwrap()); "0".into() }
            "to_json" => {
                let x = self.spill(&v[0]);
                let (f, n) = (self.enc(&v[0].t), self.tmp());
                p!(self, "scratch.n = 0; {f}(&scratch, &{x}); Str {n} = str_of_buf(c, scratch.p, scratch.n);");
                n
            }
            "as_record" => {
                let x = self.spill(&v[0]);
                let (Ty::Rec(a), Ty::Rec(b)) = (&v[0].t, &e.t) else { unreachable!() };
                let init: Vec<String> = v[1..].iter().enumerate().map(|(i, k)| { let K::Int(k) = k.k else { unreachable!() }; format!(".f_{} = {x}.f_{}", cid(&self.c.recs[*b].fields[i].name), cid(&self.c.recs[*a].fields[k as usize].name)) }).collect();
                let (t, n) = (self.need(&e.t), self.tmp());
                p!(self, "{t} {n} = {{{}}};", init.join(", "));
                n
            }
            _ => {
                let xs: Vec<String> = v.iter().map(|a| self.spill(a)).collect();
                let n = self.tmp();
                match op {
                    "now" => p!(self, "int64_t {n} = now_ms();"),
                    "sleep" => { p!(self, "nap(c, {});", xs[0]); return "0".into() }
                    "iso" => p!(self, "Str {n} = time_text(c, {});", xs[0]),
                    "text_int" | "text_float" | "text_time" => { let t = self.need(&e.t); p!(self, "{t} {n}; {n}.some = {op}({}, &{n}.v);", xs[0]) }
                    "random" => p!(self, "double {n} = random_float();"),
                    "uuid" => p!(self, "Str {n} = uuid_text(c);"),
                    "number" => {
                        let (x, l) = (&xs[0], e.line);
                        let small = |t: &Ty| matches!(t, Ty::U8 | Ty::U32);
                        return match (&v[0].t, &e.t) {
                            (a, b) if a == b => x.clone(),
                            (_, Ty::Float) => format!("((double){x})"),
                            (Ty::Float, Ty::Int) => format!("f_to_i(c, {x}, {l})"),
                            (Ty::Float, t) => format!("to_{}(c, f_to_i(c, {x}, {l}), {l})", tag(t).to_lowercase()),
                            (a, Ty::Int | Ty::U64) if small(a) => format!("(({}){x})", cty(&e.t)),
                            (Ty::U8, Ty::U32) => format!("((uint32_t){x})"),
                            (Ty::U64, Ty::Int) => format!("u_to_i(c, {x}, {l})"),
                            (Ty::Int, t) => format!("to_{}(c, {x}, {l})", tag(t).to_lowercase()),
                            (_, t) => format!("u_to_{}(c, {x}, {l})", tag(t).to_lowercase()),
                        };
                    }
                    "dec_lit" => { let K::Str(s) = &v[0].k else { unreachable!() }; return format!("dec_lit(S({}))", quote(s)) }
                    "dec_int" => return format!("{}(c, {}, {})", if v[0].t == Ty::U64 { "dec_uint" } else { "dec_int" }, xs[0], e.line),
                    "dec_add" | "dec_sub" | "dec_mul" | "dec_div" => return format!("{op}(c, {}, {}, {})", xs[0], xs[1], e.line),
                    "dec_neg" => return format!("dec_neg(c, {}, {})", xs[0], e.line),
                    "dec_cmp" => return format!("((int64_t)dec_cmp({}, {}))", xs[0], xs[1]),
                    "cut" => { let at = self.place(&v[0]); p!(self, "if ({1} < 0) iii_trap(c, \"a list can not have this length\", {2}); if ({1} < {0}.n) {{ {0}.n = {1}; TAKEN({0}) = {1}; }}", at, xs[1], e.line); return "0".into() }
                    "json_misread" => {
                        let Ty::Opt(t) = &v[1].t else { unreachable!() };
                        let (t, o) = (t.clone(), self.need(&e.t));
                        let (d, ct) = (self.dec(&t), self.need(&t));
                        p!(self, "{o} {n}; memset(&{n}, 0, sizeof {n}); {{ {ct} is; In in = {{.p = {0}.p, .e = {0}.p + {0}.n, .rg = c->rg, .strict = true}}; {n}.some = !{d}(&in, &is); ws(&in); if (in.p != in.e) {n}.some = true; if ({n}.some) {{ const char *w = in.why ? in.why : \"this is not JSON\"; {n}.v = (Str){{w, (int64_t)strlen(w)}}; }} }}", xs[0]);
                    }
                    "json_read" => {
                        let Ty::Opt(t) = (match v.get(1) { Some(as_) => &as_.t, None => &e.t }) else { unreachable!() };
                        let (d, o) = (self.dec(t), self.need(&e.t));
                        p!(self, "{o} {n}; memset(&{n}, 0, sizeof {n}); {{ In in = {{{0}.p, {0}.p + {0}.n, c->rg, NULL, 0}}; {n}.some = {d}(&in, &{n}.v); ws(&in); if (in.p != in.e) {n}.some = false; }}", xs[0]);
                    }
                    "extern" => {
                        let K::Str(f) = &v[0].k else { unreachable!() };
                        let args: String = xs[1..].iter().map(|x| format!(", {x}")).collect();
                        // The program reads only the headers that it needs, so what it calls is said here.
                        let (ps, o): (Vec<String>, _) = (v[1..].iter().map(|a| self.need(&a.t)).collect(), if let Ty::Opt(t) = &e.t { Some(self.need(t)) } else { None });
                        let whole = self.need(&e.t);
                        if self.made.insert(format!("extern {f}")) { self.helpers += &format!("{} {f}(Ctx *c{}{}, int l);\n", if o.is_some() { "bool".into() } else { whole.clone() }, ps.iter().map(|p| format!(", {p}")).collect::<String>(), o.as_ref().map_or(String::new(), |o| format!(", {o} *out"))); }
                        if o.is_some() { p!(self, "{whole} {n}; {n}.some = {f}(c{args}, &{n}.v, {});", e.line) } else { return format!("{f}(c{args}, {})", e.line) }
                    }
                    "abs" => return format!("fabs({})", xs[0]),
                    "min" => return format!("({1} < {0} ? {1} : {0})", xs[0], xs[1]),
                    "max" => return format!("({1} > {0} ? {1} : {0})", xs[0], xs[1]),
                    "wrap_add" | "wrap_mul" => { let t = cty(&e.t); let o = if op == "wrap_add" { "+" } else { "*" }; return format!("(({t})((uint64_t){} {o} (uint64_t){}))", xs[0], xs[1]) }
                    "fixed" => p!(self, "Str {n} = fixed(c, {}, {});", xs[0], xs[1]),
                    "print" => { p!(self, "console((const char *){0}.p, (size_t){0}.n);{1}", xs[0], if v[0].t == Ty::Str { format!(" if (!{0}.n || {0}.p[{0}.n - 1] != '\\n') console(\"\\n\", 1);", xs[0]) } else { String::new() }); return "0".into() }
                    "fail" => { p!(self, "iii_fail(c, S(\"expect\"), {0});", xs[0]); return "0".into() }
                    "sqrt" => return format!("sqrt({})", xs[0]),
                    "len" => return format!("{}.n", xs[0]),
                    "lower" | "upper" => return format!("str_{op}(c, {})", xs[0]),
                    "trim" => return format!("str_trim({})", xs[0]),
                    "str_has" | "str_starts" => return format!("{op}({}, {})", xs[0], xs[1]),
                    "replace" => return format!("str_replace(c, {}, {}, {})", xs[0], xs[1], xs[2]),
                    "split" => {
                        let l = self.new_list(&Ty::Str);
                        p!(self, "int64_t {n}k = str_parts({0}, {1}); {l} {n} = new_{l}(c, {n}k + 1); {{ Str r = {0}; for (int64_t i = 0; i < {n}k; i++) {n}.p[i] = str_part(&r, {1}); }} {n}.n = TAKEN({n}) = {n}k;", xs[0], xs[1]);
                    }
                    "slice" => return format!("{}(c, {}, {}, {}, {})", if *v[0].t.bare() == Ty::Bytes { "bytes_slice" } else { "str_slice" }, xs[0], xs[1], xs[2], e.line),
                    "or" => return format!("({0}.some ? {0}.v : {1})", xs[0], xs[1]),
                    "has" => { let eq = if v[1].t == Ty::Str { format!("str_eq({}.p[i], {})", xs[0], xs[1]) } else if !(v[1].t.number() || v[1].t == Ty::Bool) { let f = self.same(&v[1].t); let y = self.spill(&v[1]); format!("{f}(&{}.p[i], &{y})", xs[0]) } else { format!("{} == {}", at(&v[1].t, &xs[0], "i"), xs[1]) }; p!(self, "bool {n} = false; for (int64_t i = 0; i < {}.n && !{n}; i++) {n} = {eq};", xs[0]) }
                    "first" => { let t = self.need(&e.t); p!(self, "{t} {n} = {{0}}; if ({0}.n) {{ {n}.some = true; {n}.v = {1}; }}", xs[0], { let Ty::List(t) = &v[0].t else { unreachable!() }; at(t, &xs[0], "0") }) }
                    "join" => p!(self, "scratch.n = 0; for (int64_t i = 0; i < {0}.n; i++) {{ if (i) put_raw(&scratch, {1}.p, (size_t){1}.n); put_raw(&scratch, {0}.p[i].p, (size_t){0}.p[i].n); }} Str {n} = str_of_buf(c, scratch.p, scratch.n);", xs[0], xs[1]),
                    "list" if v[1].t == Ty::Bool => { let l = self.new_list(&Ty::Bool); p!(self, "if ({0} < 0 || {0} > (1ll << 40)) iii_trap(c, \"a list can not have this length\", {2}); {l} {n} = new_{l}(c, {0} + 1); memset({n}.p, {1} ? 255 : 0, (size_t)({0} + 8) / 8); {n}.n = TAKEN({n}) = {0};", xs[0], xs[1], e.line) }
                    "list" => { let l = self.new_list(&v[1].t); p!(self, "if ({0} < 0 || {0} > (1ll << 40)) iii_trap(c, \"a list can not have this length\", {2}); {l} {n} = new_{l}(c, {0} + 1); for (int64_t i = 0; i < {0}; i++) {n}.p[i] = {1}; {n}.n = TAKEN({n}) = {0};", xs[0], xs[1], e.line) }
                    _ => unreachable!("{op}"),
                }
                n
            }
        }
    }

    fn sort(&mut self, list: &E, l: &Lam) {
        let Ty::List(t) = &list.t else { unreachable!() };
        let (et, n) = (self.need(t), self.tmp());
        let rt = self.need(&l.ret);
        let mut free = BTreeSet::new();
        walk_block(&l.body, &mut |y| if let K::Var(v) = y.k { if self.bound.contains(&v) { free.insert(v); } }, &mut |_| {});
        let (mut env, mut load) = (String::from("typedef struct { char none;"), String::new());
        for v in &free { let t = self.need(&self.local(*v).ty.clone()); write!(env, " {t} v{v};").unwrap(); writeln!(load, "{t} v{v} = env->v{v}; (void)v{v};").unwrap(); }
        let (steps, catch) = (std::mem::take(&mut self.steps), std::mem::take(&mut self.catch));
        let was = (std::mem::take(&mut self.out), std::mem::replace(&mut self.ret, vec![Ret::Fn(l.ret.clone())]), self.bound.clone(), std::mem::take(&mut self.started), std::mem::take(&mut self.ptr));
        p!(self, "static inline {rt} {n}key(Ctx *c, {n}env *env, {et} v{0}) {{ (void)env; {load}", l.params[0]);
        self.bound.insert(l.params[0]);
        self.block(&l.body);
        p!(self, "NEVER({rt}); }}");
        let body = std::mem::replace(&mut self.out, was.0);
        (self.steps, self.catch) = (steps, catch);
        (self.ret, self.bound, self.started, self.ptr) = (was.1, was.2, was.3, was.4);
        let keys: Vec<(String, Ty)> = match &l.ret { Ty::Rec(r) => self.c.recs[*r].fields.iter().map(|f| (format!(".f_{}", cid(&f.name)), f.ty.plain())).collect(), t => vec![(String::new(), t.clone())] };
        let numbers = keys.iter().all(|k| !matches!(k.1, Ty::Str | Ty::Dec));
        let (mut num, mut less) = (String::from("0"), String::new());
        for (j, (f, t)) in keys.iter().enumerate().rev() {
            let x = format!("k{f}");
            let as_u = match t { Ty::Int => format!("key_i({x})"), Ty::Float => format!("key_f({x})"), Ty::Str | Ty::Dec => "0".into(), _ => format!("(uint64_t){x}") };
            num = if j == keys.len() - 1 { as_u } else { format!("j == {j} ? {as_u} : {num}") };
        }
        for (f, t) in &keys {
            if *t == Ty::Str { write!(less, "{{ int o = str_cmp(x{f}, y{f}); if (o) return o < 0; }} ").unwrap() } else if *t == Ty::Dec { write!(less, "{{ int o = dec_cmp(x{f}, y{f}); if (o) return o < 0; }} ").unwrap() } else { write!(less, "if (x{f} != y{f}) return x{f} < y{f}; ").unwrap() }
        }
        self.each += &format!("{env} }} {n}env;\n{body}static inline uint64_t {n}num(Ctx *c, {n}env *env, {et} e, int j) {{ (void)j; {rt} k = {n}key(c, env, e); return {num}; }}\nstatic inline bool {n}less(Ctx *c, {n}env *env, {et} a, {et} b) {{ {rt} x = {n}key(c, env, a), y = {n}key(c, env, b); {less}return false; }}\n#define {n}K(e, j) {n}num(c, env, e, j)\n#define {n}L(a, b) {n}less(c, env, a, b)\nSORT({n}sort, {et}, {n}env, {}, {n}K, {n}L)\n", if numbers { keys.len() } else { 0 });
        let init: String = free.iter().map(|v| format!(", .v{v} = {}", self.name(*v))).collect();
        let at = self.place(list);
        p!(self, "{n}env {n}e = {{0{init}}}; {n}sort(c, {at}.p, {at}.n, &{n}e);");
    }
    // ── the program
    pub fn program(mut self) -> (String, Value, u32, u32, Vec<(String, Value)>, Value) {
        let c = self.c;
        let n = c.funs.len();
        self.allocs = vec![false; n];
        loop {
            let mut more = false;
            for i in 0..n {
                if self.allocs[i] { continue }
                self.f = i;
                self.bound = HashSet::new();
                self.allocs[i] = self.closed_makes(&c.funs[i].as_ref().unwrap().body);
                more |= self.allocs[i];
            }
            if !more { break }
        }
        for i in 0..n { self.known.clear(); self.function(i, &format!("fn{i}")) }
        let bodies = std::mem::take(&mut self.out);
        let protos: String = (0..n).map(|i| self.sig(i) + ";\n").collect();
        let mut tail = String::new();
        let mut entries = vec![];
        let mut table = String::new();
        let mut registered = 0;
        // Those that loop or call themselves, or what does.
        let (mut long, mut by): (Vec<bool>, Vec<Vec<usize>>) = (vec![false; n], vec![vec![]; n]);
        for (i, f) in c.funs.iter().enumerate() { if let Some(f) = f {
            let (mut apart, mut of, mut turns) = (false, vec![], false);
            walk_block(&f.body, &mut |e| match &e.k { K::Call(j, _) => { apart |= *j <= i; of.push(*j) } K::Op(_, _, l) => apart |= l.is_some(), _ => {} }, &mut |s| turns |= matches!(s, S::For(..) | S::While(..)));
            long[i] = apart || turns; for j in of { by[j].push(i) }
        } }
        let mut next: Vec<usize> = (0..n).filter(|i| long[*i]).collect();
        while let Some(j) = next.pop() { for i in &by[j] { if !long[*i] { long[*i] = true; next.push(*i) } } }
        let mut tasks = false;
        for f in c.funs.iter().flatten() { walk_block(&f.body, &mut |e| tasks |= matches!(e.k, K::Op("stream" | "spawn" | "after", ..)), &mut |_| {}); }
        for i in 0..n {
            let f = c.funs[i].as_ref().unwrap();
            let seen: Vec<_> = c.observes.iter().filter(|o| o.target == Err(i)).collect();
            let heard = !seen.is_empty() || c.heard.contains(&i);
            let offered = self.offers.iter().any(|o| o.0 == i);
            let own = c.apart.contains(&i) || c.hooks.iter().any(|h| h.2 == i);
            if !f.x.exported && !heard && !offered && !own { continue }
            let id = format!("{}::{}", c.space, f.x.mesh_name());
            let observer = !f.x.exported && heard;
            // What is observed comes in an envelope, and what this program or a caller of an offer sends does not.
            let both = observer && (offered || own);
            let pt = Ty::Rec(f.params_rec);
            // An observer gets an envelope; the answer that it observes is in `output`.
            let run = if both { "hear" } else { "run" };
            let whole = f.params.first().filter(|p| p.whole && f.params.len() == 1).map(|p| p.ty.clone());
            for envelope in if both { vec![true, false] } else { vec![observer] } {
            let input = if envelope { f.params.first().map(|p| p.ty.clone()) } else { None };
            write!(tail, "static void {}{i}(Ctx *c, Str data, Buf *out) {{\n", if envelope { run } else { "run" }).unwrap();
            let end = if tasks && self.fx[i].waits { " tasks_end(c);" } else { "" };
            let args: String = if envelope && whole.is_none() {
                let t = input.unwrap_or(Ty::Json);
                let (d, ct) = (self.dec(&t), self.need(&t));
                let from = if seen.iter().any(|o| o.capture.as_ref().is_some_and(|c| c.contains(&"error"))) { "error" } else { "output" };
                // Without parameters there is nothing to read.
                let blind = if f.params.is_empty() { "have = true; " } else { "" };
                write!(tail, "  {ct} a; bool have = false; Str k; In in = {{data.p, data.p + data.n, c->rg, NULL, 0}}; {blind}if (!have && take(&in, '{{')) do {{ if (!get_str(&in, &k) || !take(&in, ':')) break; if (str_eq(k, S(\"{from}\"))) {{ have = {d}(&in, &a); break; }} if (!get_skip(&in, NULL)) break; }} while (take(&in, ','));\n  if (!have && !str_has(data, S(\"\\\"activation_id\\\":\"))) {{ in = (In){{data.p, data.p + data.n, c->rg, NULL, 0}}; have = {d}(&in, &a); }}\n  if (!have) iii_fail(c, S(\"invalid_input\"), S(\"what is observed does not have the type that this observer takes\"));\n").unwrap();
                let mut all = if f.params.is_empty() { String::new() } else if self.wide(&f.params[0].ty) { ", &a".into() } else { ", a".into() };
                if let Some(p) = f.params.get(1) {
                    let (d, ct) = (self.dec(&p.ty), self.need(&p.ty));
                    write!(tail, "  {ct} b; in = (In){{data.p, data.p + data.n, c->rg, NULL, 0}}; if (!{d}(&in, &b)) iii_fail(c, S(\"invalid_input\"), S(\"the observed call does not have the input that its function takes\"));\n").unwrap();
                    all += if self.wide(&p.ty) { ", &b" } else { ", b" };
                }
                all
            } else if f.params.is_empty() {
                tail += "  (void)data;\n";
                String::new()
            } else {
                let pt = whole.as_ref().unwrap_or(&pt);
                let (d, ct) = (self.dec(pt), self.need(pt));
                match c.misread.get(&i) {
                    None => write!(tail, "  {ct} a; In in = {{data.p, data.p + data.n, c->rg, NULL, 0}}; if (UNLIKELY(!{d}(&in, &a))) {{ const char *w = in.why ? in.why : \"this is not JSON\"; iii_fail(c, S(\"invalid_input\"), (Str){{w, (int64_t)strlen(w)}}); }}\n").unwrap(),
                    Some(m) => {
                        let told = format!("fn{m}(c, (Str){{w, (int64_t)strlen(w)}});");
                        let told = match &c.funs[*m].as_ref().unwrap().ret { Ty::Unit | Ty::Never => told, t => { let (e, rt) = (self.enc(t), self.need(t)); format!("{rt} r = {told} if (LIKELY(!c->err)) {{ out->n = 0; {e}(out, &r); }}") } };
                        write!(tail, "  {ct} a; In in = {{.p = data.p, .e = data.p + data.n, .rg = c->rg, .strict = true}}; if (UNLIKELY(!{d}(&in, &a))) {{ const char *w = in.why ? in.why : \"this is not JSON\"; {told} return; }}\n").unwrap();
                    }
                }
                if whole.is_some() { if self.wide(pt) { ", &a".into() } else { ", a".into() } } else { f.params.iter().map(|p| format!(", {}a.f_{}", if self.wide(&p.ty) { "&" } else { "" }, cid(&p.name))).collect() }
            };
            let (e, rt) = (self.enc(&f.ret), self.need(&f.ret));
            let end = if let Ty::Stream(_) = f.ret { format!(" if (LIKELY(!c->err)) {{ stream_answer(c, r);{end} return; }}{end}") } else { end.to_string() };
            write!(tail, "  {rt} r = fn{i}(c{args});{end} if (LIKELY(!c->err)) {{ out->n = 0; {e}(out, &r); }}\n}}\n").unwrap();
            }
            if own {
                self.own(i);
                let id = format!("{}::{}", c.space, f.x.name.trim_matches(['(', ')']).replace(' ', "-"));
                writeln!(tail, "static const Function own{i} = {{.id = {}, .run = run{i}, .calls = true, .hidden = {}}};", quote(&id), f.x.execution.iter().any(|l| l == "unobservable")).unwrap();
                if !f.x.exported && !heard && !offered { continue }
            }
            let effects = self.fx[i].json();
            // How this program runs it says nothing to a caller.
            let laws: Vec<String> = f.x.execution.iter().filter(|l| !matches!(l.as_str(), "in_order" | "unobservable")).cloned().collect();
            let by = crate::fx::earned_by(&self.fx[i], &laws);
            let grade = if self.fx[i].unknown || !self.fx[i].gaps.is_empty() { "declared" } else { "confirmed" };
            let mut entry = Map::new();
            entry.insert("id".into(), id.clone().into());
            entry.insert("description".into(), json!(f.x.description));
            let asks = match &whole { Some(Ty::Json) => json!({}), Some(t) => self.schema(t), None => { let mut s = self.schema(&pt); s["x-iii-args"] = json!(f.params.iter().map(|p| &p.name).collect::<Vec<_>>()); s } };
            entry.insert("request".into(), if observer { Value::Null } else { asks.clone() });
            entry.insert("response".into(), self.schema(&f.ret));
            entry.insert("earned_by".into(), by.clone());
            entry.insert("grade".into(), grade.into());
            let mut codes: Vec<Value> = vec![];
            for (en, tags) in &f.throws { for k in tags {
                let w = &c.enums[*en].variants[*k];
                codes.push(json!({"code": w.code, "payload": self.fields_schema(&w.fields)}));
            } }
            entry.insert("laws".into(), json!(laws));
            entry.insert("effects".into(), effects.clone());
            if !codes.is_empty() { entry.insert("error_codes".into(), Value::Array(codes)); }
            let reg = json!({"type": "registerfunction", "id": id, "description": f.x.description, "request_format": entry["request"], "response_format": entry["response"],
                "effects": {"list": effects, "earned_by": by, "laws": laws, "throws": entry.get("error_codes").cloned().unwrap_or(json!([]))}});
            let mut reg = reg;
            if let Some(m) = &f.x.meta { reg["metadata"] = m.clone() }
            // Nobody hears of its calls, and the engine says no to who asks.
            let hidden = f.x.execution.iter().any(|l| l == "unobservable");
            if hidden { reg["observable"] = false.into(); entry.insert("observable".into(), false.into()); }
            // Nobody else can say that something happened here.
            if f.x.event { reg["private"] = true.into() }
            let mut seek = "NULL".to_string();
            if let Some((t, rule, both)) = c.seeks.get(&i) {
                let s = self.schema(t);
                // What nobody knows is refused, and not left out: an observer with a mistyped field would hear everything.
                reg["args_format"] = s.clone();
                reg["args_format"]["additionalProperties"] = false.into();
                entry.insert("args".into(), s);
                if let Some(r) = rule {
                    let (ad, at, pd, pct) = (self.dec(t), self.need(t), self.dec(&pt), self.need(&pt));
                    let Ty::Rec(ar) = t else { unreachable!() };
                    let fields: Vec<(String, Ty)> = c.recs[*ar].fields.iter().map(|f| (format!("a.f_{}", cid(&f.name)), f.ty.clone())).chain(f.params.iter().map(|p| (format!("p.f_{}", cid(&p.name)), p.ty.clone()))).collect();
                    let fields = if *both { std::iter::once(("a".to_string(), t.clone())).chain(fields.into_iter().filter(|f| f.0.starts_with("p."))).collect() } else { fields };
                    let args: String = fields.iter().map(|(n, t)| format!(", {}{n}", if self.wide(t) { "&" } else { "" })).collect();
                    writeln!(tail, "static bool seek{i}(Ctx *c, Str args, Str data) {{\n  {at} a; {pct} p; In in = {{args.p, args.p + args.n, c->rg, NULL, 0}}; if (!args.n) in = (In){{\"{{}}\", \"{{}}\" + 2, c->rg, NULL, 0}}; if (!{ad}(&in, &a)) return false;\n  in = (In){{data.p, data.p + data.n, c->rg, NULL, 0}}; return {pd}(&in, &p) && fn{r}(c{args});\n}}").unwrap();
                    seek = format!("seek{i}");
                }
            }
            for (n, (_, have)) in self.offers.iter().enumerate().filter(|(_, o)| o.0 == i) {
                let beside = f.params.iter().find(|p| p.whole && f.params.len() > 1);
                let mut r = reg.clone();
                if let Some(p) = beside { r["request_format"] = if p.ty == Ty::Json { json!({}) } else { self.schema(&p.ty) } }
                for k in ["id", "description", "private"] { r.as_object_mut().unwrap().remove(k); }
                if both && beside.is_none() { r["request_format"] = asks.clone() }
                if r["request_format"].is_null() { r.as_object_mut().unwrap().remove("request_format"); }
                else {
                    let q = &mut r["request_format"];
                    if let Some(p) = q["properties"].as_object_mut() { for h in have { p.remove(h); } }
                    for k in ["required", "x-iii-args"] { if let Some(l) = q[k].as_array_mut() { l.retain(|x| !have.iter().any(|h| x == h)) } }
                }
                writeln!(tail, "static const Function offer{n} = {{{}, {}, run{i}, {}, {}, false, false, NULL, NULL, NULL, {}, {hidden}}};", quote(f.x.description.as_deref().unwrap_or("")), quote(&r.to_string()), self.fx[i].waits, long[i], beside.map_or("NULL".into(), |p| quote(&p.name))).unwrap();
            }
            if !f.x.exported && !observer { continue }
            if f.x.event { entry.insert("observer_args".into(), c.seeks.contains_key(&i).into()); }
            for k in ["description", "request_format"] { if reg[k].is_null() { reg.as_object_mut().unwrap().remove(k); } }
            let hook = |w: &str| c.hooks.iter().find(|h| h.0 == i && h.1 == w).map_or("NULL".to_string(), |h| format!("&own{}", h.2));
            writeln!(table, "  {{{}, {}, {run}{i}, {}, {}, {}, {}, {seek}, {}, {}, NULL, {}}},", quote(&id), quote(&reg.to_string()), self.fx[i].waits, long[i], f.x.event, !self.fx[i].tied, hook("joins"), hook("leaves"), hidden).unwrap();
            entries.push(Value::Object(entry));
            registered += 1;
        }
        entries.sort_by_key(|e| e["id"].as_str().unwrap().to_string());
        let mut program = "NULL";
        let mut ends: Vec<String> = vec![];
        if self.test {
            tail += "static void program_(Ctx *c) {\n  const char *t = getenv(\"III_TEST\"); switch (t ? atoi(t) : -1) {\n";
            for (k, i) in c.tests.iter().enumerate() {
                let (mut make, mut args) = (String::new(), String::new());
                for (j, p) in c.funs[*i].as_ref().unwrap().params.clone().iter().enumerate() {
                    let (t, f, e) = (self.need(&p.ty), self.any(&p.ty), self.enc(&p.ty));
                    write!(make, " {t} a{j}; {f}(c, &a{j}); {{ Buf *b = drawn({}); {e}(b, &a{j}); }}", quote(&p.name)).unwrap();
                    write!(args, ", {}a{j}", if self.wide(&p.ty) { "&" } else { "" }).unwrap();
                }
                writeln!(tail, "    case {k}: {{{make} draw_mark(); fn{i}(c{args}); }} if (c->fiber) tasks_end(c); break;").unwrap(); }
            tail += "  }\n}\n"; program = "program_";
        } else if let Some(i) = c.funs.iter().position(|f| f.as_ref().unwrap().x.name == "main" && !f.as_ref().unwrap().x.exported) {
            write!(tail, "static void program_(Ctx *c) {{ fn{i}(c); }}\n").unwrap(); program = "program_";
        }
        let mut obs = String::new();
        // `fn start()` runs before the mesh can call this worker, and `fn stop()` after the last call.
        let life = |n: &str| c.funs.iter().position(|f| { let f = f.as_ref().unwrap(); f.x.name == n && !f.x.exported && f.params.is_empty() });
        for (name, all) in [("start", [life("iii_config_start"), life("iii_config_places"), life("start")]), ("stop", [None, None, life("stop")])] {
            let mut run: String = all[..2].iter().flatten().map(|i| format!(" if (!c->err) fn{i}(c);")).collect();
            if name == "start" { run += " hold_part(c);" }
            if let Some(i) = all[2] { write!(run, " if (!c->err) fn{i}(c);").unwrap() }
            if run.is_empty() { writeln!(tail, "enum {{ {name}_none }};").unwrap(); ends.push("NULL".into()); continue }
            writeln!(tail, "static void run_{name}(Ctx *c, Str data, Buf *out) {{ (void)data;{run} if (c->fiber) tasks_end(c); out->n = 0; put_lit(out, \"null\"); }}\nstatic const Function life_{name} = {{.id = {}, .run = run_{name}, .calls = true}};", quote(&format!("{}::{name}", c.worker))).unwrap();
            ends.push(format!("&life_{name}"));
        }
        ends.push(match life("iii_config_places") { Some(i) => { writeln!(tail, "static void places_(Ctx *c) {{ fn{i}(c); }}").unwrap(); "places_".into() } None => "NULL".into() });
        for o in &c.observes {
            let target = match &o.target { Ok(id) => id.clone(), Err(i) => format!("{}::{}", c.space, c.funs[*i].as_ref().unwrap().x.mesh_name()) };
            let mut source = json!({"function_id": o.source});
            // What the engine has itself is in `default`, and the rest where this worker is, which its environment says.
            let space = |id: &str, said: &Option<String>| json!(said.as_deref().unwrap_or(if id.starts_with("engine::") || id.starts_with("configuration::") { "default" } else { "\u{1}\u{1}" }));
            source["namespace"] = space(&o.source, &o.spaces.0);
            if let Some(c) = &o.capture { source["capture"] = json!(c); }
            if let Some(f) = &o.filters { source["filters"] = f.clone(); }
            if let Some(a) = &o.args { source["args"] = a.clone(); }
            let mut to = json!({"function_id": target.clone()});
            to["namespace"] = space(&target, &o.spaces.1);
            let m = json!({"type": "observe", "id": "@ID@", "source": source, "target": to}).to_string().replace('%', "%%").replace("@ID@", "%s");
            writeln!(obs, "  {{{}}},", quote(&m)).unwrap();
        }
        // Typed errors on the wire.
        let mut errors = String::from("static void write_error(Ctx *c, Buf *b) {\n  switch (c->err) {\n");
        let thrown: BTreeSet<usize> = c.funs.iter().flat_map(|f| f.as_ref().unwrap().throws.iter().map(|t| t.0)).chain(c.thrown.iter().copied()).collect();
        for en in thrown {
            let t = self.need(&Ty::Enum(en));
            writeln!(errors, "  case {}: {{ const {t} *v = c->errv; switch (v->tag) {{", en + 1).unwrap();
            for (k, w) in c.enums[en].variants.clone().iter().enumerate() {
                let (head, said) = match w.says {
                    None if c.enums[en].foreign => (format!(",\"error\":{{\"code\":{},\"message\":", json!(w.code)), format!("put_str(b, said_or((({t}m *)v)->said, S({})));", quote(&w.name))),
                    None => (format!(",\"error\":{{\"code\":{},\"message\":{}", json!(w.code), json!(w.name)), String::new()),
                    Some(f) => (format!(",\"error\":{{\"code\":{},\"message\":", json!(w.code)), format!("put_str(b, fn{f}(c{}));", w.fields.iter().enumerate().map(|(j, x)| format!(", {}v->u.v{k}.a{j}", if self.wide(&x.ty) { "&" } else { "" })).collect::<String>())),
                };
                let d = if w.fields.is_empty() { String::new() } else { format!("put_lit(b, \",\\\"details\\\":\"); {}", self.enc_variant(en, k, w)) };
                writeln!(errors, "    case {k}: {{ put_lit(b, {}); {said} {d} put_c(b, '}}'); break; }}", quote(&head)).unwrap();
            }
            errors += "  } break; }\n";
        }
        errors += "  }\n}\n";
        let mut state = String::new();
        for (i, r) in c.resources.iter().enumerate() {
            if r.folder && self.test {
                writeln!(state, "static inline Str folder{i}(void) {{ return env_or(\"III_TEST_FOLDER_{i}\", \"/nonexistent\"); }}").unwrap()
            } else if r.folder {
                let d = quote(r.place.as_deref().unwrap_or(""));
                match &r.env { Some(e) => writeln!(state, "static inline Str folder{i}(void) {{ return env_or({}, {d}); }}", quote(e)).unwrap(), None => writeln!(state, "static inline Str folder{i}(void) {{ return S({d}); }}").unwrap() }
            } else { writeln!(state, "static Table table{i}; // {}", r.name).unwrap() }
        }
        // The tables that have a file, and how a line of it becomes a value again.
        let mut opens = String::new();
        for (i, r) in c.resources.iter().enumerate().filter(|(_, r)| !r.folder && (r.env.is_some() || r.place.is_some())) {
            let (d, t, flat) = (self.dec(&r.ty), self.need(&r.ty), self.flat(&r.ty));
            if !flat { self.mover(&r.ty) }
            let m = tag(&r.ty);
            let (size, rest) = if flat { (String::new(), String::new()) } else { (format!(" + size_{m}(&v, (size_t)-1)"), format!(" char *rest = (char *)at + ((sizeof(v) + 7) & ~(size_t)7); move_{m}(at, &rest);")) };
            writeln!(tail, "static bool load{i}(Ctx *c, Str key, Str text) {{ {t} v; In in = {{text.p, text.p + text.n, c->rg, NULL, 0}}; if (!{d}(&in, &v)) return false; {t} *at = malloc((sizeof(v) + 7 & ~(size_t)7){size}); *at = v;{rest} {} return true; }}", if r.groups { format!("char *cut = memchr(key.p, 0, (size_t)key.n); if (!cut) return false; table_set(group_at(&table{i}, (Str){{key.p, cut - key.p}}, true), (Str){{cut + 1, key.p + key.n - cut - 1}}, at);") } else { format!("table_set(&table{i}, key, at);") }).unwrap();
            let p = quote(r.place.as_deref().unwrap_or(""));
            let at = if self.test { format!("env_or(\"III_TEST_FOLDER_{i}\", \"/nonexistent\")") } else { match &r.env { Some(e) => format!("env_or({}, {p})", quote(e)), None => format!("S({p})") } };
            writeln!(opens, "  table_open(c, &table{i}, {at}, load{i});").unwrap();
        }
        if !opens.is_empty() { tail += &format!("static void load_(Ctx *c) {{\n{opens}}}\n"); }
        let load = if opens.is_empty() { "NULL" } else { "load_" };
        let helpers = self.helpers.replacen("#define TAKEN(l) ((int64_t *)(void *)(l).p)[-1]\n", "", 1000).replace("                 static inline", "static inline");
        let none = "  {0},\n";
        let text = format!(
            "// Written by iiic. Do not edit.\n#ifdef __APPLE__\nextern const char __start_iii_prog[] __asm(\"section$start$__TEXT$iii_prog\"), __stop_iii_prog[] __asm(\"section$end$__TEXT$iii_prog\");\n#pragma clang section text=\"__TEXT,iii_prog,regular,pure_instructions\"\n#else\nextern const char __start_iii_prog[], __stop_iii_prog[];\n#pragma clang section text=\"iii_prog\"\n#endif\n#include \"rt.h\"\n#define TAKEN(l) ((int64_t *)(void *)(l).p)[-1]\n{}{helpers}{state}{protos}{}\n{bodies}\n{tail}\n{errors}\nstatic const Function functions[] = {{\n{}}};\nstatic const Observer observers[] = {{\n{}}};\nconst Part part_{} = {{{}, functions, {registered}, observers, {}, write_error, {load}, {program}, {}, {}}};\n",
            self.types, self.each, if table.is_empty() { none } else { &table }, if obs.is_empty() { none } else { &obs }, cid(&c.worker), quote(&c.worker), c.observes.len(), self.asks, ends.join(", "));
        let stored = c.resources.iter().filter(|r| r.folder || r.env.is_some() || r.place.is_some()).map(|r| (r.name.clone(), self.schema(&r.ty))).collect();
        let told = Value::Object(c.told.iter().map(|(n, t)| (n.clone(), self.schema(t))).collect());
        (text, Value::Array(entries), self.early, self.many, stored, told)
    }
    fn schema(&self, t: &Ty) -> Value {
        self.schema_in(t, &[])
    }
    fn schema_in(&self, t: &Ty, path: &[usize]) -> Value {
        match t {
            Ty::Own(i, b) => {
                let (own, l) = (&self.c.owns[*i], self.c.limits(*i));
                let mut s = self.schema_in(b, path);
                s["title"] = own.name.clone().into();
                let whole = b.whole();
                let mut put = |k: &str, v: Option<f64>| if let Some(v) = v { s[k] = if whole { json!(v as i64) } else { json!(v) } };
                put("minimum", l.min); put("maximum", l.max); put("exclusiveMinimum", l.above); put("exclusiveMaximum", l.below);
                if let Some(n) = l.short { s["minLength"] = n.into() }
                if let Some(n) = l.long { s["maxLength"] = n.into() }
                if let Some(t) = l.pattern { s["pattern"] = t.into() } else if let Some(t) = l.starts { s["pattern"] = format!("^{}", t.chars().map(|c| if c.is_ascii_punctuation() && !"_-/".contains(c) { format!("\\{c}") } else { c.to_string() }).collect::<String>()).into() }
                // Who shows or keeps arguments leaves the values of these out.
                if own.name == "Secret" { s["writeOnly"] = true.into() }
                if let Some((_, text)) = &own.rule { s["x-iii-rule"] = text.clone().into() }
                s
            }
            Ty::Int => json!({"type": "integer"}),
            Ty::U8 => json!({"type": "integer", "minimum": 0, "maximum": 255}),
            Ty::U32 => json!({"type": "integer", "minimum": 0, "maximum": u32::MAX}),
            Ty::U64 => json!({"type": "integer", "minimum": 0}),
            Ty::Map(k, v) if **v == Ty::Unit => json!({"type": "array", "items": self.schema_in(k, path), "uniqueItems": true}),
            Ty::Bytes => json!({"type": "string", "contentEncoding": "base64"}),
            Ty::Dec => json!({"type": "string", "format": "decimal"}),
            Ty::Map(_, v) => json!({"type": "object", "additionalProperties": self.schema_in(v, path)}),
            Ty::Float => json!({"type": "number"}),
            Ty::Bool => json!({"type": "boolean"}),
            Ty::Str => json!({"type": "string"}),
            Ty::Unit | Ty::Never => json!({"type": "null"}),
            Ty::Stream(t) => json!({"title": "InputStream", "type": "object", "required": ["channel_id", "access_key", "direction"], "x-iii-items": self.schema_in(t, path),
                "properties": {"channel_id": {"type": "string"}, "access_key": {"type": "string"}, "direction": {"type": "string", "enum": ["read"]}}}),
            Ty::Json | Ty::Fall(..) | Ty::Task(..) => json!({}),
            Ty::List(t) => json!({"type": "array", "items": self.schema_in(t, path)}),
            Ty::Opt(t) => {
                let mut s = self.schema_in(t, path);
                match s["type"].clone() { Value::String(t) => { s["type"] = json!([t, "null"]); s } _ => json!({"anyOf": [s, {"type": "null"}]}) }
            }
            Ty::Rec(i) => {
                let r = &self.c.recs[*i];
                // A type inside of itself: its name is all there is to say.
                if path.contains(i) { return json!({"title": title(&r.name), "type": "object"}) }
                let path = &[path, &[*i]].concat();
                let mut s = self.fields_schema_in(&r.fields, path);
                if !r.name.is_empty() { s["title"] = title(&r.name).into() }
                if let Some(t) = self.c.element_of(*i) { s["x-iii-items"] = self.schema_in(t, path) }
                s
            }
            Ty::Enum(i) => {
                let e = &self.c.enums[*i];
                let name = title(&e.name);
                if path.contains(&(i + (1 << 32))) { return json!({"title": name}) }
                let path = &[path, &[i + (1 << 32)]].concat();
                // Who imports the type has its names, and not only what goes over the wire.
                let other = |v: &Variant| v.name != crate::check::variant_name(&v.wire);
                let called = |v: &Variant, mut s: Value| { if other(v) { s["x-iii-variant"] = v.name.clone().into() } s };
                if e.variants.iter().all(|v| v.fields.is_empty()) {
                    let mut s = json!({"title": name, "type": "string", "enum": e.variants.iter().map(|v| &v.wire).collect::<Vec<_>>()});
                    if e.variants.iter().any(other) { s["x-iii-variants"] = e.variants.iter().map(|v| &v.name[..]).collect() }
                    return s;
                }
                if e.tag.as_deref() == Some("") {
                    let one = |v: &Variant| { let mut s = if v.named { self.fields_schema_in(&v.fields, path) } else { self.schema_in(&v.fields[0].ty, path) }; s["x-iii-variant"] = v.name.clone().into(); s };
                    return json!({"title": name, "anyOf": e.variants.iter().map(one).collect::<Vec<_>>()});
                }
                if let Some(t) = &e.tag {
                    let one = |v: &Variant| { let mut s = self.fields_schema_in(&v.fields, path); s["properties"][t] = json!({"type": "string", "const": v.wire}); s["required"].as_array_mut().unwrap().insert(0, json!(t)); called(v, s) };
                    return json!({"title": name, "oneOf": e.variants.iter().map(one).collect::<Vec<_>>()});
                }
                let one = |v: &Variant| if v.fields.is_empty() { called(v, json!({"const": v.wire})) } else {
                    let inner = if v.named { self.fields_schema_in(&v.fields, path) } else if v.fields.len() == 1 { self.schema_in(&v.fields[0].ty, path) } else { json!({"type": "array", "items": v.fields.iter().map(|f| self.schema_in(&f.ty, path)).collect::<Vec<_>>()}) };
                    let mut p = Map::new();
                    p.insert(v.wire.clone(), inner);
                    called(v, json!({"type": "object", "properties": p, "required": [v.wire]}))
                };
                json!({"title": name, "oneOf": e.variants.iter().map(one).collect::<Vec<_>>()})
            }
        }
    }
    fn fields_schema(&self, f: &[Field]) -> Value {
        self.fields_schema_in(f, &[])
    }
    fn fields_schema_in(&self, f: &[Field], path: &[usize]) -> Value {
        let mut p = Map::new();
        for f in f {
            let mut s = if let Ty::Opt(t) = &f.ty { self.schema_in(t, path) } else { self.schema_in(&f.ty, path) };
            if !f.doc.is_empty() { s["description"] = f.doc.clone().into() }
            if let Some(d) = &f.default { s["default"] = d.0.clone() }
            p.insert(f.name.clone(), s);
        }
        let need: Vec<&str> = f.iter().filter(|f| !matches!(f.ty, Ty::Opt(_)) && f.default.is_none()).map(|f| f.name.as_str()).collect();
        json!({"type": "object", "properties": p, "required": need})
    }
}
