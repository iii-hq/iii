//! What the author wrote.
pub type Line = u32;
pub const ARGS: &str = "(args)";
/// In a record: `..user`, the fields that are not there come from it.
pub const REST: &str = "(..)";

#[derive(Clone, Debug)]
pub enum TyX {
    Name(String, Vec<TyX>, Line),
    List(Box<TyX>),
    Rec(Vec<FieldX>),
    /// `User & { level: Int }`: the fields of all of them.
    And(Vec<TyX>, Line),
    /// `(T, Int) => U`: a function, that a parameter of another function takes.
    Fn(Vec<TyX>, Box<TyX>, Line),
}
#[derive(Clone, Debug)]
pub struct FieldX {
    pub name: String,
    pub ty: TyX,
    pub doc: String,
    /// `value: Json also "data"`: its name of before, which is still understood.
    pub also: Option<String>,
    /// `mut x: T`: what the function does to it, the caller sees.
    pub mutable: bool,
    /// `{ a: Int, .. }`: the last one that is known. Others can come, and are left out.
    pub rest: bool,
    /// `all x: T`: the only parameter, which is the whole of what comes in.
    pub whole: bool,
    /// `count: Int = 1` in a type: what it is when nobody says it.
    pub default: Option<Ex>,
}
#[derive(Clone, Debug)]
pub enum Shape {
    Unit,
    Tuple(Vec<TyX>),
    Rec(Vec<FieldX>),
}
#[derive(Clone, Debug)]
pub struct VariantX {
    pub name: String,
    /// What it is called outside: `Created "state:created"`.
    pub wire: Option<String>,
    /// `says ".."`: what it tells a person, with its fields.
    pub says: Option<Ex>,
    pub shape: Shape,
}

#[derive(Clone, Debug)]
pub struct Limit {
    pub at_most: bool,
    /// `read`, or `read Stock`.
    pub items: Vec<(String, Option<String>)>,
    pub line: Line,
}
/// `<T, K: Key>`: what stands for a type, and what it has to be able to do.
pub type Vars = Vec<(String, Option<String>)>;
#[derive(Clone, Debug)]
pub struct FnX {
    pub name: String,
    pub vars: Vars,
    /// `fn compare_and_set as "compare-and-set"`: its name in the mesh.
    pub wire: Option<String>,
    /// An `event`: whoever calls it goes on at once, and only who observes it hears of it.
    pub event: bool,
    pub exported: bool,
    pub params: Vec<FieldX>,
    pub ret: Option<TyX>,
    pub description: Option<String>,
    /// `metadata { title: ".." }`: what the registry and the console show.
    pub meta: Option<serde_json::Value>,
    pub throws: Option<Vec<String>>,
    pub limit: Option<Limit>,
    pub execution: Vec<String>,
    /// It has a `yield`.
    pub yields: bool,
    pub body: Vec<St>,
    pub line: Line,
}
/// Where a place is: in the program, in the environment or in the settings.
#[derive(Clone, Debug)]
pub enum From { Here(String), Env(String, Option<String>), Setting(String, Option<String>) }
#[derive(Clone, Debug)]
pub enum Item {
    /// `space`: the namespace of the workers that it means.
    Import { names: Vec<(String, String)>, from: String, space: Option<String>, line: Line },
    /// `type Quantity = Int where it > 0`: the rule says what a value of it is.
    Type { name: String, vars: Vars, ty: TyX, rule: Option<Ex>, line: Line },
    /// `by "type"`: the name of the variant is a field among the others.
    Enum { name: String, vars: Vars, tag: Option<String>, variants: Vec<VariantX>, line: Line },
    /// `export type`: others can import it, also when no function takes or gives it.
    Told { name: String, line: Line },
    /// `aside`: for the worker itself, such as a clock, and no law speaks of it.
    Resource { name: String, kind: String, ty: TyX, env: Option<String>, place: Option<String>, aside: bool, line: Line },
    /// `resource Notes = folder("notes")`, `tls(env "API", "api.example.com:443")`, `port(setting "listen", "8080")`.
    Place { name: String, kind: String, reads: bool, from: From, line: Line },
    Fn(FnX),
    Const { name: String, value: Ex },
    Observe { source: Ex, targets: Vec<Target>, line: Line },
    /// What an observer of this event can ask for, and which calls it then gets: `for (only: String?) if only.or(name) == name`.
    Seek { event: String, args: Vec<FieldX>, defaults: Vec<St>, rule: Option<Ex>, line: Line },
    /// Its name is in the description of the function.
    Test(FnX),
}

#[derive(Clone, Debug)]
pub struct St {
    pub k: StK,
    pub line: Line,
}
#[derive(Clone, Debug)]
pub enum StK {
    /// `using vm = create() then stop(vm.id)`: the lambda without parameters runs when the function ends.
    Using { name: String, value: Ex, close: Ex },
    Bind { name: String, mutable: bool, ty: Option<TyX>, value: Ex },
    Assign { to: Ex, value: Ex },
    If { cond: Ex, then: Vec<St>, other: Vec<St> },
    For { name: String, over: Ex, body: Vec<St> },
    While { cond: Ex, body: Vec<St> },
    Return(Option<Ex>),
    Throw(Ex),
    /// `expect a == b`, `expect f(x) throws Variant`
    Expect(Ex, Option<Pat>),
    Break,
    Continue,
    Ex(Ex),
}

/// What runs after a call: `(order, call) if order.total > 500 => { .. }`, or `Err(e) => ..` for the calls that failed.
#[derive(Clone, Debug)]
pub struct Target {
    pub what: Ex,
    pub fails: bool,
    pub guard: Option<Ex>,
}
#[derive(Clone, Debug)]
pub struct Ex {
    pub k: ExK,
    pub line: Line,
}
#[derive(Clone, Debug)]
pub enum ExK {
    Int(i64),
    Float(f64),
    Bool(bool),
    Text(Vec<TextX>),
    Name(String),
    Path(Vec<String>),
    /// With the name [`ARGS`]: the arguments of a call that have a name.
    Rec(Option<String>, Vec<(String, Ex)>),
    List(Vec<Ex>),
    Field(Box<Ex>, String),
    Index(Box<Ex>, Box<Ex>),
    Call(Box<Ex>, Vec<Ex>),
    Lambda(Vec<(String, Option<TyX>)>, Vec<St>, bool),
    Bin(&'static str, Box<Ex>, Box<Ex>),
    Mut(Box<Ex>),
    Not(Box<Ex>),
    Neg(Box<Ex>),
    Try(Box<Ex>),
    /// A lambda without parameters, that runs beside the rest.
    Spawn(Box<Ex>),
    /// `source ~> observers`: of one call, or of a function for as long as the function around it runs.
    Watch(Box<Ex>, Vec<Ex>),
    /// `with stock::get = (sku) => ..`: until the test ends, this answers every call of that function.
    With(Box<Ex>, Box<Ex>),
    /// `charge(x) with { metadata: .., namespace: .., queue: .., timeout: .., wait: false }`
    Under(Box<Ex>, Vec<(String, Ex)>),
    /// One more element of the stream that this function gives.
    Yield(Box<Ex>),
    Pipe(Box<Ex>, Box<Ex>),
    Match(Box<Ex>, Vec<Arm>),
    Range(Box<Ex>, Box<Ex>),
    /// What is checked already: `x.f(y)` is `f(x, y)`.
    Done(usize),
}
#[derive(Clone, Debug)]
pub enum TextX {
    Lit(String),
    Ex(Ex),
}
#[derive(Clone, Debug)]
pub struct Arm {
    pub pat: Pat,
    pub guard: Option<Ex>,
    pub body: Vec<St>,
    /// `=> expression`, whose value is the value of the arm.
    pub value: bool,
    pub line: Line,
}
#[derive(Clone, Debug)]
pub enum Pat {
    Any,
    Bind(String),
    Int(i64),
    Bool(bool),
    Text(String),
    Variant(String, Vec<Pat>),
    /// Each field with what it has to match, which is a name for it when nothing else is said.
    Fields(String, Vec<(String, Pat)>),
}

/// A rule as text, for the schema and for the message of a value that breaks it.
pub fn written(e: &Ex) -> String {
    let all = |v: &[Ex]| v.iter().map(written).collect::<Vec<_>>().join(", ");
    match &e.k {
        ExK::Int(n) => n.to_string(),
        ExK::Float(n) => format!("{n:?}"),
        ExK::Bool(b) => b.to_string(),
        ExK::Text(p) => format!("\"{}\"", p.iter().map(|p| match p { TextX::Lit(s) => s.clone(), TextX::Ex(x) => format!("${{{}}}", written(x)) }).collect::<String>()),
        ExK::Name(n) => n.clone(),
        ExK::Path(p) => p.join("::"),
        ExK::List(v) => format!("[{}]", all(v)),
        ExK::Field(a, n) => format!("{}.{n}", written(a)),
        ExK::Index(a, i) => format!("{}[{}]", written(a), written(i)),
        ExK::Call(f, a) => format!("{}({})", written(f), all(a)),
        ExK::Bin(op, a, b) => {
            let side = |x: &Ex| if matches!(&x.k, ExK::Bin(o, ..) if o != op && !matches!((*op, *o), ("&&" | "||", "<" | "<=" | ">" | ">=" | "==" | "!="))) { format!("({})", written(x)) } else { written(x) };
            format!("{} {op} {}", side(a), side(b))
        }
        ExK::Not(a) => format!("!{}", if matches!(a.k, ExK::Bin(..)) { format!("({})", written(a)) } else { written(a) }),
        ExK::Neg(a) => format!("-{}", written(a)),
        _ => "..".into(),
    }
}

impl FnX {
    pub fn mesh_name(&self) -> &str { self.wire.as_deref().unwrap_or(&self.name) }
}
