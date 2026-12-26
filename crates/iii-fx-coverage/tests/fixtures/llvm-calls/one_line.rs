//! Forms with the call of a method that gets a closure in a block on one line with other code. In
//! each one, `with` runs only with `run`. The counts of rustc are in one_line.json.
#![allow(unused)]

pub struct S(u32);

impl S {
    pub fn with(&self, f: impl Fn(u32) -> u32) -> u32 {
        f(self.0)
    }
    pub fn with_type<T>(&self, f: impl Fn(u32) -> u32) -> u32 {
        f(self.0)
    }
    /// Calls its closure only with `run`.
    pub fn when(&self, run: bool, f: impl Fn(u32) -> u32) -> u32 {
        if run { f(self.0) } else { 0 }
    }
}

pub static ONE: S = S(1);

pub fn if_else(s: &S, run: bool) {
    let x = if run { s.with(|t| 3) } else { 0 };
}
pub fn if_else_argument(s: &S, run: bool) {
    let x = if run { s.with(|t| t + 1) } else { 0 };
}
pub fn if_else_type(s: &S, run: bool) {
    let x = if run { s.with_type::<u32>(|t| 3) } else { 0 };
}
pub fn if_else_field(s: (S, u32), run: bool) {
    let x = if run { s.0.with(|t| 3) } else { 0 };
}
pub fn if_else_static(run: bool) {
    let x = if run { ONE.with(|t| 3) } else { 0 };
}
pub fn if_alone(s: &S, run: bool) {
    if run { s.with(|t| 3); }
}
pub fn match_arm(s: &S, run: bool) {
    let x = match run { true => { s.with(|t| 3) } false => 0 };
}
pub fn then(s: &S, run: bool) {
    let x = run.then(|| { s.with(|t| 3) });
}
pub fn and_unsafe(s: &S, run: bool) {
    let x = run && unsafe { s.with(|t| 3) == 3 };
}
pub fn and_block(s: &S, run: bool) {
    let x = run && { s.with(|t| 3) == 3 };
}
pub fn while_loop(s: &S, mut run: bool) {
    while run { s.with(|t| 3); run = false; }
}
pub fn for_loop(s: &S, run: bool) {
    for n in 0..run as u32 { s.with(|t| 3); }
}
pub fn endless_loop(s: &S, run: bool) {
    loop { if !run { break; } s.with(|t| 3); break; }
}
pub fn closure(s: &S, run: bool) {
    let x = s.when(run, |t| { s.with(|u| 3) });
}
pub fn closure_in_two(s: &S, run: bool) {
    let x = s.with(|t| if run { s.with(|u| 3) } else { 0 });
}
pub fn let_else(s: &S, run: bool) -> u32 {
    let Some(x) = (!run).then_some(1) else { return s.with(|t| 3) };
    x
}
pub fn second_statement(s: &S, run: bool) -> u32 {
    if !run { return 0; } s.with(|t| 3)
}
pub fn end_of_the_block(s: &S, run: bool) {
    let x = if run {
        s.with(|t| 3) } else { 0 };
}

fn main() {
    let run = std::env::args().count() > 1;
    let s = &S(1);
    if_else(s, run);
    if_else_argument(s, run);
    if_else_type(s, run);
    if_else_field((S(1), 1), run);
    if_else_static(run);
    if_alone(s, run);
    match_arm(s, run);
    then(s, run);
    and_unsafe(s, run);
    and_block(s, run);
    while_loop(s, run);
    for_loop(s, run);
    endless_loop(s, run);
    closure(s, run);
    closure_in_two(s, run);
    let_else(s, run);
    second_statement(s, run);
    end_of_the_block(s, run);
}
