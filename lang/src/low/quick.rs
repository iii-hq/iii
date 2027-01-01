//! The tree as machine code without delay, by Cranelift: for development and tests. Each function is made alone, so all
//! processors of the machine work at once.
use super::llvm::{used, walk_st, Cpu};
use super::tree::*;
use cranelift_codegen::binemit::Reloc;
use cranelift_codegen::control::ControlPlane;
use cranelift_codegen::ir::condcodes::{FloatCC, IntCC};
use cranelift_codegen::ir::immediates::Offset32;
use cranelift_codegen::ir::types as ct;
use cranelift_codegen::ir::{AbiParam, ArgumentPurpose, Block, ExtFuncData, ExternalName, FuncRef, GlobalValueData, InstBuilder, LibCall, MemFlagsData, Signature, StackSlot, StackSlotData, StackSlotKind, TrapCode, Type, UserExternalName, UserFuncName, Value};
use cranelift_codegen::isa::{CallConv, OwnedTargetIsa};
use cranelift_codegen::settings::Configurable;
use cranelift_codegen::{settings, Context, RelocTarget};
use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext, Switch, Variable};
use object::write::{Mangling, Object, Relocation, StandardSection, Symbol, SymbolId, SymbolSection};
use object::{elf, macho, RelocationEncoding, RelocationFlags, RelocationKind, SectionKind, SymbolFlags, SymbolKind, SymbolScope};
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};

/// How a value goes to a function and comes back, as the C compilers of this processor do it: in registers, or in memory.
#[derive(Clone, PartialEq)]
enum Way { None, One(Type, i8), Parts(Vec<Type>), Memory }
/// Where a value lies.
#[derive(Clone, Copy, PartialEq)]
enum Place { Var(Variable), Slot(StackSlot, i32), At(Value, i32) }
pub const COPY: u32 = u32::MAX;
pub const ZERO: u32 = u32::MAX - 1;

pub struct Code { pub all: Vec<Done>, pub funs: Vec<bool>, pub globals: Vec<bool> }
pub struct Done { pub f: u32, pub code: Vec<u8>, pub align: u64, pub relocs: Vec<(u64, Reloc, u32, u32, i64)> }
struct Out<'a, 'b> {
    p: &'a Program,
    cpu: Cpu,
    call: CallConv,
    b: FunctionBuilder<'b>,
    ended: bool,
    back: T,
    sret: Option<Value>,
    locals: Vec<Place>,
    labels: Vec<Option<Block>>,
    loops: Vec<(Block, Option<Block>)>,
    cases: Vec<(Vec<(i128, Block)>, Option<Block>)>,
    funs: HashMap<(u32, bool), FuncRef>,
    globals: HashMap<u32, cranelift_codegen::ir::GlobalValue>,
}
fn flags() -> MemFlagsData { MemFlagsData::trusted() }

impl<'a> Out<'a, '_> {
    fn start(&mut self) { if self.ended { let b = self.b.create_block(); self.b.switch_to_block(b); self.ended = false } }
    fn open(&mut self, b: Block) { if !self.ended { self.b.ins().jump(b, &[]); } self.b.switch_to_block(b); self.ended = false }
    fn jump(&mut self, b: Block) { if !self.ended { self.b.ins().jump(b, &[]); self.ended = true } }
    fn never(&mut self) { self.start(); self.b.ins().trap(TrapCode::unwrap_user(1)); self.ended = true }
    fn block(&mut self) -> Block { self.b.create_block() }
    fn t(&self, t: T) -> Type {
        match self.p.types.at(t) { Ty::Void | Ty::Bool => ct::I8, Ty::Int(b, _) => Type::int(*b).unwrap(), Ty::F64 => ct::F64, Ty::Ptr(_) | Ty::Fun(..) => ct::I64, x => panic!("no number: {x:?}") }
    }
    fn aggregate(&self, t: T) -> bool { self.p.types.aggregate(t) }
    fn slot(&mut self, size: u64, align: u64) -> Place {
        Place::Slot(self.b.create_sized_stack_slot(StackSlotData::new(StackSlotKind::ExplicitSlot, size.max(1) as u32, align.max(1).trailing_zeros() as u8)), 0)
    }
    fn room(&mut self, t: T) -> Place { self.slot(self.p.types.size(t), self.p.types.align(t)) }
    fn int(&mut self, t: Type, n: i128) -> Value {
        if t == ct::I128 { let (a, b) = (self.b.ins().iconst(ct::I64, n as i64), self.b.ins().iconst(ct::I64, (n >> 64) as i64)); return self.b.ins().iconcat(a, b) }
        let bits = t.bits();
        // It takes the number without the bits above its size.
        let n = if bits == 64 { n as i64 } else { (n as i64) & ((1i64 << bits) - 1) };
        self.b.ins().iconst(t, n)
    }

    // ── places
    fn further(&mut self, p: Place, n: u64) -> Place { match p { Place::Slot(s, o) => Place::Slot(s, o + n as i32), Place::At(v, o) => Place::At(v, o + n as i32), Place::Var(_) => panic!("a part of a number") } }
    fn addr(&mut self, p: Place) -> Value {
        match p { Place::Slot(s, o) => self.b.ins().stack_addr(ct::I64, s, o), Place::At(v, 0) => v, Place::At(v, o) => self.b.ins().iadd_imm_s(v, o as i64), Place::Var(_) => panic!("the address of a number") }
    }
    fn get(&mut self, t: Type, p: Place) -> Value {
        match p { Place::Var(v) => self.b.use_var(v), Place::Slot(s, o) => self.b.ins().stack_load(ct::I64, t, s, o), Place::At(v, o) => self.b.ins().load(t, flags(), v, Offset32::new(o)) }
    }
    fn put(&mut self, x: Value, p: Place) {
        match p { Place::Var(v) => self.b.def_var(v, x), Place::Slot(s, o) => { self.b.ins().stack_store(ct::I64, x, s, o); } Place::At(v, o) => { self.b.ins().store(flags(), x, v, Offset32::new(o)); } }
    }
    fn copy(&mut self, t: T, to: Place, from: Place) {
        if to == from { return }
        let size = self.p.types.size(t);
        self.start();
        if size > 128 {
            let (a, z, n) = (self.addr(to), self.addr(from), self.int(ct::I64, size as i128));
            let f = self.helper(COPY);
            self.b.ins().call(f, &[a, z, n]);
            return;
        }
        let mut at = 0;
        while at < size {
            let (t, n) = match size - at { 16.. if self.p.types.align(t) >= 8 => (ct::I8X16, 16), 8.. => (ct::I64, 8), 4.. => (ct::I32, 4), 2.. => (ct::I16, 2), _ => (ct::I8, 1) };
            let (a, z) = (self.further(from, at), self.further(to, at));
            let x = self.get(t, a);
            self.put(x, z);
            at += n;
        }
    }
    fn zero(&mut self, t: T, p: Place) {
        if let Place::Var(v) = p { let ty = self.t(t); let x = if t == F64 { self.b.ins().f64const(0.0) } else { self.int(ty, 0) }; self.b.def_var(v, x); return }
        let size = self.p.types.size(t);
        if size > 128 {
            let (a, z, n) = (self.addr(p), self.int(ct::I32, 0), self.int(ct::I64, size as i128));
            let f = self.helper(ZERO);
            self.b.ins().call(f, &[a, z, n]);
            return;
        }
        let x = self.int(ct::I64, 0);
        let mut at = 0;
        while at < size {
            let n = match size - at { 8.. => 8, 4.. => 4, 2.. => 2, _ => 1 };
            let x = if n == 8 { x } else { self.int(Type::int(n * 8).unwrap(), 0) };
            let z = self.further(p, at);
            self.put(x, z);
            at += n as u64;
        }
    }
    fn name(&mut self, space: u32, i: u32) -> ExternalName { ExternalName::user(self.b.func.declare_imported_user_function(UserExternalName::new(space, i))) }
    fn helper(&mut self, which: u32) -> FuncRef {
        if let Some(f) = self.funs.get(&(which, true)) { return *f }
        let mut s = Signature::new(self.call);
        s.params = vec![AbiParam::new(ct::I64), AbiParam::new(if which == COPY { ct::I64 } else { ct::I32 }), AbiParam::new(ct::I64)];
        s.returns = vec![AbiParam::new(ct::I64)];
        let (signature, name) = (self.b.import_signature(s), self.name(0, which));
        let f = self.b.import_function(ExtFuncData { name, signature, colocated: true, patchable: false });
        self.funs.insert((which, true), f);
        f
    }
    /// `near`: to call it. Where a function of the C library lies, the loader says.
    fn fun(&mut self, i: u32, near: bool) -> FuncRef {
        let f = &self.p.funs[i as usize];
        let near = near || f.body.is_some();
        if let Some(f) = self.funs.get(&(i, near)) { return *f }
        let s = signature(self.p, self.cpu, self.call, f.t);
        let (signature, name) = (self.b.import_signature(s), self.name(0, i));
        let f = self.b.import_function(ExtFuncData { name, signature, colocated: near, patchable: false });
        self.funs.insert((i, near), f);
        f
    }
    fn global(&mut self, i: u32) -> Value {
        let g = match self.globals.get(&i) {
            Some(g) => *g,
            None => {
                let name = self.name(1, i);
                let g = self.b.create_global_value(GlobalValueData::Symbol { name, offset: 0.into(), colocated: self.p.globals[i as usize].here, tls: false });
                self.globals.insert(i, g);
                g
            }
        };
        self.b.ins().symbol_value(ct::I64, g)
    }

    // ── statements
    fn all(&mut self, b: &'a [St]) { for s in b { self.st(s) } }
    fn when(&mut self, c: &'a Ex, yes: Block, no: Block) {
        match &c.k {
            X::Not(a) => self.when(a, no, yes),
            X::Do(What::Expect(_), v) => self.when(&v[0], yes, no),
            X::Both(a, b) => { let m = self.block(); self.when(a, m, no); self.open(m); self.when(b, yes, no) }
            X::Either(a, b) => { let m = self.block(); self.when(a, yes, m); self.open(m); self.when(b, yes, no) }
            X::Int(n) => { self.start(); self.jump(if *n != 0 { yes } else { no }) }
            _ => { let x = self.ex(c); self.start(); self.b.ins().brif(x, yes, &[], no, &[]); self.ended = true }
        }
    }
    fn label(&mut self, l: u32) -> Block { if let Some(b) = self.labels[l as usize] { return b } let b = self.block(); self.labels[l as usize] = Some(b); b }
    fn st(&mut self, s: &'a St) {
        if !matches!(s, St::Case(_) | St::Other | St::Label(_) | St::Block(_)) { self.start() }
        match s {
            St::Ex(e) => self.drop(e),
            St::New(l, v) if self.aggregate(v.t) => { let a = self.place(l); self.into(v, a, true) }
            St::New(l, v) => { let x = self.ex(v); let a = self.place(l); self.start(); self.put(x, a) }
            St::If(c, a, b) => {
                let (x, y, z) = (self.block(), self.block(), self.block());
                self.when(c, x, if b.is_empty() { z } else { y });
                self.open(x);
                self.all(a);
                self.jump(z);
                if !b.is_empty() { self.open(y); self.all(b); self.jump(z) }
                self.open(z);
            }
            St::Loop { before, after, step, body } => {
                let (top, turn, next, out) = (self.block(), self.block(), self.block(), self.block());
                self.open(top);
                if let Some(c) = before { self.when(c, turn, out); self.open(turn) }
                self.loops.push((out, Some(next)));
                self.all(body);
                self.loops.pop();
                self.open(next);
                if let Some(e) = step { self.drop(e) }
                match after { Some(c) => self.when(c, top, out), None => self.jump(top) }
                self.open(out);
            }
            St::Switch(e, b) => {
                let x = self.ex(e);
                fn find(b: &[St], v: &mut Vec<Option<i128>>) {
                    for s in b { match s { St::Case(n) => v.push(Some(*n)), St::Other => v.push(None), St::Block(b) => find(b, v), St::If(_, a, b) => { find(a, v); find(b, v) } St::Loop { body, .. } => find(body, v), _ => {} } }
                }
                let mut all = vec![];
                find(b, &mut all);
                let out = self.block();
                let (mut cases, mut other) = (vec![], None);
                for c in all { let l = self.block(); match c { Some(n) => cases.push((n, l)), None => other = Some(l) } }
                let mut w = Switch::new();
                let bits = self.t(e.t).bits();
                for (n, l) in &cases { w.set_entry((*n as u128) & ((1u128 << bits) - 1), *l) }
                self.start();
                w.emit(&mut self.b, x, other.unwrap_or(out));
                self.ended = true;
                let next = self.loops.last().and_then(|l| l.1);
                self.loops.push((out, next));
                self.cases.push((cases, other));
                self.all(b);
                (self.loops.pop(), self.cases.pop());
                self.open(out);
            }
            St::Case(n) => { let l = self.cases.last().unwrap().0.iter().find(|c| c.0 == *n).unwrap().1; self.open(l) }
            St::Other => { let l = self.cases.last().unwrap().1.unwrap(); self.open(l) }
            St::Label(l) => { let b = self.label(*l); self.open(b) }
            St::Goto(l) => { let b = self.label(*l); self.jump(b) }
            St::Break => { let b = self.loops.last().unwrap().0; self.jump(b) }
            St::Continue => { let b = self.loops.last().unwrap().1.unwrap(); self.jump(b) }
            St::Block(b) => self.all(b),
            St::Zero(e) => { let a = self.place(e); self.zero(e.t, a) }
            St::Ret(None) => self.answer(&[]),
            St::Ret(Some(e)) => match way(self.p, self.cpu, self.back) {
                Way::None => { self.drop(e); self.answer(&[]) }
                Way::One(..) => { let x = self.ex(e); self.answer(&[x]) }
                Way::Memory => { let to = Place::At(self.sret.unwrap(), 0); self.into(e, to, true); self.answer(&[]) }
                Way::Parts(all) => { let a = self.held(e); let v = self.pack(&all, self.back, a); self.answer(&v) }
            },
        }
    }
    fn answer(&mut self, v: &[Value]) {
        self.start();
        self.b.ins().return_(v);
        self.ended = true;
    }
    fn pack(&mut self, all: &[Type], t: T, from: Place) -> Vec<Value> {
        self.start();
        let size = self.p.types.size(t);
        let room = if size % 8 == 0 { from } else { let r = self.slot(all.len() as u64 * 8, 8); self.copy(t, r, from); r };
        all.iter().enumerate().map(|(j, ty)| { let a = self.further(room, j as u64 * 8); self.get(*ty, a) }).collect()
    }
    /// What came in registers, to memory.
    fn unpack(&mut self, all: &[Type], from: &[Value], t: T, to: Place) {
        let size = self.p.types.size(t);
        let room = if size % 8 == 0 { to } else { self.slot(all.len() as u64 * 8, 8) };
        for j in 0..all.len() { let a = self.further(room, j as u64 * 8); self.put(from[j], a) }
        self.copy(t, to, room);
    }
    /// For what it does alone.
    fn drop(&mut self, e: &'a Ex) {
        match &e.k { X::Cast(a) if e.t == VOID => self.drop(a), X::Then(a, b) => { self.drop(a); self.drop(b) } X::Load(p) => { self.place(p); }
            _ if self.aggregate(e.t) => { self.held(e); } _ => { self.ex(e); } }
    }

    // ── places, and values in memory
    fn place(&mut self, e: &'a Ex) -> Place {
        match &e.k {
            X::Local(i) => self.locals[*i as usize],
            X::Global(g) => { self.start(); Place::At(self.global(*g), 0) }
            X::Deref(p) => Place::At(self.ex(p), 0),
            X::Field(p, at) => { let a = self.place(p); self.further(a, *at) }
            X::With(s, p) => { self.all(s); self.place(p) }
            x => panic!("no place: {x:?}"),
        }
    }
    /// Where a record lies: its own place, or one for now.
    fn held(&mut self, e: &'a Ex) -> Place {
        if let X::Load(p) = &e.k { return self.place(p) }
        if let X::Set(p, v) = &e.k { let a = self.place(p); self.into(v, a, false); return a }
        let s = self.room(e.t);
        self.into(e, s, true);
        s
    }
    /// `new`: nothing has seen the place yet, so a function can make its answer there.
    fn into(&mut self, e: &'a Ex, to: Place, new: bool) {
        match &e.k {
            X::Load(p) => { let a = self.place(p); self.copy(e.t, to, a) }
            X::If(c, a, b) => {
                let (x, y, z) = (self.block(), self.block(), self.block());
                self.when(c, x, y);
                self.open(x); self.into(a, to, new); self.jump(z);
                self.open(y); self.into(b, to, new); self.jump(z);
                self.open(z);
            }
            X::Then(a, b) => { self.drop(a); self.into(b, to, new) }
            X::With(s, v) => { self.all(s); self.into(v, to, new) }
            X::Set(..) => { let a = self.held(e); self.copy(e.t, to, a) }
            X::Call(f, v) => { self.call(f, v, e.t, Some(to), new); }
            x => panic!("no record: {x:?}"),
        }
    }
    fn call(&mut self, f: &'a Ex, args: &'a [Ex], back: T, to: Option<Place>, new: bool) -> Option<Value> {
        self.start();
        let Ty::Ptr(ft) = *self.p.types.at(f.t) else { unreachable!() };
        let Ty::Fun(_, params) = self.p.types.at(ft) else { unreachable!() };
        let (mut never, mut callee) = (false, None);
        if let X::Fun(i) = f.k {
            let g = &self.p.funs[i as usize];
            never = g.marks.never;
            if matches!(&*g.name, "floor" | "ceil" | "trunc" | "sqrt" | "fabs") {
                let x = self.ex(&args[0]);
                self.start();
                return Some(match &*g.name { "floor" => self.b.ins().floor(x), "ceil" => self.b.ins().ceil(x), "trunc" => self.b.ins().trunc(x), "sqrt" => self.b.ins().sqrt(x), _ => self.b.ins().fabs(x) });
            }
        } else { callee = Some(self.ex(f)) }
        let mut v: Vec<Value> = vec![];
        let (mut room, answer) = (None, way(self.p, self.cpu, back));
        if self.aggregate(back) {
            // The function may look at what was in the place while it makes the new value.
            let r = match to { Some(to) if new => to, _ => self.room(back) };
            if answer == Way::Memory { v.push(self.addr(r)) }
            room = Some(r);
        }
        for (w, a) in ways(self.p, self.cpu, params, back).into_iter().zip(args) {
            match w {
                Way::None => {}
                Way::One(..) => { let x = self.ex(a); v.push(x) }
                Way::Parts(all) => { let p = self.held(a); v.extend(self.pack(&all, a.t, p)) }
                Way::Memory => {
                    let mut p = self.held(a);
                    // A later argument could change the place, and on ARM the function may.
                    if (self.cpu.arm || args.len() > 1) && matches!(a.k, X::Load(_)) { let c = self.room(a.t); self.copy(a.t, c, p); p = c }
                    self.start();
                    v.push(self.addr(p));
                }
            }
        }
        self.start();
        let i = match (callee, &f.k) {
            (None, X::Fun(i)) => { let f = self.fun(*i, true); self.b.ins().call(f, &v) }
            (Some(c), _) => { let s = signature(self.p, self.cpu, self.call, ft); let s = self.b.import_signature(s); self.b.ins().call_indirect(s, c, &v) }
            _ => unreachable!(),
        };
        let x = self.b.inst_results(i).to_vec();
        if never { self.never(); if let Some(v) = x.first() { let _ = v; } self.start(); }
        let Some(room) = room else { return x.first().copied() };
        if let Way::Parts(all) = answer { self.unpack(&all, &x, back, room) }
        if let Some(to) = to { self.copy(back, to, room) }
        None
    }

    // ── numbers and pointers
    fn ex(&mut self, e: &'a Ex) -> Value { self.start(); let x = self.value(e); self.start(); x }
    fn nothing(&mut self) -> Value { self.start(); self.int(ct::I8, 0) }
    fn value(&mut self, e: &'a Ex) -> Value {
        match &e.k {
            X::Int(n) => { let t = self.t(e.t); self.int(t, if e.t == BOOL { (*n != 0) as i128 } else { *n }) }
            X::F(x) => self.b.ins().f64const(*x),
            X::Load(p) => { let a = self.place(p); self.start(); let t = self.t(e.t); self.get(t, a) }
            X::Addr(p) => { let a = self.place(p); self.start(); self.addr(a) }
            X::Fun(f) => { let f = self.fun(*f, false); self.b.ins().func_addr(ct::I64, f) }
            X::Local(_) | X::Global(_) | X::Deref(_) | X::Field(..) => panic!("a place, not its value"),
            X::Bin(op, a, z) => { let t = a.t; let (x, y) = (self.ex(a), self.ex(z)); self.bin(*op, t, x, y) }
            X::Step(p, i) => { let Ty::Ptr(t) = *self.p.types.at(p.t) else { unreachable!() }; let (p, i) = (self.ex(p), self.ex(i)); self.step(t, p, i) }
            X::Apart(a, z) => {
                let Ty::Ptr(t) = *self.p.types.at(a.t) else { unreachable!() };
                let (a, z) = (self.ex(a), self.ex(z));
                let d = self.b.ins().isub(a, z);
                let n = self.p.types.size(t);
                if n == 1 { return d }
                if n.is_power_of_two() { return self.b.ins().sshr_imm_s(d, n.trailing_zeros() as i64) }
                let n = self.int(ct::I64, n as i128);
                self.b.ins().sdiv(d, n)
            }
            X::Neg(a) => { let x = self.ex(a); if e.t == F64 { self.b.ins().fneg(x) } else { self.b.ins().ineg(x) } }
            X::Flip(a) => { let x = self.ex(a); self.b.ins().bnot(x) }
            X::Not(a) => { let x = self.ex(a); self.b.ins().icmp_imm_u(IntCC::Equal, x, 0) }
            X::Cast(a) => { if e.t == VOID { self.drop(a); return self.nothing() } let x = self.ex(a); self.cast(a.t, e.t, x) }
            X::Both(..) | X::Either(..) => {
                let (y, n, z) = (self.block(), self.block(), self.block());
                let r = self.b.append_block_param(z, ct::I8);
                self.when(e, y, n);
                for (b, v) in [(y, 1), (n, 0)] { self.open(b); let x = self.int(ct::I8, v); self.b.ins().jump(z, &[x.into()]); self.ended = true }
                self.open(z);
                r
            }
            X::If(c, a, b) => {
                let (x, y, z) = (self.block(), self.block(), self.block());
                let r = (e.t != VOID).then(|| { let t = self.t(e.t); self.b.append_block_param(z, t) });
                self.when(c, x, y);
                for (l, v) in [(x, a), (y, b)] {
                    self.open(l);
                    let v = self.ex(v);
                    if r.is_some() { self.b.ins().jump(z, &[v.into()]); } else { self.b.ins().jump(z, &[]); }
                    self.ended = true;
                }
                self.open(z);
                r.unwrap_or_else(|| self.nothing())
            }
            X::Then(a, b) => { self.drop(a); self.ex(b) }
            X::With(s, v) => { self.all(s); if v.t == VOID { self.start(); self.drop(v); self.nothing() } else { self.ex(v) } }
            X::Call(f, v) => match self.call(f, v, e.t, None, true) { Some(x) => x, None => self.nothing() },
            X::Set(p, v) => {
                if self.aggregate(e.t) { self.held(e); return self.nothing() }
                let x = self.ex(v);
                let a = self.place(p);
                self.start();
                self.put(x, a);
                x
            }
            X::Change(p, op, ct, z, old) => {
                let a = self.place(p);
                let y = self.ex(z);
                let t = self.t(e.t);
                let was = self.get(t, a);
                let new = if let Ty::Ptr(t) = *self.p.types.at(e.t) {
                    let y = if *op == Op::Sub { self.b.ins().ineg(y) } else { y };
                    self.step(t, was, y)
                } else {
                    let w = self.cast(e.t, *ct, was);
                    let n = self.bin(*op, *ct, w, y);
                    self.cast(*ct, e.t, n)
                };
                self.put(new, a);
                if *old { was } else { new }
            }
            X::Do(What::Never, _) => { self.never(); self.nothing() }
            X::Do(What::Expect(_), v) => self.ex(&v[0]),
            X::Do(What::Zeros, v) => { let x = self.ex(&v[0]); let n = self.b.ins().clz(x); self.b.ins().ireduce(ct::I32, n) }
            X::Do(What::Over(op), v) => {
                let (x, y, p) = (self.ex(&v[0]), self.ex(&v[1]), self.ex(&v[2]));
                let s = self.p.types.signed(v[0].t);
                let (n, o) = match (op, s) {
                    (Op::Add, true) => self.b.ins().sadd_overflow(x, y), (Op::Add, _) => self.b.ins().uadd_overflow(x, y),
                    (Op::Sub, true) => self.b.ins().ssub_overflow(x, y), (Op::Sub, _) => self.b.ins().usub_overflow(x, y),
                    (_, true) => self.b.ins().smul_overflow(x, y), _ => self.b.ins().umul_overflow(x, y),
                };
                self.put(n, Place::At(p, 0));
                o
            }
        }
    }
    fn step(&mut self, t: T, p: Value, i: Value) -> Value {
        let n = self.p.types.size(t);
        let i = if n == 1 { i } else { self.b.ins().imul_imm_s(i, n as i64) };
        self.b.ins().iadd(p, i)
    }
    fn bin(&mut self, op: Op, t: T, x: Value, y: Value) -> Value {
        let s = self.p.types.signed(t);
        let i = self.b.ins();
        if t == F64 {
            return match op {
                Op::Add => i.fadd(x, y), Op::Sub => i.fsub(x, y), Op::Mul => i.fmul(x, y), Op::Div => i.fdiv(x, y),
                Op::Eq => i.fcmp(FloatCC::Equal, x, y), Op::Ne => i.fcmp(FloatCC::NotEqual, x, y), Op::Lt => i.fcmp(FloatCC::LessThan, x, y),
                Op::Le => i.fcmp(FloatCC::LessThanOrEqual, x, y), Op::Gt => i.fcmp(FloatCC::GreaterThan, x, y), Op::Ge => i.fcmp(FloatCC::GreaterThanOrEqual, x, y),
                _ => panic!("no number of this kind has {op:?}"),
            };
        }
        match op {
            Op::Add => i.iadd(x, y), Op::Sub => i.isub(x, y), Op::Mul => i.imul(x, y),
            Op::Div => if s { i.sdiv(x, y) } else { i.udiv(x, y) }, Op::Rem => if s { i.srem(x, y) } else { i.urem(x, y) },
            Op::And => i.band(x, y), Op::Or => i.bor(x, y), Op::Xor => i.bxor(x, y), Op::Shl => i.ishl(x, y), Op::Shr => if s { i.sshr(x, y) } else { i.ushr(x, y) },
            Op::Eq => i.icmp(IntCC::Equal, x, y), Op::Ne => i.icmp(IntCC::NotEqual, x, y),
            Op::Lt => i.icmp(if s { IntCC::SignedLessThan } else { IntCC::UnsignedLessThan }, x, y),
            Op::Le => i.icmp(if s { IntCC::SignedLessThanOrEqual } else { IntCC::UnsignedLessThanOrEqual }, x, y),
            Op::Gt => i.icmp(if s { IntCC::SignedGreaterThan } else { IntCC::UnsignedGreaterThan }, x, y),
            Op::Ge => i.icmp(if s { IntCC::SignedGreaterThanOrEqual } else { IntCC::UnsignedGreaterThanOrEqual }, x, y),
        }
    }
    fn cast(&mut self, from: T, to: T, x: Value) -> Value {
        let ty = &self.p.types;
        if from == to { return x }
        let (a, z) = (ty.at(from), ty.at(to));
        let signed = matches!(a, Ty::Int(_, true));
        if let Ty::Bool = z {
            if from == F64 { let n = self.b.ins().f64const(0.0); return self.b.ins().fcmp(FloatCC::NotEqual, x, n) }
            if let Ty::Int(128, _) = a { let n = self.int(ct::I128, 0); return self.b.ins().icmp(IntCC::NotEqual, x, n) }
            return self.b.ins().icmp_imm_u(IntCC::NotEqual, x, 0);
        }
        if let (Ty::F64, Ty::Int(_, s)) = (a, z) { let t = self.t(to); return if *s { self.b.ins().fcvt_to_sint_sat(t, x) } else { self.b.ins().fcvt_to_uint_sat(t, x) } }
        if let Ty::F64 = z { return if signed { self.b.ins().fcvt_from_sint(ct::F64, x) } else { self.b.ins().fcvt_from_uint(ct::F64, x) } }
        let (f, t) = (self.t(from), self.t(to));
        if f == t { return x }
        let i = self.b.ins();
        if f.bits() > t.bits() { i.ireduce(t, x) } else if signed { i.sextend(t, x) } else { i.uextend(t, x) }
    }
}

// ── how values go to functions
fn way(p: &Program, cpu: Cpu, t: T) -> Way {
    let ty = &p.types;
    match ty.at(t) {
        Ty::Void => return Way::None,
        Ty::Bool => return Way::One(ct::I8, 1),
        Ty::Int(b, s) => return Way::One(Type::int(*b).unwrap(), if *b >= 32 { 0 } else if *s { -1 } else { 1 }),
        Ty::F64 => return Way::One(ct::F64, 0),
        Ty::Ptr(_) | Ty::Fun(..) => return Way::One(ct::I64, 0),
        _ => {}
    }
    let size = ty.size(t);
    let mut all = vec![];
    if size <= 32 { ty.leaves(t, 0, &mut all) }
    if cpu.arm {
        if (1..=4).contains(&all.len()) && all.iter().all(|l| l.1 == F64) { return Way::Parts(vec![ct::F64; all.len()]) }
        return if size > 16 { Way::Memory } else { Way::Parts(vec![ct::I64; size.div_ceil(8) as usize]) };
    }
    if size > 16 { return Way::Memory }
    Way::Parts((0..size.div_ceil(8)).map(|w| if all.iter().filter(|l| l.0 / 8 == w).all(|l| l.1 == F64) { ct::F64 } else { ct::I64 }).collect())
}
/// The ways of the parameters, with what does not fit into the registers in memory.
fn ways(p: &Program, cpu: Cpu, params: &[T], back: T) -> Vec<Way> {
    let (mut whole, mut fraction) = (6 - (way(p, cpu, back) == Way::Memory) as i32, 8);
    params.iter().map(|t| {
        let w = way(p, cpu, *t);
        if cpu.arm { return w }
        match &w {
            Way::One(t, _) => if *t == ct::F64 { fraction -= 1 } else { whole -= 1 },
            Way::Parts(v) => {
                let f = v.iter().filter(|t| **t == ct::F64).count() as i32;
                let n = v.len() as i32 - f;
                if n > whole.max(0) || f > fraction.max(0) { return Way::Memory }
                whole -= n; fraction -= f;
            }
            _ => {}
        }
        w
    }).collect()
}
fn signature(p: &Program, cpu: Cpu, call: CallConv, t: T) -> Signature {
    let Ty::Fun(back, params) = p.types.at(t) else { unreachable!() };
    let mut s = Signature::new(call);
    let one = |t: Type, x: i8| match x { 0 => AbiParam::new(t), 1 => AbiParam::new(t).uext(), _ => AbiParam::new(t).sext() };
    match way(p, cpu, *back) {
        Way::None => {}
        Way::One(t, x) => s.returns.push(one(t, x)),
        Way::Parts(v) => s.returns.extend(v.iter().map(|t| AbiParam::new(*t))),
        Way::Memory => s.params.push(AbiParam::special(ct::I64, ArgumentPurpose::StructReturn)),
    }
    for (w, t) in ways(p, cpu, params, *back).iter().zip(params) {
        match w {
            Way::None => {}
            Way::One(t, x) => s.params.push(one(*t, *x)),
            Way::Parts(v) => s.params.extend(v.iter().map(|t| AbiParam::new(*t))),
            Way::Memory => s.params.push(if cpu.arm { AbiParam::new(ct::I64) } else { AbiParam::special(ct::I64, ArgumentPurpose::StructArgument(p.types.size(*t).next_multiple_of(8) as u32)) }),
        }
    }
    s
}
/// The locals whose place something else knows.
fn known(f: &Fun) -> Vec<bool> {
    let mut v = vec![false; f.locals.len()];
    fn root(e: &Ex) -> Option<u32> { match &e.k { X::Local(i) => Some(*i), X::Field(p, _) | X::With(_, p) => root(p), _ => None } }
    for s in f.body.as_ref().unwrap() {
        walk_st(s, &mut |e| match &e.k { X::Addr(p) | X::Field(p, _) => if let Some(i) = root(p) { v[i as usize] = true }, _ => {} });
    }
    v
}

fn made(p: &Program, cpu: Cpu, isa: &OwnedTargetIsa, i: u32, c: &mut Context, fc: &mut FunctionBuilderContext) -> Result<Done, String> {
    let f = &p.funs[i as usize];
    let Ty::Fun(back, params) = p.types.at(f.t) else { unreachable!() };
    c.clear();
    let call = isa.default_call_conv();
    c.func.signature = signature(p, cpu, call, f.t);
    c.func.name = UserFuncName::user(0, i);
    let known = known(f);
    let mut b = FunctionBuilder::new(&mut c.func, fc);
    let entry = b.create_block();
    b.append_block_params_for_function_params(entry);
    b.switch_to_block(entry);
    let given = b.block_params(entry).to_vec();
    let mut s = Out { p, cpu, call, b, ended: false, back: *back, sret: None, locals: vec![], labels: vec![None; f.labels as usize], loops: vec![], cases: vec![], funs: HashMap::new(), globals: HashMap::new() };
    let mut given = given.into_iter();
    if way(p, cpu, *back) == Way::Memory { s.sret = given.next() }
    for (i, t) in f.locals.iter().enumerate() {
        let l = if p.types.aggregate(*t) || known[i] { s.room(*t) } else { let t = s.t(*t); Place::Var(s.b.declare_var(t)) };
        s.locals.push(l);
    }
    for (i, (w, t)) in ways(p, cpu, params, *back).into_iter().zip(params).enumerate() {
        let to = s.locals[i];
        match w {
            Way::None => {}
            Way::One(..) => { let x = given.next().unwrap(); s.put(x, to) }
            Way::Parts(all) => { let v: Vec<Value> = given.by_ref().take(all.len()).collect(); s.unpack(&all, &v, *t, to) }
            // On this processor nothing else has the copy.
            Way::Memory => s.locals[i] = Place::At(given.next().unwrap(), 0),
        }
    }
    s.all(f.body.as_ref().unwrap());
    if !s.ended { if *back == VOID { s.answer(&[]) } else { s.never() } }
    s.b.seal_all_blocks();
    s.b.finalize(isa.frontend_config());
    let fault = |e: String| format!("{}: {e}", f.name);
    if cfg!(debug_assertions) || std::env::var_os("III_VERIFY").is_some() { c.verify(&**isa).map_err(|e| fault(format!("{e:#?}\n{}", c.func.display())))? }
    c.compile(&**isa, &mut ControlPlane::default()).map_err(|e| fault(format!("{:?}", e.inner)))?;
    let code = c.compiled_code().unwrap();
    let mut relocs = vec![];
    for r in code.buffer.relocs() {
        let (space, index) = match &r.target {
            RelocTarget::ExternalName(ExternalName::User(n)) => { let n = &c.func.params.user_named_funcs()[*n]; (n.namespace, n.index) }
            RelocTarget::ExternalName(ExternalName::LibCall(LibCall::Memcpy)) => (0, COPY),
            RelocTarget::ExternalName(ExternalName::LibCall(LibCall::Memset)) => (0, ZERO),
            RelocTarget::ExternalName(ExternalName::LibCall(l)) => return Err(fault(format!("it takes {l}"))),
            x => return Err(fault(format!("{x:?}"))),
        };
        relocs.push((r.offset as u64, r.kind, space, index, r.addend));
    }
    Ok(Done { f: i, code: code.code_buffer().to_vec(), align: (code.buffer.min_alignment as u64).max(16), relocs })
}

/// The code of every function that is needed, and which globals are.
pub fn code(p: &Program, cpu: Cpu) -> Result<Code, String> {
    let (funs, globals) = used(p);
    let mut flags = settings::builder();
    for (k, v) in [("opt_level", "none"), ("is_pic", "true"), ("regalloc_algorithm", "backtracking"), ("enable_verifier", "false"), ("enable_probestack", "false"), ("unwind_info", "false"), ("enable_alias_analysis", "false"), ("machine_code_cfg_info", "false"), ("enable_llvm_abi_extensions", "true"), ("enable_multi_ret_implicit_sret", "false")] {
        flags.set(k, v).map_err(|e| format!("{k}: {e}"))?;
    }
    let triple = match (cpu.arm, cpu.mac) { (true, true) => "aarch64-apple-darwin", (false, true) => "x86_64-apple-darwin", (true, _) => "aarch64-unknown-linux-gnu", _ => "x86_64-unknown-linux-gnu" };
    let mut isa = cranelift_codegen::isa::lookup_by_name(triple).map_err(|e| e.to_string())?;
    if !cpu.arm { for f in ["has_sse3", "has_ssse3", "has_sse41", "has_sse42", "has_popcnt", "has_cmpxchg16b"] { isa.enable(f).map_err(|e| e.to_string())? } }
    let isa = isa.finish(settings::Flags::new(flags)).map_err(|e| e.to_string())?;
    let todo: Vec<u32> = (0..p.funs.len() as u32).filter(|i| funs[*i as usize] && p.funs[*i as usize].body.is_some()).collect();
    let next = AtomicUsize::new(0);
    let work = || -> Result<Vec<Done>, String> {
        let (mut c, mut fc, mut out) = (Context::new(), FunctionBuilderContext::new(), vec![]);
        loop {
            let from = next.fetch_add(8, Ordering::Relaxed);
            if from >= todo.len() { return Ok(out) }
            for i in &todo[from..(from + 8).min(todo.len())] { out.push(made(p, cpu, &isa, *i, &mut c, &mut fc)?) }
        }
    };
    let n = std::thread::available_parallelism().map_or(1, |n| n.get()).min(1 + todo.len() / 24);
    let mut all = vec![];
    std::thread::scope(|s| -> Result<(), String> {
        let others: Vec<_> = (1..n).map(|_| s.spawn(work)).collect();
        let mine = work();
        for r in std::iter::once(mine).chain(others.into_iter().map(|t| t.join().unwrap())) { all.extend(r?) }
        Ok(())
    })?;
    // The same program each time, whichever processor was first.
    all.sort_by_key(|d| d.f);
    Ok(Code { all, funs, globals })
}
/// The same as an object, for the linker.
pub fn object(p: &Program, cpu: Cpu, code: &Code) -> Result<Vec<u8>, String> {
    let Code { all, funs, globals } = code;
    use object::{Architecture, BinaryFormat, Endianness};
    let mut o = Object::new(if cpu.mac { BinaryFormat::MachO } else { BinaryFormat::Elf }, if cpu.arm { Architecture::Aarch64 } else { Architecture::X86_64 }, Endianness::Little);
    o.set_mangling(Mangling::None);
    if cpu.mac { o.set_macho_build_version({ let mut v = object::write::MachOBuildVersion::default(); v.platform = macho::PLATFORM_MACOS; v.minos = 12 << 16; v.sdk = 14 << 16; v }) }
    let text = if cpu.mac { o.add_section(b"__TEXT".to_vec(), b"iii_prog".to_vec(), SectionKind::Text) } else { o.add_section(vec![], b"iii_prog".to_vec(), SectionKind::Text) };
    let (fixed, holds, zeros) = (o.section_id(StandardSection::ReadOnlyDataWithRel), o.section_id(StandardSection::Data), o.section_id(StandardSection::UninitializedData));
    let strings = o.section_id(StandardSection::ReadOnlyData);
    let name = |n: &str| -> Vec<u8> { match n.strip_prefix('\u{1}') { Some(n) => n.into(), None if cpu.mac => format!("_{n}").into_bytes(), None => n.into() } };
    let sym = |name: Vec<u8>, kind, own: bool, here: bool| Symbol { name, value: 0, size: 0, kind, scope: if !here { SymbolScope::Unknown } else if own { SymbolScope::Compilation } else { SymbolScope::Linkage }, weak: false, section: SymbolSection::Undefined, flags: SymbolFlags::None };
    let f: Vec<Option<SymbolId>> = p.funs.iter().enumerate().map(|(i, f)| (funs[i]).then(|| o.add_symbol(sym(name(&f.name), if f.body.is_some() { SymbolKind::Text } else { SymbolKind::Unknown }, f.own, f.body.is_some())))).collect();
    let g: Vec<Option<SymbolId>> = p.globals.iter().enumerate().map(|(i, g)| (globals[i]).then(|| o.add_symbol(sym(name(&g.name), if g.here { SymbolKind::Data } else { SymbolKind::Unknown }, g.own, g.here)))).collect();
    let seen = |o: &mut Object, n: &str| -> SymbolId { let n = name(n); match o.symbol_id(&n) { Some(i) => i, None => o.add_symbol(sym(n, SymbolKind::Unknown, false, false)) } };
    let (copy, zero) = (seen(&mut o, "memcpy"), seen(&mut o, "memset"));
    let mut relocs = vec![];
    for d in all {
        let at = o.add_symbol_data(f[d.f as usize].unwrap(), text, &d.code, d.align);
        for (offset, kind, space, index, addend) in &d.relocs {
            let symbol = match (space, *index) { (0, COPY) => copy, (0, ZERO) => zero, (0, i) => f[i as usize].unwrap(), (_, i) => g[i as usize].unwrap() };
            let generic = |kind, encoding| RelocationFlags::Generic { kind, encoding, size: 32 };
            let arm = |e, m, pc| if cpu.mac { RelocationFlags::MachO { r_type: m, r_pcrel: pc, r_length: 2 } } else { RelocationFlags::Elf { r_type: e } };
            let flags = match kind {
                Reloc::X86PCRel4 => generic(RelocationKind::Relative, RelocationEncoding::Generic),
                Reloc::X86CallPCRel4 | Reloc::X86CallPLTRel4 => generic(RelocationKind::PltRelative, RelocationEncoding::X86Branch),
                Reloc::X86GOTPCRel4 => generic(RelocationKind::GotRelative, RelocationEncoding::Generic),
                Reloc::Abs8 => RelocationFlags::Generic { kind: RelocationKind::Absolute, encoding: RelocationEncoding::Generic, size: 64 },
                Reloc::Arm64Call => arm(elf::R_AARCH64_CALL26, macho::ARM64_RELOC_BRANCH26, true),
                Reloc::Aarch64AdrPrelPgHi21 => arm(elf::R_AARCH64_ADR_PREL_PG_HI21, macho::ARM64_RELOC_PAGE21, true),
                Reloc::Aarch64AddAbsLo12Nc => arm(elf::R_AARCH64_ADD_ABS_LO12_NC, macho::ARM64_RELOC_PAGEOFF12, false),
                Reloc::Aarch64AdrGotPage21 => arm(elf::R_AARCH64_ADR_GOT_PAGE, macho::ARM64_RELOC_GOT_LOAD_PAGE21, true),
                Reloc::Aarch64Ld64GotLo12Nc => arm(elf::R_AARCH64_LD64_GOT_LO12_NC, macho::ARM64_RELOC_GOT_LOAD_PAGEOFF12, false),
                x => return Err(format!("no place of the kind {x:?}")),
            };
            relocs.push((text, Relocation { offset: at + offset, symbol, addend: *addend, flags }));
        }
    }
    for (i, x) in p.globals.iter().enumerate().filter(|(i, x)| globals[*i] && x.here) {
        let (id, size, align) = (g[i].unwrap(), p.types.size(x.t), p.types.align(x.t).max(1));
        if let Some(t) = &x.text { o.add_symbol_data(id, strings, &[t, &[0u8][..]].concat(), 1); continue }
        let mut b = vec![0u8; size as usize];
        let mut names = vec![];
        for (at, e) in &x.init {
            let (from, n) = (*at as usize, p.types.size(e.t) as usize);
            match &e.k { X::Int(v) => b[from..from + n].copy_from_slice(&v.to_le_bytes()[..n]), X::F(v) => b[from..from + 8].copy_from_slice(&v.to_le_bytes()), _ => names.push((*at, constant(e))) }
        }
        if names.is_empty() && b.iter().all(|b| *b == 0) && !x.fixed { o.add_symbol_bss(id, zeros, size, align); continue }
        let section = if !names.is_empty() && x.fixed { fixed } else if x.fixed { strings } else { holds };
        let at = o.add_symbol_data(id, section, &b, align);
        for (offset, (fun, i)) in names {
            relocs.push((section, Relocation { offset: at + offset, symbol: if fun { f[i as usize] } else { g[i as usize] }.unwrap(), addend: 0, flags: RelocationFlags::Generic { kind: RelocationKind::Absolute, encoding: RelocationEncoding::Generic, size: 64 } }));
        }
    }
    for (s, r) in relocs { o.add_relocation(s, r).map_err(|e| e.to_string())? }
    o.write().map_err(|e| e.to_string())
}
pub fn constant(e: &Ex) -> (bool, u32) {
    match &e.k { X::Fun(f) => (true, *f), X::Global(g) => (false, *g), X::Addr(e) | X::Cast(e) | X::Load(e) => constant(e), x => panic!("no constant: {x:?}") }
}
