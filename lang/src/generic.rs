//! Types and functions that stand for many: `type Page<T>`, `fn first<T>(list: T[]): T?`, and functions that take functions.
//!
//! Each use gets a copy for its own types, so a number in a `Page<Int>` lies there as any other number. A function that takes
//! a function is written out at its call, with that function inside of it: no pointer is called, and nothing is allocated.
use super::*;
use std::rc::Rc;

/// In the scopes, a number from here on is a place in [`Cx::fns`].
pub const FNS: usize = 1 << 32;

pub struct Form {
    pub vars: Vars,
    pub kind: Kind,
    pub line: Line,
}
pub enum Kind {
    Type(TyX),
    Enum(Option<String>, Vec<VariantX>),
}
/// A function as an argument: what was written, and the names that it sees.
pub struct FnArg {
    /// `None`: any function, when the one that takes it is checked by itself.
    pub x: Option<Ex>,
    pub params: Vec<Ty>,
    pub ret: Ty,
    scopes: Vec<Vec<(String, usize)>>,
    bound: HashMap<String, Ty>,
    deep: Vec<String>,
}
enum Arg {
    Value(E),
    Fn(Ex),
    Missing,
}
type Bound = HashMap<String, Ty>;

pub fn subst(t: &TyX, to: &HashMap<String, TyX>) -> TyX {
    let all = |v: &[TyX]| v.iter().map(|t| subst(t, to)).collect();
    match t {
        TyX::Name(n, a, line) => match to.get(n) { Some(t) if a.is_empty() => t.clone(), _ => TyX::Name(n.clone(), all(a), *line) },
        TyX::List(t) => TyX::List(Box::new(subst(t, to))),
        TyX::Rec(f) => TyX::Rec(f.iter().map(|f| FieldX { ty: subst(&f.ty, to), ..f.clone() }).collect()),
        TyX::And(v, line) => TyX::And(all(v), *line),
        TyX::Fn(v, r, line) => TyX::Fn(all(v), Box::new(subst(r, to)), *line),
    }
}
fn shown(t: &TyX) -> String {
    let all = |v: &[TyX]| v.iter().map(shown).collect::<Vec<_>>().join(", ");
    match t {
        TyX::Name(n, a, _) if a.is_empty() => n.clone(),
        TyX::Name(n, a, _) => format!("{n}<{}>", all(a)),
        TyX::List(t) => format!("{}[]", shown(t)),
        TyX::Rec(f) => format!("{{ {} }}", f.iter().map(|f| format!("{}: {}", f.name, shown(&f.ty))).collect::<Vec<_>>().join(", ")),
        TyX::And(v, _) => v.iter().map(shown).collect::<Vec<_>>().join(" & "),
        TyX::Fn(v, r, _) => format!("({}) => {}", all(v), shown(r)),
    }
}
pub(super) fn open(t: &Ty) -> bool {
    match t {
        Ty::Never => true,
        Ty::List(t) | Ty::Opt(t) | Ty::Stream(t) => open(t),
        Ty::Map(k, v) => open(k) || open(v),
        _ => false,
    }
}
/// Whether the type can be read with what is known.
fn known(t: &TyX, vars: &Vars, b: &Bound) -> bool {
    match t {
        TyX::Name(n, a, _) => (!vars.iter().any(|v| v.0 == *n) || b.contains_key(n)) && a.iter().all(|t| known(t, vars, b)),
        TyX::List(t) => known(t, vars, b),
        TyX::Rec(f) => f.iter().all(|f| known(&f.ty, vars, b)),
        TyX::And(v, _) => v.iter().all(|t| known(t, vars, b)),
        TyX::Fn(v, r, _) => v.iter().all(|t| known(t, vars, b)) && known(r, vars, b),
    }
}

impl Checker<'_> {
    /// Runs this where the names stand for these types.
    pub(super) fn with<T>(&mut self, b: Bound, f: impl FnOnce(&mut Self) -> R<T>) -> R<T> {
        let was = std::mem::replace(&mut self.bound, b);
        let r = f(self);
        self.bound = was;
        r
    }
    fn names(&self, t: &[Ty]) -> String { t.iter().map(|t| self.show(t)).collect::<Vec<_>>().join(", ") }

    /// What goes into a `Sink<T>`, for who writes it.
    pub fn element_of(&self, rec: usize) -> Option<&Ty> { self.made.iter().find(|m| m.0 == "Sink" && m.2 == Ty::Rec(rec)).map(|m| &m.1[0]) }
    /// `Page<Int>`
    pub(super) fn form(&mut self, n: &str, args: Vec<Ty>, line: Line) -> R<Ty> {
        if let Some(m) = self.made.iter().find(|m| m.0 == n && m.1 == args) { return Ok(m.2.clone()) }
        let f = self.forms[n].clone();
        if f.vars.len() != args.len() {
            let want = f.vars.iter().map(|v| v.0.as_str()).collect::<Vec<_>>().join(", ");
            return err(line, format!("`{n}` is made for {} type{}, here {} {}\nfix: write `{n}<{want}>`, with a type for {}", f.vars.len(), if f.vars.len() == 1 { "" } else { "s" }, if args.len() == 1 { "is" } else { "are" }, args.len(), if f.vars.len() == 1 { "it" } else { "each" }));
        }
        let b: Bound = f.vars.iter().map(|v| v.0.clone()).zip(args.iter().cloned()).collect();
        self.able(&f.vars, &b, n, line)?;
        let name = if args.is_empty() { n.to_string() } else { format!("{n}<{}>", self.names(&args)) };
        if name.len() > 500 { return err(f.line, format!("`{n}` has a larger `{n}` in it, and that one a larger one again, without an end\nfix: let it hold itself with the same types")) }
        self.with(b, |s| match &f.kind {
            Kind::Type(t @ (TyX::Rec(_) | TyX::And(..))) => {
                let mut over = vec![];
                let fx = s.parts(t, &mut vec![n.to_string()], &mut over)?;
                s.recs.push(RecDef { name: name.clone(), fields: vec![] });
                let i = s.recs.len() - 1;
                if !over.is_empty() { s.extends.insert(name, over); }
                s.made.push((n.into(), args, Ty::Rec(i)));
                s.recs[i].fields = s.plain_fields(&fx)?;
                if s.ready { s.finite(&Ty::Rec(i), &mut vec![])? }
                Ok(Ty::Rec(i))
            }
            Kind::Type(t) => s.ty(t),
            Kind::Enum(tag, variants) => {
                s.enums.push(EnumDef { name, tag: tag.clone(), foreign: false, variants: vec![] });
                let i = s.enums.len() - 1;
                s.made.push((n.into(), args, Ty::Enum(i)));
                for v in variants {
                    let (named, fx) = match &v.shape {
                        Shape::Unit => (false, vec![]),
                        Shape::Tuple(v) => (false, v.iter().enumerate().map(|(i, ty)| FieldX { name: i.to_string(), ty: ty.clone(), doc: String::new(), also: None, mutable: false, rest: false, whole: false, default: None }).collect()),
                        Shape::Rec(f) => (true, f.clone()),
                    };
                    let fields = s.plain_fields(&fx)?;
                    let says = v.says.clone().map(|x| s.says(&v.name, &fx, x));
                    s.enums[i].variants.push(Variant { says, code: v.wire.clone().unwrap_or_else(|| snake(&v.name)), wire: v.wire.clone().unwrap_or_else(|| v.name.clone()), name: v.name.clone(), fields, named });
                }
                if s.ready { s.finite(&Ty::Enum(i), &mut vec![])? }
                Ok(Ty::Enum(i))
            }
        })
    }
    /// Each type can do what its `T: ..` asks.
    fn able(&self, vars: &Vars, b: &Bound, what: &str, line: Line) -> R<()> {
        for (v, does) in vars {
            let (Some(does), Some(t)) = (does, b.get(v)) else { continue };
            let p = t.bare();
            let fine = match does.as_str() {
                "Number" => p.number() || *p == Ty::Dec || ["+", "-", "*"].iter().all(|o| self.sign(o, &[t, t]).is_some()),
                "Order" => p.number() || *p == Ty::Dec || *p == Ty::Str || self.is_day(p) || self.sign("<", &[t, t]).is_some(),
                _ => p.whole() || *p == Ty::Str,
            };
            if !fine {
                let fix = match does.as_str() { "Number" => "use it with a number".into(), "Order" => format!("say how two of them compare: `fn <(a: {0}, b: {0}): Bool`", self.show(t)), _ => "make a String or a whole number of it".into() };
                return err(line, format!("`{what}` needs `{v}: {does}`, and {} is none\nfix: {fix}", self.show(t)));
            }
        }
        Ok(())
    }
    /// What the names stand for, when `p` is this type.
    fn unify(&mut self, p: &TyX, t: &Ty, vars: &Vars, b: &mut Bound) {
        if *t == Ty::Never { return }
        match (p, t) {
            (TyX::Name(n, a, _), t) if a.is_empty() && vars.iter().any(|v| v.0 == *n) => if !b.contains_key(n) && !open(t) { b.insert(n.clone(), t.clone()); },
            (TyX::Name(n, a, _), Ty::Opt(t)) if n == "Option" => self.unify(&a[0], t, vars, b),
            (TyX::Name(n, a, _), t) if n == "Option" => self.unify(&a[0], t, vars, b),
            (TyX::List(p), Ty::List(t)) => self.unify(p, t, vars, b),
            (TyX::Name(n, a, _), Ty::List(t)) if n == "List" => self.unify(&a[0], t, vars, b),
            (TyX::Name(n, a, _), Ty::Stream(t)) if n == "Stream" => self.unify(&a[0], t, vars, b),
            (TyX::Name(n, a, _), Ty::Map(k, _)) if n == "Set" => self.unify(&a[0], k, vars, b),
            (TyX::Name(n, a, _), Ty::Map(k, v)) if n == "Map" && a.len() == 2 => { self.unify(&a[0], k, vars, b); self.unify(&a[1], v, vars, b) }
            (TyX::Name(n, a, _), t) if self.forms.contains_key(n) => {
                if let Some(m) = self.made.iter().find(|m| m.0 == *n && m.2 == *t).cloned() {
                    for (p, t) in a.iter().zip(&m.1) { self.unify(p, t, vars, b) }
                } else {
                    let f = self.forms[n].clone();
                    let Kind::Type(body) = &f.kind else { return };
                    if matches!(t, Ty::Rec(_)) || !matches!(body, TyX::Rec(_) | TyX::And(..)) { self.unify(&subst(body, &f.vars.iter().map(|v| v.0.clone()).zip(a.iter().cloned()).collect()), t, vars, b) }
                }
            }
            (TyX::Rec(f), Ty::Rec(i)) => for g in self.recs[*i].fields.clone() { if let Some(f) = f.iter().find(|f| f.name == g.name) { self.unify(&f.ty, &g.ty, vars, b) } },
            _ => {}
        }
    }
    /// What the names stand for at this call, and its arguments with their types. `take` has the places that change.
    fn infer(&mut self, cx: &mut Cx, vars: &Vars, p: &[FieldX], a: Vec<Option<Ex>>, ret: Option<&TyX>, want: Option<&Ty>, what: &str, line: Line) -> R<(Bound, Vec<Arg>, Vec<Rc<FnArg>>)> {
        // A name that stands for one type around this place is another one in there.
        let mut b = Bound::new();
        let mut got = vec![];
        for (f, x) in p.iter().zip(a) {
            let Some(x) = x else { got.push(Arg::Missing); continue };
            if let TyX::Fn(..) = f.ty { got.push(Arg::Fn(x)); continue }
            let (x, changes) = match x { Ex { k: ExK::Mut(x), .. } => (*x, true), x => (x, false) };
            if changes != f.mutable { return err(line, if changes { format!("`{what}` does not change `{}`\nfix: take the `mut` out", f.name) } else { format!("`{what}` changes `{}`\nfix: write `mut` before this argument", f.name) }) }
            let t = if known(&f.ty, vars, &b) { Some(self.with(b.clone(), |s| s.ty(&f.ty))?) } else { None };
            // What changes has exactly this type, so it is not made to fit.
            let e = self.value(cx, &x, t.as_ref().filter(|_| !changes))?;
            self.unify(&f.ty, &e.t, vars, &mut b);
            got.push(Arg::Value(e));
        }
        if let (Some(r), Some(w)) = (ret, want) { self.unify(r, w, vars, &mut b) }
        let mut fns = vec![];
        for (f, x) in p.iter().zip(&got) {
            let (TyX::Fn(ps, r, _), Arg::Fn(x)) = (&f.ty, x) else { continue };
            if let Some(v) = vars.iter().find(|v| !b.contains_key(&v.0) && ps.iter().any(|p| !known(p, &vec![(*v).clone()], &b))) { return err(line, format!("nothing says what `{}` is in this call of `{what}`, and `{}` takes it\nfix: give the values before the function, or name them first with their type", v.0, f.name)) }
            let params = self.with(b.clone(), |s| ps.iter().map(|p| s.ty(p)).collect::<R<Vec<_>>>())?;
            let ret = if known(r, vars, &b) { Some(self.with(b.clone(), |s| s.ty(r))?) } else { None };
            // Looked at once for what it gives. Its errors are found where it is called.
            let (throws, declared) = (std::mem::take(&mut cx.throws), cx.declared.take());
            let frame = std::mem::replace(&mut cx.frame, 0);
            let l = self.lambda(cx, x, &params, ret.clone());
            (cx.throws, cx.declared, cx.frame) = (throws, declared, frame);
            let l = l?;
            self.unify(r, &l.ret, vars, &mut b);
            let ret = match ret { Some(t) => t, None if known(r, vars, &b) => self.with(b.clone(), |s| s.ty(r))?, None => l.ret };
            fns.push(Rc::new(FnArg { x: Some(x.clone()), params, ret, scopes: cx.scopes.clone(), bound: self.bound.clone(), deep: cx.deep.clone() }));
        }
        if let Some(v) = vars.iter().find(|v| !b.contains_key(&v.0)) {
            return err(line, format!("nothing says what `{}` is in `{what}`\nfix: name the type of the value that it gives: `const x: {} = ..`", v.0, ret.map_or("..".into(), shown)));
        }
        self.able(vars, &b, what, line)?;
        for (f, x) in p.iter().zip(&mut got) {
            if let TyX::Fn(..) = f.ty { continue }
            let t = self.with(b.clone(), |s| s.ty(&f.ty))?;
            *x = Arg::Value(match std::mem::replace(x, Arg::Missing) {
                Arg::Value(e) if f.mutable => {
                    if e.t != t { return err(line, format!("this is {} where {} is needed\nfix: a `mut` argument has exactly the type of the parameter: use a `let` of that type", self.show(&e.t), self.show(&t))) }
                    e
                }
                Arg::Value(e) => self.fit(e, &t)?,
                _ => E { k: K::None, t, line },
            });
        }
        Ok((b, got, fns))
    }
    fn places_of(&self, what: &str, p: &[FieldX], a: &[Ex], line: Line) -> R<Vec<Option<Ex>>> {
        self.arrange_by(what, &p.iter().map(|f| (f.name.as_str(), matches!(&f.ty, TyX::Name(n, ..) if n == "Option"), !matches!(&f.ty, TyX::Rec(_)) && !matches!(&f.ty, TyX::Name(n, ..) if n == "Json"))).collect::<Vec<_>>(), &|i| shown(&p[i].ty), a, line)
    }

    /// The enum that stands for many and has this variant.
    pub(super) fn form_variant(&self, v: &str) -> Option<(String, usize)> {
        self.forms.iter().find_map(|(n, f)| match &f.kind { Kind::Enum(_, w) => w.iter().position(|w| w.name == v).map(|i| (n.clone(), i)), _ => None })
    }
    pub(super) fn new_variant(&mut self, cx: &mut Cx, form: &str, v: usize, a: &[Ex], want: Option<&Ty>, line: Line) -> R<E> {
        let f = self.forms[form].clone();
        let Kind::Enum(_, w) = &f.kind else { unreachable!() };
        let (name, p): (&str, Vec<FieldX>) = (&w[v].name, match &w[v].shape {
            Shape::Unit => vec![],
            Shape::Tuple(t) => t.iter().enumerate().map(|(i, t)| FieldX { name: i.to_string(), ty: t.clone(), doc: String::new(), also: None, mutable: false, rest: false, whole: false, default: None }).collect(),
            Shape::Rec(f) => f.clone(),
        });
        let ret = TyX::Name(form.into(), f.vars.iter().map(|v| TyX::Name(v.0.clone(), vec![], line)).collect(), line);
        let a = self.places_of(name, &p, a, line)?;
        let (b, got, _) = self.infer(cx, &f.vars, &p, a, Some(&ret), want, name, line)?;
        let t = self.with(b, |s| s.ty(&ret))?;
        Ok(E { k: K::Variant(v, got.into_iter().map(|a| if let Arg::Value(e) = a { e } else { unreachable!() }).collect()), t, line })
    }
    /// `Page { items, next: None }`
    pub(super) fn new_record(&mut self, cx: &mut Cx, n: &str, form: &Form, f: &[(String, Ex)], want: Option<&Ty>, line: Line) -> R<E> {
        let Kind::Type(t @ (TyX::Rec(_) | TyX::And(..))) = &form.kind else { return err(line, format!("`{n}` has no fields\nfix: write the value itself")) };
        if f.first().is_some_and(|f| f.0 == REST) {
            // The type is that of the value after the `..`.
            let t = self.value(cx, &f[0].1, None)?.t;
            return self.ex(cx, &Ex { k: ExK::Rec(None, f.to_vec()), line }, Some(&t));
        }
        let p = self.parts(t, &mut vec![n.to_string()], &mut vec![])?;
        let ret = TyX::Name(n.into(), form.vars.iter().map(|v| TyX::Name(v.0.clone(), vec![], line)).collect(), line);
        let a = self.places_of(n, &p, &[Ex { k: ExK::Rec(Some(ARGS.into()), f.to_vec()), line }], line)?;
        let (b, got, _) = self.infer(cx, &form.vars, &p, a, Some(&ret), want, n, line)?;
        let t = self.with(b, |s| s.ty(&ret))?;
        Ok(E { k: K::Rec(got.into_iter().enumerate().map(|(i, a)| if let Arg::Value(e) = a { (i, e) } else { unreachable!() }).collect()), t, line })
    }

    /// A function of `std.iii`, read when it is needed for the first time.
    pub(super) fn std_fn(&mut self, on: &str, name: &str) -> Option<Rc<FnX>> {
        let e = prelude::entry(on, name).filter(|e| !e.builtin)?;
        let full = format!("{on}.{name}");
        if let Some(x) = self.templates.get(&full) { return Some(x.clone()) }
        let Item::Fn(f) = prelude::item(e, &self.taken) else { return None };
        let f = Rc::new(f);
        self.templates.insert(full, f.clone());
        Some(f)
    }
    pub(super) fn call_template(&mut self, cx: &mut Cx, x: Rc<FnX>, a: &[Ex], want: Option<&Ty>, line: Line) -> R<E> {
        // What goes wrong in a function of the language is said of the line that called it.
        self.call_template_in(cx, x, a, want, line).map_err(|f| if f.line == 0 { Fault { line, ..f } } else { f })
    }
    fn call_template_in(&mut self, cx: &mut Cx, x: Rc<FnX>, a: &[Ex], want: Option<&Ty>, line: Line) -> R<E> {
        let a = self.places_of(&x.name, &x.params, a, line)?;
        let (b, got, fns) = self.infer(cx, &x.vars, &x.params, a, x.ret.as_ref(), want, &x.name, line)?;
        if x.params.iter().any(|p| matches!(p.ty, TyX::Fn(..))) { return self.expand(cx, &x, b, got, fns, line) }
        if let Some(f) = x.wire.as_ref().and_then(|w| w.strip_prefix("extern ")) {
            let t = self.with(b, |s| s.ty(x.ret.as_ref().unwrap()))?;
            let v = std::iter::once(E { k: K::Str(f.into()), t: Ty::Str, line }).chain(got.into_iter().map(|a| if let Arg::Value(e) = a { e } else { unreachable!() })).collect();
            return Ok(E { k: K::Op("extern", v, None), t, line });
        }
        let i = self.instance(&x, b, line)?;
        let mut roots = vec![];
        let mut v = vec![];
        for (a, p) in got.into_iter().zip(&x.params) {
            let Arg::Value(e) = a else { unreachable!() };
            v.push(if p.mutable { let r = self.takes(cx, &e, &mut roots, line)?; cx.locals[r].elements = true; E { t: e.t.clone(), k: K::Mut(Box::new(e)), line } } else { e });
        }
        self.signed(i, v, line)
    }
    /// The variable of a `mut` argument.
    fn takes(&self, cx: &mut Cx, e: &E, roots: &mut Vec<usize>, line: Line) -> R<usize> {
        if let (K::Index(..), Ty::Bool) = (&e.k, &e.t) { return err(line, "a Bool of a list is one bit and can not go to a `mut` parameter\nfix: change a `let` and put it back") }
        let r = changes(cx, e, line)?;
        if roots.contains(&r) { return err(line, format!("`{}` goes to two `mut` parameters of one call\nfix: make two calls, or give a copy to one of them", cx.locals[r].name)) }
        roots.push(r);
        Ok(r)
    }
    /// The function for these types.
    fn instance(&mut self, x: &Rc<FnX>, b: Bound, line: Line) -> R<usize> {
        let args: Vec<Ty> = x.vars.iter().map(|v| b[&v.0].clone()).collect();
        if let Some(i) = self.instances.get(&x.name).and_then(|v| v.iter().find(|i| i.0 == args)) { return Ok(i.1) }
        let name = format!("{}<{}>", x.name, self.names(&args));
        if name.len() > 500 { return err(line, format!("`{}` calls itself with a larger type each time, without an end\nfix: call it with the same types", x.name)) }
        self.sources.push(FnX { name, vars: vec![], ..(**x).clone() });
        self.sigs.push(None);
        self.funs.push(None);
        self.open.push(false);
        let i = self.sources.len() - 1;
        self.binds.insert(i, b);
        self.instances.entry(x.name.clone()).or_default().push((args, i));
        Ok(i)
    }
    /// A function that takes functions: its body, at the place of the call.
    fn expand(&mut self, cx: &mut Cx, x: &FnX, b: Bound, got: Vec<Arg>, fns: Vec<Rc<FnArg>>, line: Line) -> R<E> {
        if cx.deep.contains(&x.name) { return err(line, format!("`{0}` takes a function and calls itself, so it would be written out without an end\nfix: keep what is left to do in a list, and loop over that", x.name)) }
        if x.yields { return err(x.line, format!("`{}` takes a function and gives a stream\nfix: take a stream instead, and give one", x.name)) }
        if x.throws.is_some() { return err(x.line, format!("the errors of `{}` are also those of the function that it takes\nfix: take the `throws` line out", x.name)) }
        if x.limit.is_some() || !x.execution.is_empty() { return err(x.line, format!("what `{}` does is also what the function does that it takes\nfix: say it at the function that calls it", x.name)) }
        let (mut params, mut v, mut roots, mut scope) = (vec![], vec![], vec![], vec![]);
        let mut fns = fns.into_iter();
        for (f, a) in x.params.iter().zip(got) {
            match a {
                Arg::Value(e) if f.mutable => {
                    let K::Var(l) = e.k else { return err(line, format!("`{}` changes `{}`, which is a part of something here\nfix: name it with a `let`, and put it back after", x.name, f.name)) };
                    self.takes(cx, &e, &mut roots, line)?;
                    scope.push((f.name.clone(), l));
                }
                Arg::Value(e) => {
                    cx.locals.push(Local { name: f.name.clone(), ty: e.t.clone(), mutable: false, elements: false });
                    params.push(cx.locals.len() - 1);
                    scope.push((f.name.clone(), cx.locals.len() - 1));
                    v.push(e);
                }
                _ => { cx.fns.push(fns.next().unwrap()); scope.push((f.name.clone(), FNS + cx.fns.len() - 1)) }
            }
        }
        let scopes = std::mem::replace(&mut cx.scopes, vec![scope]);
        let (throws, declared, frame, gives) = (std::mem::take(&mut cx.throws), cx.declared.take(), cx.frame, cx.gives.take());
        cx.deep.push(x.name.clone());
        let r = self.with(b, |s| {
            let ret = x.ret.as_ref().map_or(Ok(Ty::Unit), |t| s.ty(t))?;
            cx.ret.push(Some(ret.clone()));
            cx.loops.push(0);
            cx.frame = cx.ret.len();
            let body = s.block(cx, &x.body)?;
            if ret != Ty::Unit && !diverges(&body) { return err(x.line, format!("`{}` gives {}, but a path through it ends without `return`\nfix: end that path with `return ..` or `throw ..`", x.name, s.show(&ret))) }
            Ok(Lam { params, body, ret })
        })?;
        cx.ret.pop();
        cx.loops.pop();
        cx.deep.pop();
        (cx.scopes, cx.declared, cx.frame, cx.gives) = (scopes, declared, frame, gives);
        Ok(Self::applied(r, v, std::mem::replace(&mut cx.throws, throws), line))
    }
    fn applied(l: Lam, v: Vec<E>, throws: Vec<(usize, Vec<usize>)>, line: Line) -> E {
        let t = if throws.is_empty() { l.ret.clone() } else { Ty::Fall(Box::new(l.ret.clone()), throws) };
        E { k: K::Op("apply", v, Some(l)), t, line }
    }
    /// A call of a function that a parameter holds.
    pub(super) fn call_given(&mut self, cx: &mut Cx, n: &str, i: usize, a: &[Ex], line: Line) -> R<E> {
        let g = cx.fns[i].clone();
        if a.len() != g.params.len() { return err(line, format!("`{n}` takes {} value{}, here {} {}\nfix: give it {}", g.params.len(), if g.params.len() == 1 { "" } else { "s" }, if a.len() == 1 { "is" } else { "are" }, a.len(), self.names(&g.params))) }
        let mut v = vec![];
        for (x, t) in a.iter().zip(&g.params) { v.push(self.value(cx, x, Some(t))?) }
        let Some(x) = &g.x else { return Ok(E { k: K::Call(usize::MAX, v), t: g.ret.clone(), line }) };
        let (scopes, deep, frame) = (std::mem::replace(&mut cx.scopes, g.scopes.clone()), std::mem::replace(&mut cx.deep, g.deep.clone()), std::mem::replace(&mut cx.frame, 0));
        let (throws, declared, gives) = (std::mem::take(&mut cx.throws), cx.declared.take(), cx.gives.take());
        let l = self.with(g.bound.clone(), |s| s.lambda(cx, x, &g.params, Some(g.ret.clone())));
        (cx.scopes, cx.deep, cx.frame, cx.declared, cx.gives) = (scopes, deep, frame, declared, gives);
        let throws = std::mem::replace(&mut cx.throws, throws);
        Ok(Self::applied(l?, v, throws, line))
    }

    /// Each of them by itself, with types that can do only what `T: ..` says. What that makes is thrown away.
    pub(super) fn templates(&mut self) -> R<()> {
        // For the tests of iiic: all that the language has is right by itself.
        let std = std::env::var_os("III_STD_CHECK").is_some();
        if std { for e in prelude::all() { if !e.builtin && e.on != "type" { self.std_fn(e.on, e.name); } } }
        let mut all: Vec<Rc<FnX>> = self.templates.values().filter(|x| (x.line > 0 || std) && !x.wire.as_ref().is_some_and(|w| w.starts_with("extern "))).cloned().collect();
        all.sort_by_key(|x| x.line);
        for x in all {
            let (n, calls) = (self.sources.len(), self.calls);
            let mut b = Bound::new();
            for (v, does) in &x.vars {
                let t = match does.as_deref() {
                    None => { self.recs.push(RecDef { name: v.clone(), fields: vec![] }); Ty::Rec(self.recs.len() - 1) }
                    Some(d) => {
                        let base = if d == "Number" { Ty::Int } else { Ty::Str };
                        self.owns.push(Own { name: v.clone(), base: base.clone(), rule: None, foreign: false, range: (None, None) });
                        Ty::Own(self.owns.len() - 1, Box::new(base))
                    }
                };
                b.insert(v.clone(), t);
            }
            if x.params.iter().any(|p| matches!(p.ty, TyX::Fn(..))) {
                let mut cx = Cx { locals: vec![], scopes: vec![vec![]], throws: vec![], declared: None, ret: vec![None], loops: vec![0], gives: None, fns: vec![], frame: 1, deep: vec![], failures: vec![], handed: vec![] };
                let (mut got, mut fns) = (vec![], vec![]);
                for p in &x.params {
                    if let TyX::Fn(ps, r, _) = &p.ty {
                        let (params, ret) = self.with(b.clone(), |s| Ok((ps.iter().map(|p| s.ty(p)).collect::<R<Vec<_>>>()?, s.ty(r)?)))?;
                        fns.push(Rc::new(FnArg { x: None, params, ret, scopes: vec![], bound: Bound::new(), deep: vec![] }));
                        got.push(Arg::Missing);
                    } else {
                        let t = self.with(b.clone(), |s| s.ty(&p.ty))?;
                        let l = cx.bind("", t.clone(), true);
                        got.push(Arg::Value(E { k: K::Var(l), t, line: x.line }));
                    }
                }
                self.expand(&mut cx, &x, b, got, fns, x.line).map_err(|f| if std { Fault { message: format!("{}: {}", x.name, f.message), ..f } } else { f })?;
            } else {
                let i = self.instance(&x, b, x.line)?;
                self.with(Bound::new(), |s| s.function(i)).map_err(|f| if std { Fault { message: format!("{}: {}", x.name, f.message), ..f } } else { f })?;
            }
            self.sources.truncate(n);
            self.sigs.truncate(n);
            self.funs.truncate(n);
            self.open.truncate(n);
            self.instances.values_mut().for_each(|v| v.retain(|i| i.1 < n));
            self.binds.retain(|i, _| *i < n);
            self.calls = calls;
        }
        Ok(())
    }
}
