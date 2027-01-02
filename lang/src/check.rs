//! Names, types, errors. Gives a tree in which every node has its type and nothing is left to look up.
use crate::ast::*;
use crate::mesh::Mesh;
use crate::prelude;
use crate::Fault;
use sha2::{Digest, Sha256};
use crate::fx::walk_block;
use std::collections::{BTreeSet, HashMap, HashSet};

#[path = "generic.rs"]
mod generic;
use generic::*;

type R<T> = Result<T, Fault>;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Ty {
    Int,
    U8,
    U32,
    U64,
    Float,
    Bool,
    Str,
    /// Any bytes. Outside of the program they are base64.
    Bytes,
    /// An exact number with a point. Outside of the program it is a text, because other languages round numbers.
    Dec,
    Unit,
    Json,
    List(Box<Ty>),
    Map(Box<Ty>, Box<Ty>),
    Opt(Box<Ty>),
    Rec(usize),
    Enum(usize),
    /// Something that runs beside this. `join` gives what it gives, and throws what it throws.
    Task(Box<Ty>, Vec<(usize, Vec<usize>)>),
    /// Elements that come one after the other. It has one reader.
    Stream(Box<Ty>),
    /// This expression does not end: it returns or throws.
    Never,
    /// The answer of a call that can fail, with the variants that it can throw.
    Fall(Box<Ty>, Vec<(usize, Vec<usize>)>),
    /// A number or a text with a name of its own, see [`Own`]. The program that runs knows only what it is made of.
    Own(usize, Box<Ty>),
}
/// `type Sku = String`, `type Quantity = Int where it > 0`
#[derive(Clone, Debug)]
pub struct Own {
    pub name: String,
    pub base: Ty,
    /// The function that says whether a value is one, and how it was written.
    pub rule: Option<(usize, String)>,
    /// Of another worker: a value without a name of its own is one too.
    pub foreign: bool,
    /// What its schema says of a number.
    pub range: (Option<f64>, Option<f64>),
}
/// What the rule says that a schema can say too.
#[derive(Clone, Debug, Default)]
pub struct Limits {
    pub min: Option<f64>,
    pub max: Option<f64>,
    pub above: Option<f64>,
    pub below: Option<f64>,
    pub short: Option<i64>,
    pub long: Option<i64>,
    pub starts: Option<String>,
    pub pattern: Option<String>,
}
impl Ty {
    /// Without the names of its numbers and texts.
    pub fn plain(&self) -> Ty {
        let b = |t: &Ty| Box::new(t.plain());
        match self {
            Ty::Own(_, t) => (**t).clone(),
            Ty::List(t) => Ty::List(b(t)),
            Ty::Opt(t) => Ty::Opt(b(t)),
            Ty::Stream(t) => Ty::Stream(b(t)),
            Ty::Map(k, v) => Ty::Map(b(k), b(v)),
            Ty::Task(t, e) => Ty::Task(b(t), e.clone()),
            Ty::Fall(t, e) => Ty::Fall(b(t), e.clone()),
            t => t.clone(),
        }
    }
    /// As `plain`, but of what it holds each keeps its name.
    pub fn bare(&self) -> &Ty { if let Ty::Own(_, t) = self { t } else { self } }
    pub fn whole(&self) -> bool {
        matches!(self, Ty::Int | Ty::U8 | Ty::U32 | Ty::U64)
    }
    pub fn number(&self) -> bool {
        self.whole() || *self == Ty::Float
    }
    fn holds(&self, n: i64) -> bool {
        match self {
            Ty::U8 => (0..256).contains(&n),
            Ty::U32 => (0..1 << 32).contains(&n),
            _ => true,
        }
    }
}
#[derive(Clone, Debug)]
pub struct Field {
    pub name: String,
    pub ty: Ty,
    pub doc: String,
    /// Its name of before.
    pub also: Option<String>,
    pub mutable: bool,
    /// The last one before `..`: more can come, and is left out.
    pub rest: bool,
    /// `all x: T`: the whole of what comes in.
    pub whole: bool,
    /// What it is when nobody says it.
    pub default: Option<(serde_json::Value, Ex)>,
}
#[derive(Clone, Debug)]
pub struct RecDef {
    pub name: String,
    pub fields: Vec<Field>,
}
#[derive(Clone, Debug)]
pub struct Variant {
    pub name: String,
    pub fields: Vec<Field>,
    /// `V { a: .. }`, not `V(..)`.
    pub named: bool,
    /// Its name outside.
    pub wire: String,
    /// The code of an error.
    pub code: String,
    /// The function that gives its text for a person.
    pub says: Option<usize>,
}
#[derive(Clone, Debug)]
pub struct EnumDef {
    pub name: String,
    /// The field that holds the name of the variant, where it is one of the fields.
    pub tag: Option<String>,
    pub foreign: bool,
    pub variants: Vec<Variant>,
}
#[derive(Clone, Debug)]
pub struct Local {
    pub name: String,
    pub ty: Ty,
    pub mutable: bool,
    /// `xs[i] = ..`: only such a list needs a copy of its own.
    pub elements: bool,
}
#[derive(Clone, Debug)]
pub struct Place {
    pub name: String,
    pub kind: String,
    pub reads: bool,
    /// As the interface shows it: one for each machine of a `host`.
    pub at: Vec<serde_json::Value>,
    /// Every file, or every machine.
    pub any: bool,
    call: Ex,
}
/// The port of a way to speak, as the runtime knows them.
fn port_of(way: &str) -> Option<u16> {
    Some(match way { "http" | "ws" => 80, "https" | "wss" => 443, "redis" => 6379, "rediss" => 6379, "postgres" | "postgresql" => 5432, "mysql" => 3306, "amqp" => 5672, "amqps" => 5671, _ => return None })
}
/// Where it is, as `iii.fx/1` writes it.
fn places_of(kind: &str, n: &str) -> Vec<serde_json::Value> {
    use serde_json::json;
    match kind {
        "folder" => vec![json!({"folder": n})],
        "port" => {
            let at = if n.starts_with('/') || n.contains(':') { n.to_string() } else { format!("127.0.0.1:{n}") };
            vec![json!({"protocol": if n.starts_with('/') { "unix" } else { "tcp" }, "listen": at})]
        }
        "unix" => n.split(',').map(|h| json!({"protocol": "unix", "socket": h.trim()})).collect(),
        _ => n.split(',').map(|h| {
            let h = h.trim();
            let (way, h) = h.split_once("://").unwrap_or(("", h));
            let h = h.split('/').next().unwrap(); let h = h.rsplit_once('@').map_or(h, |x| x.1);
            let (host, port) = h.rsplit_once(':').and_then(|(h, p)| Some((h, p.parse::<u16>().ok()?))).map_or((h, port_of(way)), |(h, p)| (h, Some(p)));
            let host = host.trim_matches(|c| c == '[' || c == ']');
            match port { Some(p) => json!({"protocol": kind, "host": host, "port": p}), None => json!({"protocol": kind, "host": host}) }
        }).collect(),
    }
}
#[derive(Clone, Debug)]
pub struct Resource {
    pub name: String,
    pub folder: bool,
    /// Each key is in a group.
    pub groups: bool,
    /// No law speaks of it.
    pub aside: bool,
    pub ty: Ty,
    pub env: Option<String>,
    pub place: Option<String>,
}

#[derive(Clone, Debug)]
pub struct E {
    pub k: K,
    pub t: Ty,
    pub line: Line,
}
#[derive(Clone, Debug)]
pub struct Lam {
    pub params: Vec<usize>,
    pub body: Vec<S>,
    pub ret: Ty,
}
#[derive(Clone, Debug)]
pub enum K {
    Int(i64),
    Float(f64),
    Bool(bool),
    Str(String),
    Unit,
    None,
    Some(Box<E>),
    Concat(Vec<E>),
    Var(usize),
    Rec(Vec<(usize, E)>),
    Variant(usize, Vec<E>),
    List(Vec<E>),
    Field(Box<E>, usize),
    Index(Box<E>, Box<E>),
    Call(usize, Vec<E>),
    /// A call that goes over the mesh. The number names this place in the program.
    Mesh(u32, String, Option<Box<E>>),
    Res(&'static str, usize, Vec<E>),
    Bin(&'static str, Box<E>, Box<E>),
    Not(Box<E>),
    Neg(Box<E>),
    /// The place itself, for a `mut` parameter.
    Mut(Box<E>),
    Try(Box<E>),
    Match(Box<E>, Vec<MArm>),
    Range(Box<E>, Box<E>),
    /// Of a list, a text or an option, or a function of the language.
    Op(&'static str, Vec<E>, Option<Lam>),
}
#[derive(Clone, Debug)]
pub struct MArm {
    pub pat: P,
    pub guard: Option<E>,
    pub body: Vec<S>,
    pub value: Option<E>,
}
#[derive(Clone, Debug)]
pub enum P {
    Any,
    Bind(usize),
    Int(i64),
    Bool(bool),
    Str(String),
    Variant(usize, usize, Vec<(usize, P)>),
    /// Fields of a record.
    Record(usize, Vec<(usize, P)>),
    Some(Box<P>),
    None,
    Ok(Box<P>),
    Err(Box<P>),
    /// `Err(_)` and `Err(e)`: any failure, as `{ code, message }`.
    Failure(Option<usize>),
}
#[derive(Clone, Debug)]
pub enum S {
    Let(usize, E),
    /// `using`: a value, and what gives it back at the end of the function.
    Open(usize, E, Box<E>),
    Assign(E, E),
    If(E, Vec<S>, Vec<S>),
    For(usize, E, Vec<S>),
    While(E, Vec<S>),
    Ret(E),
    Throw(usize, E),
    Break,
    Continue,
    Ex(E),
}

#[derive(Clone, Debug)]
pub struct Fun {
    pub x: FnX,
    pub params: Vec<Field>,
    pub params_rec: usize,
    pub ret: Ty,
    pub throws: Vec<(usize, Vec<usize>)>,
    pub locals: Vec<Local>,
    pub body: Vec<S>,
}
pub struct Observe {
    pub source: String,
    /// The namespaces of the source and of the target.
    pub spaces: (Option<String>, Option<String>),
    pub args: Option<serde_json::Value>,
    /// The function that gets the envelope: a mesh id, or one of ours with the type of `output`.
    pub target: Result<String, usize>,
    /// What the engine sends along, and which calls it sends. `None`: as it does by itself.
    pub capture: Option<Vec<&'static str>>,
    pub filters: Option<serde_json::Value>,
}

/// In `S::Throw`: what `Err(e)` gave, as it is.
pub const AGAIN: usize = usize::MAX;
struct Cx {
    locals: Vec<Local>,
    scopes: Vec<Vec<(String, usize)>>,
    throws: Vec<(usize, Vec<usize>)>,
    declared: Option<Vec<usize>>,
    ret: Vec<Option<Ty>>,
    /// Loops around this place, counted for each lambda.
    loops: Vec<u32>,
    /// The elements of the stream that this function gives.
    gives: Option<Ty>,
    /// The functions that parameters hold, see [`FnArg`]. In `scopes` they have numbers from [`FNS`] on.
    fns: Vec<std::rc::Rc<FnArg>>,
    /// How long `ret` is in the body of a function itself, not in a lambda in it.
    frame: usize,
    /// The functions that take functions around this place.
    deep: Vec<String>,
    /// The names that `Err(e)` gave, with all that can be in them: `throw e` passes it on.
    failures: Vec<(usize, Vec<(usize, Vec<usize>)>)>,
    /// The streams that a task reads: nothing else does, which the end of the function tells.
    handed: Vec<(usize, isize, Line)>,
}

/// What the name on this line is, for who looks at it. A field or a method has a point in front.
pub struct Mark { pub line: Line, pub name: String, pub kind: &'static str, pub text: String, pub doc: String }
/// It stands where somebody is writing, and what could stand there is what they want to know.
pub const HERE: &str = "iii_here";

pub struct Checker<'a> {
    /// For an editor: every fault and not only the first, and what each name is.
    pub ide: bool,
    pub faults: Vec<Fault>,
    pub marks: Vec<Mark>,
    /// What could stand at `HERE`.
    pub offers: Vec<Mark>,
    failed: HashSet<usize>,
    pub worker: String,
    /// What the ids of its functions begin with: its name, unless its manifest says `functions: ..`.
    pub space: String,
    pub mesh: &'a Mesh,
    /// The files that are in the program, each with its hash.
    pub embeds: std::collections::BTreeMap<String, String>,
    pub recs: Vec<RecDef>,
    pub enums: Vec<EnumDef>,
    pub owns: Vec<Own>,
    wires: Vec<(usize, Vec<Option<String>>)>,
    /// What a Json is, as an enum.
    kinds: Option<usize>,
    /// The fields of each type that has some, and the types that each one extends.
    shapes: HashMap<String, TyX>,
    extends: HashMap<String, Vec<String>>,
    pub resources: Vec<Resource>,
    /// The types that are exported by themselves.
    pub told: Vec<(String, Ty)>,
    pub places: Vec<Place>,
    named: HashMap<String, Ty>,
    /// Where an imported type is from, and its name there.
    brought: HashMap<String, (String, String)>,
    alias: HashMap<String, TyX>,
    imports: HashMap<String, String>,
    /// The namespace of each import that has one.
    spaces: HashMap<String, String>,
    /// How the next call of another worker goes: its metadata, namespace, queue, time limit, and whether somebody waits.
    under: Option<Vec<E>>,
    /// What the compiler wrote itself asks nobody for types.
    raw: bool,
    consts: HashMap<String, Ex>,
    fn_names: HashMap<String, usize>,
    sources: Vec<FnX>,
    sigs: Vec<Option<(Vec<Field>, Ty)>>,
    pub funs: Vec<Option<Fun>>,
    open: Vec<bool>,
    pub observes: Vec<Observe>,
    /// What an observer of an event can ask for, and the function that says whether a call is for it.
    pub seeks: HashMap<usize, (Ty, Option<usize>, bool)>,
    /// What runs when somebody starts to observe an event, or no longer does.
    pub hooks: Vec<(usize, &'static str, usize)>,
    /// What says to a caller that its request can not be read.
    pub misread: HashMap<usize, usize>,
    /// Functions of this program that run on their own: `f(x) with { wait: false }`.
    pub apart: BTreeSet<usize>,
    /// What `observe(.., to: f)` goes to, and `observers` of its own.
    pub heard: BTreeSet<usize>,
    /// The functions that are a `test`.
    pub tests: Vec<usize>,
    in_test: bool,
    /// `iiic test`: each promise of a function gets a test, with its function.
    pub prove: bool,
    pub proofs: Vec<(usize, usize, String)>,
    /// The enums that a lambda throws which answers for a function.
    pub thrown: HashSet<usize>,
    calls: u32,
    /// The errors of each worker, as one enum.
    foreign: HashMap<String, usize>,
    pub failure: usize,
    /// What `T` is in the function at hand.
    bound: HashMap<String, Ty>,
    binds: HashMap<usize, HashMap<String, Ty>>,
    forms: HashMap<String, std::rc::Rc<Form>>,
    /// The types of the language whose names this program took for its own. Within the language they end with `_`.
    taken: HashSet<String>,
    /// Each type that was made from a form: its name, its types, and itself.
    made: Vec<(String, Vec<Ty>, Ty)>,
    templates: HashMap<String, std::rc::Rc<FnX>>,
    instances: HashMap<String, Vec<(Vec<Ty>, usize)>>,
    done: Vec<E>,
    /// Types of other workers that have themselves in them: those around this place, and those that are made.
    building: Vec<(String, Ty)>,
    circles: HashMap<String, Ty>,
    /// Every type has its fields.
    ready: bool,
}

fn err<T>(line: Line, m: impl Into<String>) -> R<T> {
    Err(Fault::at(line, m))
}
pub fn snake(s: &str) -> String {
    let mut o = String::new();
    for (i, c) in s.chars().enumerate() {
        if c.is_uppercase() && i > 0 {
            o.push('_')
        }
        o.extend(c.to_lowercase());
    }
    o
}
fn camel(s: &str) -> String {
    s.split(|c: char| !c.is_alphanumeric())
        .map(|w| w.chars().enumerate().map(|(i, c)| if i == 0 { c.to_ascii_uppercase() } else { c.to_ascii_lowercase() }).collect::<String>())
        .collect()
}
/// Under which names a value of this type has methods.
fn kinds(t: &Ty, c: &Checker) -> Vec<String> {
    let n = |v: &[&str]| v.iter().map(|s| s.to_string()).collect();
    match t {
        Ty::Str => n(&["String"]),
        Ty::Bytes => n(&["Bytes"]),
        Ty::List(_) => n(&["List"]),
        Ty::Map(_, v) if **v == Ty::Unit => n(&["Set"]),
        Ty::Map(..) => n(&["Map"]),
        Ty::Opt(_) => n(&["Option"]),
        Ty::Int => n(&["Int", "Number"]),
        Ty::Float => n(&["Float", "Number"]),
        Ty::Dec => n(&["Decimal", "Number"]),
        Ty::U8 | Ty::U32 | Ty::U64 => n(&["Number"]),
        Ty::Json => n(&["Json"]),
        Ty::Task(..) => n(&["Task"]),
        Ty::Stream(_) => n(&["Stream"]),
        Ty::Rec(i) => c.own_kind(&c.recs[*i].name),
        Ty::Enum(i) => c.own_kind(&c.enums[*i].name),
        _ => vec![],
    }
}
fn methods(t: &Ty, c: &Checker) -> Option<String> {
    if let Ty::Task(..) = t { return Some("`join`".into()) }
    let all: Vec<String> = kinds(t, c).iter().flat_map(|k| prelude::names(k).map(|e| format!("`{}`", e.name)).collect::<Vec<_>>()).collect();
    let (last, rest) = all.split_last()?;
    Some(if rest.is_empty() { last.clone() } else { format!("{} and {last}", rest.join(", ")) })
}
/// Whether its name stands alone somewhere in it.
fn holds_itself(s: &serde_json::Value, name: &str) -> bool {
    fn there(s: &serde_json::Value, name: &str) -> bool {
        match s {
            serde_json::Value::Object(m) => m.get("title").is_some_and(|t| t == name) && !["properties", "oneOf", "enum"].iter().any(|k| m.contains_key(*k)) || m.values().any(|v| there(v, name)),
            serde_json::Value::Array(v) => v.iter().any(|v| there(v, name)),
            _ => false,
        }
    }
    !name.is_empty() && (s["properties"].is_object() || s["oneOf"].is_array()) && there(s, name)
}
fn near<'b>(w: &str, all: impl Iterator<Item = &'b String>) -> String {
    let d = |a: &str, b: &str| {
        let b: Vec<char> = b.chars().collect();
        let mut row: Vec<usize> = (0..=b.len()).collect();
        for (i, x) in a.chars().enumerate() {
            let mut last = row[0];
            row[0] = i + 1;
            for j in 0..b.len() {
                let v = (last + (x != b[j]) as usize).min(row[j] + 1).min(row[j + 1] + 1);
                last = row[j + 1];
                row[j + 1] = v;
            }
        }
        row[b.len()]
    };
    let mut all: Vec<(usize, &String)> = all.filter(|s| !s.starts_with("observer-") && !s.to_lowercase().starts_with("iii_") && !s.starts_with("test ") && !s.starts_with('(')).map(|s| (if w.len() > 2 && s.starts_with(w) { 1 } else { d(w, s) }, s)).collect();
    all.sort();
    all.dedup();
    match &all[..] {
        [(n, s), ..] if *n <= 2.max(w.len() / 3) => format!("; did you mean `{s}`?\nfix: write `{s}`"),
        [] => "\nfix: declare it first".into(),
        _ => format!("\nfix: declare it, or use what is there: {}{}", all.iter().take(8).map(|a| format!("`{}`", a.1)).collect::<Vec<_>>().join(", "), if all.len() > 8 { ", .." } else { "" }),
    }
}

/// A type of the prelude.
fn form_of(i: Item) -> Form {
    match i {
        Item::Type { vars, ty, line, .. } => Form { vars, kind: Kind::Type(ty), line },
        Item::Enum { vars, tag, variants, line, .. } => Form { vars, kind: Kind::Enum(tag, variants), line },
        _ => unreachable!(),
    }
}
impl<'a> Checker<'a> {
    /// The functions of other workers that this one observes.
    pub fn observed(&self) -> Vec<String> {
        let mut v: Vec<String> = self.observes.iter().map(|o| o.source.clone()).filter(|s| !s.starts_with(&format!("{}::", self.space))).collect();
        v.sort();
        v.dedup();
        v
    }
    pub fn new(worker: String, mesh: &'a Mesh) -> Self {
        let f = |n: &str| Field { name: n.into(), ty: Ty::Str, doc: String::new(), also: None, mutable: false, rest: false, whole: false, default: None };
        let mut named: HashMap<String, Ty> = [
            ("Int", Ty::Int), ("U8", Ty::U8), ("U32", Ty::U32), ("U64", Ty::U64), ("Float", Ty::Float), ("Bool", Ty::Bool), ("String", Ty::Str), ("Bytes", Ty::Bytes), ("Decimal", Ty::Dec), ("Unit", Ty::Unit), ("Json", Ty::Json),
        ].into_iter().map(|(a, b)| (a.to_string(), b)).collect();
        named.insert("Failure".into(), Ty::Rec(0));
        Checker {
            space: worker.clone(), worker, mesh,
            recs: vec![RecDef { name: "Failure".into(), fields: vec![f("code"), f("message")] }],
            enums: vec![], owns: vec![], wires: vec![], kinds: None, shapes: HashMap::new(), extends: HashMap::new(), resources: vec![], places: vec![], named, brought: HashMap::new(), alias: HashMap::new(), imports: HashMap::new(), spaces: HashMap::new(), ide: false, faults: vec![], marks: vec![], offers: vec![], failed: HashSet::new(), under: None, raw: false, consts: HashMap::new(), fn_names: HashMap::new(),
            sources: vec![], sigs: vec![], funs: vec![], open: vec![], observes: vec![], seeks: HashMap::new(), hooks: vec![], misread: HashMap::new(), apart: BTreeSet::new(), heard: BTreeSet::new(), tests: vec![], in_test: false, prove: false, proofs: vec![], thrown: HashSet::new(), calls: 0, foreign: HashMap::new(), told: vec![], failure: 0,
            bound: HashMap::new(), binds: HashMap::new(), forms: HashMap::new(), taken: HashSet::new(), made: vec![], templates: HashMap::new(), instances: HashMap::new(), done: vec![], building: vec![], circles: HashMap::new(), ready: false, embeds: Default::default(),
        }
    }

    /// The fields of `User & { level: Int }`, and the names of what it extends.
    fn parts(&self, t: &TyX, open: &mut Vec<String>, over: &mut Vec<String>) -> R<Vec<FieldX>> {
        match t {
            TyX::Rec(f) => Ok(f.clone()),
            TyX::And(v, line) => {
                let mut all: Vec<FieldX> = vec![];
                for t in v {
                    for f in self.parts(t, open, over)? {
                        match all.iter().find(|g| g.name == f.name) {
                            Some(g) if format!("{:?}", g.ty).split("Name(").map(|s| s.split(", [").next().unwrap()).ne(format!("{:?}", f.ty).split("Name(").map(|s| s.split(", [").next().unwrap())) =>
                                return err(*line, format!("the field `{}` has two types here\nfix: give one of them another name", f.name)),
                            Some(_) => {}
                            None => all.push(f),
                        }
                    }
                }
                Ok(all)
            }
            TyX::Name(n, a, _) if self.forms.contains_key(n) && !open.contains(n) => {
                let f = self.forms[n].clone();
                let Kind::Type(t) = &f.kind else { return err(f.line, format!("`&` puts the fields of two types together, and `{n}` has none\nfix: name a type with fields")) };
                let to = f.vars.iter().map(|v| v.0.clone()).zip(a.iter().cloned()).collect();
                open.push(n.clone());
                let f = self.parts(&subst(t, &to), open, over);
                open.pop();
                f
            }
            TyX::Fn(.., line) => err(*line, "a field holds a value, and this is a function\nfix: give the function to the function that uses it, as a parameter"),
            TyX::Name(n, _, line) => {
                if open.contains(n) { return err(*line, format!("`{n}` extends itself\nfix: take it out after the `=`")) }
                let Some(t) = self.shapes.get(n).cloned() else { return err(*line, format!("`&` puts the fields of two types together, and `{n}` has none{}", near(n, self.shapes.keys()))) };
                if !over.contains(n) { over.push(n.clone()) }
                open.push(n.clone());
                let f = self.parts(&t, open, over);
                open.pop();
                f
            }
            TyX::List(_) => err(1, "`&` puts the fields of two types together, and a list has none\nfix: `type Admin = User & { level: Int }`"),
        }
    }
    /// Whether a value of this record is one of that record too.
    fn is_a(&self, a: usize, b: usize) -> bool {
        self.extends.get(&self.recs[a].name).is_some_and(|v| v.contains(&self.recs[b].name)) && self.recs[b].fields.iter().all(|f| self.recs[a].fields.iter().any(|g| g.name == f.name && g.ty == f.ty))
    }
    pub fn limits(&self, i: usize) -> Limits {
        let mut l = Limits::default();
        let Some(Some(f)) = self.owns[i].rule.as_ref().map(|r| self.funs[r.0].as_ref()) else { return l };
        let [S::Ret(e)] = &f.body[..] else { return l };
        let mut todo = vec![e];
        while let Some(e) = todo.pop() {
            let number = |e: &E| match &e.k { K::Int(n) => Some(*n as f64), K::Float(n) => Some(*n), K::Neg(a) => match a.k { K::Int(n) => Some(-(n as f64)), K::Float(n) => Some(-n), _ => None }, _ => None };
            match &e.k {
                K::Bin("&&", a, b) => { todo.push(a); todo.push(b) }
                K::Op("re_is", v, _) => if let (K::Var(0), K::Str(s)) = (&v[0].k, &v[1].k) { l.pattern = Some(s.clone()) },
                K::Op("str_starts", v, _) => if let (K::Var(0), K::Str(s)) = (&v[0].k, &v[1].k) { l.starts = Some(s.clone()) },
                K::Bin(op @ ("<" | "<=" | ">" | ">=" | "=="), a, b) => {
                    let turn = |o: &str| match o { "<" => ">", "<=" => ">=", ">" => "<", ">=" => "<=", _ => "==" };
                    let (op, x, n) = if let Some(n) = number(b) { (*op, a, n) } else if let Some(n) = number(a) { (turn(op), b, n) } else { continue };
                    let whole = x.t.whole();
                    let up = |v: Option<f64>, n: f64| Some(v.map_or(n, |v| v.max(n)));
                    let down = |v: Option<f64>, n: f64| Some(v.map_or(n, |v| v.min(n)));
                    match &x.k {
                        K::Var(0) => {
                            if matches!(op, ">=" | "==") { l.min = up(l.min, n) }
                            if matches!(op, "<=" | "==") { l.max = down(l.max, n) }
                            if op == ">" { if whole { l.min = up(l.min, n + 1.0) } else { l.above = up(l.above, n) } }
                            if op == "<" { if whole { l.max = down(l.max, n - 1.0) } else { l.below = down(l.below, n) } }
                        }
                        K::Op("len", v, _) if matches!(v[0].k, K::Var(0)) => {
                            let n = n as i64;
                            let (lo, hi) = match op { ">" => (Some(n + 1), None), ">=" => (Some(n), None), "<" => (None, Some(n - 1)), "<=" => (None, Some(n)), _ => (Some(n), Some(n)) };
                            l.short = l.short.max(lo);
                            l.long = match (l.long, hi) { (Some(a), Some(b)) => Some(a.min(b)), (a, b) => a.or(b) };
                        }
                        _ => {}
                    }
                }
                _ => {}
            }
        }
        l
    }
    /// What a rule says of a value that is there to read. `None`: only the program can tell.
    fn told(&self, e: &E, it: &E) -> Option<E> {
        let new = |k| Some(E { k, t: Ty::Bool, line: e.line });
        Some(match &e.k {
            K::Var(0) => it.clone(),
            K::Int(_) | K::Float(_) | K::Bool(_) | K::Str(_) => e.clone(),
            K::Neg(a) => match self.told(a, it)?.k { K::Int(n) => E { k: K::Int(-n), ..e.clone() }, K::Float(n) => E { k: K::Float(-n), ..e.clone() }, _ => return None },
            K::Not(a) => { let K::Bool(b) = self.told(a, it)?.k else { return None }; return new(K::Bool(!b)) }
            K::Op(op, v, None) => {
                let v: Vec<E> = v.iter().map(|a| self.told(a, it)).collect::<Option<_>>()?;
                match (*op, &v.iter().map(|a| &a.k).collect::<Vec<_>>()[..]) {
                    ("len", [K::Str(s)]) => return new(K::Int(s.len() as i64)),
                    ("str_starts", [K::Str(a), K::Str(b)]) => return new(K::Bool(a.starts_with(&**b))),
                    _ => return None,
                }
            }
            K::Bin(op, a, b) => {
                let (a, b) = (self.told(a, it)?, self.told(b, it)?);
                let of = |o: std::cmp::Ordering| match *op { "<" => Some(o.is_lt()), "<=" => Some(o.is_le()), ">" => Some(o.is_gt()), ">=" => Some(o.is_ge()), "==" => Some(o.is_eq()), "!=" => Some(o.is_ne()), _ => None };
                let b = match (&a.k, &b.k) {
                    (K::Bool(a), K::Bool(b)) => match *op { "&&" => *a && *b, "||" => *a || *b, _ => return None },
                    (K::Int(a), K::Int(b)) => match *op { "%" if *b > 0 => return new(K::Int(a % b)), _ => of(a.cmp(b))? },
                    (K::Float(a), K::Float(b)) => of(a.partial_cmp(b)?)?,
                    (K::Str(a), K::Str(b)) => of(a.cmp(b))?,
                    _ => return None,
                };
                return new(K::Bool(b));
            }
            _ => return None,
        })
    }
    /// A value of the type below it as one of a type with a name, whose rule is asked.
    fn named_value(&mut self, i: usize, e: E, op: &'static str) -> R<E> {
        let own = self.owns[i].clone();
        let t = Ty::Own(i, Box::new(own.base.clone()));
        let line = e.line;
        if let (K::Int(n), (lo, hi)) = (&e.k, own.range) {
            let n = *n as f64;
            if lo.is_some_and(|l| n < l) || hi.is_some_and(|h| n > h) { return err(line, format!("this is no {}: it is {}\nfix: give a value that is", own.name, [lo.map(|l| format!("{l} or more")), hi.map(|h| format!("{h} or less"))].into_iter().flatten().collect::<Vec<_>>().join(" and "))) }
        }
        let Some((f, text)) = own.rule else { return Ok(E { t, ..e }) };
        self.function(f)?;
        if let [S::Ret(r)] = &self.funs[f].as_ref().unwrap().body[..] {
            match self.told(&r.clone(), &e).map(|r| r.k) {
                Some(K::Bool(true)) => return Ok(E { t, ..e }),
                Some(K::Bool(false)) if op == "rule" => return err(line, format!("this is no {}, of which `{text}` is true\nfix: give a value of which it is", own.name)),
                _ => {}
            }
        }
        Ok(E { k: K::Op(op, vec![e, E { k: K::Int(i as i64), t: Ty::Int, line }], None), t: if op == "rule" { t } else { Ty::Opt(Box::new(t)) }, line })
    }
    /// The two are the same, where one names its numbers and texts and the other does not.
    fn widens(&self, a: &Ty, b: &Ty) -> bool {
        match (a, b) {
            _ if a == b => true,
            (Ty::Own(_, a), b) if **a == *b => true,
            (a, Ty::Own(i, b)) => self.owns[*i].foreign && self.owns[*i].rule.is_none() && *a == **b,
            (Ty::List(a), Ty::List(b)) | (Ty::Opt(a), Ty::Opt(b)) | (Ty::Stream(a), Ty::Stream(b)) => self.widens(a, b),
            (Ty::Map(k, a), Ty::Map(l, b)) => self.widens(k, l) && self.widens(a, b),
            _ => false,
        }
    }
    /// The function behind `a op b` of these types.
    fn sign(&self, op: &str, of: &[&Ty]) -> Option<usize> {
        if !of.iter().any(|t| matches!(t, Ty::Rec(_) | Ty::Enum(_) | Ty::Own(..))) { return None }
        self.fn_names.get(&format!("({op} {})", of.iter().map(|t| self.show(t)).collect::<Vec<_>>().join(" "))).copied()
    }

    pub fn program(&mut self, mut items: Vec<Item>) -> R<()> {
        // `Int where it > 0` in two places is one type.
        let mut ruled = HashSet::new();
        items.retain(|i| !matches!(i, Item::Type { name, rule: Some(_), .. } if name.contains(" where ") && !ruled.insert(name.clone())));
        for it in &items {
            if let Item::Type { name, vars, ty: ty @ (TyX::Rec(_) | TyX::And(..)), .. } = it { if !vars.is_empty() { continue } self.shapes.insert(name.clone(), ty.clone()); }
        }
        // What the system holds the process to is known before its own code runs.
        let all: String = items.iter().filter_map(|i| if let Item::Place { name, .. } = i { Some(name) } else { None }).enumerate().map(|(k, n)| format!("  const at{k} = {n}\n")).collect();
        if !all.is_empty() { items.extend(crate::parse::known(&format!("fn iii_config_places() {{\n{all}}}\n"))?); }
        self.checked(items)?;
        // From here on a number is a number. Only what comes in from outside looks at the names.
        for f in self.funs.iter_mut().flatten() {
            f.locals.iter_mut().for_each(|l| l.ty = l.ty.plain());
            plain_block(&mut f.body);
        }
        Ok(())
    }
    fn checked(&mut self, items: Vec<Item>) -> R<()> {
        let (mut observes, mut seeks) = (vec![], vec![]);
        let mut types: Vec<(Ty, Vec<(String, Shape, Option<Ex>)>)> = vec![];
        // A type that is made of another one comes after it.
        for i in &items { if let Item::Type { name, .. } | Item::Enum { name, .. } = i { if prelude::entry("type", name).is_some() { self.taken.insert(name.clone()); } } }
        let mut items = items;
        for it in &mut items {
            let Item::Import { names, from, line, .. } = it else { continue };
            let (types, rest): (Vec<_>, Vec<_>) = std::mem::take(names).into_iter().partition(|(a, _)| a.starts_with(char::is_uppercase));
            *names = rest;
            for (a, b) in types { self.type_from(&a, b, from, *line)? }
        }
        let mut names: HashSet<String> = items.iter().filter_map(|i| if let Item::Type { name, .. } = i { Some(name.clone()) } else { None }).collect();
        let mut late = vec![];
        loop {
            let before = late.len();
            let mut rest = vec![];
            for it in items {
                match &it {
                    Item::Type { name, ty: TyX::Name(n, ..), .. } if n != name && names.contains(n) => rest.push(it),
                    Item::Type { name, .. } => { names.remove(name); late.push(it) }
                    _ => late.push(it),
                }
            }
            if rest.is_empty() || late.len() == before { late.extend(rest); break }
            items = rest;
        }
        // A type comes before what uses it, wherever it is written.
        let (items, rest): (Vec<Item>, Vec<Item>) = late.into_iter().partition(|i| matches!(i, Item::Type { .. } | Item::Enum { .. }));
        for it in items.into_iter().chain(rest) {
            match it {
                Item::Type { name, vars, line, .. } | Item::Enum { name, vars, line, .. } if !vars.is_empty() && (self.named.contains_key(&name) || self.alias.contains_key(&name) || self.forms.contains_key(&name)) => return err(line, format!("there are two types with the name `{name}`\nfix: give one of them another name")),
                Item::Type { name, vars, ty, rule, line } if !vars.is_empty() => {
                    if let Some(r) = rule { return err(r.line, format!("a rule is for one type, and `{name}` stands for many\nfix: give the rule to a type without `<..>`")) }
                    self.forms.insert(name, std::rc::Rc::new(Form { vars, kind: Kind::Type(ty), line }));
                }
                Item::Enum { name, vars, tag, variants, line } if !vars.is_empty() => { self.forms.insert(name, std::rc::Rc::new(Form { vars, kind: Kind::Enum(tag, variants), line })); }
                Item::Import { names, from, space, .. } => {
                    for (a, b) in names {
                        if let Some(s) = &space { self.spaces.insert(b.clone(), s.clone()); }
                        self.imports.insert(b, format!("{from}::{a}"));
                    }
                }
                Item::Type { name, ty, rule, line, .. } => {
                    if self.named.contains_key(&name) || self.alias.contains_key(&name) || self.forms.contains_key(&name) {
                        return err(line, format!("there are two types with the name `{name}`\nfix: give one of them another name"));
                    }
                    let base = match &ty { TyX::Name(n, a, _) if a.is_empty() => self.named.get(n).map(|t| t.bare().clone()).filter(|t| t.number() || matches!(t, Ty::Str | Ty::Dec)), _ => None };
                    if let (Some(rule), None) = (&rule, &base) {
                        return err(rule.line, format!("a rule is for a number or a text, and `{name}` is {}\nfix: give the fields types with rules: `type Quantity = Int where it > 0`", if matches!(ty, TyX::Rec(_)) { "a record" } else { "another type" }));
                    }
                    if let (TyX::Name(under, ..), Some(base)) = (&ty, base) {
                        // The rule of the type below holds too.
                        let below = if let Some(Ty::Own(i, _)) = self.named.get(under) { self.owns[*i].rule.as_ref().map(|r| (r.1.clone(), self.sources[r.0].body.clone())) } else { None };
                        let mut rule = rule;
                        if let Some((_, b)) = below { if let StK::Return(Some(b)) = &b[0].k { rule = Some(match rule { Some(r) => Ex { line: r.line, k: ExK::Bin("&&", Box::new(b.clone()), Box::new(r)) }, None => b.clone() }) } }
                        let rule = rule.map(|r| {
                            let text = written(&r);
                            let name_ = if let TyX::Name(n, ..) = &ty { n } else { unreachable!() };
                            let plain = if let Some(Ty::Own(_, t)) = self.named.get(name_) { self.show(t) } else { name_.clone() };
                            self.sources.push(FnX { vars: vec![], name: format!("(rule {name})"), exported: false, wire: None, event: false, params: vec![FieldX { name: "it".into(), ty: TyX::Name(plain, vec![], line), doc: String::new(), also: None, mutable: false, rest: false, whole: false, default: None }], ret: Some(TyX::Name("Bool".into(), vec![], line)), description: None, meta: None, throws: Some(vec![]), limit: None, execution: vec![], yields: false, body: vec![St { line: r.line, k: StK::Return(Some(r)) }], line });
                            (self.sources.len() - 1, text)
                        });
                        self.owns.push(Own { name: name.clone(), base: base.clone(), rule, foreign: false, range: (None, None) });
                        self.named.insert(name, Ty::Own(self.owns.len() - 1, Box::new(base)));
                    } else if let TyX::Rec(_) | TyX::And(..) = &ty {
                        let mut over = vec![];
                        let f = self.parts(&ty, &mut vec![name.clone()], &mut over)?;
                        self.extends.insert(name.clone(), over);
                        self.recs.push(RecDef { name: name.clone(), fields: vec![] });
                        self.named.insert(name, Ty::Rec(self.recs.len() - 1));
                        types.push((Ty::Rec(self.recs.len() - 1), vec![(String::new(), Shape::Rec(f), None)]));
                    } else {
                        self.alias.insert(name, ty);
                    }
                }
                Item::Enum { name, tag, variants, line, .. } => {
                    if self.named.contains_key(&name) || self.alias.contains_key(&name) || self.forms.contains_key(&name) {
                        return err(line, format!("there are two types with the name `{name}`\nfix: give one of them another name"));
                    }
                    self.enums.push(EnumDef { name: name.clone(), tag, foreign: false, variants: vec![] });
                    self.wires.push((self.enums.len() - 1, variants.iter().map(|v| v.wire.clone()).collect()));
                    self.named.insert(name, Ty::Enum(self.enums.len() - 1));
                    types.push((Ty::Enum(self.enums.len() - 1), variants.into_iter().map(|v| (v.name, v.shape, v.says)).collect()));
                }
                Item::Place { name, kind, reads, from, line } => self.place(name, kind, reads, from, line)?,
                Item::Resource { name, kind, ty, env, place, aside, line } => {
                    let folder = match kind.as_str() {
                        "memory" | "groups" => false,
                        "folder" if env.is_some() || place.is_some() => true,
                        "folder" => return err(line, format!("a folder needs its path\nfix: `resource {name} = folder<T>(\"./{}\")`", name.to_lowercase())),
                        _ => return err(line, format!("`{kind}` is not a resource\nfix: use one of `memory<T>()`, `groups<T>()` and `folder<T>(path)`")),
                    };
                    // Outside of the folder where the worker runs, only who starts it can send it: `env`.
                    if let Some(p) = place.as_ref().filter(|p| p.starts_with('/') && env.is_none() || p.split('/').any(|x| x == "..")) { return err(line, format!("`{p}` is outside of the folder of this worker\nfix: a path in it, `{kind}<..>(\"./{}\")`, and who starts the worker can say another one: `{kind}<..>(env \"DATA\", \"./{0}\")`", name.to_lowercase())) }
                    let ty = self.ty(&ty)?;
                    self.resources.push(Resource { name, folder, groups: kind == "groups", aside, ty, env, place });
                }
                Item::Fn(f) => {
                    if !f.vars.is_empty() || f.params.iter().any(|p| matches!(p.ty, TyX::Fn(..))) {
                        if f.exported { return err(f.line, format!("`{}` is exported and takes a function, and a function does not go over the mesh\nfix: take the `export` out, or let it observe: `{0} ~> target`", f.name)) }
                        let (name, line) = (f.name.clone(), f.line);
                        if self.fn_names.contains_key(&name) || self.templates.insert(name.clone(), std::rc::Rc::new(f)).is_some() { return err(line, format!("there are two functions with the name `{name}`\nfix: give one of them another name")) }
                        continue;
                    }
                    if self.templates.contains_key(&f.name) { return err(f.line, format!("there are two functions with the name `{}`\nfix: give one of them another name", f.name)) }
                    if self.fn_names.insert(f.name.clone(), self.sources.len()).is_some() {
                        return err(f.line, format!("there are two functions with the name `{}`\nfix: give one of them another name", f.name));
                    }
                    self.sources.push(f);
                }
                Item::Told { name, line } => {
                    if self.forms.contains_key(&name) { return err(line, format!("`{name}` stands for many types, and others import one\nfix: take the `export` out")) }
                    let t = self.ty(&TyX::Name(name.clone(), vec![], line))?;
                    self.told.push((name, t));
                }
                Item::Const { name, value } => {
                    let line = value.line;
                    if self.consts.insert(name.clone(), value).is_some() && !name.starts_with("iii_") { return err(line, format!("there are two constants with the name `{name}`\nfix: give one of them another name, or take one out")) }
                }
                // Checked as any function; only `iiic test` runs it.
                Item::Test(mut f) => {
                    f.name = format!("test {}", self.tests.len());
                    self.tests.push(self.sources.len());
                    self.sources.push(f);
                }
                Item::Observe { source, targets, line } => observes.push((source, targets, line)),
                Item::Seek { event, args, defaults, rule, line } => seeks.push((event, args, defaults, rule, line)),
            }
        }
        // Enums first: a field may start with one of their variants.
        types.sort_by_key(|t| !matches!(t.0, Ty::Enum(_)));
        for (t, shapes) in types {
            for (name, shape, says) in shapes {
                let (named, fx) = match shape {
                    Shape::Unit => (false, vec![]),
                    Shape::Tuple(v) => (false, v.into_iter().enumerate().map(|(i, ty)| FieldX { name: i.to_string(), ty, doc: String::new(), also: None, mutable: false, rest: false, whole: false, default: None }).collect()),
                    Shape::Rec(f) => (true, f),
                };
                let fields = self.plain_fields(&fx)?;
                match t {
                    Ty::Rec(i) => self.recs[i].fields = fields,
                    Ty::Enum(i) => {
                        let n = self.enums[i].variants.len();
                        let wire = self.wires.iter().find(|w| w.0 == i).and_then(|w| w.1[n].clone());
                        let code = wire.clone().unwrap_or_else(|| snake(&name));
                        let says = says.map(|x| self.says(&name, &fx, x));
                        self.enums[i].variants.push(Variant { code, says, wire: wire.unwrap_or_else(|| name.clone()), name, fields, named })
                    }
                    _ => {}
                }
            }
        }
        for d in self.enums.iter().filter(|d| d.tag.as_deref() == Some("")) {
            let mut seen = vec![];
            for w in d.variants.iter().filter(|w| !w.named && w.fields.len() == 1) {
                let kind = match w.fields[0].ty.bare() { Ty::Str | Ty::Bytes => "text", Ty::Bool => "true or false", Ty::List(_) => "list", Ty::Int | Ty::Float => "number", _ => return err(0, format!("`{}::{}` holds a {}, and `by fields` tells a plain value by its kind\nfix: a String, a number, a Bool or a list; a record has names: `{} {{ .. }}`", d.name, w.name, self.show(&w.fields[0].ty), w.name)) };
                if seen.contains(&kind) { return err(0, format!("two variants of `{}` hold a {kind}, so nothing tells them apart\nfix: make one of them", d.name)) }
                seen.push(kind);
            }
        }
        for i in 0..self.recs.len() {
            self.finite(&Ty::Rec(i), &mut vec![])?;
        }
        for i in 0..self.enums.len() { self.finite(&Ty::Enum(i), &mut vec![])? }
        self.ready = true;
        self.sigs = vec![None; self.sources.len()];
        self.funs = (0..self.sources.len()).map(|_| None).collect();
        self.open = vec![false; self.sources.len()];
        // `misread (why) => { ok: false }` answers, when this is what the function gives, and throws otherwise.
        for m in 0..self.sources.len() {
            let Some(of) = self.sources[m].name.strip_prefix("(misread ").and_then(|n| n.strip_suffix(')')).and_then(|n| self.fn_names.get(n)).copied() else { continue };
            let Some(ret) = self.sources[of].ret.clone() else { continue };
            let Some(St { k: StK::Throw(e), line }) = self.sources[m].body.first().cloned() else { continue };
            let Ok(t) = self.ty(&ret) else { continue };
            let thrown = self.sources[of].throws.clone();
            let name = match &e.k { ExK::Name(n) | ExK::Rec(Some(n), _) => Some(n.clone()), ExK::Call(f, _) => if let ExK::Name(n) = &f.k { Some(n.clone()) } else { None }, _ => None };
            let answers = match (&e.k, name) {
                (ExK::Rec(None, _) | ExK::Text(_) | ExK::Int(_) | ExK::Bool(_) | ExK::List(_) | ExK::Float(_), _) => true,
                (_, Some(n)) if n == "Some" || n == "None" => true,
                (_, Some(n)) => match (&t, self.fn_names.get(&n).copied()) {
                    (_, Some(f)) => self.sources[f].ret.clone().is_some_and(|r| self.ty(&r).is_ok_and(|r| r == t)),
                    (Ty::Rec(i), _) => self.recs[*i].name == n,
                    (Ty::Enum(i), _) => self.enums[*i].variants.iter().any(|v| v.name == n) && !format!("{thrown:?}").contains(&format!("{:?}", self.enums[*i].name)),
                    _ => false,
                },
                _ => false,
            };
            if answers { self.sources[m].ret = Some(ret); self.sources[m].body = vec![St { k: StK::Return(Some(e)), line }] }
        }
        let mut i = 0;
        while i < self.sources.len() {
            if let Some(op) = self.sources[i].name.strip_prefix('(').and_then(|n| n.split_once(' ')).map(|n| n.0.to_string()).filter(|o| !["rule", "says", "misread", "joins", "leaves", "for"].contains(&&**o)) {
                let (p, r) = self.sig(i)?;
                let line = self.sources[i].line;
                if !p.iter().any(|f| matches!(f.ty, Ty::Rec(_) | Ty::Enum(_) | Ty::Own(..))) { return err(line, format!("the language has a `{op}` for these types already\nfix: make a type of your own first: `type Money = {{ .. }}`")) }
                if op == "<" && r != Ty::Bool { return err(line, "`<` gives a Bool\nfix: `fn <(a: Money, b: Money): Bool`") }
            }
            self.function(i)?;
            i += 1;
        }
        if let Err(f) = self.templates() { if !self.ide { return Err(f) } self.faults.push(f) }
        for i in 0..if self.prove { self.sources.len() } else { 0 } {
            for law in self.sources[i].execution.clone() {
                if matches!(&*law, "idempotent" | "commutative") { self.proof(i, &law)? }
            }
        }
        for (event, args, defaults, rule, line) in seeks {
            let i = self.fn_names[&event];
            let mut params = args.clone();
            let own = self.sources[i].params.clone();
            // With the same name on both sides, `asked.` says which one it is.
            let both = args.iter().any(|f| own.iter().any(|o| o.name == f.name));
            if both { params = vec![FieldX { name: "asked".into(), ty: TyX::Rec(args.clone()), doc: String::new(), also: None, mutable: false, rest: false, whole: false, default: None }]; }
            if let (true, Some(d)) = (both, defaults.first()) { return err(d.line, "the event tells something with the same name as what is asked for, so there is no default here\nfix: take the default out, and write `asked.x.or(..)` in the rule") }
            params.extend(own);
            for w in ["joins", "leaves"] { if let Some(h) = self.fn_names.get(&format!("({w} {event})")) { self.hooks.push((i, w, *h)) } }
            let rule = match rule {
                Some(r) => {
                    self.sources.push(FnX { vars: vec![], name: format!("(for {event})"), exported: false, wire: None, event: false, params, ret: Some(TyX::Name("Bool".into(), vec![], line)), description: None, meta: None, throws: Some(vec![]), limit: None, execution: vec![], yields: false, body: defaults.into_iter().chain([St { line: r.line, k: StK::Return(Some(r)) }]).collect(), line });
                    self.sigs.push(None);
                    self.funs.push(None);
                    self.open.push(false);
                    self.function(self.sources.len() - 1)?;
                    Some(self.sources.len() - 1)
                }
                None => None,
            };
            let fields = self.fields(&args)?;
            let t = Ty::Rec(self.rec_of(&format!("{event} args"), fields));
            let t = match rule { Some(r) if both => self.sig(r)?.0[0].ty.clone(), _ => t };
            self.seeks.insert(i, (t, rule, both));
        }
        for (i, x) in self.sources.iter().enumerate().filter(|(_, x)| x.exported && !x.event) {
            if let Some(&m) = self.fn_names.get(&format!("(misread {})", x.name)) { self.misread.insert(i, m); }
        }
        for (i, m) in self.misread.clone() {
            let Some(r) = self.funs[m].as_ref().map(|f| f.ret.clone()) else { continue };
            if r != Ty::Unit && r != Ty::Never && self.funs[i].as_ref().is_some_and(|f| f.ret != r) { return err(self.sources[m].line, "what `misread` answers is no answer of this function\nfix: give a value of the type that it gives, or an error that it throws") }
            let more = self.funs[m].as_ref().map_or(vec![], |f| f.throws.clone());
            if let Some(f) = &mut self.funs[i] {
                for (e, tags) in more {
                    match f.throws.iter_mut().find(|t| t.0 == e) { Some(t) => for k in tags { if !t.1.contains(&k) { t.1.push(k) } }, None => f.throws.push((e, tags)) }
                }
            }
        }
        for (s, t, line) in observes {
            if let Err(f) = self.observe(s, t, line) { if !self.ide { return Err(f) } self.faults.push(f) }
        }
        // What the last ones needed.
        let mut i = 0;
        while i < self.sources.len() { self.function(i)?; i += 1 }
        Ok(())
    }
    fn finite(&self, t: &Ty, path: &mut Vec<Ty>) -> R<()> {
        let fields: Vec<&Field> = match t {
            // The values of a map are elsewhere.
            Ty::Map(_, t) if matches!(**t, Ty::Rec(_) | Ty::Enum(_)) => return Ok(()),
            Ty::Opt(t) | Ty::Map(_, t) => return self.finite(t, path),
            Ty::Rec(i) => self.recs[*i].fields.iter().collect(),
            // A variant that has its own enum in it holds it elsewhere, see `boxed`.
            Ty::Enum(i) => self.enums[*i].variants.iter().flat_map(|v| &v.fields).filter(|f| !self.boxed(*i, &f.ty)).collect(),
            _ => return Ok(()),
        };
        if path.contains(t) {
            return err(1, format!("`{}` has itself inside of itself, so it would never end\nfix: put a list in between", self.show(t)));
        }
        path.push(t.clone());
        for f in fields {
            self.finite(&f.ty, path)?;
        }
        path.pop();
        Ok(())
    }
    /// Whether the values of this map have such a map in them, with no list of records in between.
    pub fn winds(&self, t: &Ty) -> bool {
        fn go(c: &Checker, t: &Ty, to: &Ty, seen: &mut HashSet<(bool, usize)>) -> bool {
            if t == to { return true }
            match t {
                Ty::List(e) if matches!(**e, Ty::Rec(_) | Ty::Enum(_)) => false,
                Ty::List(t) | Ty::Opt(t) | Ty::Map(_, t) | Ty::Own(_, t) => go(c, t, to, seen),
                Ty::Rec(i) => seen.insert((false, *i)) && c.recs[*i].fields.iter().any(|f| go(c, &f.ty, to, seen)),
                Ty::Enum(i) => seen.insert((true, *i)) && c.enums[*i].variants.iter().any(|v| v.fields.iter().any(|f| go(c, &f.ty, to, seen))),
                _ => false,
            }
        }
        matches!(t, Ty::Map(_, v) if matches!(**v, Ty::Rec(_) | Ty::Enum(_)) && go(self, v, t, &mut HashSet::new()))
    }
    /// Whether a field of a variant of `e` is a reference, because its value has an `e` in it again.
    pub fn boxed(&self, e: usize, t: &Ty) -> bool {
        matches!(t, Ty::Enum(_) | Ty::Opt(_)) && self.reaches(t, e, &mut vec![])
    }
    fn reaches(&self, t: &Ty, e: usize, seen: &mut Vec<Ty>) -> bool {
        if *t == Ty::Enum(e) {
            return true;
        }
        if seen.contains(t) {
            return false;
        }
        seen.push(t.clone());
        match t {
            Ty::Opt(t) => self.reaches(t, e, seen),
            Ty::Rec(i) => self.recs[*i].fields.iter().any(|f| self.reaches(&f.ty, e, seen)),
            Ty::Enum(i) => self.enums[*i].variants.iter().any(|v| v.fields.iter().any(|f| self.reaches(&f.ty, e, seen))),
            _ => false,
        }
    }
    fn fields(&mut self, f: &[FieldX]) -> R<Vec<Field>> {
        f.iter().map(|f| Ok(Field { default: f.default.as_ref().map(|x| self.default_of(f, x)).transpose()?, name: f.name.clone(), ty: self.ty(&f.ty)?, doc: f.doc.clone(), also: f.also.clone(), mutable: f.mutable, rest: f.rest, whole: f.whole })).collect()
    }
    /// A value that stands in a type, as it is in JSON too.
    fn default_of(&mut self, f: &FieldX, x: &Ex) -> R<(serde_json::Value, Ex)> {
        let t = self.ty(&f.ty)?;
        if let Ty::Opt(_) = t { return err(x.line, format!("`{0}` can be missing, and has a value when it is\nfix: take the `?` out: `{0}: .. = ..`", f.name)) }
        let v = match (&x.k, t.bare()) {
            (ExK::Name(n), Ty::Enum(i)) if self.enums[*i].tag.is_none() && self.enums[*i].variants.iter().any(|v| v.name == *n && v.fields.is_empty()) => self.enums[*i].variants.iter().find(|v| v.name == *n).unwrap().wire.clone().into(),
            (ExK::Neg(a), _) => match constant(a) { Ok(serde_json::Value::Number(n)) => if let Some(i) = n.as_i64() { (-i).into() } else { (-n.as_f64().unwrap()).into() }, _ => return err(x.line, "a value to start with is plain\nfix: a text, a number, `true` or `false`, or a list of them") },
            (_, Ty::Rec(_) | Ty::Enum(_)) => return err(x.line, format!("`{}` starts with a plain value: a text, a number, `true`, `false`, a list or a map of them, or a variant without fields\nfix: make it optional with `?`, or give the fields of its own type their values", f.name)),
            _ => constant(x).map_err(|_| Fault::at(x.line, "a value to start with is plain\nfix: a text, a number, `true` or `false`, or a list of them"))?,
        };
        if !self.starts(&v, &t) { return err(x.line, format!("`{}` is {} and starts with something else\nfix: a value of this type", f.name, self.show(&t))) }
        Ok((v, x.clone()))
    }
    fn starts(&self, v: &serde_json::Value, t: &Ty) -> bool {
        match t.bare() {
            Ty::Int => v.is_i64(),
            Ty::U8 => v.as_u64().is_some_and(|n| n < 256),
            Ty::U32 => v.as_u64().is_some_and(|n| n <= u32::MAX as u64),
            Ty::U64 => v.is_u64(),
            Ty::Float => v.is_number(),
            Ty::Bool => v.is_boolean(),
            Ty::Str => v.is_string(),
            Ty::List(t) => v.as_array().is_some_and(|l| l.iter().all(|v| self.starts(v, t))),
            Ty::Map(k, t) => **k == Ty::Str && v.as_object().is_some_and(|m| m.values().all(|v| self.starts(v, t))),
            Ty::Enum(_) => v.is_string(),
            Ty::Json => true,
            _ => false,
        }
    }
    /// Of a type: a stream has no place in it.
    /// The function that gives the text of an error.
    pub fn says(&mut self, name: &str, fields: &[FieldX], x: Ex) -> usize {
        let line = x.line;
        self.sources.push(FnX { vars: vec![], name: format!("(says {name})"), exported: false, wire: None, event: false, params: fields.to_vec(), ret: Some(TyX::Name("String".into(), vec![], line)), description: None, meta: None, throws: None, limit: None, execution: vec![], yields: false, body: vec![St { k: StK::Return(Some(x)), line }], line });
        if self.ready { self.sigs.push(None); self.funs.push(None); self.open.push(false); }
        self.sources.len() - 1
    }
    fn plain_fields(&mut self, f: &[FieldX]) -> R<Vec<Field>> {
        let v = self.fields(f)?;
        if let Some(f) = v.iter().find(|f| matches!(f.ty, Ty::Stream(_))) { return err(1, format!("the field `{}` holds a stream, and a stream is the whole of a parameter or of an answer\nfix: give the stream a parameter of its own", f.name)) }
        Ok(v)
    }
    pub fn rec_of(&mut self, name: &str, fields: Vec<Field>) -> usize {
        let same = |r: &RecDef| r.name == name && r.fields.len() == fields.len() && r.fields.iter().zip(&fields).all(|(a, b)| a.name == b.name && a.ty == b.ty && a.rest == b.rest && a.default.as_ref().map(|d| &d.0) == b.default.as_ref().map(|d| &d.0));
        self.recs.iter().position(same).unwrap_or_else(|| {
            self.recs.push(RecDef { name: name.into(), fields });
            self.recs.len() - 1
        })
    }
    fn ty(&mut self, t: &TyX) -> R<Ty> {
        let t = self.ty_in(t)?;
        let inner = match &t { Ty::List(t) | Ty::Opt(t) | Ty::Map(_, t) | Ty::Stream(t) => Some(&**t), _ => None };
        if matches!(inner, Some(Ty::Stream(_))) { return err(1, format!("{} holds a stream, and a stream is the whole of a parameter or of an answer\nfix: give the stream a parameter of its own", self.show(&t))) }
        Ok(t)
    }
    fn ty_in(&mut self, t: &TyX) -> R<Ty> {
        Ok(match t {
            TyX::List(t) => Ty::List(Box::new(self.ty(t)?)),
            TyX::And(..) => {
                let f = self.parts(t, &mut vec![], &mut vec![])?;
                let f = self.plain_fields(&f)?;
                Ty::Rec(self.rec_of("", f))
            }
            TyX::Rec(f) => {
                let f = self.plain_fields(f)?;
                Ty::Rec(self.rec_of("", f))
            }
            TyX::Fn(.., line) => return err(*line, "a function goes to a parameter of another function, and nowhere else\nfix: make it the type of a parameter: `fn each<T>(list: T[], f: (T) => Unit)`"),
            TyX::Name(n, a, _) if a.is_empty() && self.bound.contains_key(n) => self.bound[n].clone(),
            TyX::Name(n, a, line) if self.forms.contains_key(n) => {
                let a = a.iter().map(|t| self.ty(t)).collect::<R<Vec<_>>>()?;
                self.form(n, a, *line)?
            }
            TyX::Name(n, a, line) => match (n.as_str(), &a[..]) {
                ("Option", [t]) => Ty::Opt(Box::new(self.ty(t)?)),
                ("Map", [k, v]) => {
                    let k = self.ty(k)?;
                    if !k.bare().whole() && *k.bare() != Ty::Str {
                        return err(*line, format!("the key of a map is a whole number or a String, not {}\nfix: make a String of it: `Map<String, ..>` with the key `\"${{a}}/${{b}}\"`", self.show(&k)));
                    }
                    Ty::Map(Box::new(k), Box::new(self.ty(v)?))
                }
                ("Set", [k]) => {
                    let k = self.ty(k)?;
                    if !k.bare().whole() && *k.bare() != Ty::Str { return err(*line, format!("a set holds whole numbers or Strings, not {}\nfix: make a String of it: `\"${{a}}/${{b}}\"`", self.show(&k))) }
                    Ty::Map(Box::new(k), Box::new(Ty::Unit))
                }
                ("Stream", [t]) => Ty::Stream(Box::new(self.ty(t)?)),
                ("List", [t]) => Ty::List(Box::new(self.ty(t)?)),
                (_, []) => {
                    if let Some(t) = self.named.get(n) {
                        return Ok(t.clone());
                    }
                    if let Some(t) = self.alias.get(n).cloned() {
                        return self.ty(&t);
                    }
                    if let Some(f) = prelude::type_named(n).map(|e| form_of(prelude::item(e, &self.taken))) {
                        let line = f.line;
                        self.forms.insert(n.clone(), std::rc::Rc::new(f));
                        return self.form(n, vec![], line);
                    }
                    let hint = match n.as_str() {
                        "string" | "str" => "; did you mean `String`?\nfix: write `String`".into(),
                        "number" => "\nfix: write `Int` or `Float`".into(),
                        "boolean" | "bool" => "; did you mean `Bool`?\nfix: write `Bool`".into(),
                        "int" => "; did you mean `Int`?\nfix: write `Int`".into(),
                        _ => near(n, self.named.keys().chain(self.alias.keys()).chain(self.forms.keys()).chain(self.bound.keys())),
                    };
                    return err(*line, format!("there is no type `{n}`{hint}"));
                }
                _ if !self.named.contains_key(n) && !self.alias.contains_key(n) && prelude::entry("type", n).is_some() => {
                    self.forms.insert(n.clone(), std::rc::Rc::new(form_of(prelude::item(prelude::entry("type", n).unwrap(), &self.taken))));
                    let a = a.iter().map(|t| self.ty(t)).collect::<R<Vec<_>>>()?;
                    self.form(n, a, *line)?
                }
                _ => return err(*line, format!("`{n}` does not take types\nfix: write `{n}` without `<..>`; `Option<T>`, `Map<K, V>` and `Stream<T>` take types")),
            },
        })
    }
    /// The type `Date` of the language, which has an order.
    fn is_day(&self, t: &Ty) -> bool { matches!(t.bare(), Ty::Rec(i) if self.own_kind(&self.recs[*i].name) == ["Date"]) }
    /// Where the methods of a type stand that the language has: nowhere for one of the program with the same name.
    fn own_kind(&self, name: &str) -> Vec<String> {
        let name = name.split('<').next().unwrap();
        if self.taken.contains(name) { vec![] } else { vec![name.trim_end_matches('_').to_string()] }
    }
    pub fn show(&self, t: &Ty) -> String {
        match t {
            Ty::Int => "Int".into(),
            Ty::U8 => "U8".into(),
            Ty::U32 => "U32".into(),
            Ty::U64 => "U64".into(),
            Ty::Bytes => "Bytes".into(),
            Ty::Dec => "Decimal".into(),
            Ty::Map(k, v) if **v == Ty::Unit => format!("Set<{}>", self.show(k)),
            Ty::Map(k, v) => format!("Map<{}, {}>", self.show(k), self.show(v)),
            Ty::Float => "Float".into(),
            Ty::Bool => "Bool".into(),
            Ty::Str => "String".into(),
            Ty::Unit => "Unit".into(),
            Ty::Json => "Json".into(),
            Ty::Never => "no value".into(),
            Ty::List(t) => format!("{}[]", self.show(t)),
            Ty::Opt(t) => format!("Option<{}>", self.show(t)),
            Ty::Stream(t) => format!("Stream<{}>", self.show(t)),
            Ty::Task(t, _) => format!("a task that gives {}", self.show(t)),
            Ty::Fall(t, _) => format!("{} or a failure", self.show(t)),
            Ty::Enum(i) => self.enums[*i].name.trim_end_matches('_').into(),
            Ty::Own(i, _) => self.owns[*i].name.clone(),
            Ty::Rec(i) => {
                let r = &self.recs[*i];
                if r.name.is_empty() {
                    format!("{{ {} }}", r.fields.iter().map(|f| format!("{}: {}", f.name, self.show(&f.ty))).collect::<Vec<_>>().join(", "))
                } else {
                    r.name.trim_end_matches('_').into()
                }
            }
        }
    }
    fn sig(&mut self, i: usize) -> R<(Vec<Field>, Ty)> {
        if self.sigs[i].is_none() {
            let x = self.sources[i].clone();
            let b = self.binds.get(&i).cloned().unwrap_or_default();
            self.sigs[i] = Some(self.with(b, |s| Ok((s.fields(&x.params)?, x.ret.as_ref().map_or(Ok(Ty::Unit), |t| s.ty(t))?)))?);
        }
        Ok(self.sigs[i].clone().unwrap())
    }
    fn all_tags(&self, e: usize) -> (usize, Vec<usize>) {
        (e, (0..self.enums[e].variants.len()).collect())
    }
    /// A test can be given any value of this type.
    pub fn anyable(&self, t: &Ty) -> bool { !matches!(t, Ty::Stream(_) | Ty::Task(..)) }
    /// The test of a promise: the same call again changes nothing, or two calls can change places. It starts from any
    /// state, takes any arguments, and looks at all that the worker keeps.
    fn proof(&mut self, i: usize, law: &str) -> R<()> {
        let x = self.sources[i].clone();
        let fails = !self.throws_of(i, x.line)?.is_empty();
        let line = x.line;
        let at = |k| Ex { k, line };
        let st = |e| St { k: StK::Ex(e), line };
        let name = |n: &str| at(ExK::Name(n.into()));
        let call = |f: Ex, a: Vec<Ex>| at(ExK::Call(Box::new(f), a));
        let mut fill = vec![];
        for r in self.resources.iter().filter(|r| !r.folder) {
            let set = at(ExK::Field(Box::new(name(&r.name)), "set".into()));
            let body = vec![st(call(set, (0..2 + r.groups as usize).map(|_| call(name("(any)"), vec![])).collect()))];
            fill.push(St { k: StK::For { name: "_i".into(), over: at(ExK::Range(Box::new(at(ExK::Int(0))), Box::new(call(name("(draw)"), vec![at(ExK::Int(4))])))), body }, line });
        }
        let run = |mark: &str| {
            let c = call(name(&x.name), x.params.iter().map(|p| name(&format!("{}{mark}", p.name))).collect());
            let arm = |p| Arm { pat: Pat::Variant(p, vec![Pat::Any]), guard: None, body: vec![], value: false, line };
            if fails { return st(at(ExK::Match(Box::new(c), vec![arm("Ok".into()), arm("Err".into())]))) }
            if x.ret.is_some() { return St { k: StK::Bind { name: "_r".into(), mutable: false, ty: None, value: c }, line } }
            st(c)
        };
        let state = |n: &str| St { k: StK::Bind { name: n.into(), mutable: false, ty: None, value: call(name("(state)"), vec![]) }, line };
        let (mut body, mut params, words) = (fill.clone(), x.params.clone(), if law == "idempotent" { ("after one call", "after the same call again") } else { ("one way round", "the other way round") });
        // Each call is in a block of its own, for the name of what it gives.
        let block = |s: St| St { k: StK::If { cond: at(ExK::Bool(true)), then: vec![s], other: vec![] }, line };
        body.push(block(run("")));
        if law == "commutative" {
            params.extend(x.params.iter().map(|p| FieldX { name: format!("{}_2", p.name), ..p.clone() }));
            body.push(block(run("_2")));
            body.push(state("a"));
            body.push(st(call(name("(rewind)"), vec![])));
            body.extend(fill);
            body.push(block(run("_2")));
        } else {
            body.push(state("a"));
        }
        body.push(block(run("")));
        body.push(state("b"));
        let lit = |t: String| TextX::Lit(t);
        let text = vec![lit(format!("{line}\n`{}` says `{law}`, and what the worker keeps is not the same\n{}: ", x.name, words.0)), TextX::Ex(name("a")), lit(format!("\n{}: ", words.1)), TextX::Ex(name("b"))];
        let bad = vec![st(call(name("(fail)"), vec![at(ExK::Text(text))]))];
        body.push(St { k: StK::If { cond: at(ExK::Bin("!=", Box::new(name("a")), Box::new(name("b")))), then: bad, other: vec![] }, line });
        let aside: Vec<String> = self.resources.iter().filter(|r| r.aside).map(|r| format!("`{}`", r.name)).collect();
        let aside = if aside.is_empty() { String::new() } else { format!(", apart from {}", aside.join(", ")) };
        let t = self.sources.len();
        self.sources.push(FnX { vars: vec![], name: format!("test {}", self.tests.len()), exported: false, wire: None, event: false, params, ret: None, description: Some(format!("`{}` is {law}{aside}", x.name)), meta: None, throws: None, limit: None, execution: vec![], yields: false, body, line });
        self.sigs.push(None); self.funs.push(None); self.open.push(false);
        self.tests.push(t);
        self.proofs.push((t, i, law.into()));
        self.function(t)
    }
    fn throws_of(&mut self, i: usize, line: Line) -> R<Vec<(usize, Vec<usize>)>> {
        if let Some(f) = &self.funs[i] {
            return Ok(f.throws.clone());
        }
        let x = self.sources[i].clone();
        if let Some(d) = self.declared(&x)? {
            return Ok(d.into_iter().map(|e| self.all_tags(e)).collect());
        }
        if self.open[i] {
            // An error starts at a `throw` or at a call of a function outside of the circle: with none, no function
            // of the circle can fail.
            let of: Vec<String> = self.sources.iter().zip(&self.open).filter(|(_, o)| **o).map(|(x, _)| format!("{:?}", x.body)).collect();
            let calls = |n: &str| of.iter().any(|b| b.contains(&format!("k: Name({n:?})")));
            let mut fails = of.iter().any(|b| b.contains("k: Throw(") || b.contains("k: Path(")) || self.imports.keys().any(|n| calls(n));
            let outside: Vec<usize> = self.fn_names.iter().filter(|(n, j)| !self.open[**j] && calls(n)).map(|(_, j)| *j).collect();
            for j in outside {
                fails = fails || !self.throws_of(j, line)?.is_empty();
            }
            let mut seen: HashSet<String> = self.sources.iter().zip(&self.open).filter(|(_, o)| **o).filter_map(|(x, _)| x.name.split_once('<').map(|n| n.0.to_string())).collect();
            let mut next: Vec<String> = self.templates.keys().filter(|n| calls(n)).cloned().collect();
            while let (Some(n), false) = (next.pop(), fails) {
                if !seen.insert(n.clone()) { continue }
                let x = self.templates[&n].clone();
                let b = format!("{:?}", x.body);
                let has = |n: &str| b.contains(&format!("k: Name({n:?})"));
                fails = b.contains("k: Throw(") || b.contains("k: Path(") || self.imports.keys().any(|n| has(n));
                next.extend(self.templates.keys().filter(|n| has(n)).cloned());
                let out: Vec<usize> = self.fn_names.iter().filter(|(n, j)| !self.open[**j] && has(n)).map(|(_, j)| *j).collect();
                for j in out { fails = fails || !self.throws_of(j, line)?.is_empty() }
            }
            if !fails {
                return Ok(vec![]);
            }
            return err(line, format!("`{}` calls itself, so its errors can not be found from its body\nfix: add a `throws` line to it, or `throws Never`", x.name));
        }
        self.function(i)?;
        Ok(self.funs[i].as_ref().unwrap().throws.clone())
    }
    fn declared(&mut self, x: &FnX) -> R<Option<Vec<usize>>> {
        let Some(t) = &x.throws else { return Ok(None) };
        let mut v = vec![];
        for n in t {
            if n == "Never" {
                continue;
            }
            // An enum of the language is made when something names it.
            let own = match self.named.get(n) {
                Some(t) => Some(t.clone()),
                None if prelude::type_named(n).is_some() => Some(self.ty(&TyX::Name(n.clone(), vec![], x.line))?),
                None => None,
            };
            match own {
                Some(Ty::Enum(e)) => v.push(e),
                _ => match self.mesh.workers().find(|w| format!("{}Error", camel(w)) == *n).cloned() {
                    Some(w) => v.push(self.foreign_enum(&w)),
                    None => return err(x.line, format!("`throws {n}`: there is no enum `{n}`\nfix: declare it: `enum {n} {{ WhatWentWrong }}`")),
                },
            }
        }
        Ok(Some(v))
    }
    fn function(&mut self, i: usize) -> R<()> {
        if self.funs[i].is_some() {
            return Ok(());
        }
        let was = std::mem::replace(&mut self.raw, self.sources[i].name.starts_with("iii_config"));
        let mut r = if self.failed.contains(&i) { Ok(()) } else { self.function_by(i) };
        self.raw = was;
        if let (true, Err(f)) = (self.ide, &r) {
            // The rest is checked as if this one were right.
            self.faults.push(Fault { line: f.line, message: f.message.clone() });
            self.failed.insert(i);
            self.open[i] = false;
            if let Ok((params, ret)) = self.sig(i) {
                let params_rec = self.rec_of(&format!("{} input", self.sources[i].name), params.clone());
                self.funs[i] = Some(Fun { x: self.sources[i].clone(), params, params_rec, ret, throws: vec![], locals: vec![], body: vec![] });
            }
            r = Ok(());
        }
        if let (true, Some(f)) = (self.ide, &self.funs[i]) {
            let (line, more): (Line, Vec<_>) = (f.x.line, f.locals.iter().filter(|l| !l.name.starts_with(['(', '_'])).map(|l| (l.name.clone(), self.show(&l.ty), l.mutable)).collect());
            for (name, t, m) in more { self.note(line, &name, "bind", format!("{}{name}: {t}", if m { "let " } else { "" }), String::new()) }
        }
        r
    }
    fn note(&mut self, line: Line, name: &str, kind: &'static str, text: String, doc: String) {
        if self.ide { self.marks.push(Mark { line, name: name.into(), kind, text, doc }) }
    }
    /// How a function of this worker is called.
    pub fn told_of(&mut self, i: usize) -> (String, String) {
        let (x, r) = (self.sources[i].clone(), self.sig(i));
        let Ok((p, r)) = r else { return (x.name, String::new()) };
        let p: Vec<String> = p.iter().map(|f| format!("{}: {}", f.name, self.show(&f.ty))).collect();
        let throws = self.funs[i].as_ref().map_or(String::new(), |f| f.throws.iter().map(|t| self.enums[t.0].name.clone()).collect::<Vec<_>>().join(" | "));
        (format!("{}fn {}({}): {}{}", if x.exported { "export " } else { "" }, x.name, p.join(", "), self.show(&r), if throws.is_empty() { throws } else { format!(" throws {throws}") }), x.description.unwrap_or_default())
    }
    /// How a function of another worker is called, and what is known of it.
    pub fn told_far(&mut self, id: &str) -> (String, String) {
        let Ok((p, r, _)) = self.mesh_types(id) else { return (id.into(), String::new()) };
        let p = match &p { Some(Ty::Rec(r)) => self.recs[*r].fields.iter().map(|f| format!("{}: {}", f.name, self.show(&f.ty))).collect::<Vec<_>>().join(", "), Some(t) => self.show(t), None => "..".into() };
        let text = format!("{id}({p}): {}", self.show(&r));
        let Some(f) = self.mesh.functions.get(id) else { return (text, String::new()) };
        let mut doc = f.doc.clone();
        if !f.codes.is_empty() { doc += &format!("\n\nIt can fail with {}.", f.codes.iter().map(|c| format!("`{c}`")).collect::<Vec<_>>().join(", ")) }
        match &f.effects {
            Some(e) => { let t = crate::ide::touches(e); doc += &if t.is_empty() { "\n\nIt touches nothing.".into() } else { format!("\n\nIt touches: {}.", t.join("; ")) } }
            None => doc += "\n\nNobody says what it touches.",
        }
        (text, doc.trim().into())
    }
    /// What can stand after the point of a value of this type.
    fn offer_on(&mut self, t: &Ty) {
        let mut out = vec![];
        let mut put = |name: &str, kind, text: String, doc: &str| out.push(Mark { line: 0, name: name.into(), kind, text, doc: doc.into() });
        if let Ty::Rec(r) = t.bare() { for f in &self.recs[*r].fields { put(&f.name, "field", self.show(&f.ty), &f.doc) } }
        for k in kinds(t.bare(), self) { for e in prelude::names(&k) { put(e.name, "method", e.shape.into(), e.doc) } }
        if let Ty::Task(..) = t { put("join", "method", "waits for the task and gives its value".into(), "") }
        if let Ty::Stream(..) = t { put("close", "method", "reads no more of it: a loop over it ends".into(), "") }
        for i in 0..self.sources.len() {
            if self.sources[i].name.starts_with('(') || self.sources[i].name.starts_with("iii_") || self.sources[i].name.contains([' ', '-']) { continue }
            if let Some(Some((p, _))) = self.sigs.get(i).cloned() { if p.first().is_some_and(|f| f.ty == *t) { let (text, doc) = self.told_of(i); let n = self.sources[i].name.clone(); out.push(Mark { line: 0, name: n, kind: "function", text, doc }) } }
        }
        self.offers = out;
    }
    fn offer_here(&mut self, cx: &Cx) {
        let mut out: Vec<Mark> = vec![];
        for (n, l) in cx.scopes.iter().rev().flatten() { if *l < FNS && !n.starts_with(['(', '_']) && !out.iter().any(|o| o.name == *n) { out.push(Mark { line: 0, name: n.clone(), kind: "value", text: self.show(&cx.locals[*l].ty), doc: String::new() }) } }
        let names: Vec<(String, usize)> = self.fn_names.iter().filter(|n| !n.0.starts_with(['(', '"']) && !n.0.contains([' ', '-']) && !n.0.starts_with("iii_")).map(|n| (n.0.clone(), *n.1)).collect();
        for (n, i) in names { let (text, doc) = self.told_of(i); out.push(Mark { line: 0, name: n, kind: "function", text, doc }) }
        for (n, id) in self.imports.clone() { let (text, doc) = self.told_far(&id); out.push(Mark { line: 0, name: n, kind: "function", text, doc }) }
        for r in &self.resources { if r.name != "Iii_config" { out.push(Mark { line: 0, name: r.name.clone(), kind: "resource", text: self.show(&r.ty), doc: String::new() }) } }
        if self.fn_names.contains_key("iii_config") { out.push(Mark { line: 0, name: "config".into(), kind: "value", text: "Config".into(), doc: "The settings of this worker, as they are now.".into() }) }
        for n in self.consts.keys() { if !n.starts_with("iii_") { out.push(Mark { line: 0, name: n.clone(), kind: "value", text: "const".into(), doc: String::new() }) } }
        for n in self.named.keys() { if !n.starts_with("Iii") { out.push(Mark { line: 0, name: n.clone(), kind: "type", text: "type".into(), doc: String::new() }) } }
        for e in prelude::names("") { out.push(Mark { line: 0, name: e.name.into(), kind: "function", text: format!("{}{}", e.name, e.shape), doc: e.doc.into() }) }
        for w in self.mesh.workers() { out.push(Mark { line: 0, name: w.clone(), kind: "worker", text: "a worker of the mesh".into(), doc: String::new() }) }
        self.offers = out;
    }
    fn function_by(&mut self, i: usize) -> R<()> {
        let b = self.binds.get(&i).cloned().unwrap_or_default();
        if b.is_empty() && self.bound.is_empty() { return self.function_in(i) }
        let told: Vec<String> = self.sources[i].name.split_once('<').map(|n| n.0.to_string()).into_iter().collect();
        self.with(b, |s| s.function_in(i)).map_err(|f| match &told[..] {
            [n] if !f.message.contains(", with `") => { let (a, b) = f.message.split_once("\nfix: ").unwrap_or((&f.message, "")); Fault { line: f.line, message: format!("{a} (in `{n}`, with `{}`){}{b}", self.sources[i].name, if b.is_empty() { "" } else { "\nfix: " }) } }
            _ => f,
        })
    }
    fn function_in(&mut self, i: usize) -> R<()> {
        self.open[i] = true;
        let (params, ret) = self.sig(i)?;
        let x = self.sources[i].clone();
        if x.exported {
            for f in &params {
                if f.mutable {
                    return err(x.line, format!("`mut {}`: a call from another worker gets a value, not a place\nfix: take the `mut` out, and return the changed value", f.name));
                }
                if matches!(&f.ty, Ty::Rec(r) if self.recs[*r].name.is_empty()) {
                    return err(x.line, format!("the parameter `{}` of an exported function needs a named type\nfix: `type {} = {{ .. }}`", f.name, camel(&f.name)));
                }
            }
        }
        let declared = self.declared(&x)?;
        let was_test = std::mem::replace(&mut self.in_test, x.name.starts_with("test "));
        let mut cx = Cx { locals: vec![], scopes: vec![vec![]], throws: vec![], declared: declared.clone(), ret: vec![Some(ret.clone())], loops: vec![0], gives: None, fns: vec![], frame: 1, deep: vec![], failures: vec![], handed: vec![] };
        for f in &params {
            let v = cx.bind(&f.name, f.ty.clone(), f.mutable);
            cx.locals[v].elements = f.mutable;
        }
        let body = match &ret {
            Ty::Stream(t) if x.yields => {
                if let Some(f) = params.iter().find(|f| f.mutable) { return err(x.line, format!("`mut {}`: this function goes on after it gave its stream, so it can not change what is outside\nfix: take the `mut` out", f.name)) }
                cx.gives = Some((**t).clone());
                cx.frame = 2;
                let l = self.lambda(&mut cx, &Ex { k: ExK::Lambda(vec![], x.body.clone(), false), line: x.line }, &[], Some(Ty::Unit))?;
                vec![S::Ret(E { k: K::Op("stream", vec![], Some(l)), t: ret.clone(), line: x.line })]
            }
            _ if x.yields => return err(x.line, format!("`yield` is in a function that gives a stream, and this gives {}\nfix: write `: Stream<T>` after the parameters", self.show(&ret))),
            _ => self.block(&mut cx, &x.body)?,
        };
        self.in_test = was_test;
        for (v, n, line) in &cx.handed {
            if Self::reads(&body, *v) > *n { return err(*line, format!("a task runs beside this, and the stream `{}` has one reader\nfix: read it only in the task, or only outside of it", cx.locals[*v].name)) }
        }
        if ret != Ty::Unit && !diverges(&body) {
            return err(x.line, format!("`{}` gives {}, but a path through it ends without `return`\nfix: end that path with `return ..` or `throw ..`", x.name, self.show(&ret)));
        }
        let params_rec = self.rec_of(&format!("{} input", x.name), params.clone());
        let throws = match declared {
            Some(d) => d.into_iter().map(|e| self.all_tags(e)).collect(),
            None => cx.throws,
        };
        self.funs[i] = Some(Fun { x, params, params_rec, ret, throws, locals: cx.locals, body });
        self.open[i] = false;
        Ok(())
    }
    fn observe(&mut self, source: Ex, targets: Vec<Target>, line: Line) -> R<()> {
        let (path, args) = match &source.k {
            ExK::Call(f, a) if a.len() == 1 => (&f.k, Some(&a[0])),
            k => (k, None),
        };
        let id = match path {
            ExK::Path(p) => p.join("::"),
            ExK::Name(n) if self.imports.contains_key(n) => self.imports[n].clone(),
            ExK::Name(n) if self.fn_names.contains_key(n) => self.id_of(self.fn_names[n]),
            _ => return err(line, "the source of `~>` is a function\nfix: `state::on-changed ~> reindex`"),
        };
        let args = self.source_args(&id, args, line)?;
        let (input, output, _) = self.mesh_types(&id)?;
        for t in targets {
            let (mut capture, mut filters) = (None, None);
            let target = match &t.what.k {
                ExK::Path(p) => Ok(p.join("::")),
                ExK::Name(n) if self.imports.contains_key(n) => Ok(self.imports[n].clone()),
                ExK::Name(n) if self.fn_names.contains_key(n) => {
                    let i = self.fn_names[n];
                    let (p, _) = self.sig(i)?;
                    if p.len() > 1 {
                        return err(line, format!("an observer takes one value, the answer of `{id}`; `{n}` takes {}\nfix: observe with `{id} ~> (answer) => {n}(..)`", p.len()));
                    }
                    capture = Some(if p.iter().any(|f| f.whole) { vec!["input", "output", "caller", "metadata"] } else { vec!["output"] });
                    Err(i)
                }
                ExK::Lambda(p, body, _) => {
                    // The one for the settings is the language's own, and has the name that it has in every worker, unless the worker has one of that name.
                    let mut name: String = if matches!(p.first(), Some((_, Some(TyX::Name(t, ..)))) if t == "IiiChange") { "on-config-change".into() } else { format!("observer-{}", self.observes.len() + 1) };
                    while self.sources.iter().any(|x| x.exported && x.mesh_name() == name) { name = format!("own-{name}"); }
                    if p.len() > 2 {
                        return err(line, "an observer takes the answer and the call\nfix: `(answer, call) => { .. }`, where `call` has the `input`, the `caller` and more");
                    }
                    let mut params = vec![];
                    let f = |name: &str, ty: Ty| Field { name: name.into(), ty, doc: String::new(), also: None, mutable: false, rest: false, whole: false, default: None };
                    if let Some((n, ty)) = p.first() {
                        let ty = match ty { _ if t.fails => Ty::Rec(self.failure), Some(ty) => self.ty(ty)?, None => output.clone() };
                        params.push(f(n, ty));
                    }
                    if let Some((n, _)) = p.get(1) {
                        let who = self.ty(&TyX::Name("Caller".into(), vec![], line))?;
                        let opt = |t: Ty| Ty::Opt(Box::new(t));
                        let fields = vec![f("input", input.clone().unwrap_or(Ty::Json)), f("caller", opt(who)), f("function_id", Ty::Str), f("invocation_id", Ty::Str), f("status", Ty::Str), f("started_at_ms", opt(Ty::Int)), f("duration_ms", opt(Ty::Float)), f("metadata", opt(Ty::Json))];
                        let r = self.rec_of("", fields);
                        params.push(f(n, Ty::Rec(r)));
                    }
                    let i = self.sources.len();
                    let parts = t.guard.clone().map_or(vec![], ands);
                    let mut whole: Vec<St> = parts.iter().map(|g| St { k: StK::If { cond: Ex { k: ExK::Not(Box::new(g.clone())), line: g.line }, then: vec![St { k: StK::Return(None), line: g.line }], other: vec![] }, line: g.line }).collect();
                    whole.extend(body.iter().cloned());
                    // Some workers use what their observer gives: a web server answers with it.
                    let ret = if answers(body) { Ty::Json } else { Ty::Unit };
                    if ret == Ty::Json { for s in &mut whole[..parts.len()] { if let StK::If { then, .. } = &mut s.k { then[0].k = StK::Return(Some(Ex { k: ExK::Name("null".into()), line })) } } }
                    self.sources.push(FnX {
                        vars: vec![], name: name.clone(), exported: false, wire: None, event: false, params: vec![], ret: None,
                        description: Some(format!("Runs after {id}{}", if t.fails { " failed" } else { "" })), meta: None, throws: None, limit: None, execution: vec![], yields: false, body: whole, line,
                    });
                    self.sigs.push(Some((params.clone(), ret)));
                    self.funs.push(None);
                    self.open.push(false);
                    self.fn_names.insert(name, i);
                    self.function(i)?;
                    // What the engine can look at by itself does not reach this worker when it is not wanted.
                    let mut all = vec![];
                    let mut b = std::mem::take(&mut self.funs[i].as_mut().unwrap().body);
                    let mut k = 0;
                    for _ in 0..parts.len() {
                        let out = if let S::If(E { k: K::Not(c), .. }, ..) = &b[k] { self.filter(c, t.fails, &params) } else { None };
                        match out { Some(f) => { all.push(f); b.remove(k); } None => k += 1 }
                    }
                    // Of the call, only the parts that it reads.
                    let (mut reads, mut all_of) = (HashSet::new(), 0);
                    walk_block(&b, &mut |e| match &e.k { K::Field(a, n) if matches!(a.k, K::Var(1)) => { reads.insert(*n); all_of -= 1 } K::Var(1) => all_of += 1, _ => {} }, &mut |_| {});
                    self.funs[i].as_mut().unwrap().body = b;
                    let call = params.len() > 1;
                    let mut c = vec![];
                    if t.fails { c.push("error") } else if !params.is_empty() { c.push("output") }
                    if call { c.push("input"); for (n, k) in [(1, "caller"), (7, "metadata")] { if all_of > 0 || reads.contains(&n) { c.push(k) } } }
                    // With the input it would also run after the calls that went well, and the other way around.
                    if call && t.fails { all.push(serde_json::json!({"error": {"$exists": true}})) }
                    capture = Some(c);
                    filters = match all.len() { 0 => None, 1 => all.pop(), _ => Some(serde_json::json!({ "$and": all })) };
                    Err(i)
                }
                _ => return err(line, "the target of `~>` is a function or a lambda\nfix: write `source ~> name` or `source ~> (answer) => { .. }`"),
            };
            let space = |x: &Ex| if let ExK::Name(n) = &x.k { self.spaces.get(n).cloned() } else { None };
            let spaces = (match &source.k { ExK::Call(f, _) => space(f), _ => space(&source) }, space(&t.what));
            self.observes.push(Observe { source: id.clone(), spaces, args: args.clone(), target, capture, filters });
        }
        Ok(())
    }
    /// What the source is asked for, with the types that it says, as far as it says them.
    fn source_args(&mut self, id: &str, a: Option<&Ex>, line: Line) -> R<Option<serde_json::Value>> {
        let own = id.strip_prefix(&format!("{}::", self.space)).and_then(|n| self.own(n));
        let takes = match own {
            Some(i) => self.seeks.get(&i).map(|s| s.0.clone()),
            None => match self.mesh.functions.get(id) { None => return a.map(constant).transpose(), Some(f) => match f.args.clone() { Some(s) => Some(self.schema(&s, "")), None => if f.whole { None } else { return a.map(constant).transpose() } } },
        };
        let Some(a) = a else {
            if let Some(Ty::Rec(r)) = &takes { if let Some(f) = self.recs[*r].fields.iter().find(|f| !matches!(f.ty, Ty::Opt(_))) { return err(line, format!("`{id}` needs to know what to look for: {}\nfix: `{id} {{ {}: .. }} ~> ..`", self.show(takes.as_ref().unwrap()), f.name)) } }
            return Ok(None);
        };
        let Some(t) = takes else { return err(a.line, format!("`{id}` takes nothing from who observes it\nfix: take the `{{ .. }}` out, and choose the calls with `~> (answer) if .. => ..`")) };
        let mut cx = Cx { locals: vec![], scopes: vec![vec![]], throws: vec![], declared: None, ret: vec![Some(Ty::Unit)], loops: vec![0], gives: None, fns: vec![], frame: 1, deep: vec![], failures: vec![], handed: vec![] };
        self.value(&mut cx, a, Some(&t))?;
        constant(&self.in_wire(a, &t)).map(Some)
    }
    /// The same, with the variants of enums as they are called outside.
    fn in_wire(&self, x: &Ex, t: &Ty) -> Ex {
        let k = match (&x.k, t) {
            (_, Ty::Opt(t)) => return self.in_wire(x, t),
            (ExK::Rec(None, f), Ty::Rec(r)) => ExK::Rec(None, f.iter().map(|(n, x)| (n.clone(), self.recs[*r].fields.iter().find(|f| f.name == *n).map_or(x.clone(), |f| self.in_wire(x, &f.ty)))).collect()),
            (ExK::List(v), Ty::List(t)) => ExK::List(v.iter().map(|x| self.in_wire(x, t)).collect()),
            (ExK::Name(n), Ty::Enum(e)) => match self.enums[*e].variants.iter().find(|v| v.name == *n) { Some(v) => ExK::Text(vec![TextX::Lit(v.wire.clone())]), None => x.k.clone() },
            _ => x.k.clone(),
        };
        Ex { k, line: x.line }
    }
    /// A condition as the engine reads it. `None`: only the program can tell.
    fn filter(&self, e: &E, fails: bool, params: &[Field]) -> Option<serde_json::Value> {
        use serde_json::json;
        fn path(c: &Checker, e: &E, fails: bool, params: &[Field]) -> Option<String> {
            match &e.k {
                K::Var(0) => Some(if fails { "error".into() } else { "output".into() }),
                K::Field(a, i) => {
                    let Ty::Rec(r) = a.t.bare() else { return None };
                    let name = &c.recs[*r].fields[*i].name;
                    if matches!(a.k, K::Var(1)) { return matches!(&**name, "input" | "caller" | "metadata").then(|| name.clone()) }
                    Some(format!("{}.{}", path(c, a, fails, params)?, name.replace('.', "\\.")))
                }
                _ => None,
            }
        }
        let at = |e: &E| path(self, e, fails, params);
        let plain = |e: &E| match &e.k { K::Neg(a) => match a.k { K::Int(n) => Some(json!(-n)), K::Float(n) => Some(json!(-n)), _ => None }, K::Float(n) => Some(json!(n)), K::Int(_) | K::Bool(_) | K::Str(_) if *e.t.bare() != Ty::Dec => self.json_of(e), _ => None };
        Some(match &e.k {
            K::Bin("&&", a, b) => json!({"$and": [self.filter(a, fails, params)?, self.filter(b, fails, params)?]}),
            K::Bin("||", a, b) => json!({"$or": [self.filter(a, fails, params)?, self.filter(b, fails, params)?]}),
            K::Not(a) => json!({"$not": self.filter(a, fails, params)?}),
            K::Bin(op, a, b) => {
                let (op, a, b) = if plain(a).is_some() { (match *op { "<" => ">", "<=" => ">=", ">" => "<", ">=" => "<=", o => o }, b, a) } else { (*op, a, b) };
                let op = match op { "==" => "$eq", "!=" => "$ne", "<" => "$lt", "<=" => "$lte", ">" => "$gt", ">=" => "$gte", _ => return None };
                json!({ at(a)?: { op: plain(b)? } })
            }
            K::Op("str_starts", v, _) => json!({ at(&v[0])?: { "$prefix": plain(&v[1])? } }),
            K::Op("is_none", v, _) => { let p = at(&v[0])?; json!({"$or": [{ p.clone(): { "$exists": false } }, { p: { "$eq": null } }]}) }
            K::Field(..) if *e.t.bare() == Ty::Bool => json!({ at(e)?: { "$eq": true } }),
            _ => return None,
        })
    }
    fn foreign_enum(&mut self, w: &str) -> usize {
        if let Some(i) = self.foreign.get(w) {
            return *i;
        }
        let i = self.enums.len();
        self.enums.push(EnumDef { name: format!("{}Error", camel(w)), tag: None, foreign: true, variants: vec![] });
        self.foreign.insert(w.into(), i);
        for (code, payload) in self.mesh.codes(w) {
            let fields = match self.schema(&payload, "") {
                Ty::Rec(r) => self.recs[r].fields.clone(),
                _ => vec![],
            };
            self.enums[i].variants.push(Variant { says: None, name: camel(&code), wire: camel(&code), named: true, fields, code });
        }
        i
    }
    fn id_of(&self, i: usize) -> String { format!("{}::{}", self.space, self.sources[i].mesh_name()) }
    /// The function with this name in the mesh, or here.
    fn own(&self, n: &str) -> Option<usize> {
        self.fn_names.values().find(|i| self.sources[**i].mesh_name() == n).or(self.fn_names.get(n)).copied()
    }
    /// What a function of the mesh takes, gives and throws. An unknown one takes and gives any JSON.
    fn mesh_types(&mut self, id: &str) -> R<(Option<Ty>, Ty, Vec<(usize, Vec<usize>)>)> {
        if let Some(n) = id.strip_prefix(&format!("{}::", self.space)) {
            let Some(i) = self.own(n) else { return err(1, format!("this worker has no function `{n}`{}", near(n, self.fn_names.keys()))) };
            let (p, r) = self.sig(i)?;
            let t = self.throws_of(i, 1)?;
            if let [Field { whole: true, ty, .. }] = &p[..] { return Ok((Some(ty.clone()).filter(|t| *t != Ty::Json), r, t)) }
            return Ok((Some(Ty::Rec(self.rec_of(&format!("{n} input"), p))), r, t));
        }
        let mesh = self.mesh;
        if self.raw { return Ok((None, Ty::Json, vec![])) }
        let Some(f) = mesh.functions.get(id) else { return Ok((None, Ty::Json, vec![])) };
        let request = f.request.as_ref().map(|s| self.schema(s, "")).filter(|t| *t != Ty::Json);
        let response = f.response.as_ref().map_or(Ty::Json, |s| self.schema(s, ""));
        let mut throws = vec![];
        if !f.codes.is_empty() {
            let e = self.foreign_enum(id.split("::").next().unwrap());
            throws.push((e, f.codes.iter().filter_map(|c| self.enums[e].variants.iter().position(|v| v.code == *c)).collect()));
        }
        Ok((request, response, throws))
    }
    /// `import { Order } from orders`: the type of that name in what the functions of this worker take and give.
    fn type_from(&mut self, a: &str, b: String, from: &str, line: Line) -> R<()> {
        fn told<'v>(v: &'v serde_json::Value, out: &mut Vec<(String, &'v serde_json::Value)>) {
            match v {
                serde_json::Value::Object(m) => {
                    // An object with nothing but its name is the same type again, inside of itself.
                    let whole = ["properties", "enum", "oneOf", "anyOf"].iter().any(|k| m.contains_key(*k)) || matches!(v["type"].as_str(), Some("string" | "integer" | "number"));
                    if let Some(t) = v["title"].as_str().filter(|t| whole && *t != "InputStream") { out.push((t.into(), v)) }
                    m.values().for_each(|v| told(v, out));
                }
                serde_json::Value::Array(l) => l.iter().for_each(|v| told(v, out)),
                _ => {}
            }
        }
        // Two files of a worker can name the same one.
        let who = (from.to_string(), a.to_string());
        if self.brought.get(&b) == Some(&who) { return Ok(()) }
        if self.named.contains_key(&b) { return err(line, format!("there are two types with the name `{b}`\nfix: import it as another name: `import {{ {a} as Other }} from {from}`")) }
        let (mesh, mut all) = (self.mesh, vec![]);
        for (id, f) in &mesh.functions {
            if id.strip_prefix(from).is_some_and(|r| r.starts_with("::")) { [&f.request, &f.response, &f.args].into_iter().flatten().for_each(|s| told(s, &mut all)) }
        }
        if let Some(v) = mesh.types.get(from) { told(v, &mut all) }
        let Some((_, s)) = all.iter().find(|(t, _)| t == a) else {
            let names: BTreeSet<String> = all.iter().filter(|(t, _)| t.chars().all(char::is_alphanumeric)).map(|(t, _)| t.clone()).collect();
            if all.is_empty() { return err(line, format!("nobody knows the types of `{from}`\nfix: `iiic build` it first, or `iiic add {from}`")) }
            return err(line, format!("no function of `{from}` takes or gives a type `{a}`, and it exports none by that name{}", near(a, names.iter())));
        };
        let t = match self.schema(s, "") { Ty::Opt(t) => *t, t => t };
        if t == Ty::Json { return err(line, format!("`{a}` of `{from}` is any JSON\nfix: leave the import out and write `Json`")) }
        self.brought.insert(b.clone(), who);
        self.named.insert(b, t);
        Ok(())
    }
    /// A JSON Schema as a type, as far as there is one; the rest is `Json`.
    fn schema(&mut self, s: &serde_json::Value, _at: &str) -> Ty {
        use serde_json::Value as V;
        let one = |s: &str| match s {
            "string" => Ty::Str,
            "integer" => Ty::Int,
            "number" => Ty::Float,
            "boolean" => Ty::Bool,
            "null" => Ty::Unit,
            _ => Ty::Json,
        };
        // Only a name: the type of that name that this one is in.
        if let (Some(t), true) = (s["title"].as_str(), s["properties"].is_null() && s["oneOf"].is_null() && s["enum"].is_null()) {
            if let Some((_, t)) = self.building.iter().rev().find(|b| b.0 == t) { return t.clone() }
        }
        match &s["type"] {
            // The SDKs call it so. One that does not say what its elements are gives text.
            V::String(_) if s["title"] == "InputStream" && s["properties"]["channel_id"].is_object() => {
                let t = match s.get("x-iii-items") { Some(t) => self.schema(t, ""), None => Ty::Str };
                Ty::Stream(Box::new(t))
            }
            // `Sink<T>` of the other worker is the one here too, so that it can be handed on.
            V::String(_) if s["title"].as_str().is_some_and(|t| t.starts_with("SinkOf")) && s["x-iii-items"].is_object() && s["properties"]["channel_id"].is_object() && !self.taken.contains("Sink") => {
                if !self.forms.contains_key("Sink") { self.forms.insert("Sink".into(), std::rc::Rc::new(form_of(prelude::item(prelude::entry("type", "Sink").unwrap(), &self.taken)))); }
                let t = self.schema(&s["x-iii-items"], "");
                self.form("Sink", vec![t], 0).unwrap_or(Ty::Json)
            }
            V::String(t) if t == "object" && s["properties"].is_object() => {
                let need: Vec<&str> = s["required"].as_array().map_or(vec![], |a| a.iter().filter_map(|v| v.as_str()).collect());
                let mut fields = vec![];
                let name = s["title"].as_str().unwrap_or("").to_string();
                let itself = holds_itself(s, &name);
                if itself {
                    if let Some(t) = self.circles.get(&s.to_string()) { return t.clone() }
                    self.recs.push(RecDef { name: name.clone(), fields: vec![] });
                    self.building.push((name.clone(), Ty::Rec(self.recs.len() - 1)));
                }
                for (k, v) in s["properties"].as_object().unwrap() {
                    let mut ty = self.schema(v, k);
                    if !need.contains(&k.as_str()) && !matches!(ty, Ty::Opt(_)) {
                        ty = Ty::Opt(Box::new(ty));
                    }
                    fields.push(Field { name: k.clone(), ty, doc: v["description"].as_str().unwrap_or("").into(), also: None, mutable: false, rest: false, whole: false, default: None });
                }
                if itself {
                    let (_, t) = self.building.pop().unwrap();
                    if let Ty::Rec(i) = t { self.recs[i].fields = fields }
                    self.circles.insert(s.to_string(), t.clone());
                    return t;
                }
                Ty::Rec(self.rec_of(&name, fields))
            }
            V::String(t) if t == "object" && s["additionalProperties"].is_object() => Ty::Map(Box::new(Ty::Str), Box::new(self.schema(&s["additionalProperties"], ""))),
            V::String(t) if t == "array" && s["uniqueItems"] == true && matches!(s["items"]["type"].as_str(), Some("string" | "integer")) => Ty::Map(Box::new(self.schema(&s["items"], "")), Box::new(Ty::Unit)),
            V::String(t) if t == "array" => Ty::List(Box::new(self.schema(&s["items"], ""))),
            V::String(t) if t == "string" && s["enum"].is_array() && s["title"].is_string() => self.foreign_choice(s).unwrap_or(Ty::Str),
            V::String(t) => {
                if t == "string" && s["contentEncoding"] == "base64" { return Ty::Bytes }
                if t == "string" && s["format"] == "decimal" { return Ty::Dec }
                let base = one(t);
                let Some(name) = s["title"].as_str().filter(|n| (base.number() || base == Ty::Str) && s["enum"].is_null() && n.chars().next().is_some_and(char::is_uppercase)) else { return base };
                // One name is one thing in the whole mesh.
                if let Some(t @ Ty::Own(i, b)) = self.named.get(name) { if **b == base && self.owns[*i].rule.as_ref().map(|r| r.1.as_str()) == s["x-iii-rule"].as_str() { return t.clone() } }
                let i = self.owns.iter().position(|o| o.foreign && o.name == name && o.base == base).unwrap_or_else(|| { self.owns.push(Own { name: name.into(), base: base.clone(), rule: None, foreign: true, range: (s["minimum"].as_f64(), s["maximum"].as_f64()) }); self.owns.len() - 1 });
                Ty::Own(i, Box::new(base))
            }
            V::Array(a) if a.len() == 2 && a.iter().any(|v| v == "null") => {
                let mut s = s.clone();
                s["type"] = a.iter().find(|v| *v != "null").cloned().unwrap_or(V::Null);
                Ty::Opt(Box::new(self.schema(&s, "")))
            }
            _ if s["anyOf"].as_array().is_some_and(|a| a.len() == 2 && a.iter().any(|v| v["type"] == "null")) => {
                let t = self.schema(s["anyOf"].as_array().unwrap().iter().find(|v| v["type"] != "null").unwrap_or(&V::Null), "");
                Ty::Opt(Box::new(t))
            }
            _ if s["oneOf"].is_array() || s["anyOf"].as_array().is_some_and(|a| a.len() > 1 && a.iter().all(|v| v["properties"].is_object() && v["required"].as_array().is_some_and(|r| !r.is_empty()))) => self.foreign_choice(s).unwrap_or(Ty::Json),
            _ => Ty::Json,
        }
    }
    /// An enum of another worker, in the shapes that iii and the SDKs write.
    fn foreign_choice(&mut self, s: &serde_json::Value) -> Option<Ty> {
        let name = s["title"].as_str()?.to_string();
        if !holds_itself(s, &name) { return self.choice(s, &name, None) }
        if let Some(t) = self.circles.get(&s.to_string()) { return Some(t.clone()) }
        self.enums.push(EnumDef { name: name.clone(), tag: None, foreign: true, variants: vec![] });
        let i = self.enums.len() - 1;
        self.building.push((name.clone(), Ty::Enum(i)));
        let t = self.choice(s, &name, Some(i));
        self.building.pop();
        if let Some(t) = &t { self.circles.insert(s.to_string(), t.clone()); }
        t
    }
    /// `at`: its place, when it has itself in it.
    fn choice(&mut self, s: &serde_json::Value, name: &str, at: Option<usize>) -> Option<Ty> {
        let name = name.to_string();
        let called = |v: &serde_json::Value, w: &str| v["x-iii-variant"].as_str().map_or_else(|| variant_name(w), Into::into);
        let plain = |w: String, name: String| Variant { says: None, name, code: snake(&w), wire: w, named: false, fields: vec![] };
        let (mut out, mut tag) = (vec![], None);
        if let Some(all) = s["enum"].as_array() {
            for (i, v) in all.iter().enumerate() { let w = v.as_str()?; out.push(plain(w.into(), s["x-iii-variants"][i].as_str().map_or_else(|| variant_name(w), Into::into))) }
        } else if let Some(all) = s["anyOf"].as_array() {
            // Its fields say which one it is.
            tag = Some(String::new());
            for v in all {
                let w = v["x-iii-variant"].as_str().or(v["title"].as_str()).or(v["required"][0].as_str())?.to_string();
                let Ty::Rec(r) = self.schema(&{ let mut v = v.clone(); v.as_object_mut()?.remove("title"); v }, "") else { return None };
                out.push(Variant { says: None, name: variant_name(&w), code: snake(&w), named: true, wire: w, fields: self.recs[r].fields.clone() });
            }
        } else {
            for v in s["oneOf"].as_array()? {
                let only = |v: &serde_json::Value| v["const"].as_str().map(String::from).or_else(|| match v["enum"].as_array().map(|a| &a[..]) { Some([w]) => w.as_str().map(String::from), _ => None });
                if let Some(w) = only(v) { let n = called(v, &w); out.push(plain(w, n)); continue }
                let p = v["properties"].as_object()?;
                if let Some((k, w)) = p.iter().find_map(|(k, v)| only(v).map(|w| (k.clone(), w))) {
                    if tag.get_or_insert(k.clone()) != &k { return None }
                    let Ty::Rec(r) = self.schema(v, "") else { return None };
                    let fields: Vec<Field> = self.recs[r].fields.iter().filter(|f| f.name != k).cloned().collect();
                    out.push(Variant { says: None, name: called(v, &w), code: snake(&w), named: !fields.is_empty(), wire: w, fields });
                } else {
                    let (w, inner) = p.iter().next().filter(|_| p.len() == 1)?;
                    let (named, fields) = if let Some(v) = inner["items"].as_array() {
                        // `Node(Int, Tree)`: one after the other.
                        (false, v.iter().enumerate().map(|(i, v)| Field { name: i.to_string(), ty: self.schema(v, ""), doc: String::new(), also: None, mutable: false, rest: false, whole: false, default: None }).collect())
                    } else { match self.schema(inner, "") {
                        Ty::Rec(r) if inner["title"].is_null() => (true, self.recs[r].fields.clone()),
                        ty => (false, vec![Field { name: "0".into(), ty, doc: String::new(), also: None, mutable: false, rest: false, whole: false, default: None }]),
                    } };
                    out.push(Variant { says: None, name: called(v, w), code: snake(w), wire: w.clone(), named, fields });
                }
            }
        }
        if let Some(i) = at { self.enums[i].tag = tag; self.enums[i].variants = out; return Some(Ty::Enum(i)) }
        let same = |e: &EnumDef| e.name == name && e.tag == tag && e.variants.len() == out.len() && e.variants.iter().zip(&out).all(|(a, b)| a.wire == b.wire && a.fields.len() == b.fields.len() && a.fields.iter().zip(&b.fields).all(|(f, g)| f.name == g.name && f.ty.plain() == g.ty.plain()));
        if let Some(i) = self.enums.iter().position(same) { return Some(Ty::Enum(i)) }
        self.enums.push(EnumDef { name, tag, foreign: true, variants: out });
        Some(Ty::Enum(self.enums.len() - 1))
    }

    // ── statements
    fn block(&mut self, cx: &mut Cx, b: &[St]) -> R<Vec<S>> {
        cx.scopes.push(vec![]);
        let mut v = vec![];
        for s in b {
            if diverges(&v) {
                return err(s.line, "nothing gets here: the line before leaves the block\nfix: take this out, or put it before the line that leaves");
            }
            v.push(self.st(cx, s)?);
        }
        cx.scopes.pop();
        Ok(v)
    }
    fn st(&mut self, cx: &mut Cx, s: &St) -> R<S> {
        Ok(match &s.k {
            StK::Bind { name, mutable, ty, value } => {
                let want = ty.as_ref().map(|t| self.ty(t)).transpose()?;
                let e = self.value(cx, value, want.as_ref())?;
                // What changes later is a number again, unless it says that it keeps to the rule.
                let e = match &e.t { Ty::Own(i, t) if *mutable && ty.is_none() && self.owns[*i].rule.is_some() => { let t = (**t).clone(); E { t, ..e } } _ => e };
                if e.t == Ty::Unit {
                    return err(s.line, format!("`{name}` would hold no value: this gives Unit\nfix: call it without `{name} =`"));
                }
                if matches!(&e.t, Ty::List(t) if **t == Ty::Never) || matches!(&e.t, Ty::Opt(t) if **t == Ty::Never) {
                    return err(s.line, format!("nothing says what `{name}` holds\nfix: `{} {name}: String[] = []`", if *mutable { "let" } else { "const" }));
                }
                let t = e.t.clone();
                S::Let(cx.bind(name, t, *mutable), e)
            }
            StK::Using { name, value, close } => {
                if *cx.loops.last().unwrap() > 0 || cx.ret.len() != cx.frame {
                    return err(s.line, "`using` gives back at the end of its function, and this is in a loop or a lambda\nfix: put the body in a `fn` of its own");
                }
                let v = self.value(cx, value, None)?;
                if matches!(v.t, Ty::Unit | Ty::Never) {
                    return err(s.line, format!("`{name}` would hold no value: this gives {}\nfix: use what the opening call gives, or take `using` out", self.show(&v.t)));
                }
                let l = cx.bind(name, v.t.clone(), false);
                let (close, _) = self.beside(cx, close, "a clean-up runs at the end")?;
                let k = K::Op("clean", vec![], Some(close));
                return Ok(S::Open(l, v, Box::new(E { k, t: Ty::Unit, line: s.line })));
            }
            StK::Assign { to, value } => {
                let to = self.ex(cx, to, None)?;
                changes(cx, &to, s.line)?;
                let e = self.value(cx, value, Some(&to.t))?;
                S::Assign(to, e)
            }
            StK::If { cond, then, other } => S::If(self.value(cx, cond, Some(&Ty::Bool))?, self.block(cx, then)?, self.block(cx, other)?),
            StK::For { name, over, body } => {
                let o = self.value(cx, over, None)?;
                let o = if matches!(o.t, Ty::Stream(_)) { E { t: o.t.clone(), line: o.line, k: K::Op("read", vec![o], None) } } else { o };
                let t = match (&o.k, &o.t) {
                    (K::Range(..), _) => Ty::Int,
                    (_, Ty::List(t) | Ty::Stream(t)) => (**t).clone(),
                    _ => return err(s.line, format!("a loop goes over a list, a range or a stream, this is {}\nfix: write `for x in list` or `for i in 0..n`; a map has `.keys()`", self.show(&o.t))),
                };
                cx.scopes.push(vec![]);
                let l = cx.bind(name, t, false);
                *cx.loops.last_mut().unwrap() += 1;
                let b = self.block(cx, body)?;
                *cx.loops.last_mut().unwrap() -= 1;
                cx.scopes.pop();
                S::For(l, o, b)
            }
            StK::While { cond, body } => {
                let c = self.value(cx, cond, Some(&Ty::Bool))?;
                *cx.loops.last_mut().unwrap() += 1;
                let b = self.block(cx, body)?;
                *cx.loops.last_mut().unwrap() -= 1;
                S::While(c, b)
            }
            StK::Break | StK::Continue if *cx.loops.last().unwrap() == 0 => return err(s.line, "there is no loop around this\nfix: use `return` to leave a function, or put this in a loop"),
            StK::Break => S::Break,
            StK::Continue => S::Continue,
            StK::Return(e) => {
                let want = cx.ret.last().unwrap().clone();
                let v = match e {
                    Some(e) => self.value(cx, e, want.as_ref())?,
                    None => E { k: K::Unit, t: Ty::Unit, line: s.line },
                };
                match want {
                    None => *cx.ret.last_mut().unwrap() = Some(v.t.clone()),
                    Some(w) if w != v.t && v.t != Ty::Never => return err(s.line, format!("this returns {0}, not {1}\nfix: give {1} here, or change the type of the function to {0}", self.show(&v.t), self.show(&w))),
                    _ => {}
                }
                S::Ret(v)
            }
            StK::Throw(e) => {
                let v = self.value(cx, e, None)?;
                // The failure of a call goes on as it is.
                if let K::Var(n) = v.k { if let Some((_, all)) = cx.failures.iter().find(|f| f.0 == n).cloned() {
                    self.throws(cx, &all, s.line)?;
                    return Ok(S::Throw(AGAIN, v));
                } }
                let Ty::Enum(i) = v.t else { return err(s.line, format!("what is thrown is a variant of an enum, this is {}\nfix: declare `enum Error {{ NotFound }}` and `throw NotFound`", self.show(&v.t))) };
                let tags = if let K::Variant(t, _) = v.k { vec![t] } else { self.all_tags(i).1 };
                self.throws(cx, &[(i, tags)], s.line)?;
                S::Throw(i, v)
            }
            StK::Ex(e) => {
                let v = match &e.k { ExK::Match(a, arms) => self.matches(cx, a, arms, None, e.line, false)?, _ => self.value(cx, e, None)? };
                if !matches!(v.t, Ty::Unit | Ty::Never) && !matches!(v.k, K::Try(_) | K::Match(..) | K::Call(..) | K::Res("delete", ..) | K::Op("map_delete" | "extern" | "task_join" | "spawn" | "retry" | "at_once" | "after" | "apply", ..)) {
                    return err(s.line, format!("this gives {} and nothing uses it\nfix: name it, `const x = ..`, return it, or take it out", self.show(&v.t)));
                }
                S::Ex(v)
            }
            StK::Expect(e, Some(p)) => {
                let at = |k| Ex { k, line: s.line };
                let fail = |t: Vec<TextX>| vec![St { k: StK::Ex(at(ExK::Call(Box::new(at(ExK::Name("(fail)".into()))), vec![at(ExK::Text(t))]))), line: s.line }];
                let lit = |t: &str| TextX::Lit(format!("{}\n{t}", s.line));
                let arm = |pat, body| Arm { pat, guard: None, body, value: false, line: s.line };
                let code = at(ExK::Field(Box::new(at(ExK::Name("(e)".into()))), "code".into()));
                let arms = vec![
                    arm(Pat::Variant("Err".into(), vec![p.clone()]), vec![]),
                    arm(Pat::Variant("Ok".into(), vec![]), fail(vec![lit("it gave a value")])),
                    arm(Pat::Variant("Err".into(), vec![Pat::Bind("(e)".into())]), fail(vec![lit("it failed with "), TextX::Ex(code)])),
                ];
                S::Ex(self.matches(cx, e, &arms, None, s.line, false)?)
            }
            StK::Expect(e, None) => {
                let line = s.line;
                let text = |s: String| E { k: K::Str(s), t: Ty::Str, line };
                let fail = |v: Vec<E>| S::Ex(E { k: K::Op("fail", vec![E { k: K::Concat(v), t: Ty::Str, line }], None), t: Ty::Never, line });
                let ExK::Bin(op @ ("==" | "!=" | "<" | "<=" | ">" | ">="), a, b) = &e.k else {
                    let c = self.value(cx, e, Some(&Ty::Bool))?;
                    return Ok(S::If(c, vec![], vec![fail(vec![text(format!("{line}\nit is false"))])]));
                };
                // The side with a name for its type says it for the other one: `expect f(x) == { total: 2.0 }`.
                let bare = |e: E| E { t: e.t.plain(), ..e };
                let (a, b) = match self.value(cx, a, None).map(bare) {
                    Ok(a) if !matches!(a.k, K::Int(_) | K::None | K::List(_)) => { let b = self.value(cx, b, Some(&a.t.clone()))?; (a, b) }
                    r => { let b = match self.value(cx, b, None) { Ok(b) => bare(b), Err(f) => return Err(r.err().unwrap_or(f)) }; match self.value(cx, a, Some(&b.t.clone())) { Ok(a) => (a, b), Err(f) => return Err(r.err().unwrap_or(f)) } }
                };
                if !matches!(*op, "==" | "!=") && !a.t.bare().number() && *a.t.bare() != Ty::Str && (self.is_day(&a.t) || self.sign("<", &[&a.t, &b.t]).is_some()) {
                    let c = self.value(cx, e, Some(&Ty::Bool))?;
                    return Ok(S::If(c, vec![], vec![fail(vec![text(format!("{line}\nit is false"))])]));
                }
                let t = a.t.clone();
                let (l, r) = (cx.bind("(left)", t.clone(), false), cx.bind("(right)", t.clone(), false));
                let var = |v| E { k: K::Var(v), t: t.clone(), line };
                let shown = |v| E { k: K::Op("to_json", vec![var(v)], None), t: Ty::Json, line };
                let flat = t.number() || matches!(t, Ty::Bool | Ty::Str);
                if !flat && !matches!(*op, "==" | "!=") {
                    return err(line, format!("`{op}` does not work on {}\nfix: compare one of its fields, or use `==`", self.show(&t)));
                }
                // Values with parts are the same when their JSON is.
                let side = |v| if flat { var(v) } else { E { t: Ty::Str, ..shown(v) } };
                let same = if !flat && self.same_able(&t, &mut vec![]) {
                    let s = E { k: K::Op("same", vec![var(l), var(r)], None), t: Ty::Bool, line };
                    if *op == "==" { s } else { E { k: K::Not(Box::new(s)), t: Ty::Bool, line } }
                } else { E { k: K::Bin(op, Box::new(side(l)), Box::new(side(r))), t: Ty::Bool, line } };
                let told = fail(vec![text(format!("{line}\n")), shown(l), text(format!("\n{op}\n")), shown(r)]);
                S::If(E { k: K::Bool(true), t: Ty::Bool, line }, vec![S::Let(l, a), S::Let(r, b), S::If(same, vec![], vec![told])], vec![])
            }
        })
    }
    fn throws(&mut self, cx: &mut Cx, t: &[(usize, Vec<usize>)], line: Line) -> R<()> {
        for (e, tags) in t {
            if let Some(d) = &cx.declared {
                if !d.contains(e) {
                    return err(line, format!("this can throw {0}, which is not in the `throws` line\nfix: add `{0}` to the `throws` line, or handle it here with `?> {{ Ok(v) => .., Err(e) => .. }}`", self.enums[*e].name));
                }
            }
            match cx.throws.iter_mut().find(|x| x.0 == *e) {
                Some(x) => {
                    let mut s: BTreeSet<usize> = x.1.iter().copied().collect();
                    s.extend(tags);
                    x.1 = s.into_iter().collect();
                }
                None => cx.throws.push((*e, tags.clone())),
            }
        }
        Ok(())
    }

    // ── expressions
    /// A value of the wanted type. The error of a call goes on to the caller, as with `?`: only `?>` stops it.
    fn value(&mut self, cx: &mut Cx, x: &Ex, want: Option<&Ty>) -> R<E> {
        if let (Some(w @ Ty::Opt(t)), ExK::Rec(None, _) | ExK::List(_)) = (want, &x.k) { if **t == Ty::Json || matches!((&**t, &x.k), (Ty::List(_), ExK::List(_))) { let v = self.value(cx, x, Some(t))?; return self.fit(v, w) } }
        if want == Some(&Ty::Json) {
            // `{ a: [1, "two"] }` has no type of its own, and is JSON.
            let parts = match &x.k {
                ExK::List(v) => Some(self.loose(cx, x, None).or_else(|f| {
                    let v = v.iter().map(|x| self.value(cx, x, Some(&Ty::Json))).collect::<R<Vec<_>>>().map_err(|_| f)?;
                    Ok(E { k: K::List(v), t: Ty::List(Box::new(Ty::Json)), line: x.line })
                })?),
                ExK::Rec(None, v) if v.iter().all(|f| f.0 != REST) => Some(self.loose(cx, x, None).or_else(|f| {
                    let v = v.iter().enumerate().map(|(i, f)| Ok((i, self.value(cx, &f.1, Some(&Ty::Json))?))).collect::<R<Vec<_>>>().map_err(|_| f)?;
                    let ExK::Rec(_, names) = &x.k else { unreachable!() };
                    let fields = names.iter().map(|n| Field { name: n.0.clone(), ty: Ty::Json, doc: String::new(), also: None, mutable: false, rest: false, whole: false, default: None }).collect();
                    Ok(E { k: K::Rec(v), t: Ty::Rec(self.rec_of("", fields)), line: x.line })
                })?),
                _ => None,
            };
            if let Some(e) = parts {
                if let Some(s) = self.json_of(&e) { return Ok(E { k: K::Str(s.to_string()), t: Ty::Json, line: x.line }) }
                let e = if e.t == Ty::List(Box::new(Ty::Never)) { E { t: Ty::List(Box::new(Ty::Json)), ..e } } else { e };
                return self.fit(e, &Ty::Json);
            }
        }
        let mut e = self.ex(cx, x, want)?;
        if let Ty::Fall(t, throws) = e.t.clone() {
            self.throws(cx, &throws, x.line)?;
            e = E { k: K::Try(Box::new(e)), t: *t, line: x.line };
        }
        match want {
            Some(w) => self.fit(e, w),
            None => Ok(e),
        }
    }
    /// A Json that is there when the program is made.
    fn json_of(&self, e: &E) -> Option<serde_json::Value> {
        use serde_json::Value as V;
        Some(match &e.k {
            K::Int(n) => V::from(*n),
            K::Bool(b) => V::from(*b),
            K::Str(s) if e.t == Ty::Json => serde_json::from_str(s).ok()?,
            K::Str(s) => V::from(s.clone()),
            K::List(v) => V::Array(v.iter().map(|e| self.json_of(e)).collect::<Option<_>>()?),
            K::Rec(v) => { let Ty::Rec(r) = e.t else { return None }; V::Object(v.iter().map(|(i, e)| Some((self.recs[r].fields[*i].name.clone(), self.json_of(e)?))).collect::<Option<_>>()?) }
            _ => return None,
        })
    }
    /// As `value`, but another type than the wanted one is not an error yet.
    fn loose(&mut self, cx: &mut Cx, x: &Ex, want: Option<&Ty>) -> R<E> {
        let e = self.ex(cx, x, want)?;
        if let Ty::Fall(..) = e.t {
            return self.value(cx, x, want);
        }
        Ok(e)
    }
    fn fit(&mut self, e: E, want: &Ty) -> R<E> {
        if e.t == *want || e.t == Ty::Never {
            return Ok(e);
        }
        let line = e.line;
        if let Ty::Own(i, base) = want {
            // A literal is one of any type; what has another name is not.
            let literal = matches!(e.k, K::Int(_) | K::Float(_) | K::Str(_) | K::Op("dec_lit", ..)) || matches!(&e.k, K::Neg(a) if matches!(a.k, K::Int(_) | K::Float(_)));
            if !matches!(e.t, Ty::Own(..)) && literal {
                let e = self.fit(e, base)?;
                return self.named_value(*i, e, "rule");
            }
            if self.widens(&e.t, want) { return Ok(E { t: want.clone(), ..e }) }
            let name = &self.owns[*i].name;
            let how = match &e.t {
                Ty::Own(..) if self.owns[*i].foreign => format!("give it a {name}; these two are not the same thing"),
                t if (*t == **base || matches!(t, Ty::Own(..))) && name.contains(" where ") => format!("give it this type where it comes from, or give the rule a name, `type Name = {name}`, and write `Name(..)`, which fails for what is not one"),
                t if *t == **base || matches!(t, Ty::Own(..)) => format!("write `{name}(..)` if it really is one"),
                t => self.turn(t, base),
            };
            if self.owns[*i].foreign && e.t == **base { return Ok(E { t: want.clone(), ..e }) }
            return err(line, format!("this is {} where {name} is needed\nfix: {how}", self.show(&e.t)));
        }
        if let Ty::Own(..) = e.t { let t = e.t.bare().clone(); return self.fit(E { t, ..e }, want) }
        if self.widens(&e.t, want) { return Ok(E { t: want.clone(), ..e }) }
        if let (K::Int(n), true) = (&e.k, want.whole()) {
            if !want.holds(*n) {
                return err(line, format!("{n} does not fit in {}\nfix: use a smaller value, or the type Int", self.show(want)));
            }
            return Ok(E { t: want.clone(), ..e });
        }
        match (&e.t, want) {
            (a, b) if a.whole() && b.whole() => err(line, format!("this is {} where {} is needed\nfix: write `{}(..)`, which stops when the value does not fit", self.show(a), self.show(b), self.show(b).to_lowercase())),
            (Ty::Int, Ty::Float) => {
                if let K::Int(n) = e.k {
                    return Ok(E { k: K::Float(n as f64), t: Ty::Float, line });
                }
                err(line, "this is Int where Float is needed\nfix: write `float(..)`")
            }
            (a, Ty::Dec) if a.whole() => Ok(E { k: K::Op("dec_int", vec![e], None), t: Ty::Dec, line }),
            (Ty::Float, Ty::Dec) => {
                let text = match &e.k { K::Float(n) => Some(*n), K::Neg(a) => if let K::Float(n) = a.k { Some(-n) } else { None }, _ => None };
                match text {
                    Some(n) => Ok(E { k: K::Op("dec_lit", vec![E { k: K::Str(format!("{n}")), t: Ty::Str, line }], None), t: Ty::Dec, line }),
                    None => err(line, "this is Float where Decimal is needed\nfix: a Float is not exact; if that is what you have, `x.decimal()` gives None when it is no number"),
                }
            }
            (Ty::Dec, Ty::Float) => err(line, "this is Decimal where Float is needed\nfix: write `.float()`, which is not exact"),
            (Ty::Dec, Ty::Int) => err(line, "this is Decimal where Int is needed\nfix: write `.int()`, which cuts the fraction off"),
            (Ty::Float, Ty::Int) => err(line, "this is Float where Int is needed\nfix: write `int(..)`, which cuts the fraction off"),
            (Ty::List(a), Ty::List(_)) if **a == Ty::Never => Ok(E { t: want.clone(), ..e }),
            (Ty::Opt(a), Ty::Opt(_)) if **a == Ty::Never => Ok(E { t: want.clone(), ..e }),
            (t, Ty::Json) if self.task_in(t) => err(line, "a task is no value that goes anywhere\nfix: give what it gives: `.join()`"),
            (_, Ty::Json) => Ok(E { k: K::Op("to_json", vec![e], None), t: Ty::Json, line }),
            // The same fields under another name are the same value.
            (Ty::Rec(a), Ty::Rec(b)) if self.same_fields(*a, *b) || self.is_a(*a, *b) => {
                let (a, b) = (*a, *b);
                if let (K::Rec(f), true) = (&e.k, self.same_fields(a, b)) {
                    let f = f.clone().into_iter().map(|(i, v)| (self.recs[b].fields.iter().position(|g| g.name == self.recs[a].fields[i].name).unwrap(), v)).collect();
                    return Ok(E { k: K::Rec(f), t: want.clone(), line });
                }
                let order = (0..self.recs[b].fields.len()).map(|i| {
                    let name = &self.recs[b].fields[i].name;
                    self.recs[a].fields.iter().position(|g| g.name == *name).unwrap()
                });
                let args = std::iter::once(e.clone()).chain(order.map(|i| E { k: K::Int(i as i64), t: Ty::Int, line })).collect();
                Ok(E { k: K::Op("as_record", args, None), t: want.clone(), line })
            }
            (Ty::Opt(a), b) if **a == *b => err(line, format!("this can be None where {} is needed\nfix: match it, or end it with `.or(..)`", self.show(want))),
            (a, Ty::Opt(b)) if *a == **b => Ok(E { t: want.clone(), k: K::Some(Box::new(e)), line }),
            // What fits in the value fits in an Option of it.
            (a, Ty::Opt(b)) if !matches!(a, Ty::Opt(_)) && self.fit(e.clone(), b).is_ok() => { let v = self.fit(e, b)?; Ok(E { t: want.clone(), k: K::Some(Box::new(v)), line }) }
            _ => err(line, format!("this is {} where {} is needed\nfix: {}", self.show(&e.t), self.show(want), self.turn(&e.t, want))),
        }
    }
    /// What a value of this type has.
    fn has(&self, t: &Ty) -> String {
        match t {
            Ty::Opt(i) => format!("take the {} out first: match `Some(v)` and `None`, or end it with `.or(..)`", self.show(i)),
            Ty::Rec(r) => format!("it has {}", self.recs[*r].fields.iter().map(|f| format!("`{}`", f.name)).collect::<Vec<_>>().join(", ")),
            Ty::Enum(_) => "match it with `?> { .. }`".into(),
            Ty::Json => "say its type where it comes in: `const x: T = ..`".into(),
            Ty::Stream(..) => "read it in a loop: `for x in stream { .. }`".into(),
            Ty::Task(..) => "wait for its value: `.join()`".into(),
            Ty::Fall(..) => "end the call with `?`, or match `Ok(v)` and `Err(e)`".into(),
            t => methods(t, self).map_or(format!("pass it to a function that takes {}", self.show(t)), |m| format!("it has {m}, each with `(..)`")),
        }
    }
    /// The patterns that a value of this type has.
    fn patterns(&self, t: &Ty) -> String {
        match t {
            Ty::Opt(_) => "match `Some(v)` and `None`".into(),
            Ty::Fall(..) => "match `Ok(v)` and `Err(e)`".into(),
            Ty::Bool => "match `true` and `false`".into(),
            Ty::Enum(i) => format!("match {}", (0..self.enums[*i].variants.len()).map(|v| format!("`{}`", self.shape(*i, v))).collect::<Vec<_>>().join(", ")),
            Ty::Str => "match a text, or a name for the rest".into(),
            t if t.whole() => "match a number, or a name for the rest".into(),
            Ty::Rec(i) if !self.recs[*i].name.contains(' ') => format!("give it a name, `x => ..`, or name its fields, `{} {{ {} }}`", self.recs[*i].name, self.recs[*i].fields.iter().map(|f| f.name.as_str()).collect::<Vec<_>>().join(", ")),
            _ => "give it a name, `x => ..`, and look at `x` there".into(),
        }
    }
    /// How a value of the one type becomes one of the other.
    fn turn(&self, from: &Ty, to: &Ty) -> String {
        match (from, to) {
            (_, Ty::Str) if from.number() || *from == Ty::Bool => "write \"${value}\" around it".into(),
            (Ty::Str, t) if t.number() => format!("write `.{}()`, which gives None when the text is no number: `text.{}().or(0)`", if *t == Ty::Float { "float" } else { "int" }, if *t == Ty::Float { "float" } else { "int" }),
            (a, Ty::List(b)) if *a == **b => "put it in brackets: `[value]`".into(),
            (Ty::List(a), b) if **a == *b => "take one element: `xs[0]`, or `xs.first()`, which can be None".into(),
            (Ty::Opt(a), b) => { let _ = b; format!("take the {} out first, with `.or(..)` or a match, and then use one of its fields", self.show(a)) }
            (Ty::Rec(r), b) => match self.recs[*r].fields.iter().find(|f| f.ty == *b) {
                Some(f) => format!("use its field `.{}`", f.name),
                None => format!("build one: {}", self.build(b)),
            },
            (Ty::Task(..), _) => "wait for its value: `.join()`".into(),
            (Ty::Stream(..), _) => "read it in a loop: `for x in stream { .. }`".into(),
            (_, b) => format!("give {}", self.build(b)),
        }
    }
    fn build(&self, t: &Ty) -> String {
        match t {
            Ty::Rec(r) => format!("`{} {{ {} }}`", self.recs[*r].name, self.recs[*r].fields.iter().map(|f| format!("{}: ..", f.name)).collect::<Vec<_>>().join(", ")).replace("` {", "`{"),
            Ty::Enum(i) => format!("one of {}", (0..self.enums[*i].variants.len()).map(|v| format!("`{}`", self.shape(*i, v))).collect::<Vec<_>>().join(", ")),
            Ty::Unit => "no value here: call it on a line of its own".into(),
            t => format!("a value of the type {}", self.show(t)),
        }
    }
    fn place(&mut self, name: String, kind: String, reads: bool, from: From, line: Line) -> R<()> {
        let here = |n: &str| -> R<()> {
            let bad = |why: &str, fix: &str| err(line, format!("{why}\nfix: {fix}"));
            match &*kind {
                "folder" if n.split('/').any(|p| p == "..") => bad(&format!("`{n}` leaves the folder that it starts in"), "write where it is: `folder(\"/var/lib/notes\")`"),
                "folder" if n.is_empty() => bad("this folder has no name", "`folder(\"notes\")`"),
                "tls" | "tcp" if n.split(',').any(|h| h.trim().starts_with('/')) => bad(&format!("`{n}` is a socket of this machine"), &format!("`unix({n:?})`")),
                "unix" if n.split(',').any(|h| !h.trim().starts_with('/')) => bad(&format!("`{n}` is no socket of this machine"), "`unix(\"/run/x.sock\")`"),
                "tls" | "tcp" if n.split(',').any(|h| { let h = h.trim(); h.is_empty() || !h.contains("://") && (h.contains('/') || h.contains(' ')) }) => bad(&format!("`{n}` is no host"), &format!("`{kind}(\"api.example.com:443\")`")),
                // A machine without a port would open all of them, and then the system could not tell this worker from any other program.
                "tls" | "tcp" if n.split(',').any(|h| { let h = h.trim(); let (way, h) = h.split_once("://").unwrap_or(("", h)); let h = h.split('/').next().unwrap(); !h.is_empty() && h != "*" && port_of(way).is_none() && h.rsplit_once(':').is_none_or(|p| p.0.is_empty() || p.1.parse::<u16>().is_err()) }) => bad(&format!("`{n}` does not say which port"), &format!("`{kind}(\"api.example.com:443\")`")),
                "port" if !n.starts_with('/') && n.rsplit(':').next().is_none_or(|p| p.parse::<u16>().is_err()) => bad(&format!("`{n}` is no port"), "`port(\"8080\")`, or `port(\"0.0.0.0:8080\")` for other machines"),
                _ => Ok(()),
            }
        };
        let any = |n: &str| match &*kind { "folder" => n.trim_matches('/').is_empty() && n.starts_with('/'), "tls" | "tcp" => n.split(',').any(|h| h.trim().split(':').next() == Some("*")), _ => false };
        let (at, any, text) = match &from {
            From::Here(n) => { here(n)?; (places_of(&kind, n), any(n), format!("{n:?}")) }
            From::Env(n, or) | From::Setting(n, or) => {
                if let Some(o) = or { here(o)? }
                let env = matches!(from, From::Env(..));
                let mut v = match &*kind { "folder" => serde_json::json!({"folder": null}), "port" => serde_json::json!({"protocol": "tcp", "listen": null}), way => serde_json::json!({"protocol": way}) };
                v[if env { "env" } else { "config" }] = n.clone().into();
                if let Some(o) = or { v["default"] = o.clone().into() }
                if !env && !self.shapes.contains_key("Config") { return err(line, format!("this worker has no settings, so there is no `{n}`\nfix: write them above: `config {{ .. }}`")) }
                if let (false, Some(t)) = (env, self.shapes.get("Config")) {
                    let mut t = t;
                    for p in n.split('.') {
                        let TyX::Rec(f) = t else { break };
                        let Some(x) = f.iter().find(|f| f.name == *p) else { return err(line, format!("the settings have no `{p}`{}", near(p, f.iter().map(|f| &f.name)))) };
                        t = &x.ty;
                    }
                }
                let get = if env { format!("env_place_({n:?})") } else { format!("setting_(iii_config(), {n:?})") };
                (vec![v], or.as_deref().is_some_and(any), format!("{get}.or({:?})", or.as_deref().unwrap_or("")))
            }
        };
        let call = prelude::ex(&format!("{kind}_({}, {reads}, {text})", self.places.len()), 0);
        self.places.push(Place { name, kind, reads, at, any, call });
        Ok(())
    }
    /// A file or a connection: only a resource gives one.
    fn is_handle(&self, rec: usize) -> Option<String> {
        let n = &self.recs[rec].name;
        let own = n.strip_suffix('_').unwrap_or(n);
        (matches!(own, "File" | "Host" | "Port" | "Connection" | "Listener") && self.taken.contains(own) == n.ends_with('_')).then(|| own.into())
    }
    /// A value that opens something outside of the program: only a resource makes the first one.
    pub fn held(&self, t: &Ty) -> Option<String> {
        fn go(c: &Checker, t: &Ty, seen: &mut HashSet<(bool, usize)>) -> Option<String> {
            match t {
                Ty::List(t) | Ty::Opt(t) | Ty::Fall(t, _) | Ty::Own(_, t) | Ty::Task(t, _) | Ty::Stream(t) => go(c, t, seen),
                Ty::Map(k, v) => go(c, k, seen).or_else(|| go(c, v, seen)),
                Ty::Rec(i) => {
                    if !seen.insert((false, *i)) { return None }
                    if let Some(own) = c.is_handle(*i) { return Some(own) }
                    c.recs[*i].fields.iter().find_map(|f| go(c, &f.ty, seen))
                }
                Ty::Enum(i) => { if !seen.insert((true, *i)) { return None } c.enums[*i].variants.iter().flat_map(|v| &v.fields).find_map(|f| go(c, &f.ty, seen)) }
                _ => None,
            }
        }
        go(self, t, &mut HashSet::new())
    }
    fn task_in(&self, t: &Ty) -> bool {
        match t { Ty::Task(..) => true, Ty::List(t) | Ty::Opt(t) | Ty::Map(_, t) => self.task_in(t), _ => false }
    }
    /// A lambda that runs on its own: what it throws is not thrown here. `side`: it can not change what is around it.
    fn beside(&mut self, cx: &mut Cx, f: &Ex, what: &str) -> R<(Lam, Vec<(usize, Vec<usize>)>)> {
        let (throws, declared, loops) = (std::mem::take(&mut cx.throws), cx.declared.take(), std::mem::replace(&mut cx.loops, vec![0]));
        let l = self.lambda(cx, f, &[], None);
        cx.loops = loops;
        cx.declared = declared;
        let own = std::mem::replace(&mut cx.throws, throws);
        let l = l?;
        self.side_by_side(cx, &l, what)?;
        Ok((l, own))
    }
    /// How often a stream is read there. To close it is no reading.
    fn reads(b: &[S], v: usize) -> isize {
        let mut n = 0;
        walk_block(b, &mut |e| match &e.k { K::Var(x) if *x == v => n += 1, K::Op("stream_stop", s, _) if matches!(s[0].k, K::Var(x) if x == v) => n -= 1, _ => {} }, &mut |_| {});
        n
    }
    /// Nothing that is outside of the lambda changes in it.
    fn side_by_side(&self, cx: &Cx, l: &Lam, what: &str) -> R<()> {
        let mut inner: HashSet<usize> = l.params.iter().copied().collect();
        fn binds(p: &P, v: &mut HashSet<usize>) {
            match p { P::Bind(i) | P::Failure(Some(i)) => { v.insert(*i); } P::Variant(_, _, f) | P::Record(_, f) => f.iter().for_each(|f| binds(&f.1, v)), P::Some(p) | P::Ok(p) | P::Err(p) => binds(p, v), _ => {} }
        }
        let marks = std::cell::RefCell::new(vec![]);
        walk_block(&l.body, &mut |e| match &e.k {
            K::Op("push" | "cut" | "map_set" | "map_delete" | "sort_by", v, _) => marks.borrow_mut().push(v[0].clone()),
            K::Mut(a) => marks.borrow_mut().push((**a).clone()),
            K::Match(_, arms) => arms.iter().for_each(|a| binds(&a.pat, &mut inner)),
            K::Op("json_kind", v, _) if v.len() == 3 => { if let K::Int(w) = v[2].k { inner.insert(w as usize); } }
            K::Op(_, _, Some(l)) => inner.extend(&l.params),
            _ => {}
        }, &mut |s| if let S::Assign(to, _) = s { marks.borrow_mut().push(to.clone()) });
        walk_block(&l.body, &mut |_| {}, &mut |s| if let S::Let(v, _) | S::For(v, ..) = s { inner.insert(*v); });
        let mut read = None;
        walk_block(&l.body, &mut |e| if let (K::Var(v), Ty::Stream(_)) = (&e.k, &e.t) { if !inner.contains(v) && !cx.handed.iter().any(|h| h.0 == *v) && Self::reads(&l.body, *v) > 0 { read = Some((*v, e.line)) } }, &mut |_| {});
        if let Some((v, line)) = read { return err(line, format!("{what}, and the stream `{}` has one reader\nfix: read it here, or make it inside of the braces", cx.locals[v].name)) }
        for m in marks.borrow().iter() {
            let mut e = m;
            while let K::Field(a, _) | K::Index(a, _) = &e.k { e = a }
            if let K::Var(v) = e.k { if !inner.contains(&v) {
                return err(m.line, format!("{what}, and it would change `{}`, which is outside of it\nfix: return the value instead", cx.locals[v].name));
            } }
        }
        Ok(())
    }
    fn same_fields(&self, a: usize, b: usize) -> bool {
        let (a, b) = (&self.recs[a].fields, &self.recs[b].fields);
        a.len() == b.len() && a.iter().all(|f| b.iter().any(|g| g.name == f.name && self.widens(&f.ty, &g.ty)))
    }
    fn record(&mut self, cx: &mut Cx, i: usize, f: &[(String, Ex)], line: Line, what: &str, defs: &[Field]) -> R<Vec<(usize, E)>> {
        let _ = i;
        let mut all;
        let mut f = f;
        if let Some((n, x)) = f.first() { if n == REST {
            // It is a name here, see `ex`.
            let from = self.ex(cx, x, None)?;
            let Ty::Rec(r) = from.t else { return err(x.line, format!("`..` takes the fields of a record, this is {}\nfix: give it a record", self.show(&from.t))) };
            all = f[1..].to_vec();
            for g in &self.recs[r].fields {
                if defs.iter().any(|d| d.name == g.name) && !all.iter().any(|a| a.0 == g.name) { all.push((g.name.clone(), Ex { k: ExK::Field(Box::new(x.clone()), g.name.clone()), line: x.line })) }
            }
            f = &all;
        } }
        let mut v: Vec<(usize, E)> = vec![];
        for (n, x) in f {
            let Some(p) = defs.iter().position(|g| g.name == *n) else {
                return err(x.line, format!("{what} has no field `{n}`{}", near(n, defs.iter().map(|g| &g.name))));
            };
            if v.iter().any(|w| w.0 == p) {
                return err(x.line, format!("the field `{n}` is there twice\nfix: take one of them out"));
            }
            v.push((p, self.value(cx, x, Some(&defs[p].ty))?));
        }
        for (p, g) in defs.iter().enumerate() {
            if !v.iter().any(|w| w.0 == p) {
                match g.ty {
                    _ if g.default.is_some() => { let x = Ex { line, ..g.default.clone().unwrap().1 }; v.push((p, self.value(cx, &x, Some(&g.ty))?)) }
                    Ty::Opt(_) => v.push((p, E { k: K::None, t: g.ty.clone(), line })),
                    _ => return err(line, format!("{what} needs the field `{0}: {1}`\nfix: add `{0}: ..`, a value of the type {1}", g.name, self.show(&g.ty))),
                }
            }
        }
        Ok(v)
    }
    fn variant(&self, name: &str, want: Option<&Ty>, line: Line) -> R<Option<(usize, usize)>> {
        let w = match want { Some(Ty::Opt(t)) => Some(&**t), t => t };
        if let Some(Ty::Enum(i)) = w { if let Some(v) = self.enums[*i].variants.iter().position(|v| v.name == name) { return Ok(Some((*i, v))) } }
        let mut found = vec![];
        // Of an enum that stands for many, only what this place wants says which one is meant.
        let many: HashSet<usize> = self.made.iter().filter_map(|m| if let Ty::Enum(i) = m.2 { Some(i) } else { None }).collect();
        for (i, e) in self.enums.iter().enumerate().filter(|e| !e.1.name.starts_with('(') && !many.contains(&e.0)) {
            for (j, v) in e.variants.iter().enumerate() {
                if v.name == name {
                    found.push((i, j));
                }
            }
        }
        match found[..] {
            [] => Ok(None),
            [one] => Ok(Some(one)),
            _ => {
                let own: Vec<_> = found.iter().filter(|f| !self.enums[f.0].foreign && (prelude::entry("type", &self.enums[f.0].name).is_none() || self.taken.contains(&self.enums[f.0].name))).collect();
                if own.len() == 1 {
                    return Ok(Some(*own[0]));
                }
                err(line, format!("`{name}` is a variant of {}\nfix: write `{}::{name}`", found.iter().map(|f| self.enums[f.0].name.clone()).collect::<Vec<_>>().join(" and of "), self.enums[found[0].0].name))
            }
        }
    }
    /// The value of each parameter, from the arguments by place and then by name. `None`: it is not there, and can be missing.
    fn arrange(&self, name: &str, p: &[Field], a: &[Ex], line: Line) -> R<Vec<Option<Ex>>> {
        self.arrange_by(name, &p.iter().map(|f| (f.name.as_str(), matches!(f.ty, Ty::Opt(_)), matches!(f.ty.bare(), Ty::Str | Ty::Bool | Ty::List(_)) || f.ty.bare().number())).collect::<Vec<_>>(), &|i| self.show(&p[i].ty), a, line)
    }
    fn arrange_by(&self, name: &str, p: &[(&str, bool, bool)], ty: &dyn Fn(usize) -> String, a: &[Ex], line: Line) -> R<Vec<Option<Ex>>> {
        let shape = || format!("{name}({})", p.iter().enumerate().map(|(i, f)| format!("{}: {}", f.0, ty(i))).collect::<Vec<_>>().join(", "));
        let (by_place, by_name) = match a.split_last() {
            Some((Ex { k: ExK::Rec(Some(n), f), .. }, rest)) if n == ARGS => (rest, &f[..]),
            // `f({ a, b })`, where no record goes: the same arguments, written as one.
            Some((Ex { k: ExK::Rec(None, f), .. }, []))
                if f.iter().all(|(n, _)| p.iter().any(|q| q.0 == n)) || p.first().is_some_and(|q| q.2) => (&[][..], &f[..]),
            _ => (a, &[][..]),
        };
        if by_place.len() > p.len() {
            return err(line, format!("`{}` takes {} value{}, here are {}\nfix: {}", shape(), p.len(), if p.len() == 1 { "" } else { "s" }, by_place.len(), if p.is_empty() { "call it with nothing between the brackets".into() } else { format!("give only {}", p.iter().map(|f| format!("`{}`", f.0)).collect::<Vec<_>>().join(", ")) }));
        }
        let mut v: Vec<Option<Ex>> = by_place.iter().cloned().map(Some).collect();
        v.resize(p.len(), None);
        for (n, x) in by_name {
            let Some(i) = p.iter().position(|f| f.0 == n) else {
                return err(x.line, format!("`{name}` has no parameter `{n}`{}", near(n, p.iter().map(|f| f.0.to_string()).collect::<Vec<_>>().iter())));
            };
            if v[i].replace(x.clone()).is_some() {
                return err(x.line, format!("`{n}` is there twice\nfix: take one of them out"));
            }
        }
        match p.iter().zip(&v).enumerate().find(|(_, (f, x))| x.is_none() && !f.1) {
            Some((i, (f, _))) => err(line, format!("`{0}` needs `{1}`\nfix: add `{1}: ..`, a value of the type {2}", shape(), f.0, ty(i))),
            None => Ok(v),
        }
    }
    /// The namespace that the import of this name says.
    fn space_of(&mut self, cx: &mut Cx, n: &str, line: Line) -> R<()> {
        let Some(s) = self.spaces.get(n).cloned() else { return Ok(()) };
        let plain = self.plain_under(line);
        let u = self.under.get_or_insert(plain);
        if !matches!(u[1].k, K::None) { return Ok(()) }
        let s = match s.strip_prefix(crate::parse::ENV).and_then(|s| s.split_once(crate::parse::ENV)) {
            None => E { k: K::Str(s), t: Ty::Str, line },
            Some((name, other)) => {
                let text = |t: &str| Ex { k: ExK::Text(vec![TextX::Lit(t.into())]), line: 0 };
                let env = Ex { k: ExK::Call(Box::new(Ex { k: ExK::Name("env".into()), line: 0 }), vec![text(name)]), line: 0 };
                let held = self.under.take();
                let v = self.value(cx, &Ex { k: ExK::Call(Box::new(Ex { k: ExK::Field(Box::new(env), "or".into()), line: 0 }), vec![text(other)]), line: 0 }, Some(&Ty::Str));
                self.under = held;
                v?
            }
        };
        self.under.as_mut().unwrap()[1] = s;
        Ok(())
    }
    fn plain_under(&self, line: Line) -> Vec<E> {
        let none = |t| E { k: K::None, t: Ty::Opt(Box::new(t)), line };
        vec![none(Ty::Json), none(Ty::Str), none(Ty::Str), E { k: K::Int(0), t: Ty::Int, line }, E { k: K::Bool(true), t: Ty::Bool, line }, none(Ty::Str), none(Ty::Json), none(Ty::Str)]
    }
    /// `watch(run) with { wait: false }`: a function of this program that goes on when this call is over. It gets copies,
    /// like a function of the mesh, and nobody hears how it went: what goes wrong is in the log.
    fn apart(&mut self, cx: &mut Cx, i: usize, a: &[Ex], set: &[(String, Ex)], line: Line) -> R<E> {
        let (name, p) = (self.sources[i].name.clone(), self.sig(i)?.0);
        if let Some(f) = p.iter().find(|f| f.mutable || matches!(f.ty.bare(), Ty::Stream(_) | Ty::Task(..))) { return err(line, format!("`{name}` goes on by itself here, and `{}` belongs to this call\nfix: give it a plain value, or start it with `spawn`, which ends before this call does", f.name)) }
        let a = self.arrange(&name, &p, a, line)?;
        let mut v = vec![];
        for (k, (x, f)) in a.iter().zip(&p).enumerate() { v.push((k, match x { Some(x) => self.value(cx, x, Some(&f.ty))?, None => E { k: K::None, t: f.ty.clone(), line } })) }
        let t = Ty::Rec(self.rec_of(&format!("{name} input"), p));
        let mut bag = None;
        let (mut meta, mut trace) = (E { k: K::Str(String::new()), t: Ty::Json, line }, E { k: K::Str(String::new()), t: Ty::Str, line });
        for (n, x) in set {
            match &**n {
                "metadata" => meta = self.value(cx, x, Some(&Ty::Json))?,
                "trace" => trace = self.value(cx, x, Some(&Ty::Str))?,
                "baggage" => bag = Some(self.value(cx, x, Some(&Ty::Json))?),
                "wait" => {}
                _ => return err(x.line, format!("`{name}` runs in this program, so a call of it has no `{n}`\nfix: what it can have is `metadata`, `baggage`, `trace` and `wait: false`")),
            }
        }
        self.apart.insert(i);
        Ok(E { k: K::Op("apart", vec![E { k: K::Int(i as i64), t: Ty::Int, line }, E { k: K::Rec(v), t, line }, meta, trace].into_iter().chain(bag).collect(), None), t: Ty::Unit, line })
    }
    /// `charge(x) with { metadata: { tenant }, queue: "payments" }`
    fn under(&mut self, cx: &mut Cx, f: &Ex, set: &[(String, Ex)], want: Option<&Ty>, line: Line) -> R<E> {
        let ExK::Call(f, a) = &f.k else { unreachable!() };
        let (name, a) = match &f.k {
            ExK::Field(on, m) => (Some(m), std::iter::once((**on).clone()).chain(a.iter().cloned()).collect()),
            ExK::Name(n) => (Some(n), a.clone()),
            _ => (None, a.clone()),
        };
        // `paid(..) with { only: id }`: an event for one observer.
        if let (Some(&i), [(n, x)]) = (name.filter(|n| !self.imports.contains_key(*n)).and_then(|n| self.fn_names.get(n)), set) { if self.sources[i].event && n == "only" {
            let only = self.value(cx, x, Some(&Ty::Str))?;
            let mut told = self.value(cx, &Ex { k: ExK::Call(f.clone(), a), line }, None)?;
            let K::Op("emit", v, _) = &mut told.k else { unreachable!() };
            v.push(only);
            return Ok(told);
        } }
        if let Some(&i) = name.filter(|n| !self.imports.contains_key(*n)).and_then(|n| self.fn_names.get(n)).filter(|i| !self.sources[**i].exported && matches!(f.k, ExK::Name(_) | ExK::Field(..))) {
            if set.iter().any(|(n, x)| n == "wait" && matches!(x.k, ExK::Bool(false))) { return self.apart(cx, i, &a, set, line) }
            // A call inside of this program has nothing but what goes along with the calls that follow from it.
            if let [(n, b)] = set { if n == "baggage" {
                let bag = self.value(cx, b, Some(&Ty::Json))?;
                let call = Ex { k: ExK::Call(f.clone(), match &f.k { ExK::Field(..) => a[1..].to_vec(), _ => a.clone() }), line };
                let (l, throws) = self.beside(cx, &Ex { k: ExK::Lambda(vec![], vec![St { k: StK::Ex(call), line }], true), line }, "with baggage of its own it runs beside this")?;
                let t = Ty::Task(Box::new(l.ret.clone()), throws.clone());
                let ret = if throws.is_empty() { l.ret.clone() } else { Ty::Fall(Box::new(l.ret.clone()), throws) };
                return Ok(E { k: K::Op("task_join", vec![E { k: K::Op("spawn", vec![bag], Some(l)), t, line }], None), t: ret, line });
            } }
        }
        let id = match (&f.k, name) {
            (ExK::Path(p), _) => p.join("::"),
            (_, Some(n)) if self.imports.contains_key(n) => self.imports[n].clone(),
            (_, Some(n)) if self.fn_names.contains_key(n) => {
                let i = self.fn_names[n];
                if !self.sources[i].exported { return err(line, format!("`{n}` does not leave this program, so iii has nothing to do with a call of it\nfix: write `export fn {n}`, or take `with {{ .. }}` out. `{n}(..) with {{ wait: false }}` lets it run on by itself, and `with {{ baggage: {{ .. }} }}` alone is for the calls that it makes")) }
                self.id_of(i)
            }
            (_, Some(n)) if n == "call" => "*".into(),
            _ => return err(line, "`with { .. }` says how iii makes a call, and this is not a function of a worker\nfix: write it after a call: `charge(order) with { queue: \"payments\" }`"),
        };
        let mut u = vec![None, None, None, None, None, None, None, None];
        for (n, x) in set {
            let (i, t) = match &**n {
                "metadata" => (0, Ty::Json), "namespace" => (1, Ty::Str), "queue" => (2, Ty::Str), "timeout" => (3, Ty::Int), "wait" => (4, Ty::Bool), "trace" => (5, Ty::Str), "baggage" => (6, Ty::Json), "through" => (7, Ty::Str),
                _ => return err(x.line, format!("a call has no `{n}`\nfix: what it can have is `metadata`, `namespace`, `queue`, `timeout` in ms, `trace`, `baggage`, `through` an observer, and `wait: false`")),
            };
            let v = self.value(cx, x, Some(&t))?;
            if i == 4 && !matches!(v.k, K::Bool(_)) { return err(x.line, "whether the program waits is decided while it is written\nfix: write `wait: false`, or take it out") }
            u[i] = Some(v);
        }
        if u[2].is_some() && (u[3].is_some() || u[4].is_some()) { return err(line, "a queued call is done when the queue has it, so it has no `timeout` and no `wait`\nfix: take them out; the settings of the queue say how often and how long it tries") }
        let none = |t| E { k: K::None, t: Ty::Opt(Box::new(t)), line };
        let [a0, a1, a2, a3, a4, a5, a6, a7] = <[Option<E>; 8]>::try_from(u).ok().unwrap();
        self.under = Some(vec![a0.unwrap_or(none(Ty::Json)), a1.unwrap_or(none(Ty::Str)), a2.unwrap_or(none(Ty::Str)), a3.unwrap_or(E { k: K::Int(0), t: Ty::Int, line }), a4.unwrap_or(E { k: K::Bool(true), t: Ty::Bool, line }), a5.unwrap_or(none(Ty::Str)), a6.unwrap_or(none(Ty::Json)), a7.unwrap_or(none(Ty::Str))]);
        if let Some(n) = name { self.space_of(cx, n, line)? }
        let m = self.mesh_call(cx, id, &a, want, line)?;
        // Nobody hears how it went.
        if m.t == Ty::Fall(Box::new(Ty::Unit), vec![]) && matches!(&m.k, K::Mesh(_, _, Some(a)) if matches!(&a.k, K::Op("under", v, _) if matches!(v[5].k, K::Bool(false)))) { return Ok(E { k: K::Try(Box::new(m)), t: Ty::Unit, line }) }
        Ok(m)
    }
    fn mesh_call(&mut self, cx: &mut Cx, id_: String, a: &[Ex], want: Option<&Ty>, line: Line) -> R<E> {
        if self.ide { let (t, d) = self.told_far(&id_); self.note(line, &id_, "function", t, d) }
        let mut under = self.under.take();
        // `call(id, data)`: which function it is, only the running program knows.
        let some = id_ == "*";
        let (id, held);
        let a = if some {
            let f = |name: &str, ty: Ty| Field { name: name.into(), ty, doc: String::new(), also: None, mutable: false, rest: false, whole: false, default: None };
            let v = self.arrange("call", &[f("id", Ty::Str), f("data", Ty::Opt(Box::new(Ty::Json)))], a, line)?;
            let to = self.value(cx, v[0].as_ref().unwrap(), Some(&Ty::Str))?;
            let plain = self.plain_under(line);
            under.get_or_insert(plain).push(to);
            held = match &v[1] { Some(x) => { let e = self.value(cx, x, Some(&Ty::Json))?; self.done.push(e); vec![Ex { k: ExK::Done(self.done.len() - 1), line }] } None => vec![] };
            id = "*".to_string();
            &held[..]
        } else { id = id_; a };
        let id = match id.strip_prefix(&format!("{}::", self.space)).and_then(|n| self.own(n)) { Some(i) => self.id_of(i), None => id };
        let (request, response, throws) = self.mesh_types(&id).map_err(|f| Fault::at(line, f.message))?;
        if let Some(w) = id.split("::").next() {
            if self.mesh.workers().any(|x| x == w) && !self.mesh.functions.contains_key(&id) {
                return err(line, format!("`{w}` has no function `{id}`{}", near(&id, self.mesh.functions.keys().filter(|k| k.starts_with(&format!("{w}::"))))));
            }
        }
        let whole = |s: &mut Self, cx: &mut Cx| -> Option<E> {
            // One value that is the whole request: `let r: Request = ..; f(r)`.
            let ([x], Some(Ty::Rec(r))) = (a, &request) else { return None };
            if !matches!(x.k, ExK::Done(_) | ExK::Name(_) | ExK::Field(..) | ExK::Call(..) | ExK::Rec(Some(_), _)) || matches!(&x.k, ExK::Rec(Some(n), _) if n == ARGS) {
                return None;
            }
            let e = s.value(cx, x, None).ok()?;
            matches!(e.t, Ty::Rec(q) if q == *r || s.same_fields(q, *r)).then_some(e)
        };
        let arg = match &request {
            Some(Ty::Rec(r)) => {
                if let Some(e) = whole(self, cx) {
                    Some(Box::new(self.fit(e, &Ty::Rec(*r))?))
                } else {
                    let defs = self.recs[*r].fields.clone();
                    let order = self.places(&id, &defs);
                    let by_place = a.iter().filter(|x| !matches!(&x.k, ExK::Rec(n, _) if n.as_deref().is_none_or(|n| n == ARGS))).count();
                    if order.is_none() && by_place > 0 {
                        let names = defs.iter().map(|f| format!("{}: ..", f.name)).collect::<Vec<_>>().join(", ");
                        return err(line, format!("the interface of `{id}` does not say the order of its arguments, so each one has its name\nfix: write `{id}({names})`"));
                    }
                    let order = order.unwrap_or((0..defs.len()).collect());
                    let p: Vec<Field> = order.iter().map(|i| defs[*i].clone()).collect();
                    let mut v = vec![];
                    for (x, i) in self.arrange(&id, &p, a, line)?.iter().zip(order) {
                        let t = &defs[i].ty;
                        v.push((i, match x { Some(x) => self.value(cx, x, Some(t))?, None => E { k: K::None, t: t.clone(), line } }));
                    }
                    if v.is_empty() && a.is_empty() { None } else { Some(Box::new(E { k: K::Rec(v), t: Ty::Rec(*r), line })) }
                }
            }
            _ => match a {
                [] => None,
                [Ex { k: ExK::Rec(Some(n), f), line }] if n == ARGS => {
                    let x = Ex { k: ExK::Rec(None, f.clone()), line: *line };
                    Some(Box::new(self.value(cx, &x, request.as_ref())?))
                }
                [x] => Some(Box::new(self.value(cx, x, request.as_ref())?)),
                _ => return err(line, format!("nobody says what `{id}` takes, so each argument has its name\nfix: `iiic add <this folder> {}` asks the running mesh; else write `{id}(name: value)`", id.split("::").next().unwrap_or(&id))),
            },
        };
        // The answer of a function without a schema has the type that this place wants.
        let gives = if response == Ty::Json { want.cloned().unwrap_or(Ty::Json) } else { response };
        self.calls += 1;
        let (mut arg, mut gives, mut throws) = (arg, gives, throws);
        if let Some(u) = under {
            if !matches!(u[2].k, K::None) {
                let f = Field { name: "messageReceiptId".into(), ty: Ty::Str, doc: String::new(), also: None, mutable: false, rest: false, whole: false, default: None };
                (gives, throws) = (Ty::Rec(self.rec_of("Receipt", vec![f])), vec![]);
            } else if let K::Bool(false) = u[4].k { (gives, throws) = (Ty::Unit, vec![]) }
            let a = arg.map_or(E { k: K::None, t: Ty::Unit, line }, |a| *a);
            let t = a.t.clone();
            arg = Some(Box::new(E { k: K::Op("under", std::iter::once(a).chain(u).collect(), None), t, line }));
        }
        Ok(E { k: K::Mesh(self.calls, id, arg), t: Ty::Fall(Box::new(gives), throws), line })
    }
    /// The order of the arguments of a function of the mesh: its interface says it, or there is one that a call needs.
    fn places(&self, id: &str, defs: &[Field]) -> Option<Vec<usize>> {
        if id.starts_with(&format!("{}::", self.space)) {
            return Some((0..defs.len()).collect());
        }
        let said = self.mesh.functions.get(id).and_then(|f| f.request.as_ref()).and_then(|r| r["x-iii-args"].as_array());
        let mut v: Vec<usize> = vec![];
        for n in said.into_iter().flatten() {
            let i = defs.iter().position(|f| n == &f.name)?;
            if !v.contains(&i) { v.push(i) }
        }
        let mut rest: Vec<usize> = (0..defs.len()).filter(|i| !v.contains(i)).collect();
        rest.sort_by_key(|i| matches!(defs[*i].ty, Ty::Opt(_)));
        let needed = rest.iter().filter(|i| !matches!(defs[**i].ty, Ty::Opt(_))).count();
        if said.is_none() && needed != 1 && defs.len() != 1 {
            return if defs.is_empty() { Some(vec![]) } else { None };
        }
        v.extend(rest);
        Some(v)
    }
    fn lambda(&mut self, cx: &mut Cx, x: &Ex, params: &[Ty], ret: Option<Ty>) -> R<Lam> {
        let ExK::Lambda(p, body, value) = &x.k else {
            // The name of a function, where a lambda is meant.
            if let ExK::Name(_) | ExK::Path(_) = &x.k {
                let names: Vec<(String, Option<TyX>)> = (0..params.len()).map(|i| (format!("it{i}"), None)).collect();
                let args = names.iter().map(|n| Ex { k: ExK::Name(n.0.clone()), line: x.line }).collect();
                let call = Ex { k: ExK::Call(Box::new(x.clone()), args), line: x.line };
                return self.lambda(cx, &Ex { k: ExK::Lambda(names, vec![St { k: StK::Ex(call), line: x.line }], true), line: x.line }, params, ret);
            }
            return err(x.line, "a function goes here\nfix: write `x => ..`");
        };
        if p.len() != params.len() {
            return err(x.line, format!("this function gets {} value{}\nfix: write `{}`", params.len(), if params.len() == 1 { "" } else { "s" }, if params.len() == 1 { "x => .." } else { "(a, b) => .." }));
        }
        cx.scopes.push(vec![]);
        let ps = p.iter().zip(params).map(|(p, t)| cx.bind(&p.0, t.clone(), false)).collect();
        let gives = if *value || ret != Some(Ty::Unit) { crate::parse::last_value(body) } else { None };
        cx.ret.push(ret);
        cx.loops.push(0);
        let body = if let Some((before, e)) = gives {
            let line = e.line;
            let mut out = vec![];
            for s in before { out.push(self.st(cx, s)?) }
            if diverges(&out) { return err(line, "nothing gets here: the line before leaves the block\nfix: take this out, or put it before the line that leaves") }
            out.push(self.st(cx, &St { k: StK::Return(Some(e)), line })?);
            out
        } else {
            self.block(cx, body)?
        };
        cx.loops.pop();
        let ret = cx.ret.pop().unwrap().unwrap_or(Ty::Unit);
        cx.scopes.pop();
        if ret != Ty::Unit && !diverges(&body) {
            return err(x.line, "a path through this function ends without `return`\nfix: end that path with `return ..`");
        }
        Ok(Lam { params: ps, body, ret })
    }
    /// `Payment.Card`: a variant with the name of its enum in front. What the place wants decides for an enum that stands for many.
    fn of_enum(&mut self, cx: &Cx, x: &Ex) -> Option<(String, Option<Ty>)> {
        let ExK::Field(a, v) = &x.k else { return None };
        let ExK::Name(n) = &a.k else { return None };
        if !n.starts_with(|c: char| c.is_uppercase()) || v == HERE || cx.find(n).is_some() { return None }
        let (t, has) = match (self.named.get(n), self.forms.get(n)) {
            (Some(Ty::Enum(i)), _) => (Some(Ty::Enum(*i)), self.enums[*i].variants.iter().any(|x| x.name == *v)),
            (_, Some(f)) => (None, matches!(&f.kind, Kind::Enum(_, all) if all.iter().any(|x| x.name == *v))),
            _ => return None,
        };
        has.then(|| (v.clone(), t))
    }
    fn ex(&mut self, cx: &mut Cx, x: &Ex, want: Option<&Ty>) -> R<E> {
        let line = x.line;
        if let ExK::Field(..) | ExK::Call(..) = &x.k {
            let (on, args) = if let ExK::Call(f, a) = &x.k { (&**f, Some(a)) } else { (x, None) };
            if let Some((v, t)) = self.of_enum(cx, on) {
                let k = match args.map(|a| &a[..]) {
                    None => ExK::Name(v),
                    Some([Ex { k: ExK::Rec(Some(n), f), .. }]) if n == ARGS => ExK::Rec(Some(v), f.clone()),
                    Some(a) => ExK::Call(Box::new(Ex { k: ExK::Name(v), line }), a.to_vec()),
                };
                return self.ex(cx, &Ex { k, line }, t.as_ref().or(want));
            }
        }
        let e = |k, t| Ok(E { k, t, line });
        match &x.k {
            ExK::Int(n) => match want {
                Some(Ty::Float) => e(K::Float(*n as f64), Ty::Float),
                Some(t) if t.whole() => { let v = E { k: K::Int(*n), t: Ty::Int, line }; self.fit(v, t) }
                _ => e(K::Int(*n), Ty::Int),
            },
            ExK::Float(n) => e(K::Float(*n), Ty::Float),
            ExK::Bool(b) => e(K::Bool(*b), Ty::Bool),
            ExK::Text(p) => {
                if let [TextX::Lit(s)] = &p[..] {
                    return e(K::Str(s.clone()), Ty::Str);
                }
                let mut v = vec![];
                for p in p {
                    v.push(match p {
                        TextX::Lit(s) => E { k: K::Str(s.clone()), t: Ty::Str, line },
                        TextX::Ex(x) => {
                            let x = self.value(cx, x, None)?;
                            // Of an error, a text has what it says.
                            if matches!((&x.k, &x.t), (K::Var(v), Ty::Rec(r)) if *r == self.failure && cx.failures.iter().any(|f| f.0 == *v)) { E { line: x.line, k: K::Field(Box::new(x), 1), t: Ty::Str } } else { x }
                        }
                    });
                }
                e(K::Concat(v), Ty::Str)
            }
            ExK::Name(n) => {
                if n == HERE { self.offer_here(cx); return err(line, HERE) }
                if let Some(l) = cx.find(n) {
                    if l < FNS { let t = self.show(&cx.locals[l].ty); self.note(line, n, "value", format!("{n}: {t}"), String::new()) }
                    if l >= FNS { return err(line, format!("`{n}` is a function\nfix: call it, `{n}(..)`, or give it to a function that takes one")) }
                    return e(K::Var(l), cx.locals[l].ty.clone());
                }
                if n == "config" && self.fn_names.contains_key("iii_config") { return self.ex(cx, &prelude::ex("iii_config()", line), want) }
                if n == "iii_worker" { return e(K::Str(self.worker.clone()), Ty::Str) }
                if n == "iii_entry" { return e(K::Op("entry", vec![E { k: K::Str(self.worker.clone()), t: Ty::Str, line }], None), Ty::Str) }
                if n == "iii_schema" { let t = self.named["Config"].clone(); return e(K::Op("schema", vec![E { k: K::None, t, line }], None), Ty::Json) }
                if n == "null" && matches!(want, Some(Ty::Json)) { return e(K::Str("null".into()), Ty::Json) }
                if n == "None" || n == "null" && matches!(want, Some(Ty::Opt(_))) {
                    return e(K::None, want.filter(|t| matches!(t, Ty::Opt(_))).cloned().unwrap_or(Ty::Opt(Box::new(Ty::Never))));
                }
                if let Some((en, v)) = self.variant(n, want, line)? {
                    if !self.enums[en].variants[v].fields.is_empty() {
                        return err(line, format!("`{n}` has values with it\nfix: write `{}`", self.shape(en, v)));
                    }
                    return e(K::Variant(v, vec![]), Ty::Enum(en));
                }
                if let Some((f, v)) = self.form_variant(n) { return self.new_variant(cx, &f, v, &[], want, line) }
                if let Some(x) = self.consts.get(n).cloned() {
                    let mut out = Cx { locals: std::mem::take(&mut cx.locals), scopes: vec![vec![]], throws: vec![], declared: None, ret: vec![], loops: vec![0], gives: None, fns: vec![], frame: 1, deep: vec![], failures: vec![], handed: vec![] };
                    let v = self.value(&mut out, &x, want.filter(|t| t.number()));
                    cx.locals = out.locals;
                    if !out.throws.is_empty() || matches!(&v, Ok(E { k: K::Try(_), .. })) {
                        return err(x.line, format!("the constant `{n}` calls a function that can fail\nfix: make it a `fn`"));
                    }
                    return v;
                }
                if self.fn_names.contains_key(n) || self.templates.contains_key(n) {
                    return err(line, format!("`{n}` is a function\nfix: call it, `{n}(..)`"));
                }
                if let Some(p) = self.places.iter().find(|p| p.name == *n) { let x = p.call.clone(); return self.ex(cx, &x, want).map_err(|f| if f.line == 0 { Fault { line, ..f } } else { f }) }
                if self.resources.iter().any(|r| r.name == *n) {
                    return err(line, format!("`{n}` is a resource\nfix: use one of `{n}.get(key)`, `{n}.set(key, value)`, `{n}.delete(key)`, `{n}.list()`"));
                }
                if n == "null" || n == "undefined" {
                    return err(line, format!("there is no `{n}`\nfix: a value that can be missing is an `Option<T>`, `Some(v)` or `None`"));
                }
                let names: Vec<String> = cx.scopes.iter().flatten().map(|s| s.0.clone()).chain(self.fn_names.keys().cloned()).collect();
                err(line, format!("there is no `{n}` here{}", near(n, names.iter())))
            }
            ExK::Path(p) => {
                if let [en, v] = &p[..] {
                    if let Some(Ty::Enum(i)) = self.named.get(en) {
                        if let Some(j) = self.enums[*i].variants.iter().position(|w| w.name == *v && w.fields.is_empty()) {
                            return e(K::Variant(j, vec![]), Ty::Enum(*i));
                        }
                    }
                    if self.forms.contains_key(en) { return self.ex(cx, &Ex { k: ExK::Name(v.clone()), line }, want) }
                }
                err(line, format!("`{}` is a function\nfix: call it, `{}({{ .. }})`", p.join("::"), p.join("::")))
            }
            ExK::Rec(name, f) if f.first().is_some_and(|f| f.0 == REST && !matches!(f.1.k, ExK::Name(_))) => {
                let mut g = f.clone();
                g[0].1 = Ex { k: ExK::Name("(rest)".into()), line };
                let arm = Arm { pat: Pat::Bind("(rest)".into()), guard: None, body: vec![St { k: StK::Ex(Ex { k: ExK::Rec(name.clone(), g), line }), line }], value: true, line };
                self.ex(cx, &Ex { k: ExK::Match(Box::new(f[0].1.clone()), vec![arm]), line }, want)
            }
            ExK::Rec(name, f) => {
                let f_ = f;
                for (i, (n, x)) in f.iter().enumerate() { if f[..i].iter().any(|g| g.0 == *n) && n != REST { return err(x.line, format!("the field `{n}` is there twice\nfix: take one of them out")) } }
                let own;
                let want = if let (Some((n, x)), true, None) = (f.first(), !matches!(want, Some(Ty::Rec(_))), name) { if n == REST { own = self.ex(cx, x, None)?.t; Some(&own) } else { want } } else { want };
                if let (true, Some(Ty::Rec(t))) = (line > 0, name.as_ref().map_or(want, |n| self.named.get(n))) { if let Some(h) = self.is_handle(*t) { return err(line, format!("`{h}` comes only from a resource\nfix: `resource Notes = folder(\"notes\")`, and then `Notes.at(\"a.txt\")`")) } }
                if let Some(n) = name {
                    if !self.named.contains_key(n) && !self.forms.contains_key(n) && prelude::type_named(n).is_some() { self.ty(&TyX::Name(n.clone(), vec![], line))?; }
                    if let Some(Ty::Rec(r)) = self.named.get(n).cloned() {
                        let defs = self.recs[r].fields.clone();
                        return e(K::Rec(self.record(cx, r, f, line, &format!("`{n}`"), &defs)?), Ty::Rec(r));
                    }
                    if let Some(f) = self.forms.get(n).cloned() { return self.new_record(cx, n, &f, f_, want, line) }
                    let hit = self.variant(n, want, line)?;
                    if let (None, Some((form, v))) = (hit, self.form_variant(n)) { return self.new_variant(cx, &form, v, &[Ex { k: ExK::Rec(Some(ARGS.into()), f_.clone()), line }], want, line) }
                    let Some((en, v)) = hit else {
                        return err(line, format!("there is no type `{n}`{}", near(n, self.named.keys())));
                    };
                    let defs = self.enums[en].variants[v].fields.clone();
                    let mut f = self.record(cx, 0, f, line, &format!("`{n}`"), &defs)?;
                    f.sort_by_key(|f| f.0);
                    return e(K::Variant(v, f.into_iter().map(|f| f.1).collect()), Ty::Enum(en));
                }
                if let Some(Ty::Rec(r)) = want {
                    let defs = self.recs[*r].fields.clone();
                    let what = self.show(&Ty::Rec(*r));
                    return e(K::Rec(self.record(cx, *r, f, line, &format!("`{what}`"), &defs)?), Ty::Rec(*r));
                }
                // `{ a: 1 }` where a map is wanted.
                let want = match want { Some(Ty::Opt(t)) if matches!(**t, Ty::Map(..)) => Some(&**t), _ => want };
                if let Some(Ty::Map(k, x)) = want { if **k == Ty::Str && **x != Ty::Unit {
                    for (_, y) in f { self.value(cx, y, Some(x))?; }
                    let j = self.value(cx, &Ex { k: ExK::Rec(None, f.clone()), line }, Some(&Ty::Json))?;
                    let map = want.unwrap().clone();
                    let none = self.value(cx, &Ex { k: ExK::Call(Box::new(Ex { k: ExK::Name("map".into()), line: 0 }), vec![]), line: 0 }, want)?;
                    return e(K::Op("or", vec![E { k: K::Op("json_read", vec![j], None), t: Ty::Opt(Box::new(map.clone())), line }, none], None), map);
                } }
                let mut v = vec![];
                let mut defs = vec![];
                for (i, (n, x)) in f.iter().enumerate() {
                    let y = self.value(cx, x, None)?;
                    defs.push(Field { name: n.clone(), ty: y.t.clone(), doc: String::new(), also: None, mutable: false, rest: false, whole: false, default: None });
                    v.push((i, y));
                }
                let r = self.rec_of("", defs);
                e(K::Rec(v), Ty::Rec(r))
            }
            ExK::List(items) => {
                let mut t = match want {
                    Some(Ty::List(t)) => Some((**t).clone()),
                    _ => None,
                };
                let mut v = vec![];
                for x in items {
                    let y = self.value(cx, x, t.as_ref())?;
                    t.get_or_insert_with(|| y.t.clone());
                    v.push(y);
                }
                e(K::List(v), Ty::List(Box::new(t.unwrap_or(Ty::Never))))
            }
            ExK::Field(a, n) => {
                let a = self.value(cx, a, None)?;
                if n == HERE { self.offer_on(&a.t); return err(line, HERE) }
                let Ty::Rec(r) = a.t else { return err(line, format!("{} has no field `{n}`{}", self.show(&a.t), if n == "len" { "\nfix: write `.len()`".to_string() } else { format!("\nfix: {}", self.has(&a.t)) })) };
                let Some(i) = self.recs[r].fields.iter().position(|f| f.name == *n) else {
                    return err(line, format!("{} has no field `{n}`{}", self.show(&a.t), near(n, self.recs[r].fields.iter().map(|f| &f.name))));
                };
                let t = self.recs[r].fields[i].ty.clone();
                if self.ide { let (s, d) = (format!("{n}: {}", self.show(&t)), self.recs[r].fields[i].doc.clone()); self.note(line, &format!(".{n}"), "field", s, d) }
                e(K::Field(Box::new(a), i), t)
            }
            ExK::Index(a, i) => {
                let a = self.value(cx, a, None)?;
                let i = self.value(cx, i, Some(&Ty::Int))?;
                let Ty::List(t) = a.t.clone() else { return err(line, format!("{} has no elements\nfix: {}", self.show(&a.t), self.has(&a.t))) };
                e(K::Index(Box::new(a), Box::new(i)), *t)
            }
            ExK::Call(f, a) => self.call(cx, f, a, want, line),
            ExK::Spawn(f) => {
                // A stream goes to the task for good, when this runs once.
                let was = cx.handed.len();
                if cx.loops == [0] { for v in 0..cx.locals.len() { if matches!(cx.locals[v].ty, Ty::Stream(_)) && !cx.handed.iter().any(|h| h.0 == v) { cx.handed.push((v, 0, line)) } } }
                let (l, throws) = self.beside(cx, f, "a task runs beside this")?;
                for h in &mut cx.handed[was..] { h.1 = Self::reads(&l.body, h.0) }
                cx.handed.retain(|h| h.1 > 0);
                let t = Ty::Task(Box::new(l.ret.clone()), throws);
                e(K::Op("spawn", vec![], Some(l)), t)
            }
            ExK::Under(f, set) => self.under(cx, f, set, want, line),
            ExK::With(what, by) => {
                if matches!(&what.k, ExK::Name(n) if n == "config") && self.in_test && self.fn_names.contains_key("iii_config") {
                    let t = self.named["Config"].clone();
                    let v = self.value(cx, by, Some(&t))?;
                    self.done.push(v);
                    let to = Ex { k: ExK::Name("Iii_config".into()), line };
                    return self.call(cx, &Ex { k: ExK::Field(Box::new(to), "set".into()), line }, &[Ex { k: ExK::Text(vec![]), line }, Ex { k: ExK::Done(self.done.len() - 1), line }], want, line);
                }
                if !self.in_test { return err(line, "`with` stands in for a function in a `test`\nfix: write it in the test that needs it") }
                if *cx.loops.last().unwrap() > 0 || cx.ret.len() > 1 { return err(line, "`with` counts until the test ends, and this is in a loop or a lambda\nfix: write it at the start of the test") }
                let id = match &what.k {
                    ExK::Path(p) => p.join("::"),
                    ExK::Name(n) if self.imports.contains_key(n) => self.imports[n].clone(),
                    ExK::Name(n) if self.fn_names.contains_key(n) => return err(line, format!("`{n}` is in this worker, and a call of it does not leave the program\nfix: stand in for a function of another worker, which `{n}` calls")),
                    _ => return err(line, "`with` stands in for a function of another worker\nfix: `with stock::get = (sku) => None`"),
                };
                let known = self.mesh.functions.contains_key(&id);
                if !known && id.split("::").next().is_some_and(|w| self.mesh.workers().any(|x| x == w)) { return err(line, format!("nobody has a function `{id}`{}", near(&id, self.mesh.functions.keys()))) }
                let (mut request, response, _) = self.mesh_types(&id)?;
                // A worker that is not here: the names of the stand-in are those of its arguments.
                if let (false, ExK::Lambda(p, ..)) = (known, &by.k) {
                    let mut f = vec![];
                    for (n, t) in p { f.push(Field { name: n.clone(), ty: match t { Some(t) => self.ty(t)?, None => Ty::Json }, doc: String::new(), also: None, mutable: false, rest: false, whole: false, default: None }) }
                    request = Some(Ty::Rec(self.rec_of(&format!("{id} input"), f)));
                }
                if matches!(response, Ty::Stream(_)) { return err(line, "a stand-in gives a value, and this function gives a stream\nfix: let the worker itself answer in this test") }
                let defs = if let Some(Ty::Rec(r)) = &request { self.recs[*r].fields.clone() } else { vec![] };
                let order = self.places(&id, &defs).unwrap_or((0..defs.len()).collect());
                let ExK::Lambda(p, b, v) = &by.k else { return err(line, "a stand-in is a lambda\nfix: `with stock::get = (sku) => None`") };
                let mut p = p.clone();
                if p.len() > order.len() { return err(line, format!("`{id}` takes {}, and this stand-in {}\nfix: `with {id} = ({}) => ..`", order.len(), p.len(), order.iter().map(|i| defs[*i].name.clone()).collect::<Vec<_>>().join(", "))) }
                while p.len() < order.len() { p.push((format!("_{}", p.len()), None)) }
                let types: Vec<Ty> = order.iter().map(|i| defs[*i].ty.clone()).collect();
                let given = Ex { k: ExK::Lambda(p, b.clone(), *v), line: by.line };
                let (throws, declared, loops) = (std::mem::take(&mut cx.throws), cx.declared.take(), std::mem::replace(&mut cx.loops, vec![0]));
                let l = self.lambda(cx, &given, &types, Some(response));
                let own = std::mem::replace(&mut cx.throws, throws);
                (cx.loops, cx.declared) = (loops, declared);
                let l = l?;
                self.side_by_side(cx, &l, "a stand-in runs beside the test")?;
                self.thrown.extend(own.iter().map(|t| t.0));
                let places = order.iter().map(|i| E { k: K::Int(*i as i64), t: Ty::Int, line }).collect();
                let request = E { k: K::List(places), t: request.unwrap_or(Ty::Json), line };
                e(K::Op("with", vec![E { k: K::Str(id), t: Ty::Str, line }, request], Some(l)), Ty::Unit)
            }
            ExK::Yield(x) => {
                let Some(t) = cx.gives.clone().filter(|_| cx.ret.len() == 2) else { return err(line, "`yield` is in the body of a function that gives a stream, not in a lambda\nfix: write it in a `for` loop of the function") };
                let v = self.value(cx, x, Some(&t))?;
                e(K::Op("yield", vec![v], None), Ty::Unit)
            }
            ExK::Watch(source, targets) => {
                // A call: its own observers, that get its answer. A function: every call of it, until this function ends.
                let id = match &source.k {
                    ExK::Path(p) => Some(p.join("::")),
                    ExK::Name(n) if cx.scopes.iter().any(|s| s.iter().any(|v| v.0 == *n)) => None,
                    ExK::Name(n) if self.imports.contains_key(n) => Some(self.imports[n].clone()),
                    ExK::Name(n) if self.fn_names.contains_key(n) => Some(self.id_of(self.fn_names[n])),
                    _ => None,
                };
                if let (Some(_), ExK::Name(n)) = (&id, &source.k) { if self.spaces.contains_key(n) { return err(line, format!("`{n}` is of another namespace, and an observer that comes and goes has the one of this worker\nfix: observe it at the top of the file: `{n} ~> ..`")) } }
                let mut last = match &id {
                    Some(id) => {
                        if *cx.loops.last().unwrap() > 0 || cx.ret.len() != cx.frame {
                            return err(line, "an observer of a function goes when the function around it ends, and this is in a loop or a lambda\nfix: put it before the loop, or observe one call: `f(x) ~> observer`");
                        }
                        E { k: K::Str(id.clone()), t: Ty::Str, line }
                    }
                    None => {
                        let v = self.ex(cx, source, None)?;
                        if !matches!(v.k, K::Call(..) | K::Mesh(..) | K::Try(..) | K::Op("after", ..)) { return err(line, "`~>` observes a call or a function\nfix: `orders::create(order) ~> audit`, or `orders::created ~> audit`") }
                        v
                    }
                };
                let out = match (&id, &last.t) { (Some(id), _) => self.mesh_types(id)?.1, (_, Ty::Fall(t, _)) => (**t).clone(), (_, t) => t.clone() };
                for t in targets {
                    let given = match &t.k {
                        ExK::Lambda(p, b, v) if p.is_empty() => Ex { k: ExK::Lambda(vec![("_".into(), None)], b.clone(), *v), line: t.line },
                        _ => t.clone(),
                    };
                    let (throws, declared, loops) = (std::mem::take(&mut cx.throws), cx.declared.take(), std::mem::replace(&mut cx.loops, vec![0]));
                    let l = self.lambda(cx, &given, &[out.clone()], None);
                    (cx.loops, cx.declared, cx.throws) = (loops, declared, throws);
                    let l = l?;
                    self.side_by_side(cx, &l, "an observer runs beside this")?;
                    let t = if id.is_some() { Ty::Unit } else { last.t.clone() };
                    let op = if id.is_some() { "watch" } else { "after" };
                    let new = E { k: K::Op(op, vec![last.clone()], Some(l)), t, line };
                    if id.is_some() && targets.len() > 1 {
                        return err(line, "a function gets one observer here\nfix: write a line for each: `f ~> a`, `f ~> b`");
                    }
                    last = new;
                }
                Ok(last)
            }
            ExK::Done(i) => Ok(self.done[*i].clone()),
            ExK::Lambda(..) => err(line, "a function goes to `map`, `filter`, `fold`, `|>` or `~>`\nfix: write a `fn` with a name and call it"),
            ExK::Range(a, b) => {
                let (a, b) = (self.value(cx, a, Some(&Ty::Int))?, self.value(cx, b, Some(&Ty::Int))?);
                e(K::Range(Box::new(a), Box::new(b)), Ty::List(Box::new(Ty::Int)))
            }
            ExK::Not(a) => {
                let a = self.value(cx, a, Some(&Ty::Bool))?;
                e(K::Not(Box::new(a)), Ty::Bool)
            }
            ExK::Mut(_) => err(line, "`mut` has no meaning here\nfix: write it before an argument, where the parameter of the function says `mut` too"),
            ExK::Neg(a) => {
                let a = self.value(cx, a, want.filter(|t| **t == Ty::Float))?;
                if let Some(i) = self.sign("-", &[&a.t]) { return self.signed(i, vec![a], line) }
                if let Ty::Own(i, _) = a.t { if self.owns[i].rule.is_none() && matches!(a.t.bare(), Ty::Int | Ty::Float) { let t = a.t.clone(); return e(K::Neg(Box::new(a)), t) } }
                let a = E { t: a.t.bare().clone(), ..a };
                if a.t == Ty::Dec { return e(K::Op("dec_neg", vec![a], None), Ty::Dec) }
                if !matches!(a.t, Ty::Int | Ty::Float) {
                    return err(line, format!("`-` needs a number, this is {}\nfix: make a number of it first: `text.int().or(0)`", self.show(&a.t)));
                }
                let t = a.t.clone();
                e(K::Neg(Box::new(a)), t)
            }
            ExK::Bin(op, a, b) => {
                let logic = matches!(*op, "&&" | "||");
                let shift = matches!(*op, "<<" | ">>");
                let side = if logic { Some(Ty::Bool) } else if matches!(*op, "<" | "<=" | ">" | ">=" | "==" | "!=") { None } else { want.filter(|t| t.number() || **t == Ty::Dec).cloned() };
                // Only a literal takes the type of its place; the rest says what it is.
                let lit = |x: &Ex| if logic || matches!(x.k, ExK::Int(_) | ExK::Bin(..) | ExK::Neg(_)) { side.as_ref() } else { None };
                // What is written out is what it is compared with: `x == null`, `x == Some({ n: 1 })`.
                let written = |x: &Ex| match &x.k { ExK::Name(n) => n == "null", ExK::Rec(None, _) | ExK::List(_) => true, ExK::Call(f, _) => matches!(&f.k, ExK::Name(n) if n == "Some"), _ => false };
                let (mut a, mut b) = if matches!(*op, "==" | "!=") && written(a) != written(b) {
                    let (x, y) = if written(a) { (b, a) } else { (a, b) };
                    let v = self.loose(cx, x, lit(x))?;
                    let w = match self.value(cx, y, Some(&v.t.clone())) { Ok(w) if w.t == v.t => w, _ => self.loose(cx, y, lit(y))? };
                    if written(a) { (w, v) } else { (v, w) }
                } else { (self.loose(cx, a, lit(a))?, self.loose(cx, b, if shift { None } else { lit(b) })?) };
                // Days stand in the order of their numbers.
                if matches!(*op, "<" | "<=" | ">" | ">=") && self.is_day(&a.t) && self.is_day(&b.t) {
                    let number = self.std_fn("Date", "number").unwrap();
                    for x in [&mut a, &mut b] {
                        self.done.push(x.clone());
                        *x = self.call_template(cx, number.clone(), &[Ex { k: ExK::Done(self.done.len() - 1), line }], None, line)?;
                    }
                }
                // An operator of a type, where the program has one.
                if !logic && !shift {
                    for (o, turned, not) in [(*op, false, false), ("<", true, false), ("<", true, true), ("<", false, true)] {
                        if o != *op && !matches!((*op, turned, not), (">", true, false) | ("<=", true, true) | (">=", false, true)) { continue }
                        let float = |x: &E| if let K::Int(n) = x.k { E { k: K::Float(n as f64), t: Ty::Float, line: x.line } } else { x.clone() };
                        for (x, y) in [(a.clone(), b.clone()), (float(&a), float(&b))] {
                            let v = if turned { vec![y, x] } else { vec![x, y] };
                            if let Some(i) = self.sign(o, &[&v[0].t, &v[1].t]) {
                                let r = self.signed(i, v, line)?;
                                return if not { e(K::Not(Box::new(r)), Ty::Bool) } else { Ok(r) };
                            }
                        }
                    }
                }
                // Two names do not mix. A name without a rule stays: Usd + Usd is Usd, and Usd * 2.0 too.
                let mut stays = None;
                if let (Ty::Own(..), _) | (_, Ty::Own(..)) = (&a.t, &b.t) {
                    let free = |s: &Self, t: &Ty| matches!(t, Ty::Own(i, _) if s.owns[*i].rule.is_none() && !s.owns[*i].foreign);
                    let literal = |e: &E| matches!(e.k, K::Int(_) | K::Float(_));
                    match (&a.t, &b.t) {
                        (Ty::Own(i, _), Ty::Own(j, _)) if i != j && !matches!(*op, "*" | "/" | "%" | "&&" | "||") && self.show(&a.t) != self.show(&b.t) => return err(line, format!("`{op}` between {} and {}, which are not the same thing\nfix: compare or add two values of one type", self.show(&a.t), self.show(&b.t))),
                        (x, y) if x == y && matches!(*op, "+" | "-" | "%") && free(self, x) => stays = Some(x.clone()),
                        (x, _) if free(self, x) && matches!(*op, "+" | "-") && literal(&b) || free(self, x) && matches!(*op, "*" | "/") && !matches!(b.t, Ty::Own(..)) => stays = Some(x.clone()),
                        (_, y) if free(self, y) && matches!(*op, "+" | "-") && literal(&a) || free(self, y) && *op == "*" && !matches!(a.t, Ty::Own(..)) => stays = Some(y.clone()),
                        _ => {}
                    }
                    a.t = a.t.bare().clone();
                    b.t = b.t.bare().clone();
                }
                if shift {
                    if !a.t.whole() || b.t != Ty::Int {
                        return err(line, format!("`{op}` shifts a whole number by an Int\nfix: make both sides whole numbers: `int(..)`"));
                    }
                    let t = a.t.clone();
                    return e(K::Bin(op, Box::new(a), Box::new(b)), t);
                }
                if (a.t == Ty::Dec) != (b.t == Ty::Dec) && (a.t.number() || b.t.number()) && !logic {
                    if a.t == Ty::Dec { b = self.fit(b, &Ty::Dec)? } else { a = self.fit(a, &Ty::Dec)? }
                }
                if a.t == Ty::Dec && b.t == Ty::Dec && !logic {
                    let f = match *op { "+" => "dec_add", "-" => "dec_sub", "*" => "dec_mul", "/" => "dec_div", "==" | "!=" | "<" | "<=" | ">" | ">=" => "dec_cmp", _ => return err(line, format!("`{op}` does not work on Decimal\nfix: make a whole number of it: `.int()`")) };
                    let v = E { k: K::Op(f, vec![a, b], None), t: if f == "dec_cmp" { Ty::Int } else { Ty::Dec }, line };
                    if f == "dec_cmp" { return e(K::Bin(op, Box::new(v), Box::new(E { k: K::Int(0), t: Ty::Int, line })), Ty::Bool) }
                    return e(v.k, stays.unwrap_or(Ty::Dec));
                }
                if matches!(a.k, K::Int(_)) && b.t.whole() {
                    a = self.fit(a, &b.t.clone())?;
                } else if a.t.whole() && matches!(b.k, K::Int(_)) {
                    b = self.fit(b, &a.t.clone())?;
                }
                if a.t == Ty::Float && matches!(b.k, K::Int(_)) {
                    b = self.fit(b, &Ty::Float)?;
                }
                if b.t == Ty::Float && matches!(a.k, K::Int(_)) {
                    a = self.fit(a, &Ty::Float)?;
                }
                if matches!(*op, "==" | "!=") {
                    let is = |k: E| if *op == "==" { k } else { E { k: K::Not(Box::new(k)), t: Ty::Bool, line } };
                    for (x, y) in [(&a, &b), (&b, &a)] {
                        if matches!(x.t, Ty::Opt(_)) && matches!(y.k, K::None) { return Ok(is(E { k: K::Op("is_none", vec![x.clone()], None), t: Ty::Bool, line })) }
                    }
                    // A Json can be compared with any value.
                    let json = |x: E| E { k: K::Op("to_json", vec![x], None), t: Ty::Json, line };
                    if a.t == Ty::Json && b.t != Ty::Json && !self.task_in(&b.t) { b = json(b) } else if b.t == Ty::Json && a.t != Ty::Json && !self.task_in(&a.t) { a = json(a) }
                }
                if *op == "+" && a.t == Ty::Str && b.t == Ty::Str {
                    // `a + b + c` is one text, not two.
                    let mut all = match a.k { K::Concat(v) => v, _ => vec![a] };
                    match b.k { K::Concat(v) => all.extend(v), _ => all.push(b) }
                    return e(K::Concat(all), Ty::Str);
                }
                if a.t != b.t {
                    if let (Ty::Enum(i), K::Str(n)) = if matches!(a.t, Ty::Enum(_)) { (&a.t, &b.k) } else { (&b.t, &a.k) } {
                        let v = self.enums[*i].variants.iter().find(|v| v.wire == *n || v.name == *n).map_or("one of its variants".into(), |v| format!("`{}`", v.name));
                        return err(line, format!("`{op}` between {} and {}\nfix: compare it with {v}", self.show(&a.t), self.show(&b.t)));
                    }
                    let fix = if a.t.whole() && b.t.whole() { "\nfix: make both the same with `int(..)`, `u32(..)` or `u64(..)`" } else if matches!((&a.t, &b.t), (Ty::Int, Ty::Float) | (Ty::Float, Ty::Int)) { "\nfix: make the Int a Float with `float(..)`" } else if a.t == Ty::Str || b.t == Ty::Str { "\nfix: write \"${a}${b}\" to join them as text" } else { "\nfix: compare or add two values of one type, such as a field of each" };
                    return err(line, format!("`{op}` between {} and {}{fix}", self.show(&a.t), self.show(&b.t)));
                }
                let plain = match &a.t {
                    Ty::Enum(i) => self.enums[*i].variants.iter().all(|v| v.fields.is_empty()),
                    t => t.number() || matches!(t, Ty::Bool | Ty::Str),
                };
                // Values with parts are the same when each part is.
                if !plain && matches!(*op, "==" | "!=") && self.same_able(&a.t, &mut vec![]) {
                    let same = E { k: K::Op("same", vec![a, b], None), t: Ty::Bool, line };
                    return if *op == "==" { Ok(same) } else { e(K::Not(Box::new(same)), Ty::Bool) };
                }
                let ok = match *op {
                    "&&" | "||" => true,
                    "==" | "!=" => plain || a.t.number() || matches!(a.t, Ty::Bool | Ty::Str),
                    "%" | "&" | "|" | "^" => a.t.whole(),
                    "<" | "<=" | ">" | ">=" => a.t.number() || a.t == Ty::Str,
                    _ => a.t.number(),
                };
                if !ok {
                    let fix = if *op == "+" && a.t == Ty::Str { "\nfix: write \"${a}${b}\"".into() } else if let (Ty::Rec(_) | Ty::Enum(_), true) = (&a.t, matches!(*op, "+" | "-" | "*" | "/" | "%" | "<" | ">" | "<=" | ">=")) { let (o, n) = (if op.starts_with(['<', '>']) { "<" } else { op }, self.show(&a.t)); format!("\nfix: use a field of it that is a number, or say what it does: `fn {o}(a: {n}, b: {n}): {}`", if o == "<" { "Bool" } else { &n }) } else { "\nfix: use a field of it that is a number, or a function that gives one".into() };
                    return err(line, format!("`{op}` does not work on {}{fix}", self.show(&a.t)));
                }
                let t = if matches!(*op, "+" | "-" | "*" | "/" | "%" | "&" | "|" | "^") { stays.unwrap_or(a.t.clone()) } else { Ty::Bool };
                e(K::Bin(op, Box::new(a), Box::new(b)), t)
            }
            ExK::Try(a) => {
                let a = self.ex(cx, a, want)?;
                // Of an Option: what is in it. Without, this function gives None, and a test fails.
                if let (Ty::Opt(_), true) = (&a.t, self.in_test || matches!(cx.ret.last(), Some(Some(Ty::Opt(_))))) {
                    self.done.push(a);
                    let none = if self.in_test && !matches!(cx.ret.last(), Some(Some(Ty::Opt(_)))) { "stop(\"this is None\")" } else { "{ return None }" };
                    let mut all = prelude::ex(&format!("x ?> {{ Some(it) => it, None => {none} }}"), line);
                    let ExK::Match(x, arms) = &mut all.k else { unreachable!() };
                    x.k = ExK::Done(self.done.len() - 1);
                    if let Some(St { k: StK::Ex(Ex { k: ExK::Call(f, _), .. }), .. }) = arms[1].body.first_mut() { f.k = ExK::Name("(fail)".into()) }
                    return self.ex(cx, &all, want);
                }
                let Ty::Fall(t, throws) = a.t.clone() else {
                    return err(line, format!("`?` has nothing to pass on: this can not fail\nfix: {}", if let Ty::Opt(_) = a.t { "end it with `.or(..)`, or match it: only a function that gives an Option can pass a None on" } else { "take the `?` out" }));
                };
                self.throws(cx, &throws, line)?;
                e(K::Try(Box::new(a)), *t)
            }
            ExK::Pipe(a, f) => match &f.k {
                ExK::Try(g) => {
                    let p = Ex { k: ExK::Pipe(a.clone(), g.clone()), line };
                    self.ex(cx, &Ex { k: ExK::Try(Box::new(p)), line }, want)
                }
                ExK::Lambda(p, body, true) if p.len() == 1 => {
                    let arm = Arm { pat: Pat::Bind(p[0].0.clone()), guard: None, body: body.clone(), value: true, line };
                    self.ex(cx, &Ex { k: ExK::Match(a.clone(), vec![arm]), line }, want)
                }
                ExK::Name(_) | ExK::Path(_) => self.call(cx, f, std::slice::from_ref(a), want, line),
                _ => err(line, "after `|>` there is a function\nfix: write its name, or `x => value`"),
            },
            ExK::Match(a, arms) => self.matches(cx, a, arms, want, line, true),
        }
    }
    fn signed(&mut self, i: usize, v: Vec<E>, line: Line) -> R<E> {
        let (_, r) = self.sig(i)?;
        let t = self.throws_of(i, line)?;
        Ok(E { k: K::Call(i, v), t: if t.is_empty() { r } else { Ty::Fall(Box::new(r), t) }, line })
    }
    /// `==` works on it.
    fn same_able(&self, t: &Ty, seen: &mut Vec<Ty>) -> bool {
        if seen.contains(t) { return true }
        seen.push(t.clone());
        match t {
            Ty::Opt(t) | Ty::List(t) => self.same_able(t, seen),
            Ty::Rec(i) => self.recs[*i].fields.iter().all(|f| self.same_able(&f.ty, seen)),
            Ty::Enum(i) => self.enums[*i].variants.iter().all(|v| v.fields.iter().all(|f| self.same_able(&f.ty, seen))),
            Ty::Map(_, v) => **v == Ty::Unit || self.same_able(v, seen),
            Ty::Stream(_) | Ty::Task(..) | Ty::Fall(..) | Ty::Unit | Ty::Never => false,
            _ => true,
        }
    }
    fn shape(&self, en: usize, v: usize) -> String {
        let w = &self.enums[en].variants[v];
        let f: Vec<String> = w.fields.iter().map(|f| if w.named { format!("{}: {}", f.name, self.show(&f.ty)) } else { self.show(&f.ty) }).collect();
        if w.named { format!("{} {{ {} }}", w.name, f.join(", ")) } else { format!("{}({})", w.name, f.join(", ")) }
    }
    fn call(&mut self, cx: &mut Cx, f: &Ex, a: &[Ex], want: Option<&Ty>, line: Line) -> R<E> {
        let e = |k, t| Ok(E { k, t, line });
        let count = |n: usize, what: &str| if a.len() == n { Ok(()) } else { err(line, format!("`{what}` takes {n} value{}, here {} {}\nfix: give {n}", if n == 1 { "" } else { "s" }, if a.len() == 1 { "is" } else { "are" }, a.len())) };
        match &f.k {
            ExK::Path(p) => {
                if matches!(self.named.get(&p[0]), Some(Ty::Enum(_))) || self.forms.contains_key(&p[0]) {
                    let named = self.named.get(&p[0]).cloned();
                    if let [Ex { k: ExK::Rec(Some(n), f), .. }] = a { if n == ARGS { return self.ex(cx, &Ex { k: ExK::Rec(Some(p[1].clone()), f.clone()), line }, if matches!(named, Some(Ty::Enum(_))) { named.as_ref() } else { want }); } }
                    return self.call(cx, &Ex { k: ExK::Name(p[1].clone()), line }, a, if matches!(named, Some(Ty::Enum(_))) { named.as_ref() } else { want }, line);
                }
                self.mesh_call(cx, p.join("::"), a, want, line)
            }
            ExK::Name(n) => {
                if let Some(l) = cx.find(n).filter(|l| *l >= FNS) { return self.call_given(cx, n, l - FNS, a, line) }
                // What the language wrote in its own functions (line 0) means its own, whatever the worker has with that name.
                let own = line != 0 || n.starts_with("iii_");
                if let Some(x) = self.templates.get(n).filter(|_| own).cloned() { return self.call_template(cx, x, a, want, line) }
                if let Some(&i) = self.fn_names.get(n).filter(|_| own) {
                    if self.ide { let (t, d) = self.told_of(i); self.note(line, n, "function", t, d) }
                    let (p, r) = self.sig(i)?;
                    let a = &self.arrange(n, &p, a, line)?[..];
                    if self.sources[i].event {
                        let mut v = vec![];
                        for (k, (x, f)) in a.iter().zip(&p).enumerate() { v.push((k, match x { Some(x) => self.value(cx, x, Some(&f.ty))?, None => E { k: K::None, t: f.ty.clone(), line } })) }
                        let t = Ty::Rec(self.rec_of(&format!("{n} input"), p));
                        return e(K::Op("emit", vec![E { k: K::Int(i as i64), t: Ty::Int, line }, E { k: K::Rec(v), t, line }], None), Ty::Unit);
                    }
                    let mut v = vec![];
                    let mut roots = vec![];
                    for (x, f) in a.iter().zip(&p) {
                        let Some(x) = x else { v.push(E { k: K::None, t: f.ty.clone(), line }); continue };
                        match (&x.k, f.mutable) {
                            (ExK::Mut(x), true) => {
                                let to = self.value(cx, x, None)?;
                                if to.t != f.ty {
                                    return err(line, format!("this is {} where {} is needed\nfix: a `mut` argument has exactly the type of the parameter: use a `let` of that type", self.show(&to.t), self.show(&f.ty)));
                                }
                                if let (K::Index(..), Ty::Bool) = (&to.k, &to.t) {
                                    return err(line, "a Bool of a list is one bit and can not go to a `mut` parameter\nfix: change a `let` and put it back");
                                }
                                let r = changes(cx, &to, line)?;
                                cx.locals[r].elements = true;
                                if roots.contains(&r) {
                                    return err(line, format!("`{}` goes to two `mut` parameters of one call\nfix: make two calls, or give a copy to one of them", cx.locals[r].name));
                                }
                                roots.push(r);
                                v.push(E { t: to.t.clone(), k: K::Mut(Box::new(to)), line });
                            }
                            (_, true) => return err(line, format!("`{n}` changes `{}`\nfix: write `mut` before this argument", f.name)),
                            (ExK::Mut(_), false) => return err(line, format!("`{n}` does not change `{}`\nfix: take the `mut` out", f.name)),
                            _ => v.push(self.value(cx, x, Some(&f.ty))?),
                        }
                    }
                    let t = self.throws_of(i, line)?;
                    return e(K::Call(i, v), if t.is_empty() { r } else { Ty::Fall(Box::new(r), t) });
                }
                if let Some(id) = self.imports.get(n).cloned() {
                    self.space_of(cx, n, line)?;
                    return self.mesh_call(cx, id, a, want, line);
                }
                if let Some(Ty::Own(i, base)) = self.named.get(n).cloned() {
                    count(1, n)?;
                    let v = self.value(cx, &a[0], None)?;
                    let v = self.fit(E { t: v.t.bare().clone(), ..v }, &base)?;
                    return self.named_value(i, v, "rule");
                }
                let hit = self.variant(n, want, line)?;
                if let (None, Some((form, v))) = (hit, self.form_variant(n)) { return self.new_variant(cx, &form, v, a, want, line) }
                if let Some((en, v)) = hit {
                    let defs = self.enums[en].variants[v].fields.clone();
                    count(defs.len(), n)?;
                    let mut out = vec![];
                    for (x, d) in a.iter().zip(&defs) {
                        out.push(self.value(cx, x, Some(&d.ty))?);
                    }
                    return e(K::Variant(v, out), Ty::Enum(en));
                }
                let one = |s: &mut Self, cx: &mut Cx, t: Ty| -> R<Vec<E>> { count(1, n)?; Ok(vec![s.value(cx, &a[0], Some(&t))?]) };
                match n.as_str() {
                    "Some" => {
                        count(1, n)?;
                        let inner = if let Some(Ty::Opt(t)) = want { Some(&**t) } else { None };
                        let v = self.value(cx, &a[0], inner)?;
                        let t = v.t.clone();
                        e(K::Some(Box::new(v)), Ty::Opt(Box::new(t)))
                    }
                    "(any)" => { let t = want.unwrap().clone(); e(K::Op("given", vec![], None), t) }
                    "(draw)" => { let v = one(self, cx, Ty::Int)?; e(K::Op("draw", v, None), Ty::Int) }
                    "(state)" => e(K::Op("state", vec![], None), Ty::Str),
                    "(rewind)" => e(K::Op("rewind", vec![], None), Ty::Unit),
                    "(fail)" => { let v = one(self, cx, Ty::Str)?; e(K::Op("fail", v, None), Ty::Never) }
                    "now" => { count(0, n)?; e(K::Op("now", vec![], None), Ty::Int) }
                    "settle" => {
                        count(0, n)?;
                        if !self.in_test { return err(line, "only a test can wait until the mesh is quiet\nfix: wait for what you need: join the task, or observe the function") }
                        e(K::Op("sleep", vec![E { k: K::Int(i64::MIN), t: Ty::Int, line }], None), Ty::Unit)
                    }
                    // A function of this worker under one more id, which is known only now.
                    "offer" => {
                        let Some(i) = (match a.first().map(|x| &x.k) { Some(ExK::Name(f)) => self.fn_names.get(f).copied(), _ => None }) else { return err(line, "`offer` takes a function of this worker first\nfix: `offer(get, \"${team}::get\", given: { team })`") };
                        let p = self.sig(i)?.0;
                        if p.iter().any(|f| f.mutable) || self.sources[i].event { return err(line, format!("`{}` can not be called from outside\nfix: offer a function that takes values, without `mut`, and that is no event", self.sources[i].name)) }
                        let opt = |t: Ty| Ty::Opt(Box::new(t));
                        let field = |name: &str, ty: Ty| Field { name: name.into(), ty, doc: String::new(), also: None, mutable: false, rest: false, whole: false, default: None };
                        let all = [field("id", Ty::Str), field("given", opt(Ty::Json)), field("about", opt(Ty::Str)), field("metadata", opt(Ty::Json))];
                        let a = self.arrange("offer", &all, &a[1..], line)?;
                        let id = self.value(cx, a[0].as_ref().unwrap(), Some(&Ty::Str))?;
                        let (mut v, mut have) = (vec![], vec![]);
                        match a[1].as_ref().map(|x| &x.k) {
                            None => {}
                            Some(ExK::Rec(None, f)) => for (n, x) in f {
                                let Some(q) = p.iter().find(|q| q.name == *n && !q.whole) else { return err(x.line, format!("`{}` has no parameter `{n}`{}", self.sources[i].name, near(n, p.iter().map(|f| f.name.clone()).collect::<Vec<_>>().iter()))) };
                                v.push((have.len(), self.value(cx, x, Some(&q.ty))?));
                                have.push(q.clone());
                            },
                            _ => return err(line, "`given` is written out here: the names of the parameters that are known, each with its value\nfix: `given: { team }`"),
                        }
                        if let Some(w) = p.iter().find(|f| f.whole && p.len() > 1) {
                            if let Some(f) = p.iter().find(|f| !f.whole && !have.iter().any(|h| h.name == f.name)) { return err(line, format!("`all {}` is all that a caller sends, so nobody says `{}`\nfix: `given: {{ {1} }}`", w.name, f.name)) }
                        }
                        let t = Ty::Rec(self.rec_of(&format!("given {}", have.iter().map(|f| f.name.as_str()).collect::<Vec<_>>().join(" ")), have));
                        let mut all = vec![E { k: K::Int(i as i64), t: Ty::Int, line }, id, E { k: K::Rec(v), t, line }];
                        for (x, t) in a[2..].iter().zip([Ty::Str, Ty::Json]) { all.push(match x { Some(x) => self.value(cx, x, Some(&t))?, None => E { k: K::Str(String::new()), t, line } }) }
                        e(K::Op("offer", all, None), Ty::Unit)
                    }
                    "call" => self.mesh_call(cx, "*".into(), a, want, line),
                    // An observer of a function that is known only now.
                    "observe" => {
                        let opt = |t: Ty| Ty::Opt(Box::new(t));
                        let field = |name: &str, ty: Ty| Field { name: name.into(), ty, doc: String::new(), also: None, mutable: false, rest: false, whole: false, default: None };
                        let all = [field("id", Ty::Str), field("source", Ty::Str), field("to", Ty::Unit), field("args", opt(Ty::Json)), field("when", opt(Ty::Json)), field("namespace", opt(Ty::Str)), field("capture", opt(Ty::List(Box::new(Ty::Str)))), field("metadata", opt(Ty::Json)), field("times", opt(Ty::Int)), field("expires_in", opt(Ty::Int)), field("news", opt(Ty::Unit))];
                        let a = self.arrange("observe", &all, a, line)?;
                        let own = |s: &Self, x: &Option<Ex>| match x.as_ref().map(|x| &x.k) { Some(ExK::Name(f)) => s.fn_names.get(f).copied(), _ => None };
                        let to = own(self, &a[2]);
                        // A function of another worker: its name, or a text that the run knows.
                        let (other, space) = match (&a[2], to) {
                            (_, Some(_)) => (None, String::new()),
                            (Some(x), None) => {
                                let (id, s) = match &x.k {
                                    ExK::Name(n) if self.imports.contains_key(n) => (self.imports[n].clone(), n.as_str()),
                                    ExK::Path(p) if p.len() > 1 && self.mesh.functions.contains_key(&p.join("::")) => (p.join("::"), ""),
                                    ExK::Path(p) => return err(line, format!("nobody has a function `{}`{}", p.join("::"), near(&p.join("::"), self.mesh.functions.keys()))),
                                    _ => (String::new(), ""),
                                };
                                if id.is_empty() { (Some(self.value(cx, x, Some(&Ty::Str))?), String::new()) } else { (Some(E { k: K::Str(id), t: Ty::Str, line }), s.to_string()) }
                            }
                            _ => return err(line, "`to` is a function of this worker, or the id of another one\nfix: `observe(id, source, to: heard)`, with `fn heard(answer: Json) { .. }`"),
                        };
                        let (p, name) = match to { Some(to) => (self.sig(to)?.0, self.sources[to].name.clone()), None => (vec![], String::new()) };
                        let by_name = to.is_none_or(|to| self.sources[to].exported);
                        if !by_name && p.iter().any(|f| matches!(f.ty.bare(), Ty::Stream(_))) { return err(line, format!("`{name}` takes a stream, which comes by its name\nfix: `export fn {name}(..)`, and the names of its parameters are those of what comes")) }
                        if p.len() > 1 && p.iter().any(|f| f.whole) { return err(line, format!("`{name}` takes more than an observer gets\nfix: `fn {name}(all call: Observed)`")) }
                        if p.iter().any(|f| f.mutable) || to.is_some_and(|to| self.sources[to].event) { return err(line, format!("`{name}` can not be called from outside\nfix: observe with a function that takes values, without `mut`, and that is no event")) }
                        if !by_name && p.len() > 2 { return err(line, format!("`{name}` takes more than an observer gets\nfix: `fn {name}(answer: Json)`, `fn {name}(answer: Json, call: Observed)`, or `fn {name}(all call: Observed)` for the failures too")) }
                        let mut news = -1;
                        if a[10].is_some() {
                            let state = self.ty(&TyX::Name("ObserverState".into(), vec![], line))?;
                            let Some(i) = own(self, &a[10]) else { return err(line, "`news` is a function of this worker\nfix: `news: told`, with `fn told(id: String, state: ObserverState) { .. }`") };
                            let q = self.sig(i)?.0;
                            if !matches!(&q[..], [a, b] if a.ty == Ty::Str && b.ty == state && a.name == "id" && b.name == "state") || self.sources[i].exported { return err(line, format!("`{0}` is told of an observer and what became of it\nfix: `fn {0}(id: String, state: ObserverState) {{ .. }}`", self.sources[i].name)) }
                            self.apart.insert(i);
                            news = i as i64;
                        }
                        if let Some(to) = to { self.heard.insert(to); }
                        let mut v = vec![match (to, other) { (Some(to), _) => E { k: K::Int(to as i64), t: Ty::Int, line }, (_, o) => o.unwrap() }, E { k: K::Int(news), t: Ty::Int, line }];
                        for (k, f) in all.iter().enumerate() {
                            if matches!(k, 2 | 10) { continue }
                            v.push(match &a[k] {
                                Some(x) => self.value(cx, x, Some(&f.ty))?,
                                // What the function looks at is what comes along.
                                None if k == 6 => { let all: &[&str] = match &p[..] { [f] if !f.whole && !by_name => &["output"], [] => &["output"], _ => &["input", "output", "caller", "metadata"] }; let l = Ty::List(Box::new(Ty::Str)); E { k: K::Some(Box::new(E { k: K::List(all.iter().map(|s| E { k: K::Str(s.to_string()), t: Ty::Str, line }).collect()), t: l.clone(), line })), t: opt(l), line } }
                                None => E { k: K::None, t: f.ty.clone(), line },
                            });
                        }
                        let held = self.under.take();
                        if !space.is_empty() { self.space_of(cx, &space, line)? }
                        let s = std::mem::replace(&mut self.under, held).map(|u| u[1].clone()).filter(|s| !matches!(s.k, K::None));
                        v.push(s.unwrap_or(E { k: K::Str(String::new()), t: Ty::Str, line }));
                        e(K::Op("observe", v, None), Ty::Unit)
                    }
                    // Whether an event of this worker has an observer.
                    "observed" => {
                        count(1, n)?;
                        let Some(i) = (match &a[0].k { ExK::Name(f) => self.fn_names.get(f).copied().filter(|i| self.sources[*i].event), _ => None }) else { return err(line, "`observed` takes an event of this worker\nfix: `export event paid(..)`, and then `if observed(paid) { .. }`") };
                        let id = self.id_of(i);
                        e(K::Op("extern", vec![E { k: K::Str("observe_any".into()), t: Ty::Str, line }, E { k: K::Str(id), t: Ty::Str, line }], None), Ty::Bool)
                    }
                    "withdraw" => { let v = one(self, cx, Ty::Str)?; e(K::Op("withdraw", v, None), Ty::Bool) }
                    "sleep" => { let v = one(self, cx, Ty::Int)?; e(K::Op("sleep", v, None), Ty::Unit) }
                    "retry" => {
                        count(2, n)?;
                        let times = self.value(cx, &a[0], Some(&Ty::Int))?;
                        let l = self.lambda(cx, &a[1], &[], want.filter(|t| !matches!(t, Ty::Unit | Ty::Never)).cloned())?;
                        self.side_by_side(cx, &l, "`retry` can run this more than once")?;
                        let t = l.ret.clone();
                        e(K::Op("retry", vec![times], Some(l)), t)
                    }
                    "caller" => {
                        count(0, n)?;
                        let t = self.ty(&TyX::Name("Caller".into(), vec![], line))?;
                        e(K::Op("json_read", vec![E { k: K::Op("caller", vec![], None), t: Ty::Json, line }], None), Ty::Opt(Box::new(t)))
                    }
                    "observer" => { count(0, n)?; e(K::Op("observer", vec![], None), Ty::Opt(Box::new(Ty::Str))) }
                    "baggage" => { let v = one(self, cx, Ty::Str)?; e(K::Op("baggage", v, None), Ty::Opt(Box::new(Ty::Str))) }
                    "metadata" => { count(0, n)?; e(K::Op("json_read", vec![E { k: K::Op("metadata", vec![], None), t: Ty::Json, line }], None), Ty::Opt(Box::new(want.and_then(|t| if let Ty::Opt(t) = t { Some((**t).clone()) } else { None }).unwrap_or(Ty::Json)))) }
                    "random" => { count(0, n)?; e(K::Op("random", vec![], None), Ty::Float) }
                    // A file of the worker's folder, which goes into the program as it is at the build.
                    "embed" => {
                        count(1, n)?;
                        let ExK::Text(p) = &a[0].k else { return err(line, "a file goes into the program when it is built, so its name is written here\nfix: `embed(\"page.html\")`") };
                        let [TextX::Lit(name)] = &p[..] else { return err(line, "a file goes into the program when it is built, so its name is written here\nfix: `embed(\"page.html\")`, without a value in the name") };
                        if name.starts_with('/') || name.split('/').any(|p| p == "..") { return err(line, format!("`{name}` is outside of the folder of this worker\nfix: copy it into the folder, and name it from there")) }
                        let b = std::fs::read(self.mesh.home.join(name)).map_err(|e| Fault::at(line, format!("`{name}` can not be read: {e}\nfix: the name starts at the folder of the worker, where `iii.worker.yaml` is")))?;
                        let t = String::from_utf8(b).map_err(|_| Fault::at(line, format!("`{name}` is no text\nfix: read it with `file(..)` while the worker runs")))?;
                        self.embeds.insert(name.clone(), format!("sha256:{:x}", Sha256::digest(&t)));
                        e(K::Str(t), Ty::Str)
                    }
                    "uuid" => { count(0, n)?; e(K::Op("uuid", vec![], None), Ty::Str) }
                    "int" | "u8" | "u32" | "u64" | "float" => {
                        count(1, n)?;
                        let v = self.value(cx, &a[0], None)?;
                        let v = E { t: v.t.bare().clone(), ..v };
                        if !v.t.number() {
                            return err(line, format!("`{n}` takes a number, this is {}\nfix: make a number of it first: `text.int().or(0)`", self.show(&v.t)));
                        }
                        let t = match n.as_str() { "int" => Ty::Int, "u8" => Ty::U8, "u32" => Ty::U32, "u64" => Ty::U64, _ => Ty::Float };
                        e(K::Op("number", vec![v], None), t)
                    }
                    "wrap_add" | "wrap_mul" | "min" | "max" => {
                        count(2, n)?;
                        let mut x = self.value(cx, &a[0], None)?;
                        x.t = x.t.bare().clone();
                        let y = self.value(cx, &a[1], Some(&x.t.clone())).or_else(|f| if matches!(x.k, K::Int(_)) { self.value(cx, &a[1], None) } else { Err(f) })?;
                        let y = E { t: y.t.bare().clone(), ..y };
                        x = self.fit(x, &y.t)?;
                        if !x.t.number() || (n.starts_with("wrap") && x.t == Ty::Float) {
                            return err(line, format!("`{n}` does not work on {}\nfix: give it whole numbers, or a number for `min` and `max`", self.show(&x.t)));
                        }
                        let t = x.t.clone();
                        e(K::Op(match n.as_str() { "wrap_add" => "wrap_add", "wrap_mul" => "wrap_mul", "min" => "min", _ => "max" }, vec![x, y], None), t)
                    }
                    "abs" => { let v = one(self, cx, Ty::Float)?; e(K::Op("abs", v, None), Ty::Float) }
                    "fixed" => { count(2, n)?; let v = self.value(cx, &a[0], Some(&Ty::Float))?; let d = self.value(cx, &a[1], Some(&Ty::Int))?; e(K::Op("fixed", vec![v, d], None), Ty::Str) }
                    "print" => { let v = one(self, cx, Ty::Str)?; e(K::Op("print", v, None), Ty::Unit) }
                    "print_bytes" => { let v = one(self, cx, Ty::List(Box::new(Ty::U8)))?; e(K::Op("print", v, None), Ty::Unit) }
                    "set" if !a.is_empty() => {
                        count(1, n)?;
                        let inner = if let Some(Ty::Map(k, _)) = want { Some(Ty::List(k.clone())) } else { None };
                        let v = self.value(cx, &a[0], inner.as_ref())?;
                        self.done.push(v);
                        let list = Ex { k: ExK::Done(self.done.len() - 1), line };
                        self.method(cx, &list, "set", &[], want, line)
                    }
                    "map" | "set" => {
                        count(0, n)?;
                        let Some(t @ Ty::Map(..)) = want else { return err(line, if n == "set" { "nothing says what the set holds\nfix: `let seen: Set<String> = set()`" } else { "nothing says what the map holds\nfix: `let counts: Map<String, Int> = map()`" }) };
                        e(K::Op("map_new", vec![], None), t.clone())
                    }
                    "sqrt" => { let v = one(self, cx, Ty::Float)?; e(K::Op("sqrt", v, None), Ty::Float) }
                    "list" => {
                        count(2, n)?;
                        let len = self.value(cx, &a[0], Some(&Ty::Int))?;
                        let v = self.value(cx, &a[1], if let Some(Ty::List(t)) = want { Some(t) } else { None })?;
                        let t = Ty::List(Box::new(v.t.clone()));
                        e(K::Op("list", vec![len, v], None), t)
                    }
                    "decimal" => { count(1, n)?; self.value(cx, &a[0], Some(&Ty::Dec)) }
                    "file" | "connect" | "listen" if self.std_fn("", n).is_none() => {
                        let (k, v, u) = match &**n { "file" => ("folder", "notes", "Notes.at(\"a.txt\")"), "connect" => ("tls", "api.example.com:443", "Notes.connect()"), _ => ("port", "8080", "Notes.listen()") };
                        err(line, format!("who allows this worker to run has to see which {k} it uses, so there is no `{n}`\nfix: above the functions `resource Notes = {k}(\"{v}\")`, and here `{u}`"))
                    }
                    "env" if line > 0 && !a.first().is_some_and(|x| matches!(&x.k, ExK::Text(t) if t.iter().all(|t| matches!(t, TextX::Lit(_))))) => err(line, "who allows this worker to run has to see which names of the environment it reads\nfix: write the name here: `env(\"HOME\")`"),
                    _ if (line == 0 || self.raw || !n.ends_with('_')) && self.std_fn("", n).is_some() => { let x = self.std_fn("", n).unwrap(); self.call_template(cx, x, a, want, line) }
                    _ => err(line, format!("there is no function `{n}` here{}", near(n, self.fn_names.keys().chain(self.imports.keys()).chain(self.templates.keys())))),
                }
            }
            ExK::Field(on, m) if matches!(&on.k, ExK::Name(n) if n == "log") && matches!(&**m, "debug" | "info" | "warn" | "error") && cx.find("log").is_none() => {
                if a.is_empty() || a.len() > 2 { return err(line, format!("a log line has a text, and the values that belong to it\nfix: `log.{m}(\"order packed\", {{ id }})`")) }
                let text = self.value(cx, &a[0], Some(&Ty::Str))?;
                let data = match a.get(1) { Some(x) => self.value(cx, x, Some(&Ty::Json))?, None => E { k: K::None, t: Ty::Opt(Box::new(Ty::Json)), line } };
                let level = match &**m { "debug" => 5, "info" => 9, "warn" => 13, _ => 17 };
                e(K::Op("log", vec![E { k: K::Int(level), t: Ty::Int, line }, text, data], None), Ty::Unit)
            }
            ExK::Field(on, m) => {
                if let ExK::Name(n) = &on.k {
                    if let (None, Some(Ty::Own(i, base)), "of") = (cx.find(n), self.named.get(n).cloned(), m.as_str()) {
                        count(1, "of")?;
                        let v = self.value(cx, &a[0], None)?;
                        let v = self.fit(E { t: v.t.bare().clone(), ..v }, &base)?;
                        let v = self.named_value(i, v, "rule_of")?;
                        return if let Ty::Own(..) = v.t { let t = Ty::Opt(Box::new(v.t.clone())); e(K::Some(Box::new(v)), t) } else { Ok(v) };
                    }
                    if let (None, Some(r)) = (cx.find(n), self.resources.iter().position(|r| r.name == *n)) {
                        let t = self.resources[r].ty.clone();
                        let (groups, folder) = (self.resources[r].groups, self.resources[r].folder);
                        // In groups, the group comes before the key.
                        let g = groups as usize;
                        let (n_, rt) = match m.as_str() {
                            "get" => (1 + g, Ty::Opt(Box::new(t.clone()))),
                            "delete" => (1 + g, Ty::Bool),
                            "set" => (2 + g, Ty::Unit),
                            "list" => (g, Ty::List(Box::new(t.clone()))),
                            "keys" if !folder => (g, Ty::List(Box::new(Ty::Str))),
                            "len" if !folder => (g, Ty::Int),
                            "groups" if groups => (0, Ty::List(Box::new(Ty::Str))),
                            _ => return err(line, format!("this resource has no `{m}`\nfix: use {}", if groups { "`get(group, key)`, `set(group, key, value)`, `delete(group, key)`, `list(group)`, `keys(group)`, `len(group)` or `groups()`" } else if folder { "`get`, `set`, `delete` or `list`" } else { "`get`, `set`, `delete`, `list`, `keys` or `len`" })),
                        };
                        count(n_, m)?;
                        let mut v = vec![];
                        for (i, x) in a.iter().enumerate() { v.push(self.value(cx, x, Some(if i == 1 + g { &t } else { &Ty::Str }))?) }
                        let op = ["get", "delete", "set", "list", "keys", "len", "groups"].into_iter().find(|o| o == m).unwrap();
                        return e(K::Res(op, r, v), rt);
                    }
                }
                self.method(cx, on, m, a, want, line)
            }
            _ => err(line, "this can not be called\nfix: write the name of a function before the bracket"),
        }
    }
    fn method(&mut self, cx: &mut Cx, on: &Ex, m: &str, a: &[Ex], want: Option<&Ty>, line: Line) -> R<E> {
        let o = self.value(cx, on, None)?;
        if m == HERE { self.offer_on(&o.t); return err(line, HERE) }
        if self.ide { if let Some(x) = kinds(o.t.bare(), self).iter().find_map(|k| prelude::entry(k, m)) { self.note(line, &format!(".{m}"), "method", format!("fn {}.{}{}", x.on, x.name, x.shape), x.doc.into()) } }
        let whole = o.clone();
        let o = E { t: o.t.bare().clone(), ..o };
        let ot = o.t.clone();
        let n = a.len();
        let e = |k, t| Ok(E { k, t, line });
        // A function of the worker with this name that is for something else, such as its own `get(scope, key)`.
        let other = match self.fn_names.get(m).copied() {
            Some(i) if kinds(&ot, self).iter().any(|k| self.std_fn(k, m).is_some()) => {
                let first = self.sig(i)?.0.first().map(|f| f.ty.clone());
                first.is_none_or(|t| { let (of, on) = (kinds(t.bare(), self), kinds(&ot, self)); !of.is_empty() && !of.iter().any(|k| on.contains(k)) })
            }
            _ => false,
        } || line == 0;
        match (&ot, m) {
            (Ty::Task(t, throws), "join") if n == 0 => {
                let t = if throws.is_empty() { (**t).clone() } else { Ty::Fall(t.clone(), throws.clone()) };
                e(K::Op("task_join", vec![o], None), t)
            }
            (Ty::Stream(_), "close") if n == 0 => e(K::Op("stream_stop", vec![o], None), Ty::Unit),
            (Ty::Str, "int" | "float" | "time") if n == 0 => {
                let (op, t) = match m { "int" => ("text_int", Ty::Int), "float" => ("text_float", Ty::Float), _ => ("text_time", Ty::Int) };
                e(K::Op(op, vec![o], None), Ty::Opt(Box::new(t)))
            }
            (Ty::Json, "bytes") if n == 0 => e(K::Op("len", vec![o], None), Ty::Int),
            (Ty::Json, "depth") if n == 0 => e(K::Op("json_depth", vec![o], None), Ty::Int),
            (Ty::Int, "iso") if n == 0 => e(K::Op("iso", vec![o], None), Ty::Str),
            (Ty::List(t), "map") if n == 1 => {
                // What the place wants says what each element is.
                let each = if let Some(Ty::List(t)) = want { Some((**t).clone()).filter(|t| matches!(t, Ty::Json | Ty::Rec(_) | Ty::Enum(_) | Ty::Opt(_) | Ty::Own(..) | Ty::Float)) } else { None };
                let wanted = each.and_then(|t| { let (n, m, s, r, o) = (cx.locals.len(), self.faults.len(), cx.scopes.len(), cx.ret.len(), cx.loops.len()); let l = self.lambda(cx, &a[0], &[(**match &ot { Ty::List(t) => t, _ => unreachable!() }).clone()], Some(t)).ok(); if l.is_none() { cx.locals.truncate(n); self.faults.truncate(m); cx.scopes.truncate(s); cx.ret.truncate(r); cx.loops.truncate(o) } l });
                let l = match wanted { Some(l) => l, None => self.lambda(cx, &a[0], &[(**t).clone()], None)? };
                let r = Ty::List(Box::new(l.ret.clone()));
                e(K::Op("map", vec![o], Some(l)), r)
            }
            // As `map`, and every element starts before the first one is done. `map` does so by itself where nothing is written.
            (Ty::List(t), "at_once") if n == 1 => {
                let l = self.lambda(cx, &a[0], &[(**t).clone()], None)?;
                self.side_by_side(cx, &l, "`at_once` runs its elements side by side")?;
                let r = Ty::List(Box::new(l.ret.clone()));
                e(K::Op("at_once", vec![o], Some(l)), r)
            }
            (Ty::List(t), "filter" | "any" | "all") if n == 1 => {
                let l = self.lambda(cx, &a[0], &[(**t).clone()], Some(Ty::Bool))?;
                let (op, r) = match m { "filter" => ("filter", ot.clone()), "any" => ("any", Ty::Bool), _ => ("all", Ty::Bool) };
                e(K::Op(op, vec![o], Some(l)), r)
            }
            (Ty::List(t), "fold") if n == 2 => {
                let init = self.value(cx, &a[0], None)?;
                let r = init.t.clone();
                let l = self.lambda(cx, &a[1], &[r.clone(), (**t).clone()], Some(r.clone()))?;
                e(K::Op("fold", vec![o, init], Some(l)), r)
            }
            (Ty::List(t), "push") if n == 1 => {
                changes(cx, &o, line)?;
                let v = self.value(cx, &a[0], Some(t))?;
                e(K::Op("push", vec![o, v], None), Ty::Unit)
            }
            (Ty::Map(k, u), "add") if n == 1 && **u == Ty::Unit => {
                let r = changes(cx, &o, line)?;
                cx.locals[r].elements = true;
                let k = self.value(cx, &a[0], Some(k))?;
                e(K::Op("map_set", vec![o, k, E { k: K::Unit, t: Ty::Unit, line }], None), Ty::Unit)
            }
            (Ty::Map(k, u), "has") if n == 1 && **u == Ty::Unit => {
                let k = self.value(cx, &a[0], Some(k))?;
                e(K::Op("map_has", vec![o, k], None), Ty::Bool)
            }
            (Ty::Map(k, u), "list") if n == 0 && **u == Ty::Unit => e(K::Op("map_keys", vec![o], None), Ty::List(k.clone())),
            (Ty::Map(_, u), "get" | "keys") if **u == Ty::Unit => err(line, format!("{} has no `{m}(..)`\nfix: `has(x)` says whether it is there, and `list()` gives all", self.show(&ot))),
            (Ty::List(_), "cut") if n == 1 => {
                let r = changes(cx, &o, line)?;
                cx.locals[r].elements = true;
                let k = self.value(cx, &a[0], Some(&Ty::Int))?;
                e(K::Op("cut", vec![o, k], None), Ty::Unit)
            }
            (Ty::List(t), "bytes") if n == 0 && *t.bare() == Ty::U8 => e(K::Op("list_bytes", vec![o], None), Ty::Bytes),
            (Ty::Bytes, "slice") if n == 2 => {
                let (p, q) = (self.value(cx, &a[0], Some(&Ty::Int))?, self.value(cx, &a[1], Some(&Ty::Int))?);
                e(K::Op("slice", vec![o, p, q], None), Ty::Bytes)
            }
            (Ty::Bytes, "len") if n == 0 => e(K::Op("len", vec![o], None), Ty::Int),
            (Ty::Str, "matches" | "find_match" | "match_all" | "replace_match" | "split_match") if n == if m == "replace_match" { 2 } else { 1 } => {
                let p = self.value(cx, &a[0], Some(&Ty::Str))?;
                let K::Str(text) = &p.k else { return err(line, format!("`{m}` takes a pattern that is written out, so that iiic can read it\nfix: write it here, `{m}(r\"..\")`, or as a `const`")) };
                let re = crate::re::read(text).map_err(|e| Fault::at(line, e))?;
                if m == "matches" { return e(K::Op("re_is", vec![o, p], None), Ty::Bool) }
                let f = |name: &str, ty: Ty| Field { name: name.into(), ty, doc: String::new(), also: None, mutable: false, rest: false, whole: false, default: None };
                let mut fields = vec![f("text", Ty::Str), f("start", Ty::Int), f("end", Ty::Int)];
                if re.groups.iter().any(|g| g.0.is_none()) { fields.push(f("groups", Ty::List(Box::new(Ty::Opt(Box::new(Ty::Str)))))) }
                for (name, always) in &re.groups {
                    let Some(name) = name else { continue };
                    if fields.iter().any(|f| f.name == *name) { return err(line, format!("a match has its own `{name}`\nfix: give the group another name")) }
                    fields.push(f(name, if *always { Ty::Str } else { Ty::Opt(Box::new(Ty::Str)) }));
                }
                let t = Ty::Rec(self.rec_of("", fields));
                if m == "find_match" { return e(K::Op("re_find", vec![o, p], None), Ty::Opt(Box::new(t))) }
                self.done.push(o.clone());
                let text = Ex { k: ExK::Done(self.done.len() - 1), line };
                let all = E { k: K::Op("re_all", vec![o, p], None), t: Ty::List(Box::new(t)), line };
                if m == "match_all" { return Ok(all) }
                self.done.push(all);
                let all = Ex { k: ExK::Done(self.done.len() - 1), line };
                let mut args = vec![text, all, prelude::ex("m => m.start", line), prelude::ex("m => m.end", line)];
                let to = if m == "split_match" { "split_at_" } else if matches!(a[1].k, ExK::Lambda(..)) { args.push(a[1].clone()); "put_" } else { args.push(a[1].clone()); "put_all_" };
                let x = self.std_fn("String", to).unwrap();
                self.call_template(cx, x, &args, want, line)
            }
            (Ty::Str, "json") if n == 0 => e(K::Op("text_json", vec![o], None), Ty::Opt(Box::new(Ty::Json))),
            (Ty::Json, "misread") if n == 1 => {
                let ExK::Lambda(p, b, _) = &a[0].k else { return err(line, "nothing says as what this is read\nfix: name the type: `body.misread<Order>()`") };
                if !b.is_empty() || p.len() != 1 || p[0].1.is_none() { return err(line, "nothing says as what this is read\nfix: name the type: `body.misread<Order>()`") }
                let t = self.ty(p[0].1.as_ref().unwrap())?;
                e(K::Op("json_misread", vec![o, E { k: K::None, t: Ty::Opt(Box::new(t)), line }], None), Ty::Opt(Box::new(Ty::Str)))
            }
            (Ty::Json, "read") if n == 1 && matches!(&a[0].k, ExK::Lambda(p, b, _) if b.is_empty() && p.len() == 1 && p[0].1.is_some()) => {
                let ExK::Lambda(p, ..) = &a[0].k else { unreachable!() };
                let t = self.ty(p[0].1.as_ref().unwrap())?;
                e(K::Op("json_read", vec![o, E { k: K::None, t: Ty::Opt(Box::new(t.clone())), line }], None), Ty::Opt(Box::new(t)))
            }
            (Ty::Json, "read") if n == 0 => {
                let Some(Ty::Opt(t)) = want else { return err(line, "nothing says as what this is read\nfix: name the type: `body.read<Order>()`") };
                e(K::Op("json_read", vec![o, E { k: K::None, t: Ty::Opt(t.clone()), line }], None), Ty::Opt(t.clone()))
            }
            (Ty::Map(k, v), "set") if n == 2 => {
                let r = changes(cx, &o, line)?;
                cx.locals[r].elements = true;
                let (k, v) = (self.value(cx, &a[0], Some(k))?, self.value(cx, &a[1], Some(v))?);
                e(K::Op("map_set", vec![o, k, v], None), Ty::Unit)
            }
            (Ty::Map(k, _), "delete") if n == 1 => {
                let r = changes(cx, &o, line)?;
                cx.locals[r].elements = true;
                let k = self.value(cx, &a[0], Some(k))?;
                e(K::Op("map_delete", vec![o, k], None), Ty::Bool)
            }
            (Ty::Map(k, v), "get") if n == 1 => {
                let k = self.value(cx, &a[0], Some(k))?;
                e(K::Op("map_get", vec![o, k], None), Ty::Opt(v.clone()))
            }
            (Ty::Map(k, _), "keys") if n == 0 => e(K::Op("map_keys", vec![o], None), Ty::List(k.clone())),
            (Ty::Map(..), "len") if n == 0 => e(K::Op("len", vec![o], None), Ty::Int),
            (Ty::List(t), "sort_by") if n == 1 => {
                let r = changes(cx, &o, line)?;
                cx.locals[r].elements = true;
                let l = self.lambda(cx, &a[0], &[(**t).clone()], None)?;
                let ok = |t: &Ty| { let t = t.bare(); t.number() || matches!(t, Ty::Str | Ty::Bool | Ty::Dec) };
                let fine = match &l.ret { Ty::Rec(r) => self.recs[*r].fields.iter().all(|f| ok(&f.ty)), t => ok(t) };
                if !fine {
                    return err(line, format!("`sort_by` needs a key that has an order, this is {}\nfix: give a number, a String, or a record of them such as `{{ score: x.score, id: x.id }}`", self.show(&l.ret)));
                }
                e(K::Op("sort_by", vec![o], Some(l)), Ty::Unit)
            }
            (Ty::List(t), "contains") if n == 1 && self.same_able(t, &mut vec![]) => {
                let v = self.value(cx, &a[0], Some(t))?;
                e(K::Op("has", vec![o, v], None), Ty::Bool)
            }
            (Ty::List(t), "first") if n == 0 => e(K::Op("first", vec![o], None), Ty::Opt(t.clone())),
            (Ty::List(_), "len") if n == 0 => e(K::Op("len", vec![o], None), Ty::Int),
            (Ty::List(t), "join") if n == 1 && **t == Ty::Str => {
                let v = self.value(cx, &a[0], Some(&Ty::Str))?;
                e(K::Op("join", vec![o, v], None), Ty::Str)
            }
            (Ty::Str, "len") if n == 0 => e(K::Op("len", vec![o], None), Ty::Int),
            (Ty::Str, "lower" | "upper" | "trim") if n == 0 => e(K::Op(match m { "lower" => "lower", "upper" => "upper", _ => "trim" }, vec![o], None), Ty::Str),
            (Ty::Str, "split") if n == 1 => {
                let v = self.value(cx, &a[0], Some(&Ty::Str))?;
                e(K::Op("split", vec![o, v], None), Ty::List(Box::new(Ty::Str)))
            }
            (Ty::Str, "replace") if n == 2 => {
                let (v, w) = (self.value(cx, &a[0], Some(&Ty::Str))?, self.value(cx, &a[1], Some(&Ty::Str))?);
                e(K::Op("replace", vec![o, v, w], None), Ty::Str)
            }
            (Ty::Str, "contains" | "starts_with") if n == 1 => {
                let v = self.value(cx, &a[0], Some(&Ty::Str))?;
                e(K::Op(if m == "contains" { "str_has" } else { "str_starts" }, vec![o, v], None), Ty::Bool)
            }
            (Ty::Str, "slice") if n == 2 => {
                let (p, q) = (self.value(cx, &a[0], Some(&Ty::Int))?, self.value(cx, &a[1], Some(&Ty::Int))?);
                e(K::Op("slice", vec![o, p, q], None), Ty::Str)
            }
            (Ty::Opt(t), "or") if n == 1 => {
                let v = self.value(cx, &a[0], Some(t))?;
                e(K::Op("or", vec![o, v], None), (**t).clone())
            }
            // `x.f(y)` is `f(x, y)`.
            _ if self.fn_names.contains_key(m) && !other || self.templates.contains_key(m) && line != 0 || self.imports.contains_key(m) && !(!a.iter().any(|x| matches!(&x.k, ExK::Rec(Some(n), _) if n == ARGS)) && kinds(&ot, self).iter().any(|k| self.std_fn(k, m).is_some_and(|x| x.params.len() == n + 1))) => {
                let mutable = match (self.fn_names.get(m), self.templates.get(m)) { (Some(i), _) => self.sources[*i].params.first().is_some_and(|p| p.mutable), (_, Some(x)) => x.params.first().is_some_and(|p| p.mutable), _ => false };
                self.done.push(whole);
                let mut first = Ex { k: ExK::Done(self.done.len() - 1), line };
                if mutable { first = Ex { k: ExK::Mut(Box::new(first)), line } }
                let all: Vec<Ex> = std::iter::once(first).chain(a.iter().cloned()).collect();
                self.call(cx, &Ex { k: ExK::Name(m.into()), line }, &all, want, line)
            }
            _ => {
                if let Some(x) = kinds(&ot, self).iter().find_map(|k| self.std_fn(k, m)) {
                    self.done.push(whole);
                    let mut first = Ex { k: ExK::Done(self.done.len() - 1), line };
                    if x.params[0].mutable { first = Ex { k: ExK::Mut(Box::new(first)), line } }
                    let all: Vec<Ex> = std::iter::once(first).chain(a.iter().cloned()).collect();
                    return self.call_template(cx, x, &all, want, line);
                }
                let shown = self.show(&ot);
                if ot.number() && ["int", "float", "u8", "u32", "u64"].contains(&m) { return err(line, format!("{shown} has no `{m}(..)`\nfix: write `{m}(..)` around it")) }
                let names: Vec<String> = kinds(&ot, self).iter().flat_map(|k| prelude::names(k).map(|e| e.name.to_string()).collect::<Vec<_>>()).chain(matches!(ot, Ty::Task(..)).then(|| "join".into())).chain(matches!(ot, Ty::Stream(..)).then(|| "close".into())).collect();
                if names.is_empty() { return err(line, format!("{shown} has no `{m}(..)`\nfix: {}", self.has(&ot))) }
                if let Some(e) = kinds(&ot, self).iter().find_map(|k| prelude::entry(k, m)) { return err(line, format!("{shown} has no `{m}` with {n} value{}\nfix: it is `{m}{}`, where the first is what stands before the point", if n == 1 { "" } else { "s" }, e.shape)) }
                err(line, format!("{shown} has no `{m}(..)`{}", near(m, names.iter())))
            }
        }
    }

    // ── `?>`
    /// `value ?> { Object(fields) => .., List(items) => .., Text(s) => .., Int(n) => .., Float(x) => .., Bool(b) => .., Null => .. }`
    fn json_kinds(&mut self) -> usize {
        if let Some(i) = self.kinds { return i }
        let v = |n: &str, t: Option<Ty>| Variant { says: None, name: n.into(), wire: n.into(), code: snake(n), named: false, fields: t.into_iter().map(|ty| Field { name: "0".into(), ty, doc: String::new(), also: None, mutable: false, rest: false, whole: false, default: None }).collect() };
        let j = || Box::new(Ty::Json);
        self.enums.push(EnumDef { name: "(Json)".into(), tag: None, foreign: true, variants: vec![
            v("Null", None), v("Bool", Some(Ty::Bool)), v("Int", Some(Ty::Int)), v("Float", Some(Ty::Float)), v("Text", Some(Ty::Str)), v("List", Some(Ty::List(j()))), v("Object", Some(Ty::Map(Box::new(Ty::Str), j()))),
        ] });
        self.kinds = Some(self.enums.len() - 1);
        self.enums.len() - 1
    }
    fn matches(&mut self, cx: &mut Cx, a: &Ex, arms: &[Arm], want: Option<&Ty>, line: Line, wanted: bool) -> R<E> {
        let mut s = self.ex(cx, a, None)?;
        let (mut whole, mut inner) = (None, None);
        // Without errors of its own a function can still end with the failure of a call in it.
        if matches!(s.k, K::Call(..)) && !matches!(s.t, Ty::Fall(..)) && arms.iter().any(|a| matches!(&a.pat, Pat::Variant(n, _) if n == "Err")) && !matches!(&s.t, Ty::Enum(i) if self.enums[*i].variants.iter().any(|v| v.name == "Err")) {
            s.t = Ty::Fall(Box::new(s.t), vec![]);
        }
        if s.t == Ty::Json && arms.iter().any(|a| matches!(a.pat, Pat::Variant(..))) {
            let i = self.json_kinds();
            let deep = arms.iter().any(|a| matches!(&a.pat, Pat::Variant(n, v) if matches!(&**n, "Object" | "List" | "Text") && v.iter().any(|p| !matches!(p, Pat::Any))));
            let mut v = vec![s, E { k: K::Int(deep as i64), t: Ty::Int, line }];
            // `other => ..` is the value itself, and not what it is one of.
            if arms.iter().any(|a| matches!(a.pat, Pat::Bind(_))) {
                cx.locals.push(Local { name: "(whole)".into(), ty: Ty::Json, mutable: false, elements: false });
                whole = Some(cx.locals.len() - 1);
                v.push(E { k: K::Int(cx.locals.len() as i64 - 1), t: Ty::Int, line });
            }
            s = E { k: K::Op("json_kind", v, None), t: Ty::Enum(i), line };
        } else if matches!(&s.t, Ty::Opt(t) if **t == Ty::Json) && arms.iter().any(|a| matches!(&a.pat, Pat::Variant(_, v) if matches!(v[..], [Pat::Variant(..)]))) {
            // `Some(Object(fields))`
            let t = Ty::Opt(Box::new(Ty::Enum(self.json_kinds())));
            let mut v = vec![s, E { k: K::Int(1), t: Ty::Int, line }];
            // `Some(v) => ..` is the Json itself as well, and so is `other => ..`.
            if arms.iter().any(|a| matches!(&a.pat, Pat::Bind(_)) || matches!(&a.pat, Pat::Variant(_, v) if matches!(v[..], [Pat::Bind(_)]))) {
                for (n, ty) in [("(whole)", Ty::Opt(Box::new(Ty::Json))), ("(inner)", Ty::Json)] {
                    cx.locals.push(Local { name: n.into(), ty, mutable: false, elements: false });
                    v.push(E { k: K::Int(cx.locals.len() as i64 - 1), t: Ty::Int, line });
                }
                whole = Some(cx.locals.len() - 2);
                inner = Some(cx.locals.len() - 1);
            }
            s = E { k: K::Op("json_kind", v, None), t, line };
        }
        let mut out: Vec<MArm> = vec![];
        let mut t: Option<Ty> = want.cloned();
        let (mut some, mut none) = (false, None);
        // What an arm takes for sure, when nothing in it can say no.
        fn takes(p: &Pat) -> Option<String> {
            match p {
                Pat::Any | Pat::Bind(_) => Some("_".into()),
                Pat::Int(n) => Some(n.to_string()),
                Pat::Bool(b) => Some(b.to_string()),
                Pat::Text(t) => Some(format!("{t:?}")),
                Pat::Variant(n, v) => v.iter().all(|p| matches!(p, Pat::Any | Pat::Bind(_))).then(|| n.clone()),
                Pat::Fields(n, v) => v.iter().all(|(_, p)| matches!(p, Pat::Any | Pat::Bind(_))).then(|| n.clone()),
            }
        }
        let mut taken: Vec<String> = vec![];
        for a in arms {
            if taken.iter().any(|t| t == "_") { return err(a.line, "the arm above takes everything, so this never runs\nfix: put it above, or take it out") }
            let Some(t) = takes(&a.pat) else { continue };
            if taken.contains(&t) { return err(a.line, format!("an arm above takes each {t}, so this never runs\nfix: take it out")) }
            if a.guard.is_none() { taken.push(t) }
        }
        for arm in arms {
            cx.scopes.push(vec![]);
            let pat = match (&arm.pat, whole) {
                (Pat::Bind(n), Some(w)) => { cx.scopes.last_mut().unwrap().push((n.clone(), w)); P::Any }
                (Pat::Variant(some, v), _) if inner.is_some() && some == "Some" && matches!(v[..], [Pat::Bind(_)]) => {
                    let Pat::Bind(n) = &v[0] else { unreachable!() };
                    cx.scopes.last_mut().unwrap().push((n.clone(), inner.unwrap()));
                    P::Some(Box::new(P::Any))
                }
                _ => self.pat(cx, &arm.pat, &s.t, arm.line)?,
            };
            let guard = arm.guard.as_ref().map(|g| self.value(cx, g, Some(&Ty::Bool))).transpose()?;
            let (body, value) = if let Some((before, x)) = if arm.value || wanted { crate::parse::last_value(&arm.body) } else { None } {
                let mut body = vec![];
                for s in before { body.push(self.st(cx, s)?) }
                if diverges(&body) { return err(x.line, "nothing gets here: the line before leaves the block\nfix: take this out, or put it before the line that leaves") }
                let x = &x;
                // `None` and `[]` say nothing of their type: another arm does.
                let v = self.value(cx, x, t.as_ref().filter(|t| **t != Ty::Unit && !generic::open(t)))?;
                if v.t != Ty::Never && v.t != Ty::Unit {
                    if t.as_ref().is_none_or(generic::open) { t = Some(v.t.clone()) }
                    some = true;
                } else if v.t == Ty::Unit {
                    none = Some(arm.line);
                }
                (body, Some(v))
            } else {
                let b = self.block(cx, &arm.body)?;
                if !diverges(&b) {
                    none = Some(arm.line);
                }
                (b, None)
            };
            cx.scopes.pop();
            out.push(MArm { pat, guard, body, value });
        }
        if let (true, Some(l)) = (some, none) {
            return err(l, "the other arms give a value and this one does not\nfix: write `=> value` here too, or leave with `return` or `throw`");
        }
        if let Some(t) = t.as_ref().filter(|t| some && !generic::open(t)) {
            for a in &mut out { if let Some(v) = a.value.take() { a.value = Some(if v.t != Ty::Never && generic::open(&v.t) { self.fit(v, t)? } else { v }) } }
        }
        let pats: Vec<&P> = out.iter().filter(|a| a.guard.is_none()).map(|a| &a.pat).collect();
        if let Some(m) = self.missing(&s.t, &pats) {
            return err(line, format!("nothing matches {m}\nfix: add `{m} => ..`"));
        }
        let t = if some { t.unwrap() } else if none.is_some() { Ty::Unit } else { Ty::Never };
        Ok(E { k: K::Match(Box::new(s), out), t, line })
    }
    fn pat(&mut self, cx: &mut Cx, p: &Pat, t: &Ty, line: Line) -> R<P> {
        let wrong = |s: &Self| err(line, format!("this pattern does not fit {}\nfix: {}", s.show(t), s.patterns(t)));
        Ok(match (p, if matches!(p, Pat::Bind(_)) { t } else { t.bare() }) {
            (Pat::Any, _) => P::Any,
            (Pat::Bind(_), Ty::Fall(..)) => return err(line, "this can fail\nfix: match it with `Ok(v)` and `Err(e)`"),
            (Pat::Bind(n), _) => P::Bind(cx.bind(n, t.clone(), false)),
            (Pat::Int(n), t) if t.whole() => P::Int(*n),
            (Pat::Bool(b), Ty::Bool) => P::Bool(*b),
            (Pat::Text(s), Ty::Str) => P::Str(s.clone()),
            (Pat::Variant(n, a), Ty::Opt(t)) => match (n.as_str(), &a[..]) {
                ("Some", [p]) => P::Some(Box::new(self.pat(cx, p, t, line)?)),
                ("None", []) => P::None,
                _ => return wrong(self),
            },
            (Pat::Variant(n, a), Ty::Fall(t, throws)) => match (n.as_str(), &a[..]) {
                ("Ok", []) => P::Ok(Box::new(P::Any)),
                ("Ok", [p]) => P::Ok(Box::new(self.pat(cx, p, t, line)?)),
                ("Err", [Pat::Any]) => P::Failure(None),
                ("Err", [Pat::Bind(b)]) => {
                    let v = cx.bind(b, Ty::Rec(self.failure), false);
                    cx.failures.push((v, throws.clone()));
                    P::Failure(Some(v))
                }
                ("Err", [q @ (Pat::Variant(v, _) | Pat::Fields(v, _))]) => {
                    let Some(en) = throws.iter().find(|e| self.enums[e.0].variants.iter().any(|w| w.name == *v)) else {
                        let names: Vec<String> = throws.iter().flat_map(|(e, t)| t.iter().map(|t| self.enums[*e].variants[*t].name.clone())).collect();
                        return err(line, format!("this call does not throw `{v}`\nfix: {}", if names.is_empty() { "take this arm out: it says that it throws nothing; `Err(e)` matches the errors of the mesh".into() } else { format!("match one of {}", names.join(", ")) }));
                    };
                    P::Err(Box::new(self.pat(cx, q, &Ty::Enum(en.0), line)?))
                }
                _ => return wrong(self),
            },
            (Pat::Variant(n, a), Ty::Enum(i)) => {
                let Some(v) = self.enums[*i].variants.iter().position(|w| w.name == *n) else {
                    return err(line, format!("{} has no variant `{n}`{}", self.show(t), near(n, self.enums[*i].variants.iter().map(|v| &v.name))));
                };
                let f = self.enums[*i].variants[v].fields.clone();
                if a.len() != f.len() && !a.is_empty() {
                    return err(line, format!("`{n}` has another shape\nfix: write `{}`", self.shape(*i, v)));
                }
                let mut out = vec![];
                for (k, (p, f)) in a.iter().zip(&f).enumerate() {
                    out.push((k, self.pat(cx, p, &f.ty, line)?));
                }
                P::Variant(*i, v, out)
            }
            (Pat::Fields(n, names), Ty::Enum(i)) => {
                let Some(v) = self.enums[*i].variants.iter().position(|w| w.name == *n) else { return wrong(self) };
                let f = self.enums[*i].variants[v].fields.clone();
                let mut out = vec![];
                for (m, p) in names {
                    let Some(k) = f.iter().position(|f| f.name == *m) else { return err(line, format!("`{n}` has no field `{m}`{}", near(m, f.iter().map(|f| &f.name)))) };
                    out.push((k, self.pat(cx, p, &f[k].ty, line)?));
                }
                P::Variant(*i, v, out)
            }
            (Pat::Fields(n, names), Ty::Rec(i)) if matches!(self.named.get(n).map(|t| t.bare()), Some(Ty::Rec(j)) if j == i) || self.recs[*i].name == *n => {
                let f = self.recs[*i].fields.clone();
                let mut out = vec![];
                for (m, p) in names {
                    let Some(k) = f.iter().position(|f| f.name == *m) else { return err(line, format!("`{n}` has no field `{m}`{}", near(m, f.iter().map(|f| &f.name)))) };
                    out.push((k, self.pat(cx, p, &f[k].ty, line)?));
                }
                P::Record(*i, out)
            }
            _ => return wrong(self),
        })
    }
    /// A value that no pattern takes, as a pattern.
    fn missing(&self, t: &Ty, p: &[&P]) -> Option<String> {
        if p.iter().any(|p| matches!(p, P::Any | P::Bind(_))) {
            return None;
        }
        match t {
            Ty::Fall(t, throws) => {
                let ok: Vec<&P> = p.iter().filter_map(|p| if let P::Ok(q) = p { Some(&**q) } else { None }).collect();
                if let Some(m) = self.missing(t, &ok) {
                    return Some(format!("Ok({m})"));
                }
                if p.iter().any(|p| matches!(p, P::Failure(_))) {
                    return None;
                }
                if throws.is_empty() {
                    return Some("Err(_)".into());
                }
                let errs: Vec<&P> = p.iter().filter_map(|p| if let P::Err(q) = p { Some(&**q) } else { None }).collect();
                throws.iter().find_map(|(e, tags)| self.missing_tags(*e, tags, &errs)).map(|m| format!("Err({m})"))
            }
            _ => self.gap(&[t.clone()], p.iter().map(|p| vec![Some(*p)]).collect()).map(|m| m[0].clone()),
        }
    }
    /// Values, one of each type, that no row takes. A place of a row without a pattern takes each value.
    fn gap(&self, t: &[Ty], rows: Vec<Vec<Option<&P>>>) -> Option<Vec<String>> {
        let Some((first, rest)) = t.split_first() else { return rows.is_empty().then(Vec::new) };
        let any = |p: &Option<&P>| matches!(p, None | Some(P::Any | P::Bind(_)));
        // What is left of the rows when the first value is made this way, from `n` others.
        let made = |n: usize, take: &dyn Fn(&P) -> Option<Vec<Option<&P>>>| -> Vec<Vec<Option<&P>>> {
            rows.iter().filter_map(|r| { let mut v = if any(&r[0]) { vec![None; n] } else { take(r[0].unwrap())? }; v.extend(&r[1..]); Some(v) }).collect()
        };
        let named = |name: String, mut m: Vec<String>| { let mut v = vec![name]; v.append(&mut m); v };
        if !rows.iter().all(|r| any(&r[0])) {
            match first {
                Ty::Bool => return [true, false].iter().find_map(|b| self.gap(rest, made(0, &|p| matches!(p, P::Bool(c) if c == b).then(Vec::new))).map(|m| named(b.to_string(), m))),
                Ty::Opt(t) => {
                    if let Some(m) = self.gap(rest, made(0, &|p| matches!(p, P::None).then(Vec::new))) { return Some(named("None".into(), m)) }
                    let all: Vec<Ty> = std::iter::once((**t).clone()).chain(rest.iter().cloned()).collect();
                    return self.gap(&all, rows.iter().filter_map(|r| { let mut v = vec![match r[0] { Some(P::Some(q)) => Some(&**q), p if any(&p) => None, _ => return None }]; v.extend(&r[1..]); Some(v) }).collect()).map(|mut m| { let x = m.remove(0); named(format!("Some({x})"), m) });
                }
                Ty::Enum(e) => return (0..self.enums[*e].variants.len()).find_map(|v| self.gap_of(*e, v, rest, &rows)),
                Ty::Rec(i) => {
                    let (r, n) = (&self.recs[*i], self.recs[*i].fields.len());
                    let all: Vec<Ty> = r.fields.iter().map(|f| f.ty.clone()).chain(rest.iter().cloned()).collect();
                    let left = made(n, &|p| { let P::Record(_, f) = p else { return None }; let mut w = vec![None; n]; for (k, p) in f { w[*k] = Some(p) } Some(w) });
                    return self.gap(&all, left).map(|mut m| {
                        let rest = m.split_off(n);
                        let f: Vec<String> = r.fields.iter().zip(&m).filter(|(_, m)| *m != "_").map(|(f, m)| format!("{}: {m}", f.name)).collect();
                        named(if f.is_empty() { "_".into() } else { format!("{} {{ {} }}", r.name, f.join(", ")) }, rest)
                    });
                }
                _ => {}
            }
        }
        // Of numbers and texts there is always one more.
        self.gap(rest, rows.into_iter().filter(|r| any(&r[0])).map(|r| r[1..].to_vec()).collect()).map(|m| named("_".into(), m))
    }
    fn gap_of(&self, e: usize, tag: usize, rest: &[Ty], rows: &[Vec<Option<&P>>]) -> Option<Vec<String>> {
        let v = &self.enums[e].variants[tag];
        let n = v.fields.len();
        let all: Vec<Ty> = v.fields.iter().map(|f| f.ty.clone()).chain(rest.iter().cloned()).collect();
        let left = rows.iter().filter_map(|r| {
            let mut w: Vec<Option<&P>> = vec![None; n];
            match r[0] { None | Some(P::Any | P::Bind(_)) => {} Some(P::Variant(_, t, f)) if *t == tag => for (k, p) in f { w[*k] = Some(p) }, _ => return None }
            w.extend(&r[1..]);
            Some(w)
        }).collect();
        self.gap(&all, left).map(|mut m| {
            let rest = m.split_off(n);
            let shown = if n == 0 { v.name.clone() } else if v.named {
                let f: Vec<String> = v.fields.iter().zip(&m).filter(|(_, m)| *m != "_").map(|(f, m)| format!("{}: {m}", f.name)).collect();
                if f.is_empty() { format!("{} {{ }}", v.name) } else { format!("{} {{ {} }}", v.name, f.join(", ")) }
            } else { format!("{}({})", v.name, m.join(", ")) };
            std::iter::once(shown).chain(rest).collect()
        })
    }
    fn missing_tags(&self, e: usize, tags: &[usize], p: &[&P]) -> Option<String> {
        let rows: Vec<Vec<Option<&P>>> = p.iter().filter(|p| !matches!(p, P::Variant(i, ..) if *i != e)).map(|p| vec![Some(*p)]).collect();
        tags.iter().find_map(|&t| self.gap_of(e, t, &[], &rows)).map(|m| m[0].clone())
    }
}

/// The variable that changes when this place does.
fn changes(cx: &mut Cx, to: &E, line: Line) -> R<usize> {
    let (mut root, mut index) = (to, false);
    let v = loop {
        match &root.k {
            K::Var(v) => break *v,
            K::Field(e, _) => root = e,
            K::Index(e, _) => {
                index = true;
                root = e
            }
            _ => return err(line, "only a `let`, its fields and its elements can change\nfix: name it first, `let x = ..`, and change `x`"),
        }
    };
    if !cx.locals[v].mutable {
        let n = &cx.locals[v].name;
        return err(line, format!("`{n}` does not change\nfix: write `let {n}` where it starts, or `mut {n}` if it is a parameter"));
    }
    cx.locals[v].elements |= index;
    Ok(v)
}
impl Cx {
    fn bind(&mut self, name: &str, ty: Ty, mutable: bool) -> usize {
        self.locals.push(Local { name: name.into(), ty, mutable, elements: false });
        self.scopes.last_mut().unwrap().push((name.into(), self.locals.len() - 1));
        self.locals.len() - 1
    }
    fn find(&self, n: &str) -> Option<usize> {
        self.scopes.iter().rev().flat_map(|s| s.iter().rev()).find(|s| s.0 == n).map(|s| s.1)
    }
}
pub fn diverges(b: &[S]) -> bool {
    match b.last() {
        Some(S::Ret(_) | S::Throw(..) | S::Break | S::Continue) => true,
        Some(S::If(_, a, b)) => diverges(a) && diverges(b),
        Some(S::Ex(e)) => e.t == Ty::Never,
        Some(S::While(E { k: K::Bool(true), .. }, b)) => !has_break(b),
        _ => false,
    }
}
/// `x = y ?> { None => break }`
fn breaks(e: &E) -> bool {
    let mut found = false;
    crate::fx::walk(e, &mut |_| {}, &mut |s| found |= matches!(s, S::Break));
    found
}
fn has_break(b: &[S]) -> bool {
    b.iter().any(|s| match s {
        S::Break => true,
        S::If(c, a, b) => breaks(c) || has_break(a) || has_break(b),
        S::Ex(E { k: K::Match(e, arms), .. }) => breaks(e) || arms.iter().any(|a| has_break(&a.body)),
        S::Let(_, e) | S::Ret(e) | S::Throw(_, e) | S::Ex(e) => breaks(e),
        S::Assign(a, b) => breaks(a) || breaks(b),
        _ => false,
    })
}
/// `a && b && c`, one by one.
fn ands(x: Ex) -> Vec<Ex> {
    match x.k { ExK::Bin("&&", a, b) => { let mut v = ands(*a); v.extend(ands(*b)); v } _ => vec![x] }
}
/// A `return` with a value is somewhere in it.
fn answers(b: &[St]) -> bool {
    fn ex(x: &Ex) -> bool { match &x.k { ExK::Match(_, arms) => arms.iter().any(|a| !a.value && answers(&a.body)), _ => false } }
    b.iter().any(|s| match &s.k { StK::Return(Some(_)) => true, StK::If { then, other, .. } => answers(then) || answers(other), StK::For { body, .. } | StK::While { body, .. } => answers(body), StK::Ex(x) => ex(x), _ => false })
}
fn constant(x: &Ex) -> R<serde_json::Value> {
    use serde_json::Value as V;
    Ok(match &x.k {
        ExK::Int(n) => V::from(*n),
        ExK::Float(n) => V::from(*n),
        ExK::Bool(b) => V::from(*b),
        ExK::Text(p) => match &p[..] {
            [TextX::Lit(s)] => V::from(s.clone()),
            _ => return err(x.line, "an observation at the top of a file has plain values\nfix: write a text, a number, `true` or `false` here"),
        },
        ExK::Rec(None, f) => V::Object(f.iter().map(|(n, x)| Ok((n.clone(), constant(x)?))).collect::<R<_>>()?),
        ExK::List(v) => V::Array(v.iter().map(constant).collect::<R<_>>()?),
        _ => return err(x.line, "an observation at the top of a file has plain values\nfix: write a text, a number, `true` or `false` here"),
    })
}

fn plain_block(b: &mut [S]) {
    for s in b {
        match s {
            S::Let(_, e) | S::Ret(e) | S::Throw(_, e) | S::Ex(e) => plain_ex(e),
            S::Open(_, e, close) => { plain_ex(e); plain_ex(close) }
            S::Assign(a, b) => { plain_ex(a); plain_ex(b) }
            S::If(c, a, b) => { plain_ex(c); plain_block(a); plain_block(b) }
            S::For(_, e, b) | S::While(e, b) => { plain_ex(e); plain_block(b) }
            S::Break | S::Continue => {}
        }
    }
}
fn plain_ex(e: &mut E) {
    // Any value of a type is one that its rule allows.
    if !matches!(e.k, K::Op("given", ..)) { e.t = e.t.plain() }
    match &mut e.k {
        K::Some(a) | K::Field(a, _) | K::Not(a) | K::Neg(a) | K::Mut(a) | K::Try(a) => plain_ex(a),
        K::Concat(v) | K::Variant(_, v) | K::List(v) | K::Call(_, v) | K::Res(_, _, v) => v.iter_mut().for_each(plain_ex),
        K::Rec(v) => v.iter_mut().for_each(|x| plain_ex(&mut x.1)),
        K::Index(a, b) | K::Bin(_, a, b) | K::Range(a, b) => { plain_ex(a); plain_ex(b) }
        K::Mesh(_, _, a) => if let Some(a) = a { plain_ex(a) },
        K::Match(a, arms) => {
            plain_ex(a);
            for m in arms {
                if let Some(g) = &mut m.guard { plain_ex(g) }
                plain_block(&mut m.body);
                if let Some(v) = &mut m.value { plain_ex(v) }
            }
        }
        // The type that JSON is read as keeps its rules.
        K::Op("json_read" | "json_misread", v, _) => plain_ex(&mut v[0]),
        K::Op(_, v, l) => {
            v.iter_mut().for_each(plain_ex);
            if let Some(l) = l { l.ret = l.ret.plain(); plain_block(&mut l.body) }
        }
        _ => {}
    }
}

/// The name of a variant of which only the text on the wire is known: `rate_limited` is `RateLimited`.
pub fn variant_name(wire: &str) -> String {
    let c: String = wire.split(|c: char| !c.is_ascii_alphanumeric()).filter(|p| !p.is_empty()).map(|p| p[..1].to_uppercase() + &p[1..]).collect();
    if c.starts_with(|c: char| c.is_ascii_digit()) { format!("V{c}") } else { c }
}
