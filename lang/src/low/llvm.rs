//! The tree as the text that LLVM reads.
use super::tree::*;
use std::fmt::Write;

#[derive(Clone, Copy, PartialEq)]
pub struct Cpu { pub arm: bool, pub mac: bool }
/// How a value goes to a function and comes back, as the C compilers of this processor do it.
enum Way { None, Plain(String, &'static str), Parts(Vec<&'static str>), Memory }
struct Out<'a> {
    p: &'a Program,
    cpu: Cpu,
    /// This is one part of several: what the program calls its own has a name that the runtime can not have.
    split: bool,
    o: String,
    head: String,
    n: u32,
    /// The block at hand, and whether it has its end.
    at: String,
    ended: bool,
    f: &'a Fun,
    back: T,
    loops: Vec<(String, String)>,
    cases: Vec<Vec<(i128, String)>>,
    others: Vec<Option<String>>,
}
macro_rules! l { ($s:expr, $($a:tt)*) => { { $s.start(); $s.o.push_str("  "); writeln!($s.o, $($a)*).unwrap(); } } }

/// Which functions and globals are needed, from what others can see.
pub fn used(p: &Program) -> (Vec<bool>, Vec<bool>) {
    let (mut f, mut g) = (vec![false; p.funs.len()], vec![false; p.globals.len()]);
    let mut todo: Vec<(bool, u32)> = p.funs.iter().enumerate().filter(|f| f.1.body.is_some() && (!f.1.own || f.1.marks.used)).map(|f| (true, f.0 as u32)).chain(p.globals.iter().enumerate().filter(|g| g.1.here && !g.1.own).map(|g| (false, g.0 as u32))).collect();
    while let Some((fun, i)) = todo.pop() {
        let seen = if fun { &mut f[i as usize] } else { &mut g[i as usize] };
        if std::mem::replace(seen, true) { continue }
        let mut see = |e: &Ex| match e.k { X::Fun(i) => todo.push((true, i)), X::Global(i) => todo.push((false, i)), _ => {} };
        if fun { if let Some(b) = &p.funs[i as usize].body { for s in b { walk_st(s, &mut see) } } } else { for (_, e) in &p.globals[i as usize].init { walk(e, &mut see) } }
    }
    (f, g)
}
pub fn walk(e: &Ex, f: &mut dyn FnMut(&Ex)) {
    f(e);
    match &e.k {
        X::Deref(a) | X::Field(a, _) | X::Load(a) | X::Addr(a) | X::Neg(a) | X::Flip(a) | X::Not(a) | X::Cast(a) => walk(a, f),
        X::Bin(_, a, b) | X::Step(a, b) | X::Apart(a, b) | X::Both(a, b) | X::Either(a, b) | X::Then(a, b) | X::Set(a, b) | X::Change(a, _, _, b, _) => { walk(a, f); walk(b, f) }
        X::If(a, b, c) => { walk(a, f); walk(b, f); walk(c, f) }
        X::Call(a, v) => { walk(a, f); for e in v { walk(e, f) } }
        X::Do(_, v) => for e in v { walk(e, f) },
        X::With(s, e) => { for s in s { walk_st(s, f) } walk(e, f) }
        _ => {}
    }
}
pub fn walk_st(s: &St, f: &mut dyn FnMut(&Ex)) {
    match s {
        St::New(l, e) => { walk(l, f); walk(e, f) }
        St::Ex(e) | St::Ret(Some(e)) | St::Zero(e) => walk(e, f),
        St::If(c, a, b) => { walk(c, f); for s in a.iter().chain(b) { walk_st(s, f) } }
        St::Loop { before, after, step, body } => { for e in [before, after, step].into_iter().flatten() { walk(e, f) } for s in body { walk_st(s, f) } }
        St::Switch(e, b) => { walk(e, f); for s in b { walk_st(s, f) } }
        St::Block(b) => for s in b { walk_st(s, f) },
        _ => {}
    }
}
pub const MATH: &[&str] = &["floor", "ceil", "round", "trunc", "sqrt", "fabs", "sin", "cos", "tan", "asin", "acos", "atan", "atan2", "exp", "log", "log2", "log10", "pow"];

fn name(n: &str) -> String {
    if n.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'.') { return n.into() }
    let mut s = String::from("\"");
    for b in n.bytes() { if b.is_ascii_graphic() && b != b'"' && b != b'\\' { s.push(b as char) } else { write!(s, "\\{b:02X}").unwrap() } }
    s + "\""
}
/// What a part of the program has of a function or a global of another one.
#[derive(Clone, Copy, PartialEq)]
enum Has { Nothing, Word, Copy, All }
/// How many expressions a part has, about, and a function that is copied to the parts that call it, so that it can be
/// taken into them.
const SIZE: usize = 24_000;
const SMALL: usize = 60;

/// The program as texts that LLVM can take side by side. A small one is one text, in which LLVM sees all of it. Where the
/// parts end depends on the functions there and not on what is before them, so most parts of a program that somebody
/// changed are the texts that they were.
pub fn write(p: &Program, cpu: Cpu, triple: &str) -> Vec<String> {
    // For the tests of this: a small program in many parts.
    let room = std::env::var("III_PART").ok().and_then(|n| n.parse().ok()).unwrap_or(SIZE);
    let (f, g) = used(p);
    let size: Vec<usize> = p.funs.iter().zip(&f).map(|(x, y)| { let mut n = 0; if *y { for s in x.body.iter().flatten() { walk_st(s, &mut |_| n += 1) } } n }).collect();
    let all = |on: &[bool]| on.iter().map(|y| if *y { Has::All } else { Has::Nothing }).collect::<Vec<_>>();
    if size.iter().sum::<usize>() < 2 * room { return vec![part(p, cpu, triple, &all(&f), &all(&g), false)] }
    let (mut home, mut at, mut n) = (vec![0; p.funs.len()], 0, 0);
    for (i, x) in p.funs.iter().enumerate().filter(|x| size[x.0] > 0) {
        home[i] = at;
        n += size[i];
        let sign = x.name.bytes().fold(0u32, |h, b| (h ^ b as u32).wrapping_mul(16777619));
        if n >= 2 * room || n >= room / 2 && sign >> 8 & 31 == 0 { (at, n) = (at + 1, 0) }
    }
    (0..=at).map(|k| {
        let (mut fs, mut gs) = (vec![Has::Nothing; p.funs.len()], vec![Has::Nothing; p.globals.len()]);
        let mut todo: Vec<u32> = (0..p.funs.len()).filter(|i| size[*i] > 0 && home[*i] == k).map(|i| i as u32).collect();
        for i in &todo { fs[*i as usize] = Has::All }
        // The globals are in the first one, but each has the texts that it uses.
        if k == 0 { for (i, x) in p.globals.iter().enumerate() { if g[i] && x.here && x.text.is_none() { gs[i] = Has::All } } }
        let mut named = vec![];
        for (i, x) in p.globals.iter().enumerate() { if gs[i] == Has::All { for (_, e) in &x.init { walk(e, &mut |e| named.push(e.k.clone())) } } }
        loop {
            for x in std::mem::take(&mut named) {
                match x {
                    X::Global(i) => if gs[i as usize] == Has::Nothing { gs[i as usize] = if p.globals[i as usize].text.is_some() { Has::All } else { Has::Word } },
                    X::Fun(i) => {
                        let (j, m) = (i as usize, &p.funs[i as usize].marks);
                        if fs[j] != Has::Nothing { continue }
                        let copy = p.funs[j].own && size[j] > 0 && (size[j] <= SMALL || m.inline) && !m.apart && !m.cold;
                        fs[j] = if copy { todo.push(i); Has::Copy } else { Has::Word };
                    }
                    _ => {}
                }
            }
            let Some(i) = todo.pop() else { break };
            for s in p.funs[i as usize].body.iter().flatten() { walk_st(s, &mut |e| if matches!(e.k, X::Global(_) | X::Fun(_)) { named.push(e.k.clone()) }) }
        }
        part(p, cpu, triple, &fs, &gs, true)
    }).collect()
}
fn part(p: &Program, cpu: Cpu, triple: &str, f: &[Has], g: &[Has], split: bool) -> String {
    let none = Fun::default();
    let mut s = Out { p, cpu, split, o: String::with_capacity(1 << 18), head: String::new(), n: 0, at: String::new(), ended: false, f: &none, back: VOID, loops: vec![], cases: vec![], others: vec![] };
    writeln!(s.o, "target triple = \"{triple}\"\n").unwrap();
    for (x, has) in p.globals.iter().zip(g).filter(|x| *x.1 != Has::Nothing) { s.global(x, *has == Has::All) }
    for (x, has) in p.funs.iter().zip(f).filter(|x| *x.1 != Has::Nothing) {
        if x.body.is_some() && *has != Has::Word { s.fun(x, *has) }
        else if !MATH.contains(&&*x.name) && x.name != "memcpy" { let h = s.signature(x, false); writeln!(s.o, "declare {}{h}{}", if split && x.own { "hidden " } else { "" }, s.attributes(x)).unwrap() }
    }
    writeln!(s.o, "attributes #0 = {{ nounwind }}\nattributes #1 = {{ noreturn cold }}").unwrap();
    for t in ["declare i1 @llvm.expect.i1(i1, i1)", "declare i64 @llvm.ctlz.i64(i64, i1)", "declare void @llvm.memcpy.p0.p0.i64(ptr, ptr, i64, i1)", "declare void @llvm.memset.p0.i64(ptr, i8, i64, i1)"] { writeln!(s.o, "{t}").unwrap() }
    for o in ["sadd", "ssub", "smul", "uadd", "usub", "umul"] { for b in [8, 16, 32, 64] { let t = format!("@llvm.{o}.with.overflow.i{b}"); if s.o.contains(&t) { writeln!(s.o, "declare {{i{b}, i1}} {t}(i{b}, i{b})").unwrap() } } }
    for m in MATH { let t = format!("@llvm.{}.f64(", if *m == "fabs" { "fabs" } else { m }); if s.o.contains(&t) { writeln!(s.o, "declare double {t}double{})", if matches!(*m, "pow" | "atan2") { ", double" } else { "" }).unwrap() } }
    s.o
}
impl<'a> Out<'a> {
    fn tmp(&mut self) -> String { self.n += 1; format!("%t{}", self.n) }
    fn block(&mut self) -> String { self.n += 1; format!("b{}", self.n) }
    /// What follows a jump has a block of its own, that nothing comes to.
    fn start(&mut self) { if self.ended { let b = self.block(); self.open(&b) } }
    fn open(&mut self, b: &str) { if !self.ended { writeln!(self.o, "  br label %{b}").unwrap() } writeln!(self.o, "{b}:").unwrap(); self.at = b.into(); self.ended = false }
    fn end(&mut self, t: &str) { self.start(); writeln!(self.o, "  {t}").unwrap(); self.ended = true }
    fn jump(&mut self, b: &str) { if !self.ended { self.end(&format!("br label %{b}")) } }
    /// As a number or a pointer in a register.
    fn t(&self, t: T) -> String { match self.p.types.at(t) { Ty::Void => "void".into(), Ty::Bool => "i1".into(), Ty::Int(b, _) => format!("i{b}"), Ty::F64 => "double".into(), Ty::Ptr(_) | Ty::Fun(..) => "ptr".into(), _ => format!("[{} x i8]", self.p.types.size(t)) } }
    fn in_memory(&self, t: T) -> String { if t == BOOL { "i8".into() } else { self.t(t) } }
    fn aggregate(&self, t: T) -> bool { self.p.types.aggregate(t) }
    fn slot(&mut self, t: T) -> String { let x = self.tmp(); writeln!(self.head, "  {x} = alloca {}, align {}", self.in_memory(t), self.p.types.align(t)).unwrap(); x }
    fn slot16(&mut self) -> String { let x = self.tmp(); writeln!(self.head, "  {x} = alloca [16 x i8], align 16").unwrap(); x }

    // ── how values go to functions
    fn way(&self, t: T) -> Way {
        let ty = &self.p.types;
        match ty.at(t) {
            Ty::Void => return Way::None,
            Ty::Bool => return Way::Plain("i1".into(), " zeroext"),
            Ty::Int(b, s) if *b < 32 => return Way::Plain(format!("i{b}"), if *s { " signext" } else { " zeroext" }),
            Ty::Rec(_) | Ty::List(..) => {}
            _ => return Way::Plain(self.t(t), ""),
        }
        let size = ty.size(t);
        let mut all = vec![];
        ty.leaves(t, 0, &mut all);
        if self.cpu.arm {
            if (1..=4).contains(&all.len()) && all.iter().all(|l| l.1 == F64) { return Way::Plain(format!("[{} x double]", all.len()), "") }
            return if size > 16 { Way::Memory } else if size > 8 { Way::Parts(vec!["[2 x i64]"]) } else { Way::Parts(vec!["i64"]) };
        }
        if size > 16 { return Way::Memory }
        Way::Parts((0..size.div_ceil(8)).map(|w| {
            let here: Vec<_> = all.iter().filter(|l| l.0 / 8 == w).collect();
            if here.iter().all(|l| l.1 == F64) { return "double" }
            if let [l] = here[..] { if let Ty::Ptr(_) = ty.at(l.1) { return "ptr" } }
            "i64"
        }).collect())
    }
    fn answer(&self, t: T) -> String {
        match self.way(t) { Way::None | Way::Memory => "void".into(), Way::Plain(t, x) => format!("{}{t}", if x.is_empty() { String::new() } else { format!("{} ", x.trim()) }), Way::Parts(v) => if v.len() == 1 { v[0].into() } else { format!("{{{}}}", v.join(", ")) } }
    }
    /// The ways of the parameters, with what does not fit into the registers in memory.
    fn ways(&self, params: &[T], back: T) -> Vec<Way> {
        let (mut whole, mut fraction) = if self.cpu.arm { (8i32, 8i32) } else { (6 - matches!(self.way(back), Way::Memory) as i32, 8) };
        params.iter().map(|t| {
            let w = self.way(*t);
            match &w {
                Way::Plain(t, _) => if t == "double" { fraction -= 1 } else if !t.starts_with('[') { whole -= 1 },
                Way::Parts(v) if !self.cpu.arm => {
                    let f = v.iter().filter(|t| **t == "double").count() as i32;
                    let n = v.len() as i32 - f;
                    if n > whole || f > fraction { return Way::Memory }
                    whole -= n; fraction -= f;
                }
                Way::Memory if self.cpu.arm => whole -= 1,
                _ => {}
            }
            w
        }).collect()
    }
    fn fname(&self, f: &Fun) -> String { if self.split && f.own { name(&format!("iii.{}", f.name)) } else { name(&f.name) } }
    fn gname(&self, g: &Global) -> String {
        match &g.text {
            // By what it says: a number would be another one after a change.
            Some(t) if self.split && g.own => { let h = |by: u64| t.iter().fold(by, |h, b| (h ^ *b as u64).wrapping_mul(0x100000001b3)); format!("iii.text.{:x}{:016x}.{}", h(0xcbf29ce484222325), h(0x9ae16a3b2f90404f), t.len()) }
            _ if self.split && g.own => name(&format!("iii.{}", g.name)),
            _ => name(&g.name),
        }
    }
    fn signature(&mut self, f: &Fun, names: bool) -> String {
        let Ty::Fun(back, params) = self.p.types.at(f.t) else { unreachable!() };
        let mut v = vec![];
        let size = |t: T| format!("([{} x i8])", self.p.types.size(t));
        if let Way::Memory = self.way(*back) { v.push(format!("ptr noalias sret{} align {} {}", size(*back), self.p.types.align(*back), if names { "%r" } else { "" })) }
        for (i, (w, t)) in self.ways(params, *back).iter().zip(params).enumerate() {
            let n = |j: usize| if names { format!(" %p{i}.{j}") } else { String::new() };
            match w {
                Way::None => {}
                Way::Plain(t, x) => v.push(format!("{t}{x}{}{}", if f.params.get(i) == Some(&true) { " noalias" } else { "" }, n(0))),
                Way::Parts(all) => for (j, t) in all.iter().enumerate() { v.push(format!("{t}{}", n(j))) },
                Way::Memory => v.push(if self.cpu.arm { format!("ptr{}", n(0)) } else { format!("ptr byval{} align {}{}", size(*t), self.p.types.align(*t).max(8), n(0)) }),
            }
        }
        format!("{}{} @{}({})", if f.marks.fresh || f.name == "malloc" { "noalias " } else { "" }, self.answer(*back), self.fname(f), v.join(", "))
    }
    fn attributes(&self, f: &Fun) -> String {
        let m = &f.marks;
        let mut s = String::from(" #0");
        for (y, n) in [(m.cold, " cold noinline"), (m.apart && !m.cold, " noinline"), (m.never, " noreturn"), (m.inline && !m.apart, " inlinehint")] { if y { s += n } }
        s
    }
    fn global(&mut self, g: &Global, all: bool) {
        let size = self.p.types.size(g.t);
        if !g.here || !all { writeln!(self.o, "@{} = external {}{} [{size} x i8], align {}", self.gname(g), if self.split && g.own { "hidden " } else { "" }, if self.split && g.fixed { "constant" } else { "global" }, self.p.types.align(g.t)).unwrap(); return }
        let how = format!("@{} = {}{}", self.gname(g), if !g.own { "" } else if self.split && g.text.is_none() { "hidden " } else { "internal " }, if g.text.is_some() { "unnamed_addr constant" } else if g.fixed { "constant" } else { "global" });
        let bytes = |v: &[u8]| { let mut s = format!("[{} x i8] c\"", v.len()); for b in v { if b.is_ascii_graphic() && *b != b'"' && *b != b'\\' || *b == b' ' { s.push(*b as char) } else { write!(s, "\\{b:02X}").unwrap() } } s + "\"" };
        if let Some(t) = &g.text { let t = [t, &[0u8][..]].concat(); writeln!(self.o, "{how} {}, align 1", bytes(&t)).unwrap(); return }
        // Bytes, and between them what only the linker knows.
        let mut all = g.init.iter().collect::<Vec<_>>();
        all.sort_by_key(|x| x.0);
        let (mut types, mut values, mut held, mut at) = (vec![], vec![], vec![], 0u64);
        for (to, e) in all {
            held.resize(held.len() + (to - at) as usize, 0u8);
            at = to + self.p.types.size(e.t);
            let n = self.p.types.size(e.t) as usize;
            match &e.k {
                X::Int(x) => held.extend(&x.to_le_bytes()[..n]),
                X::F(x) => held.extend(x.to_le_bytes()),
                _ => {
                    if !held.is_empty() { types.push(format!("[{} x i8]", held.len())); values.push(bytes(&held)); held.clear() }
                    types.push("ptr".into());
                    values.push(format!("ptr {}", self.fixed(e)));
                }
            }
        }
        held.resize(held.len() + (size - at) as usize, 0);
        let align = self.p.types.align(g.t);
        if values.is_empty() && held.iter().all(|b| *b == 0) { writeln!(self.o, "{how} [{size} x i8] zeroinitializer, align {align}").unwrap(); return }
        if !held.is_empty() { types.push(format!("[{} x i8]", held.len())); values.push(bytes(&held)) }
        writeln!(self.o, "{how} <{{{}}}> <{{{}}}>, align {align}", types.join(", "), values.join(", ")).unwrap();
    }
    fn fixed(&self, e: &Ex) -> String {
        match &e.k {
            X::Fun(f) => format!("@{}", self.fname(&self.p.funs[*f as usize])),
            X::Global(g) => format!("@{}", self.gname(&self.p.globals[*g as usize])),
            X::Addr(e) | X::Cast(e) | X::Load(e) => self.fixed(e),
            x => panic!("no constant: {x:?}"),
        }
    }

    fn fun(&mut self, f: &'a Fun, has: Has) {
        let Ty::Fun(back, params) = self.p.types.at(f.t) else { unreachable!() };
        (self.f, self.back, self.n) = (f, *back, 0);
        let sign = self.signature(f, true);
        let (own, section) = (match has { Has::Copy => "available_externally hidden ", _ if !f.own => "", _ if self.split => "hidden ", _ => "internal " }, match has { Has::Copy => "", _ if self.cpu.mac => " section \"__TEXT,iii_prog,regular,pure_instructions\"", _ => " section \"iii_prog\"" });
        writeln!(self.o, "define {own}{sign}{}{section} {{\nentry:", self.attributes(f)).unwrap();
        let top = self.o.len();
        self.head.clear();
        for (i, t) in f.locals.iter().enumerate() { writeln!(self.head, "  %v{i} = alloca {}, align {}", self.in_memory(*t), self.p.types.align(*t)).unwrap() }
        (self.at, self.ended) = ("entry".into(), false);
        for (i, (w, t)) in self.ways(params, *back).into_iter().zip(params).enumerate() {
            let (v, p) = (format!("%v{i}"), format!("%p{i}"));
            match w {
                Way::None => {}
                Way::Plain(ty, _) => if self.aggregate(*t) { l!(self, "store {ty} {p}.0, ptr {v}, align 8") } else { self.store(*t, &format!("{p}.0"), &v) },
                Way::Parts(all) => self.unpack(&all, &(0..all.len()).map(|j| format!("{p}.{j}")).collect::<Vec<_>>(), *t, &v),
                Way::Memory => self.copy(*t, &v, &format!("{p}.0")),
            }
        }
        for s in f.body.as_ref().unwrap() { self.st(s) }
        if !self.ended { if *back == VOID { self.end("ret void") } else { self.end("unreachable") } }
        let head = std::mem::take(&mut self.head);
        self.o.insert_str(top, &head);
        self.head = head;
        self.o += "}\n";
    }
    /// What came in registers, to memory.
    fn unpack(&mut self, all: &[&str], from: &[String], t: T, to: &str) {
        let size = self.p.types.size(t);
        let room = if size % 8 == 0 { to.to_string() } else { self.slot16() };
        for (j, ty) in all.iter().enumerate() { let a = self.further(&room, j as u64 * 8); l!(self, "store {ty} {}, ptr {a}, align 8", from[j]) }
        if room != to { self.copy(t, to, &room) }
    }
    fn further(&mut self, p: &str, n: u64) -> String { if n == 0 { return p.into() } let x = self.tmp(); l!(self, "{x} = getelementptr inbounds nuw i8, ptr {p}, i64 {n}"); x }
    fn copy(&mut self, t: T, to: &str, from: &str) { let (a, n) = (self.p.types.align(t), self.p.types.size(t)); l!(self, "call void @llvm.memcpy.p0.p0.i64(ptr align {a} {to}, ptr align {a} {from}, i64 {n}, i1 false)") }
    fn store(&mut self, t: T, x: &str, to: &str) {
        if t == BOOL { let y = self.tmp(); l!(self, "{y} = zext i1 {x} to i8"); l!(self, "store i8 {y}, ptr {to}, align 1"); return }
        l!(self, "store {} {x}, ptr {to}, align {}", self.t(t), self.p.types.align(t))
    }
    fn load(&mut self, t: T, from: &str) -> String {
        let x = self.tmp();
        if t == BOOL { let y = self.tmp(); l!(self, "{y} = load i8, ptr {from}, align 1, !range !{{i8 0, i8 2}}"); l!(self, "{x} = trunc nuw i8 {y} to i1"); return x }
        l!(self, "{x} = load {}, ptr {from}, align {}", self.t(t), self.p.types.align(t));
        x
    }

    // ── statements
    fn all(&mut self, b: &'a [St]) { for s in b { self.st(s) } }
    fn when(&mut self, c: &'a Ex, yes: &str, no: &str) {
        match &c.k {
            X::Not(a) => self.when(a, no, yes),
            X::Both(a, b) => { let m = self.block(); self.when(a, &m, no); self.open(&m); self.when(b, yes, no) }
            X::Either(a, b) => { let m = self.block(); self.when(a, yes, &m); self.open(&m); self.when(b, yes, no) }
            X::Int(n) => { let to = if *n != 0 { yes } else { no }; self.end(&format!("br label %{to}")) }
            _ => { let x = self.ex(c); self.end(&format!("br i1 {x}, label %{yes}, label %{no}")) }
        }
    }
    fn st(&mut self, s: &'a St) {
        match s {
            St::Ex(e) => { self.drop(e); }
            St::New(l, v) if self.aggregate(v.t) => { let a = self.place(l); self.into(v, &a, true) }
            St::New(l, v) => { let x = self.ex(v); let a = self.place(l); self.store(l.t, &x, &a) }
            St::If(c, a, b) => {
                let (x, y, z) = (self.block(), self.block(), self.block());
                self.when(c, &x, if b.is_empty() { &z } else { &y });
                self.open(&x);
                self.all(a);
                self.jump(&z);
                if !b.is_empty() { self.open_after(&y); self.all(b); self.jump(&z) }
                self.open_after(&z);
            }
            St::Loop { before, after, step, body } => {
                let (top, turn, next, out) = (self.block(), self.block(), self.block(), self.block());
                self.open(&top);
                if let Some(c) = before { self.when(c, &turn, &out); self.open_after(&turn) }
                self.loops.push((out.clone(), next.clone()));
                self.all(body);
                self.loops.pop();
                self.open(&next);
                if let Some(e) = step { self.drop(e) }
                match after { Some(c) => self.when(c, &top, &out), None => self.jump(&top) }
                self.open_after(&out);
            }
            St::Switch(e, b) => {
                let x = self.ex(e);
                fn find<'b>(b: &'b [St], v: &mut Vec<Option<i128>>) {
                    for s in b { match s { St::Case(n) => v.push(Some(*n)), St::Other => v.push(None), St::Block(b) => find(b, v), St::If(_, a, b) => { find(a, v); find(b, v) } St::Loop { body, .. } => find(body, v), _ => {} } }
                }
                let mut all = vec![];
                find(b, &mut all);
                let out = self.block();
                let (mut cases, mut other) = (vec![], None);
                for c in all { let l = self.block(); match c { Some(n) => cases.push((n, l)), None => other = Some(l) } }
                let t = self.t(e.t);
                let list: String = cases.iter().map(|(n, l)| format!(" {t} {n}, label %{l}")).collect();
                self.end(&format!("switch {t} {x}, label %{} [{list} ]", other.as_ref().unwrap_or(&out)));
                let next = self.loops.last().map_or(String::new(), |l| l.1.clone());
                self.loops.push((out.clone(), next));
                self.cases.push(cases);
                self.others.push(other);
                self.all(b);
                (self.loops.pop(), self.cases.pop(), self.others.pop());
                self.open(&out);
            }
            St::Case(n) => { let l = self.cases.last().unwrap().iter().find(|c| c.0 == *n).unwrap().1.clone(); self.open(&l) }
            St::Other => { let l = self.others.last().unwrap().clone().unwrap(); self.open(&l) }
            St::Label(l) => self.open(&format!("L{l}")),
            St::Goto(l) => self.end(&format!("br label %L{l}")),
            St::Break => { let l = self.loops.last().unwrap().0.clone(); self.end(&format!("br label %{l}")) }
            St::Continue => { let l = self.loops.last().unwrap().1.clone(); self.end(&format!("br label %{l}")) }
            St::Block(b) => self.all(b),
            St::Zero(e) => { let (a, t) = (self.place(e), &self.p.types); let (al, n) = (t.align(e.t), t.size(e.t)); l!(self, "call void @llvm.memset.p0.i64(ptr align {al} {a}, i8 0, i64 {n}, i1 false)") }
            St::Ret(None) => self.end("ret void"),
            St::Ret(Some(e)) => {
                let t = self.back;
                match self.way(t) {
                    Way::None => { self.drop(e); self.end("ret void") }
                    Way::Plain(ty, _) if self.aggregate(t) => { let a = self.held(e); let x = self.tmp(); l!(self, "{x} = load {ty}, ptr {a}, align 8"); self.end(&format!("ret {ty} {x}")) }
                    Way::Plain(ty, _) => { let x = self.ex(e); self.end(&format!("ret {ty} {x}")) }
                    Way::Memory => { self.into(e, "%r", true); self.end("ret void") }
                    Way::Parts(all) => {
                        let a = self.held(e);
                        let v = self.pack(&all, t, &a);
                        if v.len() == 1 { self.end(&format!("ret {} {}", all[0], v[0])); return }
                        let (x, y) = (self.tmp(), self.tmp());
                        let ty = format!("{{{}}}", all.join(", "));
                        l!(self, "{x} = insertvalue {ty} poison, {} {}, 0", all[0], v[0]);
                        l!(self, "{y} = insertvalue {ty} {x}, {} {}, 1", all[1], v[1]);
                        self.end(&format!("ret {ty} {y}"));
                    }
                }
            }
        }
    }
    fn open_after(&mut self, b: &str) { self.open(b) }
    fn pack(&mut self, all: &[&str], t: T, from: &str) -> Vec<String> {
        let room = if self.p.types.size(t) % 8 == 0 { from.to_string() } else { let r = self.slot16(); self.copy(t, &r, from); r };
        all.iter().enumerate().map(|(j, ty)| { let a = self.further(&room, j as u64 * 8); let x = self.tmp(); l!(self, "{x} = load {ty}, ptr {a}, align 8"); x }).collect()
    }
    /// For what it does alone.
    fn drop(&mut self, e: &'a Ex) {
        match &e.k { X::Cast(a) if e.t == VOID => self.drop(a), X::Then(a, b) => { self.drop(a); self.drop(b) } X::Load(p) => { self.place(p); }
            _ if self.aggregate(e.t) => { self.held(e); } _ => { self.ex(e); } }
    }

    // ── places, and values in memory
    fn place(&mut self, e: &'a Ex) -> String {
        match &e.k {
            X::Local(i) => format!("%v{i}"),
            X::Global(g) => format!("@{}", self.gname(&self.p.globals[*g as usize])),
            X::Deref(p) => self.ex(p),
            X::Field(p, at) => { let a = self.place(p); self.further(&a, *at) }
            X::With(s, p) => { self.all(s); self.place(p) }
            x => panic!("no place: {x:?}"),
        }
    }
    /// Where a record lies: its own place, or one for now.
    fn held(&mut self, e: &'a Ex) -> String {
        if let X::Load(p) = &e.k { return self.place(p) }
        if let X::Set(p, v) = &e.k { let a = self.place(p); self.into(v, &a, false); return a }
        let s = self.slot(e.t);
        self.into(e, &s, true);
        s
    }
    /// `new`: nothing has seen the place yet, so a function can make its answer there.
    fn into(&mut self, e: &'a Ex, to: &str, new: bool) {
        match &e.k {
            X::Load(p) => { let a = self.place(p); if a != to { self.copy(e.t, to, &a) } }
            X::If(c, a, b) => {
                let (x, y, z) = (self.block(), self.block(), self.block());
                self.when(c, &x, &y);
                self.open(&x); self.into(a, to, new); self.jump(&z);
                self.open_after(&y); self.into(b, to, new); self.jump(&z);
                self.open_after(&z);
            }
            X::Then(a, b) => { self.drop(a); self.into(b, to, new) }
            X::With(s, v) => { self.all(s); self.into(v, to, new) }
            X::Set(..) => { let a = self.held(e); self.copy(e.t, to, &a) }
            X::Call(f, v) => { self.call(f, v, e.t, Some(to), new); }
            x => panic!("no record: {x:?}"),
        }
    }
    fn call(&mut self, f: &'a Ex, args: &'a [Ex], back: T, to: Option<&str>, new: bool) -> String {
        let Ty::Ptr(ft) = self.p.types.at(f.t) else { unreachable!() };
        let Ty::Fun(_, params) = self.p.types.at(*ft) else { unreachable!() };
        let (mut never, mut callee) = (false, None);
        if let X::Fun(i) = f.k {
            let f = &self.p.funs[i as usize];
            never = f.marks.never;
            if MATH.contains(&&*f.name) { let v: Vec<String> = args.iter().map(|a| format!("double {}", self.ex(a))).collect(); let x = self.tmp(); l!(self, "{x} = call double @llvm.{}.f64({})", f.name, v.join(", ")); return x }
            if f.name == "memcpy" { let v: Vec<String> = args.iter().map(|a| self.ex(a)).collect(); l!(self, "call void @llvm.memcpy.p0.p0.i64(ptr {}, ptr {}, i64 {}, i1 false)", v[0], v[1], v[2]); return v[0].clone() }
            if f.name == "memset" { let v: Vec<String> = args.iter().map(|a| self.ex(a)).collect(); let b = self.tmp(); l!(self, "{b} = trunc i32 {} to i8", v[1]); l!(self, "call void @llvm.memset.p0.i64(ptr {}, i8 {b}, i64 {}, i1 false)", v[0], v[2]); return v[0].clone() }
            callee = Some(format!("@{}", self.fname(f)));
        }
        let callee = match callee { Some(c) => c, None => self.ex(f) };
        let mut v: Vec<String> = vec![];
        let mut room = String::new();
        if self.aggregate(back) {
            // The function may look at what was in the place while it makes the new value.
            room = match to { Some(to) if new => to.into(), _ => self.slot(back) };
            if let Way::Memory = self.way(back) { v.push(format!("ptr sret([{} x i8]) align {} {room}", self.p.types.size(back), self.p.types.align(back))) }
        }
        for (w, a) in self.ways(params, back).into_iter().zip(args) {
            match w {
                Way::None => {}
                Way::Plain(ty, _) if self.aggregate(a.t) => { let p = self.held(a); let x = self.tmp(); l!(self, "{x} = load {ty}, ptr {p}, align 8"); v.push(format!("{ty} {x}")) }
                Way::Plain(ty, x) => { let e = self.ex(a); v.push(format!("{ty}{x} {e}")) }
                Way::Parts(all) => { let p = self.held(a); let parts = self.pack(&all, a.t, &p); for (t, x) in all.iter().zip(parts) { v.push(format!("{t} {x}")) } }
                Way::Memory => {
                    let mut p = self.held(a);
                    // A later argument could change the place, and on ARM the function may.
                    if (self.cpu.arm || args.len() > 1) && matches!(a.k, X::Load(_)) { let c = self.slot(a.t); self.copy(a.t, &c, &p); p = c }
                    v.push(if self.cpu.arm { format!("ptr {p}") } else { format!("ptr byval([{} x i8]) align {} {p}", self.p.types.size(a.t), self.p.types.align(a.t).max(8)) })
                }
            }
        }
        let (ans, mark) = (self.answer(back), if never { " #1" } else { "" });
        let args = v.join(", ");
        if ans == "void" { l!(self, "call void {callee}({args}){mark}") }
        let x = if ans == "void" { String::new() } else { let x = self.tmp(); l!(self, "{x} = call {ans} {callee}({args}){mark}"); x };
        if never { self.end("unreachable"); return if ans == "void" { String::new() } else { "poison".into() } }
        if !self.aggregate(back) { return x }
        match self.way(back) {
            Way::Plain(ty, _) => l!(self, "store {ty} {x}, ptr {room}, align 8"),
            Way::Parts(all) => {
                let parts = if all.len() == 1 { vec![x] } else { (0..all.len()).map(|j| { let y = self.tmp(); l!(self, "{y} = extractvalue {ans} {x}, {j}"); y }).collect() };
                self.unpack(&all, &parts, back, &room);
            }
            _ => {}
        }
        if let Some(to) = to.filter(|to| *to != room) { self.copy(back, to, &room) }
        room
    }

    // ── numbers and pointers
    fn ex(&mut self, e: &'a Ex) -> String {
        match &e.k {
            X::Int(n) => match self.p.types.at(e.t) { Ty::Ptr(_) => if *n == 0 { "null".into() } else { format!("inttoptr (i64 {n} to ptr)") }, Ty::Bool => if *n == 0 { "false".into() } else { "true".into() }, _ => n.to_string() },
            X::F(x) => format!("0x{:016X}", x.to_bits()),
            X::Load(p) => { let a = self.place(p); self.load(e.t, &a) }
            X::Addr(p) => self.place(p),
            X::Fun(f) => format!("@{}", self.fname(&self.p.funs[*f as usize])),
            X::Local(_) | X::Global(_) | X::Deref(_) | X::Field(..) => panic!("a place, not its value"),
            X::Bin(op, a, z) => {
                let t = a.t;
                let (x, y) = (self.ex(a), self.ex(z));
                self.bin(*op, t, &x, &y)
            }
            X::Step(p, i) => {
                let Ty::Ptr(t) = *self.p.types.at(p.t) else { unreachable!() };
                let (p, i) = (self.ex(p), self.ex(i));
                self.step(t, &p, &i)
            }
            X::Apart(a, z) => {
                let Ty::Ptr(t) = *self.p.types.at(a.t) else { unreachable!() };
                let (a, z) = (self.ex(a), self.ex(z));
                let (x, y, d) = (self.tmp(), self.tmp(), self.tmp());
                l!(self, "{x} = ptrtoint ptr {a} to i64");
                l!(self, "{y} = ptrtoint ptr {z} to i64");
                l!(self, "{d} = sub i64 {x}, {y}");
                let n = self.p.types.size(t);
                if n == 1 { return d }
                let q = self.tmp();
                l!(self, "{q} = sdiv exact i64 {d}, {n}");
                q
            }
            X::Neg(a) => { let x = self.ex(a); let y = self.tmp(); if e.t == F64 { l!(self, "{y} = fneg double {x}") } else { l!(self, "{y} = sub {}{} 0, {x}", if self.p.types.signed(e.t) { "nsw " } else { "" }, self.t(e.t)) } y }
            X::Flip(a) => { let x = self.ex(a); let y = self.tmp(); l!(self, "{y} = xor {} {x}, -1", self.t(e.t)); y }
            X::Not(a) => { let x = self.ex(a); let y = self.tmp(); l!(self, "{y} = xor i1 {x}, true"); y }
            X::Cast(a) => { if e.t == VOID { self.drop(a); return String::new() } let x = self.ex(a); self.cast(a.t, e.t, x) }
            X::Both(..) | X::Either(..) => {
                let both = matches!(e.k, X::Both(..));
                let (X::Both(a, b) | X::Either(a, b)) = &e.k else { unreachable!() };
                let (m, z) = (self.block(), self.block());
                let x = self.ex(a);
                self.start();
                let from = self.at.clone();
                self.end(&if both { format!("br i1 {x}, label %{m}, label %{z}") } else { format!("br i1 {x}, label %{z}, label %{m}") });
                self.open(&m);
                let y = self.ex(b);
                self.start();
                let to = self.at.clone();
                self.jump(&z);
                self.open_after(&z);
                let r = self.tmp();
                l!(self, "{r} = phi i1 [ {}, %{from} ], [ {y}, %{to} ]", !both);
                r
            }
            X::If(c, a, b) => {
                let (x, y, z) = (self.block(), self.block(), self.block());
                self.when(c, &x, &y);
                self.open(&x);
                let p = self.ex(a);
                self.start();
                let from = self.at.clone();
                self.jump(&z);
                self.open_after(&y);
                let q = self.ex(b);
                self.start();
                let to = self.at.clone();
                self.jump(&z);
                self.open_after(&z);
                if e.t == VOID { return String::new() }
                let r = self.tmp();
                l!(self, "{r} = phi {} [ {p}, %{from} ], [ {q}, %{to} ]", self.t(e.t));
                r
            }
            X::Then(a, b) => { self.drop(a); self.ex(b) }
            X::With(s, v) => { self.all(s); if v.t == VOID { self.drop(v); String::new() } else { self.ex(v) } }
            X::Call(f, v) => self.call(f, v, e.t, None, true),
            X::Set(p, v) => {
                if self.aggregate(e.t) { self.held(e); return String::new() }
                let x = self.ex(v);
                let a = self.place(p);
                self.store(e.t, &x, &a);
                x
            }
            X::Change(p, op, ct, z, old) => {
                let a = self.place(p);
                let was = self.load(e.t, &a);
                let y = self.ex(z);
                let new = if let Ty::Ptr(t) = *self.p.types.at(e.t) {
                    let y = if *op == Op::Sub { let n = self.tmp(); l!(self, "{n} = sub i64 0, {y}"); n } else { y };
                    self.step(t, &was, &y)
                } else {
                    let w = self.cast(e.t, *ct, was.clone());
                    let n = self.bin(*op, *ct, &w, &y);
                    self.cast(*ct, e.t, n)
                };
                self.store(e.t, &new, &a);
                if *old { was } else { new }
            }
            X::Do(What::Never, _) => { self.end("unreachable"); String::new() }
            X::Do(What::Expect(y), v) => { let x = self.ex(&v[0]); let r = self.tmp(); l!(self, "{r} = call i1 @llvm.expect.i1(i1 {x}, i1 {y})"); r }
            X::Do(What::Zeros, v) => { let x = self.ex(&v[0]); let (r, t) = (self.tmp(), self.tmp()); l!(self, "{r} = call i64 @llvm.ctlz.i64(i64 {x}, i1 true)"); l!(self, "{t} = trunc i64 {r} to i32"); t }
            X::Do(What::Over(op), v) => {
                let (x, y, p) = (self.ex(&v[0]), self.ex(&v[1]), self.ex(&v[2]));
                let (t, r, n, o) = (self.t(v[0].t), self.tmp(), self.tmp(), self.tmp());
                l!(self, "{r} = call {{{t}, i1}} @llvm.{}{}.with.overflow.{t}({t} {x}, {t} {y})", if self.p.types.signed(v[0].t) { "s" } else { "u" }, match op { Op::Add => "add", Op::Sub => "sub", _ => "mul" });
                l!(self, "{n} = extractvalue {{{t}, i1}} {r}, 0");
                l!(self, "{o} = extractvalue {{{t}, i1}} {r}, 1");
                self.store(v[0].t, &n, &p);
                o
            }
        }
    }
    fn step(&mut self, t: T, p: &str, i: &str) -> String {
        let x = self.tmp();
        let n = self.p.types.size(t);
        l!(self, "{x} = getelementptr inbounds {}, ptr {p}, i64 {i}", match n { 1 | 2 | 4 | 8 => format!("i{}", n * 8), n => format!("[{n} x i8]") });
        x
    }
    fn bin(&mut self, op: Op, t: T, x: &str, y: &str) -> String {
        let r = self.tmp();
        let (s, f) = (self.p.types.signed(t), t == F64);
        let nsw = if s { " nsw" } else { "" };
        let o = match op {
            Op::Add => if f { "fadd".into() } else { format!("add{nsw}") }, Op::Sub => if f { "fsub".into() } else { format!("sub{nsw}") }, Op::Mul => if f { "fmul".into() } else { format!("mul{nsw}") },
            Op::Div => if f { "fdiv" } else if s { "sdiv" } else { "udiv" }.to_string(), Op::Rem => if s { "srem" } else { "urem" }.into(),
            Op::And => "and".into(), Op::Or => "or".into(), Op::Xor => "xor".into(), Op::Shl => "shl".into(), Op::Shr => if s { "ashr" } else { "lshr" }.into(),
            _ => { let c = match op { Op::Eq => if f { "oeq" } else { "eq" }, Op::Ne => if f { "une" } else { "ne" }, o => match (o, f, s) { (Op::Lt, true, _) => "olt", (Op::Le, true, _) => "ole", (Op::Gt, true, _) => "ogt", (_, true, _) => "oge", (Op::Lt, _, true) => "slt", (Op::Le, _, true) => "sle", (Op::Gt, _, true) => "sgt", (_, _, true) => "sge", (Op::Lt, ..) => "ult", (Op::Le, ..) => "ule", (Op::Gt, ..) => "ugt", _ => "uge" } }; format!("{} {c}", if f { "fcmp" } else { "icmp" }) }
        };
        l!(self, "{r} = {o} {} {x}, {y}", self.t(t));
        r
    }
    fn cast(&mut self, from: T, to: T, x: String) -> String {
        let ty = &self.p.types;
        if from == to { return x }
        let (a, z) = (ty.at(from), ty.at(to));
        let bits = |t: &Ty| match t { Ty::Bool => 1, Ty::Int(b, _) => *b, _ => 64 };
        let how = match (a, z) {
            (Ty::Ptr(_), Ty::Ptr(_)) => return x,
            (_, Ty::Bool) => { let r = self.tmp(); if from == F64 { l!(self, "{r} = fcmp une double {x}, 0.0") } else { l!(self, "{r} = icmp ne {} {x}, {}", self.t(from), if let Ty::Ptr(_) = a { "null" } else { "0" }) } return r }
            (Ty::Ptr(_), _) => "ptrtoint",
            (_, Ty::Ptr(_)) => "inttoptr",
            (Ty::F64, Ty::Int(_, s)) => if *s { "fptosi" } else { "fptoui" },
            (Ty::Int(_, true), Ty::F64) => "sitofp",
            (_, Ty::F64) => "uitofp",
            _ if bits(a) == bits(z) => return x,
            _ if bits(a) > bits(z) => "trunc",
            (Ty::Int(_, true), _) => "sext",
            _ => "zext",
        };
        let r = self.tmp();
        l!(self, "{r} = {how} {} {x} to {}", self.t(from), self.t(to));
        r
    }
}
