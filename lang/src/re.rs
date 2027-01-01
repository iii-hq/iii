//! Regular expressions. iiic reads the pattern, so a wrong one is an error of the program and not of a run, and what it
//! finds has types: `(?<year>\d+)` is a field `year`. The program gets tables. Every search takes time in line with the
//! length of the text, whatever the pattern, because nothing is ever tried again.
use regex_automata::dfa::{dense, Automaton, StartKind};
use regex_automata::nfa::thompson::{State, WhichCaptures, NFA};
use regex_automata::util::{look::Look, syntax};
use regex_automata::{Input, MatchKind};
use regex_syntax::hir::{Hir, HirKind};
use std::collections::HashMap;
use std::fmt::Write;

pub struct Re {
    /// The groups after the whole match: a name, and whether it is there in every match.
    pub groups: Vec<(Option<String>, bool)>,
    nfa: NFA,
}

pub fn read(p: &str) -> Result<Re, String> {
    let hir = regex_syntax::Parser::new().parse(p).map_err(|e| {
        let (kind, at) = match &e { regex_syntax::Error::Parse(e) => (e.kind().to_string(), e.span().start.offset), regex_syntax::Error::Translate(e) => (e.kind().to_string(), e.span().start.offset), _ => (e.to_string(), 0) };
        let fix = if kind.contains("look-around") { "it has no look-ahead, no look-behind and no back reference, so that no text can make it slow. Look at what it found with a second test" } else if kind.contains("backreferences") { "compare the two groups after the match" } else { "correct it there; `\\` in front takes the meaning from a sign" };
        format!("this pattern is wrong at {}: {kind}\nfix: {fix}", at + 1)
    })?;
    let mut groups = vec![];
    fn go(h: &Hir, always: bool, out: &mut Vec<(Option<String>, bool)>) {
        match h.kind() {
            HirKind::Capture(c) => { out.push((c.name.as_ref().map(|n| n.to_string()), always)); go(&c.sub, always, out) }
            HirKind::Repetition(r) => go(&r.sub, always && r.min > 0, out),
            HirKind::Concat(v) => v.iter().for_each(|h| go(h, always, out)),
            HirKind::Alternation(v) => v.iter().for_each(|h| go(h, false, out)),
            _ => {}
        }
    }
    go(&hir, true, &mut groups);
    let nfa = NFA::compiler().configure(NFA::config().nfa_size_limit(Some(1 << 22)).which_captures(WhichCaptures::All)).build_from_hir(&hir).map_err(|_| "this pattern is too large\nfix: make it smaller: a count such as `{1000}` writes its part out as often".to_string())?;
    Ok(Re { groups, nfa })
}

impl Re {
    /// As tables in C, under this name. With `all` also those that find where each group is.
    pub fn tables(&self, p: &str, name: &str) -> String {
        let mut out = String::new();
        // The states, each at its place in one array.
        let (mut at, mut n) = (vec![], 0);
        for s in self.nfa.states() {
            at.push(n as i32);
            n += match s { State::ByteRange { .. } => 4, State::Sparse(t) => 2 + 3 * t.transitions.len(), State::Dense(_) => unreachable!("only the lazy DFA makes these"), State::Look { .. } | State::Capture { .. } => 3, State::Union { alternates } => 2 + alternates.len(), State::BinaryUnion { .. } => 4, State::Fail { .. } | State::Match { .. } => 1 };
        }
        let mut v: Vec<i32> = vec![];
        let to = |s: &regex_automata::util::primitives::StateID| at[s.as_usize()];
        for s in self.nfa.states() {
            match s {
                State::ByteRange { trans: t } => v.extend([0, t.start as i32, t.end as i32, to(&t.next)]),
                State::Sparse(t) => { v.extend([1, t.transitions.len() as i32]); for t in t.transitions.iter() { v.extend([t.start as i32, t.end as i32, to(&t.next)]) } }
                State::Look { look, next } => v.extend([2, match look {
                    Look::Start => 0, Look::End => 1, Look::StartLF => 2, Look::EndLF => 3, Look::StartCRLF => 4, Look::EndCRLF => 5,
                    Look::WordAscii | Look::WordUnicode => 6, Look::WordAsciiNegate | Look::WordUnicodeNegate => 7,
                    Look::WordStartAscii | Look::WordStartUnicode => 8, Look::WordEndAscii | Look::WordEndUnicode => 9,
                    Look::WordStartHalfAscii | Look::WordStartHalfUnicode => 10, Look::WordEndHalfAscii | Look::WordEndHalfUnicode => 11,
                }, to(next)]),
                State::Union { alternates } => { v.extend([3, alternates.len() as i32]); v.extend(alternates.iter().map(to)) }
                State::BinaryUnion { alt1, alt2 } => v.extend([3, 2, to(alt1), to(alt2)]),
                State::Capture { next, slot, .. } => v.extend([4, slot.as_usize() as i32, to(next)]),
                State::Fail => v.push(5),
                State::Match { .. } => v.push(6),
                State::Dense(_) => unreachable!(),
            }
        }
        let list = |v: &[i32]| v.iter().map(|n| n.to_string()).collect::<Vec<_>>().join(",");
        writeln!(out, "static const int32_t {name}p[] = {{{}}};", list(&v)).unwrap();
        // The bytes that a match can start with.
        let (mut first, mut any) = ([false; 256], false);
        let (mut todo, mut seen) = (vec![self.nfa.start_anchored()], std::collections::HashSet::new());
        while let Some(s) = todo.pop() {
            if !seen.insert(s) { continue }
            match self.nfa.state(s) {
                State::ByteRange { trans: t } => (t.start..=t.end).for_each(|b| first[b as usize] = true),
                State::Sparse(t) => t.transitions.iter().for_each(|t| (t.start..=t.end).for_each(|b| first[b as usize] = true)),
                State::Look { next, .. } | State::Capture { next, .. } => todo.push(*next),
                State::Union { alternates } => todo.extend(alternates.iter().copied()),
                State::BinaryUnion { alt1, alt2 } => todo.extend([*alt1, *alt2]),
                State::Match { .. } => any = true,
                _ => {}
            }
        }
        if any { first = [true; 256] }
        writeln!(out, "static const uint8_t {name}f[] = {{{}}};", list(&first.map(|b| b as i32))).unwrap();
        let dfa = self.dfa(p);
        if let Some((cls, k, t, acc)) = &dfa {
            writeln!(out, "static const uint8_t {name}c[] = {{{}}};\nstatic const uint16_t {name}t[] = {{{}}};\nstatic const uint8_t {name}a[] = {{{}}};\nenum {{ {name}k = {k} }};", list(cls), list(t), list(acc)).unwrap();
        }
        let (c, t, a, k) = if dfa.is_some() { (format!("{name}c"), format!("{name}t"), format!("{name}a"), format!("{name}k")) } else { ("NULL".into(), "NULL".into(), "NULL".into(), "0".into()) };
        writeln!(out, "static const Re {name} = {{{name}p, {name}f, {c}, {t}, {a}, {k}, {}, {}, {}, {}}};", v.len(), at[self.nfa.start_anchored().as_usize()], self.groups.len() + 1, self.nfa.is_always_start_anchored()).unwrap();
        out
    }
    /// One step for each byte, when the table for it is small: the class of each byte, the classes, the next states, and
    /// whether a state is the end, 1 for a match and 2 for none.
    #[allow(clippy::type_complexity)]
    fn dfa(&self, p: &str) -> Option<([i32; 256], usize, Vec<i32>, Vec<i32>)> {
        if self.nfa.look_set_any().contains_word_unicode() { return None }
        let d = dense::Builder::new().configure(dense::Config::new().accelerate(false).minimize(true).start_kind(StartKind::Unanchored).match_kind(MatchKind::All).dfa_size_limit(Some(1 << 20)).determinize_size_limit(Some(1 << 21))).syntax(syntax::Config::new()).build(p).ok()?;
        let classes = d.byte_classes();
        let mut reps: Vec<u8> = vec![];
        let mut cls = [0i32; 256];
        for b in 0..=255u8 { let c = classes.get(b) as usize; if c >= reps.len() { reps.push(b) } cls[b as usize] = c as i32; }
        let k = reps.len() + 1;
        let start = d.start_state_forward(&Input::new("")).ok()?;
        let (mut ids, mut all, mut t) = (HashMap::from([(start, 0)]), vec![start], vec![]);
        let mut i = 0;
        while i < all.len() {
            let s = all[i];
            i += 1;
            let mut add = |n, all: &mut Vec<_>| *ids.entry(n).or_insert_with(|| { all.push(n); all.len() as i32 - 1 });
            for b in &reps { t.push(add(d.next_state(s, *b), &mut all)) }
            t.push(add(d.next_eoi_state(s), &mut all));
            if all.len() * k > 1 << 15 { return None }
        }
        Some((cls, k, t, all.iter().map(|s| if d.is_match_state(*s) { 1 } else if d.is_dead_state(*s) { 2 } else { 0 }).collect()))
    }
}
