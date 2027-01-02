//! What each function does outside of itself, found from its body and the interfaces of the functions it calls.
use crate::check::*;
use crate::Fault;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Debug, PartialEq)]
pub struct Item {
    pub kind: String,
    pub name: Option<String>,
    pub function: Option<String>,
    pub place: Option<Value>,
    pub from: Option<(String, Option<String>)>,
}
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Fx {
    pub items: Vec<Item>,
    /// It gets to a function of which nobody knows what it does.
    pub unknown: bool,
    /// Those functions.
    pub blind: BTreeSet<String>,
    /// It asks for the time or for something random, so two calls can give two answers.
    pub varies: bool,
    /// It waits for the mesh, so it runs on a stack of its own.
    pub waits: bool,
    /// It looks at the memory of this process, so it runs in no other one.
    pub tied: bool,
    /// What it does with files, and whether it connects or lets others connect. `placed` turns both into effects of the resources.
    files: BTreeMap<&'static str, bool>,
    net: bool,
    places: BTreeSet<usize>,
    /// Why what is known of it does not say enough.
    pub gaps: BTreeSet<String>,
}
impl Fx {
    fn add(&mut self, i: Item) -> bool {
        // The same effect through another way is the same effect.
        let new = !self.items.iter().any(|j| (&j.kind, &j.name, &j.function, &j.place) == (&i.kind, &i.name, &i.function, &i.place));
        if new {
            self.items.push(i)
        }
        new
    }
    fn join(&mut self, o: &Fx) -> bool {
        let mut more = (o.unknown && !self.unknown) || (o.waits && !self.waits) || (o.varies && !self.varies) || (o.tied && !self.tied) || !o.blind.is_subset(&self.blind)
            || (o.net && !self.net) || !o.places.is_subset(&self.places) || !o.gaps.is_subset(&self.gaps) || o.files.keys().any(|k| !self.files.contains_key(k));
        self.net |= o.net;
        self.places.extend(&o.places);
        self.gaps.extend(o.gaps.iter().cloned());
        self.files.extend(o.files.iter().map(|(k, v)| (*k, *v)));
        self.tied |= o.tied;
        self.varies |= o.varies;
        self.blind.extend(o.blind.iter().cloned());
        self.unknown |= o.unknown;
        self.waits |= o.waits;
        for i in &o.items {
            more |= self.add(i.clone());
        }
        more
    }
    pub fn only_reads(&self) -> bool {
        !self.unknown && self.items.iter().all(|i| matches!(i.kind.as_str(), "read" | "get" | "call"))
    }
    pub fn json(&self) -> Value {
        let mut v: Vec<Value> = self.items.iter().map(|i| {
            let mut m = Map::new();
            m.insert("kind".into(), i.kind.clone().into());
            if let Some(n) = &i.name { m.insert("name".into(), n.clone().into()); }
            if let Some(f) = &i.function { m.insert("function".into(), f.clone().into()); }
            if let Some(p) = &i.place { m.insert("place".into(), p.clone()); }
            match &i.from {
                None => { m.insert("evidence".into(), "in code".into()); }
                Some((f, g)) => {
                    let mut o = Map::new();
                    o.insert("function".into(), f.clone().into());
                    if let Some(g) = g { o.insert("grade".into(), g.clone().into()); }
                    m.insert("from".into(), Value::Object(o));
                }
            }
            Value::Object(m)
        }).collect();
        for f in &self.blind {
            v.push(json!({"kind": "unknown", "function": f, "from": {"function": f, "grade": "unknown"}}));
        }
        Value::Array(v)
    }
}

/// The effects on folders, hosts and ports. A function works only on those that it, or what it calls, takes from a resource;
/// when it gets a file from elsewhere, it can be of any of them.
fn placed(c: &Checker, fx: &mut Fx) {
    let all = |folder: bool| (0..c.places.len()).filter(move |p| (c.places[*p].kind == "folder") == folder);
    let of = |fx: &Fx, folder: bool| -> Vec<usize> { let v: Vec<usize> = all(folder).filter(|p| fx.places.contains(p)).collect(); if v.is_empty() { all(folder).collect() } else { v } };
    let mut add = vec![];
    for k in fx.files.keys() { for p in of(fx, true) { if !c.places[p].reads || *k == "read" { add.push((*k, p)) } } }
    if fx.net { for p in of(fx, false) { add.push(("write", p)) } }
    for (kind, p) in add {
        let p = &c.places[p];
        if p.any { fx.gaps.insert(format!("`{}` is {}", p.name, if p.kind == "folder" { "every file of the machine" } else { "every machine" })); }
        for at in &p.at { fx.add(Item { kind: kind.into(), name: Some(format!("{}:{}", c.worker, p.name)), function: None, place: Some(at.clone()), from: None }); }
    }
}

/// What the compiler did to know the effects, from which the engine works out the grade.
pub fn earned_by(fx: &Fx, laws: &[String]) -> Value {
    // It follows each path of the code. A function that a call gets to, and of which nobody knows, is a gap.
    let gaps: Vec<String> = fx.blind.iter().map(|f| format!("nobody says what `{f}` does")).chain(fx.gaps.iter().cloned()).collect();
    let mut known = Map::new();
    for l in laws {
        let sees = match l.as_str() { "deterministic" => true, "idempotent" => fx.only_reads(), _ => false };
        known.insert(l.clone(), if sees { "compiled" } else { "stated" }.into());
    }
    let mut v = json!({"tool": concat!("iiic ", env!("CARGO_PKG_VERSION")), "method": "compiled", "language": "iii", "gaps": gaps, "varies": fx.varies});
    if !known.is_empty() { v["laws"] = Value::Object(known); }
    v
}

pub fn walk_block(b: &[S], f: &mut dyn FnMut(&E), s: &mut dyn FnMut(&S)) {
    for x in b {
        s(x);
        match x {
            S::Let(_, e) | S::Ret(e) | S::Throw(_, e) | S::Ex(e) => walk(e, f, s),
            S::Open(_, e, close) => { walk(e, f, s); walk(close, f, s) }
            S::Assign(a, b) => { walk(a, f, s); walk(b, f, s) }
            S::If(c, a, b) => { walk(c, f, s); walk_block(a, f, s); walk_block(b, f, s) }
            S::For(_, e, b) | S::While(e, b) => { walk(e, f, s); walk_block(b, f, s) }
            S::Break | S::Continue => {}
        }
    }
}
pub fn walk(e: &E, f: &mut dyn FnMut(&E), s: &mut dyn FnMut(&S)) {
    f(e);
    match &e.k {
        K::Some(a) | K::Field(a, _) | K::Not(a) | K::Neg(a) | K::Mut(a) | K::Try(a) => walk(a, f, s),
        K::Concat(v) | K::Variant(_, v) | K::List(v) | K::Call(_, v) | K::Res(_, _, v) => v.iter().for_each(|x| walk(x, f, s)),
        K::Rec(v) => v.iter().for_each(|x| walk(&x.1, f, s)),
        K::Index(a, b) | K::Bin(_, a, b) | K::Range(a, b) => { walk(a, f, s); walk(b, f, s) }
        K::Mesh(_, _, a) => if let Some(a) = a { walk(a, f, s) },
        K::Match(a, arms) => {
            walk(a, f, s);
            for m in arms {
                if let Some(g) = &m.guard { walk(g, f, s) }
                walk_block(&m.body, f, s);
                if let Some(v) = &m.value { walk(v, f, s) }
            }
        }
        K::Op(_, v, l) => {
            v.iter().for_each(|x| walk(x, f, s));
            if let Some(l) = l { walk_block(&l.body, f, s) }
        }
        _ => {}
    }
}

/// A function of the runtime during which others run.
pub fn rt_waits(v: &[E]) -> bool { matches!(&v[0].k, K::Str(f) if f == "file_write" || f == "turn_take" || f == "sink_send" || f == "sink_bytes" || f == "observe_state" || f == "box_take" || f == "stream_take" || f.starts_with("net_") && f != "net_says" && f != "net_why" && f != "net_host") }
pub fn of_expr(c: &Checker, fx: &[Fx], e: &E, out: &mut Fx) -> bool {
    match &e.k {
        K::Call(i, v) => {
            let of = c.funs[*i].as_ref().is_some_and(|f| f.x.line == 0 && matches!(&*f.x.name, ".folder_<>" | ".tls_<>" | ".tcp_<>" | ".unix_<>" | ".port_<>"));
            let new = if let (true, Some(K::Int(p))) = (of, v.first().map(|e| &e.k)) { out.places.insert(*p as usize) } else { false };
            new | out.join(&fx[*i])
        }
        // It runs on by itself, and what it does is done because of this call.
        K::Op("apart", v, _) => { let K::Int(i) = v[0].k else { return false }; let f = Fx { waits: false, tied: true, ..fx[i as usize].clone() }; out.join(&f) }
        K::Res(op, r, _) => {
            let r = &c.resources[*r];
            // What lies in memory can come from any of them.
            let held = c.held(&r.ty).is_some() && { let n = out.places.len(); out.places.extend(0..c.places.len()); out.places.len() > n };
            // Two processes that write one file would give another order than the calls had.
            let tied = (!r.folder || matches!(*op, "set" | "delete")) && !std::mem::replace(&mut out.tied, true);
            let mut place = Map::new();
            if r.folder || r.env.is_some() || r.place.is_some() {
                if let Some(e) = &r.env { place.insert("folder".into(), Value::Null); place.insert("env".into(), e.clone().into()); }
                if let Some(p) = &r.place { place.insert(if r.env.is_some() { "default" } else { "folder" }.into(), p.clone().into()); }
            } else {
                place.insert("memory".into(), r.name.clone().into());
            }
            held | tied | out.add(Item {
                kind: match *op { "set" => "write", "delete" => "delete", _ => "read" }.into(),
                name: Some(format!("{}:{}", c.worker, r.name)), function: None, place: Some(Value::Object(place)), from: None,
            })
        }
        K::Op("print", ..) => out.add(Item { kind: "write".into(), name: Some(format!("{}:stdout", c.worker)), function: None, place: Some(json!({"output": "stdout"})), from: None }),
        // What the observer does is in its body, and this says that the function looks at another one.
        K::Op("watch", v, _) => {
            let more = !out.tied || !out.waits;
            (out.tied, out.waits) = (true, true);
            let K::Str(id) = &v[0].k else { return more };
            more | out.add(Item { kind: "observe".into(), name: None, function: Some(id.clone()), place: None, from: None })
        }
        K::Op("with" | "stream" | "yield" | "read" | "spawn" | "after" | "task_join" | "sleep" | "clean" | "retry", ..) => !std::mem::replace(&mut out.waits, true),
        K::Op("emit", v, _) => { let K::Int(i) = v[0].k else { return false }; out.add(Item { kind: "call".into(), name: None, function: Some(format!("{}::{}", c.space, c.funs[i as usize].as_ref().unwrap().x.mesh_name())), place: None, from: None }) }
        K::Op("extern", v, _) if matches!(&v[0].k, K::Str(f) if f.starts_with("rnd_") || f == "up_ms") => !std::mem::replace(&mut out.varies, true),
        // Which folder, host or port it is, the resources say that the function gets to: see `placed`.
        K::Op("extern", v, _) if matches!(&v[0].k, K::Str(f) if f.starts_with("file_") && f != "file_says" && f != "file_why" && f != "file_unlock") => {
            let K::Str(f) = &v[0].k else { unreachable!() };
            let kind = match f.as_str() { "file_read" | "file_list" | "file_info" | "file_real" | "file_names" => "read", "file_remove" => "delete", _ => "write" };
            let waits = f == "file_write" && !std::mem::replace(&mut out.waits, true);
            waits | !std::mem::replace(&mut out.tied, true) | !std::mem::replace(out.files.entry(kind).or_default(), true)
        }
        // Turns and the connection to the engine are those of this process.
        K::Op("extern", v, _) if matches!(&v[0].k, K::Str(f) if f.starts_with("turn_") || f.starts_with("sink_") || f == "mesh_up" || f.starts_with("observe_") || f.starts_with("box_") || f == "worker_end" || f.starts_with("trace_") || f == "file_unlock") => {
            let waits = rt_waits(v) && !std::mem::replace(&mut out.waits, true);
            waits | !std::mem::replace(&mut out.tied, true)
        }
        // A connection belongs to this process, and what it does waits for others.
        K::Op("extern", v, _) if matches!(&v[0].k, K::Str(f) if f.starts_with("net_") && f != "net_says" && f != "net_why" && f != "net_host") => {
            let any = matches!((&v[0].k, v.get(3).map(|e| &e.k)), (K::Str(f), Some(K::Bool(false))) if f == "net_secure") && out.gaps.insert("it takes any certificate, so nobody knows who is at the other end".into());
            any | !std::mem::replace(&mut out.tied, true) | !std::mem::replace(&mut out.waits, true) | !std::mem::replace(&mut out.net, true)
        }
        K::Op("extern", v, _) if matches!(&v[0].k, K::Str(f) if f == "env_get") => {
            let n = if let Some(K::Str(n)) = v.get(1).map(|e| &e.k) { n.as_str() } else { "*" };
            out.add(Item { kind: "read".into(), name: Some(format!("{}:env.{n}", c.worker)), function: None, place: Some(json!({"variable": n})), from: None })
        }
        // What a worker offers, the process with the connection knows.
        K::Op("offer" | "withdraw", ..) => !std::mem::replace(&mut out.tied, true) | out.add(Item { kind: "write".into(), name: Some("iii:functions".into()), function: None, place: Some(json!({"engine": "functions"})), from: None }),
        // The connection is that of this process. What it goes to runs by itself, as after any `~>`.
        K::Op("observe", v, _) => {
            let more = !std::mem::replace(&mut out.tied, true);
            // What another worker does then, this one has caused.
            let more = match &v[0].k {
                K::Int(_) => more,
                K::Str(id) => more | out.add(Item { kind: "call".into(), name: match v.last().map(|e| &e.k) { Some(K::Str(n)) if !n.is_empty() => Some(format!("namespace:{n}")), _ => None }, function: Some(id.clone()), place: None, from: None }),
                _ => more | !std::mem::replace(&mut out.unknown, true) | out.blind.insert("*".into()),
            };
            more | match &v[3].k {
                K::Str(id) => out.add(Item { kind: "observe".into(), name: None, function: Some(id.clone()), place: None, from: None }),
                _ => !std::mem::replace(&mut out.unknown, true) | out.blind.insert("*".into()),
            }
        }
        K::Op("now" | "uuid" | "random", ..) => !std::mem::replace(&mut out.varies, true),
        K::Mesh(_, id, a) => {
            let mut more = !out.waits;
            out.waits = true;
            // `call("a::b", data)` names its function, though nobody said its types.
            let id = match a.as_deref() { Some(E { k: K::Op("under", v, _), .. }) if id == "*" => match v.get(9).map(|e| &e.k) { Some(K::Str(n)) if !n.is_empty() => n, _ => id }, _ => id };
            // `with { queue, namespace }`: where the call goes is an effect too, and a name that only the run knows is a gap.
            if let Some(E { k: K::Op("under", v, _), .. }) = a.as_deref() {
                for (word, x) in [("namespace", &v[2]), ("queue", &v[3])] {
                    if let K::None = x.k { continue }
                    let n = if let K::Str(n) = &x.k { n.clone() } else { more |= out.gaps.insert(format!("only the run says which {word} the call of `{id}` goes to")); "*".into() };
                    let place = Some(json!({"engine": format!("{word}:{n}")}));
                    more |= out.add(if word == "queue" { Item { kind: "write".into(), name: Some(format!("queue:{n}")), function: None, place, from: None } }
                        else { Item { kind: "call".into(), name: Some(format!("namespace:{n}")), function: Some(id.clone()), place, from: None } });
                }
            }
            more |= out.add(Item { kind: "call".into(), name: None, function: Some(id.clone()), place: None, from: None });
            let from = |g: &str| Some((id.clone(), Some(g.to_string())));
            if let Some(i) = id.strip_prefix(&format!("{}::", c.space)).and_then(|n| c.funs.iter().position(|f| f.as_ref().unwrap().x.mesh_name() == n)) {
                for i in fx[i].items.clone() {
                    more |= out.add(Item { from: from("declared"), ..i });
                }
                more |= out.join(&Fx { items: vec![], ..fx[i].clone() });
            } else {
                match c.mesh.functions.get(id) {
                    Some(f) if f.grade != "unknown" && f.effects.is_some() => {
                        if !f.alike { more |= !std::mem::replace(&mut out.varies, true) }
                        for i in f.effects.as_ref().unwrap() {
                            let text = |k: &str| i[k].as_str().map(String::from);
                            if i["kind"] == "unknown" { out.unknown = true; more |= out.blind.insert(text("function").unwrap_or(id.clone())); continue; }
                            more |= out.add(Item {
                                kind: text("kind").unwrap_or_default(), name: text("name"), function: text("function"),
                                place: Some(i["place"].clone()).filter(|p| !p.is_null()), from: from(&f.grade),
                            });
                        }
                    }
                    _ => { (out.unknown, out.varies) = (true, true); more |= out.blind.insert(id.clone()); }
                }
            }
            more
        }
        _ => false,
    }
}

/// What `retry` runs can run twice, because an answer that got lost says nothing about whether the call ran.
fn repeats(c: &Checker, fx: &[Fx]) -> Result<(), Fault> {
    for f in c.funs.iter().flatten() {
        let mut bad = None;
        walk_block(&f.body, &mut |e| if let K::Op("retry", _, Some(l)) = &e.k {
            walk_block(&l.body, &mut |x| {
                let why = match &x.k {
                    K::Mesh(_, id, _) => {
                        let own = id.strip_prefix(&format!("{}::", c.space)).and_then(|n| c.funs.iter().position(|f| f.as_ref().unwrap().x.mesh_name() == n));
                        let safe = match own {
                            Some(i) => fx[i].only_reads() || c.funs[i].as_ref().unwrap().x.execution.iter().any(|l| l == "idempotent"),
                            None => c.mesh.functions.get(id).is_some_and(|f| f.only_reads() || f.laws.iter().any(|l| l == "idempotent")),
                        };
                        (!safe).then(|| format!("`{id}` changes something and does not say that a repeat is safe: when its answer gets lost, nobody knows whether it ran\nfix: write `execution {{ idempotent }}` at `{id}` if a second call changes nothing more, or call it without `retry`"))
                    }
                    K::Call(i, _) => {
                        let g = c.funs[*i].as_ref().unwrap();
                        (!fx[*i].only_reads() && !g.x.execution.iter().any(|l| l == "idempotent")).then(|| format!("`{}` changes something and does not say that a repeat is safe\nfix: write `execution {{ idempotent }}` at `{0}` if a second call changes nothing more, or call it without `retry`", g.x.name))
                    }
                    K::Res("set" | "delete", ..) => Some("`retry` can run this change of a resource twice\nfix: retry only the call, and change the resource after it".into()),
                    _ => None,
                };
                if let (Some(w), None) = (why, &bad) { bad = Some(Fault::at(x.line, w)) }
            }, &mut |_| {});
        }, &mut |_| {});
        if let Some(b) = bad { return Err(b) }
    }
    Ok(())
}

pub fn effects(c: &Checker) -> Result<Vec<Fx>, Fault> {
    let n = c.funs.len();
    let mut fx = vec![Fx::default(); n];
    // Who calls a function: only those are looked at again when more is known of it.
    let mut by: Vec<BTreeSet<usize>> = vec![BTreeSet::new(); n];
    for i in 0..n {
        walk_block(&c.funs[i].as_ref().unwrap().body, &mut |e| match &e.k {
            K::Call(j, _) => { by[*j].insert(i); }
            K::Op("apart", v, _) => if let K::Int(j) = v[0].k { by[j as usize].insert(i); },
            _ => {}
        }, &mut |_| {});
    }
    let mut again = vec![true; n];
    while again.iter().any(|a| *a) {
        for i in 0..n {
            if !std::mem::take(&mut again[i]) { continue }
            let mut out = fx[i].clone();
            let mut had = BTreeSet::new();
            walk_block(&c.funs[i].as_ref().unwrap().body, &mut |e| {
                // The second call of one function adds nothing, other than of what opens a place.
                if let K::Call(j, _) = &e.k { if c.funs[*j].as_ref().is_some_and(|f| f.x.line != 0) && !had.insert(*j) { return } }
                of_expr(c, &fx, e, &mut out);
            }, &mut |_| {});
            if out != fx[i] { fx[i] = out; again[i] = true; for j in &by[i] { again[*j] = true } }
        }
    }
    for x in &mut fx { placed(c, x) }
    repeats(c, &fx)?;
    // Nobody hands in a file that this worker did not open.
    for f in c.funs.iter().flatten().filter(|f| f.x.exported) {
        if let Some((p, h)) = f.params.iter().find_map(|p| Some((&p.name, c.held(&p.ty)?))) { return Err(Fault::at(f.x.line, format!("`{}` takes a `{h}` in `{p}`, and that does not go over the mesh\nfix: take a name, and open it here", f.x.name))) }
    }
    for f in c.funs.iter().flatten() {
        let mut bad = None;
        walk_block(&f.body, &mut |e| if let K::Op("json_read", ..) = e.k { if let Some(h) = c.held(&e.t) { bad.get_or_insert((e.line, h)); } }, &mut |_| {});
        if let Some((l, h)) = bad { return Err(Fault::at(l, format!("JSON can not hold a `{h}`\nfix: keep its name, and open it here"))) }
    }
    for (f, x) in c.funs.iter().map(|f| f.as_ref().unwrap()).zip(&fx) {
        if let Some(name) = f.x.name.strip_prefix("(rule ") {
            let why = if x.varies { "it reads the clock or takes a random value" } else if x.waits || x.unknown || !x.items.is_empty() { "it does something besides looking at the value" } else { "" };
            if !why.is_empty() || !f.throws.is_empty() { return Err(Fault::at(f.x.body[0].line, format!("the rule of `{}` is not only about the value: {}\nfix: look only at `it`", name.trim_end_matches(')'), if why.is_empty() { "it can fail" } else { why }))) }
        }
        if f.x.execution.iter().any(|l| l == "deterministic") {
            let why = if x.varies { Some("uses `now()`, `uuid()` or `random()`".to_string()) } else if let Some(b) = x.blind.first() { Some(format!("calls `{b}`, and nobody says what that does")) } else { x.items.iter().find(|i| i.kind != "call").map(|i| if i.kind == "observe" { format!("observes `{}`", i.function.clone().unwrap_or_default()) } else { format!("does {} {}", i.kind, i.name.clone().unwrap_or_default()) }) };
            if let Some(why) = why {
                return Err(Fault::at(f.x.line, format!("`{0}` says that it is deterministic, and it {why}\nfix: take `deterministic` out, or give that value to `{0}` as a parameter", f.x.name)));
            }
        }
        let Some(l) = &f.x.limit else { continue };
        let said = |i: &Item| l.items.iter().any(|(k, on)| *k == i.kind && on.as_ref().is_none_or(|on| {
            i.function.as_ref() == Some(on) || i.name.as_ref().is_some_and(|n| n == on || *n == format!("{}:{on}", c.worker))
        }));
        // Calls and observers count when the line names some.
        let counts = |kind: &str| !matches!(kind, "call" | "observe") || l.items.iter().any(|i| i.0 == kind);
        if x.unknown {
            let who = x.blind.first().cloned().unwrap_or_default();
            return Err(Fault::at(l.line, format!("`{}` calls `{who}`, and nobody knows what that does\nfix: put the `interface.json` of its worker next to this one, or take the `effects` line out", f.x.name)));
        }
        for i in x.items.iter().filter(|i| counts(&i.kind)) {
            if !said(i) {
                let what = i.function.as_ref().or(i.name.as_ref()).cloned().unwrap_or_default();
                let via = i.from.as_ref().map_or(String::new(), |f| format!(", through `{}`", f.0));
                return Err(Fault::at(l.line, format!("`{0}` does more than it says: {1} {what}{via}\nfix: add `{1} {2}` to its `effects`, or take that out of its body", f.x.name, i.kind, what.strip_prefix(&format!("{}:", c.worker)).unwrap_or(&what))));
            }
        }
        if !l.at_most {
            for (k, on) in &l.items {
                let there = x.items.iter().any(|i| *k == i.kind && on.as_ref().is_none_or(|on| i.function.as_ref() == Some(on) || i.name.as_ref().is_some_and(|n| n == on || *n == format!("{}:{on}", c.worker))));
                if !there {
                    return Err(Fault::at(l.line, format!("`{}` does not {k} {}\nfix: take it out, or write `effects <= {{ .. }}` for a limit", f.x.name, on.clone().unwrap_or_default())));
                }
            }
        }
    }
    Ok(fx)
}
