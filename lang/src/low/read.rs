//! The text that `gen.rs` and `rt.h` write, read into the tree.
use super::tree::*;
use std::collections::HashMap;

#[derive(Clone, Copy, PartialEq, Debug)]
enum K<'a> { Id(&'a str), Int(u64, T), F(f64), Str(&'a [u8]), P(&'static str), End }
const PUNCT: &[&str] = &["...", "<<=", ">>=", "##", "->", "++", "--", "<<", ">>", "<=", ">=", "==", "!=", "&&", "||", "+=", "-=", "*=", "/=", "%=", "&=", "|=", "^=", "#",
    "+", "-", "*", "/", "%", "&", "|", "^", "~", "!", "<", ">", "=", "?", ":", ";", ",", ".", "(", ")", "[", "]", "{", "}"];
struct Macro<'a> { params: Option<Vec<&'a str>>, body: Vec<K<'a>> }

fn lex<'a>(line: &'a str, out: &mut Vec<K<'a>>) {
    let b = line.as_bytes();
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        if c == b' ' || c == b'\t' || c == b'\r' || c == b'\n' || c == b'\\' { i += 1; continue }
        if c == b'/' && b.get(i + 1) == Some(&b'/') { while i < b.len() && b[i] != b'\n' { i += 1 } continue }
        if c.is_ascii_alphabetic() || c == b'_' {
            let s = i;
            while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_') { i += 1 }
            out.push(K::Id(&line[s..i]));
        } else if c.is_ascii_digit() || (c == b'.' && b.get(i + 1).is_some_and(|c| c.is_ascii_digit())) {
            let s = i;
            let hex = c == b'0' && matches!(b.get(i + 1), Some(b'x' | b'X'));
            if hex { i += 2 }
            while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'.' || (!hex && (b[i] == b'-' || b[i] == b'+') && matches!(b[i - 1], b'e' | b'E'))) { i += 1 }
            let t = &line[s..i];
            if !hex && t.contains(['.', 'e', 'E']) { out.push(K::F(t.parse().unwrap())); continue }
            let digits = t.trim_end_matches(['u', 'U', 'l', 'L']);
            let (n, unsigned, long) = (if hex { u64::from_str_radix(&digits[2..], 16) } else { digits.parse() }.unwrap(), t.contains(['u', 'U']), t.contains(['l', 'L']));
            out.push(K::Int(n, match (unsigned, long || n > if unsigned || hex { u32::MAX as u64 } else { i32::MAX as u64 }) { (false, false) => if n > i32::MAX as u64 { U32 } else { I32 }, (true, false) => U32, (false, true) => if n > i64::MAX as u64 { U64 } else { I64 }, _ => U64 }));
        } else if c == b'"' || c == b'\'' {
            let mut v = vec![];
            i += 1;
            while b[i] != c {
                if b[i] != b'\\' { v.push(b[i]); i += 1; continue }
                i += 1;
                if b[i].is_ascii_digit() {
                    let (mut n, mut k) = (0u32, 0);
                    while k < 3 && (b'0'..b'8').contains(&b[i]) { n = n * 8 + (b[i] - b'0') as u32; i += 1; k += 1 }
                    v.push(n as u8);
                } else { v.push(match b[i] { b'n' => b'\n', b't' => b'\t', b'r' => b'\r', x => x }); i += 1 }
            }
            i += 1;
            out.push(if c == b'"' { K::Str(Box::leak(v.into_boxed_slice())) } else { K::Int(v[0] as u64, I32) });
        } else {
            let p = PUNCT.iter().find(|p| line[i..].starts_with(**p)).unwrap_or_else(|| panic!("`{}`", &line[i..i + 1]));
            out.push(K::P(p));
            i += p.len();
        }
    }
}
/// Names with a text of their own, as `rt.h` has them.
struct Names<'a> { all: HashMap<&'a str, Macro<'a>>, head: &'a str, once: bool }
/// Between the workers of one program: what a worker calls its own is not there for the next one.
const HEADED: K = K::P("end of the head");
const NEXT: K = K::P("next worker");
impl<'a> Names<'a> {
    fn file(&mut self, text: &'a str, out: &mut Vec<K<'a>>) {
        let mut on: Vec<(bool, bool)> = vec![]; // whether this part counts, and whether one did
        let (mut at, mut held) = (0, vec![]);
        while at < text.len() {
            let mut end = text[at..].find('\n').map_or(text.len(), |n| at + n);
            if text.as_bytes()[at] == b'#' { while text[at..end].ends_with('\\') { end = text[end + 1..].find('\n').map_or(text.len(), |n| end + 1 + n) } }
            let line = &text[at..end];
            at = end + 1;
            let Some(d) = line.strip_prefix('#') else { if on.iter().all(|o| o.0) { lex(line, &mut held) } continue };
            let (word, rest) = d.trim_start().split_once(' ').unwrap_or((d, ""));
            let rest = rest.split("//").next().unwrap().trim();
            match word.trim() {
                "ifdef" | "ifndef" => { let y = self.all.contains_key(rest) == (word == "ifdef"); on.push((y, y)) }
                "elif" => { let o = on.last_mut().unwrap(); let y = !o.1 && self.all.contains_key(rest.trim_start_matches("defined(").trim_end_matches(')')); *o = (y, o.1 | y) }
                "else" => { let o = on.last_mut().unwrap(); *o = (!o.1, true) }
                "endif" => { on.pop(); }
                _ if !on.iter().all(|o| o.0) => {}
                "define" => {
                    let n = rest.find(|c: char| !c.is_alphanumeric() && c != '_').unwrap_or(rest.len());
                    let (name, mut tail) = rest.split_at(n);
                    let mut params = None;
                    if let Some(t) = tail.strip_prefix('(') { let (p, t) = t.split_once(')').unwrap(); params = Some(p.split(',').map(|p| p.trim()).collect()); tail = t }
                    let mut body = vec![];
                    lex(tail, &mut body);
                    self.flush(&mut held, out);
                    self.all.insert(name, Macro { params, body });
                }
                "include" => { self.flush(&mut held, out); if rest.starts_with('"') && !std::mem::replace(&mut self.once, true) { let h = self.head; self.file(h, out); out.push(HEADED) } }
                _ => {}
            }
        }
        self.flush(&mut held, out);
    }
    fn flush(&self, held: &mut Vec<K<'a>>, out: &mut Vec<K<'a>>) { self.expand(held, out, &mut vec![]); held.clear() }
    fn expand(&self, from: &[K<'a>], out: &mut Vec<K<'a>>, busy: &mut Vec<&'a str>) {
        let mut i = 0;
        while i < from.len() {
            let t = from[i];
            i += 1;
            let K::Id(n) = t else { out.push(t); continue };
            let Some((name, m)) = self.all.get_key_value(n).filter(|_| !busy.contains(&n)) else { out.push(t); continue };
            let mut args: Vec<&[K<'a>]> = vec![];
            if m.params.is_some() {
                if from.get(i) != Some(&K::P("(")) { out.push(t); continue }
                let (mut deep, mut s) = (0, i + 1);
                loop {
                    match from[i] {
                        K::P("(" | "[" | "{") => deep += 1,
                        K::P(")" | "]" | "}") => { deep -= 1; if deep == 0 { args.push(&from[s..i]); i += 1; break } }
                        // A comma between braces still divides, as in C.
                        K::P(",") if deep == 1 => { args.push(&from[s..i]); s = i + 1 }
                        _ => {}
                    }
                    i += 1;
                }
            }
            let mut body: Vec<K<'a>> = vec![];
            let params = m.params.as_deref().unwrap_or(&[]);
            let of = |t: &K<'a>| if let K::Id(n) = t { params.iter().position(|p| p == n) } else { None };
            let mut j = 0;
            while j < m.body.len() {
                let t = m.body[j];
                if m.body.get(j + 1) == Some(&K::P("##")) {
                    let mut s = String::new();
                    loop {
                        match of(&m.body[j]).map_or(m.body[j], |p| args[p][0]) { K::Id(n) => s += n, K::Int(n, _) => s += &n.to_string(), x => panic!("{x:?}") }
                        if m.body.get(j + 1) != Some(&K::P("##")) { break }
                        j += 2;
                    }
                    body.push(K::Id(Box::leak(s.into_boxed_str())));
                } else if let Some(p) = of(&t) { self.expand(args[p], &mut body, busy) } else { body.push(t) }
                j += 1;
            }
            busy.push(name);
            self.expand(&body, out, busy);
            busy.pop();
        }
    }
}

const HEAD: &str = "void *memcpy(void *, const void *, size_t), *memset(void *, int, size_t), *memmove(void *, const void *, size_t), *memchr(const void *, int, size_t); int memcmp(const void *, const void *, size_t); size_t strlen(const char *);\n";
#[derive(Clone, Copy)]
enum Name { Type(T), Local(u32), Global(u32), Fun(u32), Int(i128) }
#[derive(Default, Clone)]
struct Spec { typedef: bool, fixed: bool, own: bool, outside: bool, marks: Marks }
struct Read<'a> {
    k: Vec<K<'a>>,
    i: usize,
    p: Program,
    names: Vec<HashMap<&'a str, Name>>,
    tags: HashMap<&'a str, T>,
    texts: HashMap<&'a [u8], u32>,
    /// The parameters of the function type that was read last, and which of them nothing else points into.
    /// Whether the pointer that was just declared is itself constant: `T *const p`, and not `const T *p`.
    still: Option<bool>,
    params: Vec<(Option<&'a str>, bool)>,
    f: Fun,
    labels: HashMap<&'a str, u32>,
    back: T,
    /// What is put after the names that a worker keeps to itself.
    own: String,
}
pub fn read(texts: &[&str], head: &str, mac: bool) -> Program {
    // The names live as long as the reading.
    let mut names = Names { all: HashMap::new(), head, once: false };
    if mac { names.all.insert("__APPLE__", Macro { params: None, body: vec![] }); }
    let mut k = vec![];
    lex(HEAD, &mut k);
    for (i, t) in texts.iter().enumerate() { if i > 0 { k.push(NEXT) } names.file(t, &mut k) }
    k.push(K::End);
    let mut r = Read { k, i: 0, p: Program::default(), names: vec![HashMap::new()], tags: HashMap::new(), texts: HashMap::new(), params: vec![], still: None, f: Fun::default(), labels: HashMap::new(), back: VOID, own: String::new() };
    for (n, t) in [("void", VOID), ("bool", BOOL), ("char", I8), ("int8_t", I8), ("uint8_t", U8), ("int", I32), ("int32_t", I32), ("uint32_t", U32), ("int64_t", I64), ("uint64_t", U64), ("size_t", U64), ("double", F64), ("__uint128_t", U128)] { r.names[0].insert(n, Name::Type(t)); }
    let (s, u) = (r.p.types.of(Ty::Int(16, true)), r.p.types.of(Ty::Int(16, false)));
    r.names[0].insert("int16_t", Name::Type(s));
    r.names[0].insert("uint16_t", Name::Type(u));
    for (n, v) in [("true", 1), ("false", 0)] { r.names[0].insert(n, Name::Int(v)); }
    let (mut base, mut n) = ((HashMap::new(), HashMap::new()), 0);
    loop {
        match r.k[r.i] {
            K::End => break,
            HEADED => base = (r.names[0].clone(), r.tags.clone()),
            NEXT => {
                n += 1;
                let all = std::mem::replace(&mut r.names[0], base.0.clone());
                r.names[0].extend(all.into_iter().filter(|(_, v)| match v { Name::Fun(f) => !r.p.funs[*f as usize].own, Name::Global(g) => !r.p.globals[*g as usize].own, _ => false }));
                (r.tags, r.own) = (base.1.clone(), format!(".{n}"));
            }
            _ => { r.top(); continue }
        }
        r.i += 1;
    }
    r.p
}
fn b(e: Ex) -> Box<Ex> { Box::new(e) }
fn int(t: T, n: i128) -> Ex { Ex { t, k: X::Int(n) } }
fn place(e: &Ex) -> bool { match &e.k { X::Local(_) | X::Global(_) | X::Deref(_) | X::Field(..) => true, X::With(_, e) => place(e), _ => false } }
impl<'a> Read<'a> {
    fn now(&self) -> K<'a> { self.k[self.i] }
    fn next(&mut self) -> K<'a> { self.i += 1; self.k[self.i - 1] }
    fn is(&self, p: &str) -> bool { matches!(self.k[self.i], K::P(x) if x == p) || matches!(self.k[self.i], K::Id(x) if x == p) }
    fn eat(&mut self, p: &str) -> bool { let y = self.is(p); self.i += y as usize; y }
    #[track_caller]
    fn must(&mut self, p: &str) { if !self.eat(p) { self.wrong(&format!("`{p}` is missing")) } }
    #[track_caller]
    fn wrong(&self, why: &str) -> ! { panic!("{why} in {} at {:?}", self.f.name, &self.k[self.i.saturating_sub(16)..(self.i + 8).min(self.k.len())]) }
    fn id(&mut self) -> &'a str { match self.next() { K::Id(n) => n, _ => { self.i -= 1; self.wrong("a name is missing") } } }
    fn find(&self, n: &str) -> Option<Name> { self.names.iter().rev().find_map(|m| m.get(n).copied()) }
    fn ty(&self, t: T) -> &Ty { self.p.types.at(t) }

    // ── types
    fn starts(&self) -> bool {
        let K::Id(n) = self.now() else { return false };
        matches!(n, "const" | "struct" | "union" | "enum" | "static" | "extern" | "unsigned" | "signed" | "long" | "short" | "typedef" | "inline" | "__typeof__" | "_Noreturn" | "__attribute__" | "volatile") || matches!(self.find(n), Some(Name::Type(_)))
    }
    fn marks(&mut self, m: &mut Marks) {
        self.must("(");
        let mut deep = 1;
        while deep > 0 { match self.next() { K::P("(") => deep += 1, K::P(")") => deep -= 1, K::Id("cold") => m.cold = true, K::Id("noinline") => m.apart = true, K::Id("malloc") => m.fresh = true, K::Id("used") => m.used = true, _ => {} } }
    }
    fn spec(&mut self) -> (Spec, T) {
        let (mut s, mut t, mut unsigned, mut long) = (Spec::default(), None, None, 0);
        loop {
            let K::Id(n) = self.now() else { break };
            match n {
                "typedef" => s.typedef = true,
                "const" => s.fixed = true,
                "volatile" | "signed" => {}
                "static" => s.own = true,
                "extern" => s.outside = true,
                "inline" => s.marks.inline = true,
                "_Noreturn" => s.marks.never = true,
                "unsigned" => unsigned = Some(true),
                "long" => long += 1,
                "short" => long = -1,
                "__attribute__" => { self.i += 1; self.marks(&mut s.marks); continue }
                "__typeof__" => { self.i += 1; self.must("("); let e = self.expr(); self.must(")"); t = Some(e.t); continue }
                "struct" | "union" => { self.i += 1; t = Some(self.record(n == "union")); continue }
                "enum" => {
                    self.i += 1;
                    if !self.is("{") { self.id(); }
                    if self.eat("{") { let mut n = 0; while !self.eat("}") { let k = self.id(); if self.eat("=") { let e = self.cond(); n = self.constant(&e) } self.names.last_mut().unwrap().insert(k, Name::Int(n)); n += 1; self.eat(","); } }
                    t = Some(I32);
                    continue;
                }
                n => match self.find(n) { Some(Name::Type(x)) if t.is_none() && unsigned.is_none() && long == 0 || matches!(n, "int" | "char") && t.is_none() => t = Some(if let Some(Name::Type(x)) = self.find(n) { x } else { unreachable!("{x}") }), _ => break },
            }
            self.i += 1;
        }
        let t = match (t, unsigned.is_some(), long) {
            (Some(I8), true, _) => U8,
            (None | Some(I32), u, 0) if t.is_some() || u => if u { U32 } else { I32 },
            (None | Some(I32), u, -1) => self.p.types.of(Ty::Int(16, !u)),
            (None | Some(I32), u, _) if long > 0 => if u { U64 } else { I64 },
            (Some(t), ..) => t,
            _ => self.wrong("a type is missing"),
        };
        (s, t)
    }
    fn record(&mut self, union: bool) -> T {
        let tag = if let K::Id(n) = self.now() { self.i += 1; Some(n) } else { None };
        let known = tag.and_then(|n| self.tags.get(n).copied());
        let t = known.unwrap_or_else(|| {
            self.p.types.recs.push(Rec { name: tag.unwrap_or("").into(), union, ..Default::default() });
            let t = self.p.types.of(Ty::Rec(self.p.types.recs.len() as u32 - 1));
            if let Some(n) = tag { self.tags.insert(n, t); }
            t
        });
        if !self.eat("{") { return t }
        let (mut fields, mut size, mut align) = (vec![], 0u64, 1u64);
        while !self.eat("}") {
            let (_, base) = self.spec();
            loop {
                let (n, ft) = self.declared(base);
                let a = self.p.types.align(ft);
                let at = if union { 0 } else { size.next_multiple_of(a) };
                size = size.max(at + self.p.types.size(ft));
                align = align.max(a);
                fields.push((n.unwrap_or("").to_string(), ft, at));
                if !self.eat(",") { break }
            }
            self.must(";");
        }
        let Ty::Rec(r) = *self.ty(t) else { unreachable!() };
        let r = &mut self.p.types.recs[r as usize];
        (r.fields, r.size, r.align) = (fields, size.next_multiple_of(align), align);
        t
    }
    /// `*name[3]`, `(*name)(int)`
    fn declared(&mut self, mut t: T) -> (Option<&'a str>, T) {
        let (mut alone, mut still) = (false, None);
        while self.eat("*") {
            t = self.p.types.ptr(t); still = Some(false);
            loop { if self.eat("restrict") { alone = true } else if self.eat("const") { still = Some(true) } else { break } }
        }
        if self.is("(") && self.k[self.i + 1] == K::P("*") {
            let inside = self.i + 1;
            let mut deep = 0;
            loop { match self.next() { K::P("(") => deep += 1, K::P(")") => { deep -= 1; if deep == 0 { break } } _ => {} } }
            let t = self.after(t);
            let end = std::mem::replace(&mut self.i, inside);
            let r = self.declared(t);
            self.i = end;
            return r;
        }
        let n = if let K::Id(n) = self.now() { self.i += 1; Some(n) } else { None };
        let t = self.after(t);
        self.still = still;
        if !matches!(self.ty(t), Ty::Fun(..)) { self.params = vec![(None, alone)] }
        (n, t)
    }
    fn after(&mut self, t: T) -> T {
        if self.eat("[") {
            let n = if self.is("]") { 0 } else { let e = self.cond(); self.constant(&e) as u64 };
            self.must("]");
            let t = self.after(t);
            return self.p.types.of(Ty::List(t, n));
        }
        if self.eat("(") {
            let (mut all, mut names) = (vec![], vec![]);
            if self.is("void") && self.k[self.i + 1] == K::P(")") { self.i += 1 }
            while !self.eat(")") {
                let (_, base) = self.spec();
                let (n, mut p) = self.declared(base);
                if let Ty::List(e, _) = *self.ty(p) { p = self.p.types.ptr(e) }
                let alone = self.params.len() == 1 && self.params[0].0.is_none() && self.params[0].1;
                all.push(p);
                names.push((n, alone));
                self.eat(",");
            }
            self.params = names;
            return self.p.types.of(Ty::Fun(t, all));
        }
        t
    }
    fn type_name(&mut self) -> T { let (_, t) = self.spec(); self.declared(t).1 }

    // ── the outside
    fn top(&mut self) {
        if self.eat(";") { return }
        let (spec, base) = self.spec();
        if self.eat(";") { return }
        loop {
            let (n, t) = self.declared(base);
            let n = n.unwrap_or_else(|| self.wrong("a name is missing"));
            let mut spec = spec.clone();
            let mut name = n.to_string();
            while self.is("__attribute__") || self.is("__asm") {
                if self.eat("__asm") { self.must("("); if let K::Str(s) = self.next() { name = format!("\u{1}{}", String::from_utf8_lossy(s)) } self.must(")"); } else { self.i += 1; self.marks(&mut spec.marks) }
            }
            if spec.own { name += &self.own }
            if spec.typedef { self.names.last_mut().unwrap().insert(n, Name::Type(t)); }
            else if let Ty::Fun(back, all) = self.ty(t).clone() {
                let f = match self.names[0].get(n) { Some(Name::Fun(f)) => *f as usize, _ => { self.p.funs.push(Fun { name: name.clone(), t, ..Default::default() }); self.names[0].insert(n, Name::Fun(self.p.funs.len() as u32 - 1)); self.p.funs.len() - 1 } };
                let g = &mut self.p.funs[f];
                g.own |= spec.own;
                let m = &mut g.marks;
                (m.cold, m.apart, m.never, m.fresh, m.inline, m.used) = (m.cold | spec.marks.cold, m.apart | spec.marks.apart, m.never | spec.marks.never, m.fresh | spec.marks.fresh, m.inline | spec.marks.inline, m.used | spec.marks.used);
                let params = std::mem::take(&mut self.params);
                g.params = params.iter().map(|p| p.1).collect();
                if self.eat("{") {
                    self.names.push(params.iter().enumerate().filter_map(|(i, p)| Some((p.0?, Name::Local(i as u32)))).collect());
                    self.f = Fun { name, locals: all, ..Default::default() };
                    self.labels.clear();
                    self.back = back;
                    let body = self.block();
                    self.names.pop();
                    let g = &mut self.p.funs[f];
                    (g.locals, g.labels, g.body) = (std::mem::take(&mut self.f.locals), self.labels.len() as u32, Some(body));
                    return;
                }
            } else { self.global(n, name, t, &spec) }
            if !self.eat(",") { break }
        }
        self.must(";");
    }
    fn global(&mut self, n: &'a str, name: String, t: T, spec: &Spec) {
        let g = match self.names.last().unwrap().get(n) { Some(Name::Global(g)) => *g, _ => { self.p.globals.push(Global { name, t, own: spec.own, fixed: self.still.unwrap_or(spec.fixed), ..Default::default() }); self.p.globals.len() as u32 - 1 } };
        self.names.last_mut().unwrap().insert(n, Name::Global(g));
        if spec.outside { return }
        self.p.globals[g as usize].here = true;
        if !self.eat("=") { return }
        let (mut all, mut n) = (vec![], 0);
        if let (Ty::List(..), K::Str(s)) = (self.ty(t), self.now()) { self.i += 1; n = s.len() as u64 + 1; all = s.iter().enumerate().map(|(i, c)| (i as u64, int(I8, *c as i128))).collect() }
        else { self.fill(t, &mut vec![], &mut |at, e| all.push((at, e)), &mut n) }
        if let Ty::List(e, 0) = *self.ty(t) { self.p.globals[g as usize].t = self.p.types.of(Ty::List(e, n)) }
        self.p.globals[g as usize].init = all;
    }
    /// `{1, {2}, .x = 3}` of a type: each value with its place.
    fn fill(&mut self, t: T, path: &mut Vec<u64>, put: &mut dyn FnMut(u64, Ex), count: &mut u64) {
        let base: u64 = path.iter().sum();
        if !self.eat("{") {
            // `{0}`, whatever the first part is.
            if self.p.types.aggregate(t) && matches!(self.now(), K::Int(0, _)) { self.i += 1; return }
            let e = self.assign();
            if self.p.types.aggregate(t) && e.t != t { self.wrong("a list of values is needed") }
            let e = self.to(t, e);
            put(base, e);
            return;
        }
        let mut i = 0u64;
        while !self.eat("}") {
            let (at, ft) = if self.eat("[") {
                let e = self.cond();
                i = self.constant(&e) as u64;
                self.must("]"); self.must("=");
                let Ty::List(e, _) = *self.ty(t) else { self.wrong("no list") };
                (i * self.p.types.size(e), e)
            } else {
                match self.ty(t).clone() {
                    Ty::List(e, _) => (i * self.p.types.size(e), e),
                    Ty::Rec(r) => {
                        if self.eat(".") {
                            let n = self.id();
                            i = self.p.types.recs[r as usize].fields.iter().position(|f| f.0 == n).unwrap_or_else(|| self.wrong("no such field")) as u64;
                            let f = &self.p.types.recs[r as usize].fields[i as usize];
                            let (mut at, mut ft) = (f.2, f.1);
                            while self.eat(".") { let n = self.id(); let (t2, at2) = self.field(ft, n); at += at2; ft = t2 }
                            self.must("=");
                            (at, ft)
                        } else { match self.p.types.recs[r as usize].fields.get(i as usize) { Some(f) => (f.2, f.1), None => self.wrong("too many values") } }
                    }
                    _ => (0, t),
                }
            };
            path.push(at);
            self.fill(ft, path, put, &mut 0);
            path.pop();
            i += 1;
            *count = (*count).max(i);
            self.eat(",");
        }
    }
    fn field(&self, t: T, n: &str) -> (T, u64) {
        let Ty::Rec(r) = *self.ty(t) else { self.wrong(&format!("`{n}` of what is no record")) };
        self.p.types.recs[r as usize].fields.iter().find(|f| f.0 == n).map(|f| (f.1, f.2)).unwrap_or_else(|| self.wrong(&format!("there is no field `{n}`")))
    }
    fn constant(&self, e: &Ex) -> i128 {
        match &e.k {
            X::Int(n) => *n,
            X::Cast(a) => self.constant(a),
            X::Neg(a) => -self.constant(a),
            X::Bin(op, a, c) => { let (a, c) = (self.constant(a), self.constant(c)); match op { Op::Add => a + c, Op::Sub => a - c, Op::Mul => a * c, Op::Div => a / c, Op::Shl => a << c, _ => self.wrong("no constant") } }
            _ => self.wrong("a constant is needed"),
        }
    }

    // ── statements
    fn block(&mut self) -> Vec<St> {
        let mut v = vec![];
        self.names.push(HashMap::new());
        while !self.eat("}") { self.stmt(&mut v) }
        self.names.pop();
        v
    }
    fn one(&mut self) -> Vec<St> { let mut v = vec![]; if self.eat("{") { return self.block() } self.stmt(&mut v); v }
    fn label(&mut self, n: &'a str) -> u32 { let k = self.labels.len() as u32; *self.labels.entry(n).or_insert(k) }
    fn test(&mut self) -> Ex { self.must("("); let e = self.expr(); self.must(")"); self.truth(e) }
    fn local(&mut self, t: T) -> Ex { self.f.locals.push(t); Ex { t, k: X::Local(self.f.locals.len() as u32 - 1) } }
    fn stmt(&mut self, out: &mut Vec<St>) {
        if let K::Id(n) = self.now() {
            if self.k[self.i + 1] == K::P(":") && n != "default" { self.i += 2; let l = self.label(n); out.push(St::Label(l)); return }
            self.i += 1;
            match n {
                "if" => { let c = self.test(); let a = self.one(); let z = if self.eat("else") { self.one() } else { vec![] }; out.push(St::If(c, a, z)); return }
                "while" => { let c = self.test(); let body = self.one(); out.push(St::Loop { before: Some(c), after: None, step: None, body }); return }
                "do" => { let body = self.one(); self.must("while"); let c = self.test(); self.must(";"); out.push(St::Loop { before: None, after: Some(c), step: None, body }); return }
                "for" => {
                    self.must("(");
                    self.names.push(HashMap::new());
                    let mut all = vec![];
                    if !self.eat(";") { self.stmt(&mut all) }
                    let before = if self.is(";") { None } else { let e = self.expr(); Some(self.truth(e)) };
                    self.must(";");
                    let step = if self.is(")") { None } else { Some(self.expr()) };
                    self.must(")");
                    let body = self.one();
                    self.names.pop();
                    all.push(St::Loop { before, after: None, step, body });
                    out.push(St::Block(all));
                    return;
                }
                "switch" => { self.must("("); let e = self.expr(); self.must(")"); let e = self.grown(e); let body = self.one(); out.push(St::Switch(e, body)); return }
                "case" => { let e = self.cond(); self.must(":"); out.push(St::Case(self.constant(&e))); return }
                "default" => { self.must(":"); out.push(St::Other); return }
                "goto" => { let n = self.id(); let l = self.label(n); self.must(";"); out.push(St::Goto(l)); return }
                "break" => { self.must(";"); out.push(St::Break); return }
                "continue" => { self.must(";"); out.push(St::Continue); return }
                "return" => { let e = if self.is(";") { None } else { let e = self.expr(); Some(if self.back == VOID { e } else { self.to(self.back, e) }) }; self.must(";"); out.push(St::Ret(e)); return }
                _ => self.i -= 1,
            }
        }
        if self.eat(";") { return }
        if self.eat("{") { let b = self.block(); out.push(St::Block(b)); return }
        if self.starts() { self.declare(out); return }
        let e = self.expr();
        self.must(";");
        out.push(St::Ex(e));
    }
    fn declare(&mut self, out: &mut Vec<St>) {
        let (spec, base) = self.spec();
        if self.eat(";") { return }
        loop {
            let (n, t) = self.declared(base);
            let n = n.unwrap_or_else(|| self.wrong("a name is missing"));
            if spec.typedef { self.names.last_mut().unwrap().insert(n, Name::Type(t)); }
            else if spec.own { let name = format!("{}.{n}.{}", self.f.name, self.p.globals.len()); self.global(n, name, t, &spec) }
            else {
                let l = self.local(t);
                let X::Local(i) = l.k else { unreachable!() };
                self.names.last_mut().unwrap().insert(n, Name::Local(i));
                if self.eat("=") { self.init(l, out) }
            }
            if !self.eat(",") { break }
        }
        self.must(";");
    }
    fn init(&mut self, mut l: Ex, out: &mut Vec<St>) {
        if !self.is("{") { let e = self.assign(); let e = self.to(l.t, e); out.push(St::New(l, e)); return }
        let t = l.t;
        let (mut all, mut n) = (vec![], 0);
        self.fill(t, &mut vec![], &mut |at, e| all.push((at, e)), &mut n);
        // `T x[] = { .. }` has as many as it is given.
        if let (Ty::List(e, 0), X::Local(i)) = (self.ty(t).clone(), &l.k) { l.t = self.p.types.of(Ty::List(e, n)); self.f.locals[*i as usize] = l.t }
        // What is not named is zero.
        let mut have = vec![];
        self.p.types.leaves(t, 0, &mut have);
        let given: u64 = all.iter().map(|(_, e)| { let mut v = vec![]; self.p.types.leaves(e.t, 0, &mut v); v.len() as u64 }).sum();
        let union = |t: &Types| { fn u(t: &Types, x: T) -> bool { match t.at(x) { Ty::Rec(r) => t.recs[*r as usize].union || t.recs[*r as usize].fields.iter().any(|f| u(t, f.1)), Ty::List(e, _) => u(t, *e), _ => false } } u(t, l.t) };
        if given < have.len() as u64 || union(&self.p.types) { out.push(St::Zero(l.clone())) }
        for (at, e) in all {
            if matches!(e.k, X::Int(0)) && given < have.len() as u64 { continue }
            out.push(St::Ex(Ex { t: e.t, k: X::Set(b(Ex { t: e.t, k: X::Field(b(l.clone()), at) }), b(e)) }));
        }
    }

    // ── values
    /// What is in a place; a list is the pointer to its first element.
    fn val(&mut self, e: Ex) -> Ex {
        if !place(&e) { return e }
        if let Ty::List(x, _) = *self.ty(e.t) { let t = self.p.types.ptr(x); return Ex { t, k: X::Addr(b(e)) } }
        Ex { t: e.t, k: X::Load(b(e)) }
    }
    fn to(&mut self, t: T, e: Ex) -> Ex {
        let e = self.val(e);
        if e.t == t { return e }
        if t == VOID { return Ex { t, k: X::Cast(b(e)) } }
        if let X::Int(n) = e.k {
            match *self.ty(t) {
                Ty::Bool => return int(t, (n != 0) as i128),
                Ty::Int(64, true) => return int(t, n as i64 as i128),
                Ty::Int(bits, s) if bits < 128 => { let m = n & ((1i128 << bits) - 1); return int(t, if s && m >> (bits - 1) & 1 == 1 { m - (1 << bits) } else { m }) }
                Ty::F64 => return Ex { t, k: X::F(n as f64) },
                Ty::Ptr(_) => return int(t, n),
                _ => {}
            }
        }
        if self.p.types.aggregate(t) || self.p.types.aggregate(e.t) { self.wrong(&format!("{:?} is no {:?}", self.ty(e.t), self.ty(t))) }
        // From one pointer to another nothing happens.
        if let (Ty::Ptr(_), Ty::Ptr(_)) = (self.ty(t), self.ty(e.t)) { return Ex { t, k: e.k } }
        Ex { t, k: X::Cast(b(e)) }
    }
    fn truth(&mut self, e: Ex) -> Ex { let e = self.val(e); self.to(BOOL, e) }
    /// At least as large as an `int`.
    fn grown(&mut self, e: Ex) -> Ex { let e = self.val(e); match *self.ty(e.t) { Ty::Bool | Ty::Int(8 | 16, _) => self.to(I32, e), _ => e } }
    fn common(&mut self, a: Ex, z: Ex) -> (Ex, Ex, T) {
        let (a, z) = (self.grown(a), self.grown(z));
        let rank = |t: &Ty| match t { Ty::F64 => 1000, Ty::Int(n, s) => *n as u32 * 2 + !s as u32, _ => 0 };
        let t = if rank(self.ty(a.t)) >= rank(self.ty(z.t)) { a.t } else { z.t };
        (self.to(t, a), self.to(t, z), t)
    }
    fn bin(&mut self, op: Op, a: Ex, z: Ex) -> Ex {
        let (a, z) = (self.val(a), self.val(z));
        let (pa, pz) = (if let Ty::Ptr(e) = *self.ty(a.t) { Some(e) } else { None }, if let Ty::Ptr(e) = *self.ty(z.t) { Some(e) } else { None });
        if op.compares() {
            let (a, z) = match (pa, pz) { (Some(_), Some(_)) => (a, z), (Some(_), None) => { let t = a.t; (a, self.to(t, z)) } (None, Some(_)) => { let t = z.t; (self.to(t, a), z) } _ => if a.t == BOOL && z.t == BOOL { (a, z) } else { let (a, z, _) = self.common(a, z); (a, z) } };
            return Ex { t: BOOL, k: X::Bin(op, b(a), b(z)) };
        }
        match (op, pa, pz) {
            (Op::Sub, Some(_), Some(_)) => return Ex { t: I64, k: X::Apart(b(a), b(z)) },
            (Op::Add, None, Some(_)) => return self.bin(op, z, a),
            (Op::Add | Op::Sub, Some(_), None) => { let z = self.to(I64, z); let z = if op == Op::Sub { if let X::Int(n) = z.k { int(I64, -n) } else { Ex { t: I64, k: X::Neg(b(z)) } } } else { z }; return Ex { t: a.t, k: X::Step(b(a), b(z)) } }
            _ => {}
        }
        if let Op::Shl | Op::Shr = op { let a = self.grown(a); let z = self.to(a.t, z); if let (X::Int(x), X::Int(y), Op::Shl) = (&a.k, &z.k, op) { let e = int(U128, x << y); return self.to(a.t, e) } return Ex { t: a.t, k: X::Bin(op, b(a), b(z)) } }
        let (a, z, t) = self.common(a, z);
        if let (X::Int(x), X::Int(y)) = (&a.k, &z.k) { let n = match op { Op::Add => Some(x + y), Op::Sub => Some(x - y), Op::Mul => x.checked_mul(*y), _ => None }; if let Some(n) = n { return self.to(t, Ex { t: U128, k: X::Int(n) }) } }
        Ex { t, k: X::Bin(op, b(a), b(z)) }
    }
    pub fn expr(&mut self) -> Ex { let mut e = self.assign(); while self.eat(",") { let z = self.assign(); let z = self.val(z); e = Ex { t: z.t, k: X::Then(b(e), b(z)) } } e }
    fn assign(&mut self) -> Ex {
        let e = self.cond();
        let K::P(p) = self.now() else { return e };
        let op = match p { "=" => { self.i += 1; let z = self.assign(); let z = self.to(e.t, z); return Ex { t: e.t, k: X::Set(b(e), b(z)) } }
            "+=" => Op::Add, "-=" => Op::Sub, "*=" => Op::Mul, "/=" => Op::Div, "%=" => Op::Rem, "&=" => Op::And, "|=" => Op::Or, "^=" => Op::Xor, "<<=" => Op::Shl, ">>=" => Op::Shr, _ => return e };
        self.i += 1;
        let z = self.assign();
        self.change(e, op, z, false)
    }
    fn change(&mut self, e: Ex, op: Op, z: Ex, old: bool) -> Ex {
        let t = e.t;
        if let Ty::Ptr(_) = self.ty(t) { let z = self.to(I64, z); return Ex { t, k: X::Change(b(e), op, t, b(z), old) } }
        let now = Ex { t, k: X::Load(b(e.clone())) };
        let (ct, z) = if let Op::Shl | Op::Shr = op { let a = self.grown(now); let z = self.to(a.t, z); (a.t, z) } else { let (_, z, ct) = self.common(now, z); (ct, z) };
        Ex { t, k: X::Change(b(e), op, ct, b(z), old) }
    }
    fn cond(&mut self) -> Ex {
        let c = self.binary(0);
        if !self.eat("?") { return c }
        let c = self.truth(c);
        let a = self.expr();
        let a = self.val(a);
        self.must(":");
        let z = self.cond();
        let z = self.val(z);
        let (a, z) = if a.t == z.t { (a, z) } else if a.t == VOID || z.t == VOID { (self.to(VOID, a), self.to(VOID, z)) }
            else if let Ty::Ptr(_) = self.ty(a.t) { let t = if let (Ty::Ptr(VOID), Ty::Ptr(_)) = (self.ty(a.t), self.ty(z.t)) { z.t } else { a.t }; (self.to(t, a), self.to(t, z)) }
            else if let Ty::Ptr(_) = self.ty(z.t) { let t = z.t; (self.to(t, a), z) } else { let (a, z, _) = self.common(a, z); (a, z) };
        Ex { t: a.t, k: X::If(b(c), b(a), b(z)) }
    }
    fn binary(&mut self, least: u8) -> Ex {
        let mut a = self.unary();
        loop {
            let K::P(p) = self.now() else { return a };
            let (n, op) = match p { "||" => (1, None), "&&" => (2, None), "|" => (3, Some(Op::Or)), "^" => (4, Some(Op::Xor)), "&" => (5, Some(Op::And)), "==" => (6, Some(Op::Eq)), "!=" => (6, Some(Op::Ne)),
                "<" => (7, Some(Op::Lt)), "<=" => (7, Some(Op::Le)), ">" => (7, Some(Op::Gt)), ">=" => (7, Some(Op::Ge)), "<<" => (8, Some(Op::Shl)), ">>" => (8, Some(Op::Shr)), "+" => (9, Some(Op::Add)), "-" => (9, Some(Op::Sub)),
                "*" => (10, Some(Op::Mul)), "/" => (10, Some(Op::Div)), "%" => (10, Some(Op::Rem)), _ => return a };
            if n <= least { return a }
            self.i += 1;
            let z = self.binary(n);
            a = match op { Some(op) => self.bin(op, a, z), None => { let (a, z) = (self.truth(a), self.truth(z)); Ex { t: BOOL, k: if n == 1 { X::Either(b(a), b(z)) } else { X::Both(b(a), b(z)) } } } };
        }
    }
    fn unary(&mut self) -> Ex {
        let t = self.next();
        match t {
            K::P("-") => { let e = self.unary(); let e = self.grown(e); match e.k { X::Int(n) => { let e2 = int(U128, -n); self.to(e.t, e2) } X::F(x) => Ex { t: e.t, k: X::F(-x) }, _ => Ex { t: e.t, k: X::Neg(b(e)) } } }
            K::P("+") => self.unary(),
            K::P("~") => { let e = self.unary(); let e = self.grown(e); if let X::Int(n) = e.k { let x = int(U128, !n); return self.to(e.t, x) } Ex { t: e.t, k: X::Flip(b(e)) } }
            K::P("!") => { let e = self.unary(); let e = self.truth(e); Ex { t: BOOL, k: X::Not(b(e)) } }
            K::P("*") => { let e = self.unary(); let e = self.val(e); self.deref(e) }
            K::P("&") => { let e = self.unary(); if let X::Fun(_) = e.k { return e } if !place(&e) { self.wrong("this has no place") } let t = self.p.types.ptr(e.t); Ex { t, k: X::Addr(b(e)) } }
            K::P(p @ ("++" | "--")) => { let e = self.unary(); self.change(e, if p == "++" { Op::Add } else { Op::Sub }, int(I32, 1), false) }
            K::Id("sizeof") => {
                if self.is("(") && { self.i += 1; let y = self.starts(); self.i -= 1; y } { self.i += 1; let t = self.type_name(); self.must(")"); return int(U64, self.p.types.size(t) as i128) }
                // Of a text in quotes, with the zero at its end.
                let e = self.unary();
                int(U64, self.p.types.size(e.t) as i128)
            }
            K::P("(") if self.starts() => {
                let t = self.type_name();
                self.must(")");
                if self.is("{") { let l = self.local(t); let mut all = vec![]; self.init(l.clone(), &mut all); let e = Ex { t, k: X::With(all, b(l)) }; return self.post(e) }
                let e = self.unary();
                self.to(t, e)
            }
            _ => { self.i -= 1; let e = self.first(); self.post(e) }
        }
    }
    fn deref(&mut self, e: Ex) -> Ex {
        let Ty::Ptr(t) = *self.ty(e.t) else { self.wrong("this is no pointer") };
        if let Ty::Fun(..) = self.ty(t) { return e }
        if let X::Addr(p) = e.k { if p.t == t { return *p } return Ex { t, k: X::Deref(b(Ex { t: e.t, k: X::Addr(p) })) } }
        Ex { t, k: X::Deref(b(e)) }
    }
    fn first(&mut self) -> Ex {
        match self.next() {
            K::Int(n, t) => int(t, n as i128),
            K::F(x) => Ex { t: F64, k: X::F(x) },
            K::Str(s) => {
                let mut s = s;
                while let K::Str(more) = self.now() { self.i += 1; s = Box::leak([s, more].concat().into_boxed_slice()) }
                let g = match self.texts.get(s) { Some(g) => *g, None => {
                    let t = self.p.types.of(Ty::List(I8, s.len() as u64 + 1));
                    self.p.globals.push(Global { name: format!(".s{}", self.texts.len()), t, own: true, fixed: true, here: true, init: vec![], text: Some(s.to_vec()) });
                    self.texts.insert(s, self.p.globals.len() as u32 - 1);
                    self.p.globals.len() as u32 - 1
                } };
                Ex { t: self.p.globals[g as usize].t, k: X::Global(g) }
            }
            K::P("(") => {
                if self.eat("{") {
                    self.names.push(HashMap::new());
                    let mut v = vec![];
                    while !self.eat("}") { self.stmt(&mut v) }
                    self.names.pop();
                    self.must(")");
                    return if let Some(St::Ex(_)) = v.last() { let Some(St::Ex(e)) = v.pop() else { unreachable!() }; let e = self.val(e); Ex { t: e.t, k: X::With(v, b(e)) } } else { Ex { t: VOID, k: X::With(v, b(int(VOID, 0))) } };
                }
                let e = self.expr();
                self.must(")");
                e
            }
            K::Id(n) => self.named(n),
            _ => { self.i -= 1; self.wrong("a value is missing") }
        }
    }
    fn args(&mut self) -> Vec<Ex> { let mut v = vec![]; self.must("("); while !self.eat(")") { v.push(self.assign()); self.eat(","); } v }
    fn named(&mut self, n: &'a str) -> Ex {
        if let Some(x) = self.find(n) {
            return match x {
                Name::Local(i) => Ex { t: self.f.locals[i as usize], k: X::Local(i) },
                Name::Global(g) => Ex { t: self.p.globals[g as usize].t, k: X::Global(g) },
                Name::Fun(f) => { let t = self.p.funs[f as usize].t; Ex { t: self.p.types.ptr(t), k: X::Fun(f) } }
                Name::Int(v) => int(I32, v),
                Name::Type(_) => self.wrong("a type is no value"),
            };
        }
        match n {
            "NULL" => { let t = self.p.types.ptr(VOID); int(t, 0) }
            "INT64_MAX" => int(I64, i64::MAX as i128),
            "INT64_MIN" => int(I64, i64::MIN as i128),
            "UINT32_MAX" => int(U32, u32::MAX as i128),
            "offsetof" => { self.must("("); let t = self.type_name(); self.must(","); let f = self.id(); self.must(")"); int(U64, self.field(t, f).1 as i128) }
            "__builtin_unreachable" => { self.args(); Ex { t: VOID, k: X::Do(What::Never, vec![]) } }
            "__builtin_expect" => { let mut v = self.args(); let yes = self.constant(&v[1]) != 0; let e = self.truth(v.swap_remove(0)); Ex { t: BOOL, k: X::Do(What::Expect(yes), vec![e]) } }
            "__builtin_clzll" => { let mut v = self.args(); let e = self.to(U64, v.remove(0)); Ex { t: I32, k: X::Do(What::Zeros, vec![e]) } }
            "__builtin_add_overflow" | "__builtin_sub_overflow" | "__builtin_mul_overflow" => {
                let mut v = self.args();
                let at = self.val(v.pop().unwrap());
                let Ty::Ptr(t) = *self.ty(at.t) else { self.wrong("no pointer") };
                let z = self.to(t, v.pop().unwrap());
                let a = self.to(t, v.pop().unwrap());
                Ex { t: BOOL, k: X::Do(What::Over(match &n[10..13] { "add" => Op::Add, "sub" => Op::Sub, _ => Op::Mul }), vec![a, z, at]) }
            }
            _ => self.wrong(&format!("there is no `{n}`")),
        }
    }
    /// So that a part of it has a place.
    fn placed(&mut self, e: Ex) -> Ex {
        if place(&e) { return e }
        let l = self.local(e.t);
        Ex { t: e.t, k: X::With(vec![St::Ex(Ex { t: e.t, k: X::Set(b(l.clone()), b(e)) })], b(l)) }
    }
    fn post(&mut self, mut e: Ex) -> Ex {
        loop {
            let K::P(p) = self.now() else { return e };
            match p {
                "[" => { self.i += 1; let i = self.expr(); self.must("]"); let p = self.bin(Op::Add, e, i); e = self.deref(p) }
                "." => { self.i += 1; let n = self.id(); let (t, at) = self.field(e.t, n); let p = self.placed(e); e = Ex { t, k: X::Field(b(p), at) } }
                "->" => { self.i += 1; let n = self.id(); let p = self.val(e); let p = self.deref(p); let (t, at) = self.field(p.t, n); e = Ex { t, k: X::Field(b(p), at) } }
                "++" | "--" => { self.i += 1; e = self.change(e, if p == "++" { Op::Add } else { Op::Sub }, int(I32, 1), true) }
                "(" => {
                    let f = self.val(e);
                    let Ty::Ptr(ft) = *self.ty(f.t) else { self.wrong("this is no function") };
                    let Ty::Fun(back, params) = self.ty(ft).clone() else { self.wrong("this is no function") };
                    let args = self.args();
                    if args.len() != params.len() { self.wrong(&format!("{} values for {} parameters", args.len(), params.len())) }
                    let args = args.into_iter().zip(params).map(|(a, t)| self.to(t, a)).collect();
                    e = Ex { t: back, k: X::Call(b(f), args) }
                }
                _ => return e,
            }
        }
    }
}
