//! What a program is between the checker and the processor: functions of typed expressions over memory, with the sizes
//! and places that the runtime, which was compiled before, has too.
use std::collections::HashMap;

pub type T = u32;
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub enum Ty {
    Void,
    Bool,
    /// Bits, and whether it has a sign.
    Int(u16, bool),
    F64,
    Ptr(T),
    List(T, u64),
    Rec(u32),
    Fun(T, Vec<T>),
}
#[derive(Default, Debug)]
pub struct Rec { pub name: String, pub fields: Vec<(String, T, u64)>, pub union: bool, pub size: u64, pub align: u64 }
pub const VOID: T = 0;
pub const BOOL: T = 1;
pub const I8: T = 2;
pub const U8: T = 3;
pub const I32: T = 4;
pub const U32: T = 5;
pub const I64: T = 6;
pub const U64: T = 7;
pub const F64: T = 8;
pub const U128: T = 9;
pub struct Types { pub all: Vec<Ty>, by: HashMap<Ty, T>, pub recs: Vec<Rec> }
impl Default for Types {
    fn default() -> Self {
        let mut t = Types { all: vec![], by: HashMap::new(), recs: vec![] };
        for x in [Ty::Void, Ty::Bool, Ty::Int(8, true), Ty::Int(8, false), Ty::Int(32, true), Ty::Int(32, false), Ty::Int(64, true), Ty::Int(64, false), Ty::F64, Ty::Int(128, false)] { t.of(x); }
        t
    }
}
impl Types {
    pub fn of(&mut self, t: Ty) -> T {
        if let Some(i) = self.by.get(&t) { return *i }
        self.all.push(t.clone());
        self.by.insert(t, self.all.len() as T - 1);
        self.all.len() as T - 1
    }
    pub fn at(&self, t: T) -> &Ty { &self.all[t as usize] }
    pub fn ptr(&mut self, t: T) -> T { self.of(Ty::Ptr(t)) }
    pub fn size(&self, t: T) -> u64 {
        match self.at(t) {
            Ty::Void | Ty::Bool | Ty::Fun(..) => 1,
            Ty::Int(b, _) => *b as u64 / 8,
            Ty::F64 | Ty::Ptr(_) => 8,
            Ty::List(e, n) => self.size(*e) * n,
            Ty::Rec(r) => self.recs[*r as usize].size,
        }
    }
    pub fn align(&self, t: T) -> u64 {
        match self.at(t) { Ty::List(e, _) => self.align(*e), Ty::Rec(r) => self.recs[*r as usize].align.max(1), _ => self.size(t) }
    }
    pub fn whole(&self, t: T) -> bool { matches!(self.at(t), Ty::Int(..) | Ty::Bool) }
    pub fn aggregate(&self, t: T) -> bool { matches!(self.at(t), Ty::Rec(_) | Ty::List(..)) }
    pub fn signed(&self, t: T) -> bool { matches!(self.at(t), Ty::Int(_, true)) }
    /// The numbers and pointers of a value, with their places.
    pub fn leaves(&self, t: T, at: u64, out: &mut Vec<(u64, T)>) {
        match self.at(t) {
            Ty::Rec(r) => for f in &self.recs[*r as usize].fields { self.leaves(f.1, at + f.2, out) },
            Ty::List(e, n) => for i in 0..*n { self.leaves(*e, at + i * self.size(*e), out) },
            _ => out.push((at, t)),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Op { Add, Sub, Mul, Div, Rem, And, Or, Xor, Shl, Shr, Eq, Ne, Lt, Le, Gt, Ge }
impl Op { pub fn compares(self) -> bool { self as u8 >= Op::Eq as u8 } }
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum What { Expect(bool), Never, Over(Op), Zeros }
#[derive(Clone, Debug)]
pub struct Ex { pub t: T, pub k: X }
#[derive(Clone, Debug)]
pub enum X {
    Int(i128),
    F(f64),
    // Places.
    Local(u32),
    Global(u32),
    Deref(Box<Ex>),
    Field(Box<Ex>, u64),
    // Values.
    Load(Box<Ex>),
    Addr(Box<Ex>),
    Fun(u32),
    /// Both sides have one type, except for the count of a shift.
    Bin(Op, Box<Ex>, Box<Ex>),
    /// As many elements further.
    Step(Box<Ex>, Box<Ex>),
    Apart(Box<Ex>, Box<Ex>),
    Neg(Box<Ex>),
    Flip(Box<Ex>),
    Not(Box<Ex>),
    Cast(Box<Ex>),
    Both(Box<Ex>, Box<Ex>),
    Either(Box<Ex>, Box<Ex>),
    If(Box<Ex>, Box<Ex>, Box<Ex>),
    Then(Box<Ex>, Box<Ex>),
    Call(Box<Ex>, Vec<Ex>),
    Set(Box<Ex>, Box<Ex>),
    /// A place that changes: the type to count in, the other number, and whether the old value is the answer.
    Change(Box<Ex>, Op, T, Box<Ex>, bool),
    /// Statements, and then a place or a value.
    With(Vec<St>, Box<Ex>),
    Do(What, Vec<Ex>),
}
#[derive(Clone, Debug)]
pub enum St {
    Ex(Ex),
    /// A local that starts, and its first value.
    New(Ex, Ex),
    If(Ex, Vec<St>, Vec<St>),
    /// Asks before each turn or after it, and does `step` between two.
    Loop { before: Option<Ex>, after: Option<Ex>, step: Option<Ex>, body: Vec<St> },
    Switch(Ex, Vec<St>),
    Case(i128),
    Other,
    Label(u32),
    Goto(u32),
    Break,
    Continue,
    Ret(Option<Ex>),
    Block(Vec<St>),
    Zero(Ex),
}
#[derive(Default, Clone, Debug)]
pub struct Marks { pub cold: bool, pub apart: bool, pub never: bool, pub fresh: bool, pub inline: bool, pub used: bool }
#[derive(Default)]
pub struct Fun { pub name: String, pub t: T, pub own: bool, pub marks: Marks, pub params: Vec<bool>, pub locals: Vec<T>, pub labels: u32, pub body: Option<Vec<St>> }
#[derive(Default)]
pub struct Global { pub name: String, pub t: T, pub own: bool, pub fixed: bool, pub here: bool, pub init: Vec<(u64, Ex)>, pub text: Option<Vec<u8>> }
#[derive(Default)]
pub struct Program { pub types: Types, pub funs: Vec<Fun>, pub globals: Vec<Global> }
