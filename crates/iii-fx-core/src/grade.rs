//! Grades of `iii-fx-policy/src/grade.rs`, with the same order and discriminants.

use vstd::prelude::*;

verus! {

/// `unknown < self-declared < declared < confirmed < enforced`
#[derive(Clone, Copy, Debug)]
pub enum Earned {
    Unknown,
    SelfDeclared,
    Declared,
    Confirmed,
    Enforced,
}

/// The grade a tier requires: `self-declared` (1) to `proven` (5).
#[derive(Clone, Copy, Debug)]
pub enum Required {
    SelfDeclared,
    Declared,
    Confirmed,
    Enforced,
    Proven,
}

pub open spec fn erank(g: Earned) -> nat {
    match g {
        Earned::Unknown => 0,
        Earned::SelfDeclared => 1,
        Earned::Declared => 2,
        Earned::Confirmed => 3,
        Earned::Enforced => 4,
    }
}

pub open spec fn rrank(g: Required) -> nat {
    match g {
        Required::SelfDeclared => 1,
        Required::Declared => 2,
        Required::Confirmed => 3,
        Required::Enforced => 4,
        Required::Proven => 5,
    }
}

pub fn erank_of(g: Earned) -> (r: u8)
    ensures r as nat == erank(g),
{
    match g {
        Earned::Unknown => 0,
        Earned::SelfDeclared => 1,
        Earned::Declared => 2,
        Earned::Confirmed => 3,
        Earned::Enforced => 4,
    }
}

pub fn rrank_of(g: Required) -> (r: u8)
    ensures r as nat == rrank(g),
{
    match g {
        Required::SelfDeclared => 1,
        Required::Declared => 2,
        Required::Confirmed => 3,
        Required::Enforced => 4,
        Required::Proven => 5,
    }
}

/// `PolicyGrade::is_met_by`.
pub open spec fn met(required: Required, found: Earned) -> bool {
    erank(found) >= rrank(required)
}

pub fn is_met_by(required: Required, found: Earned) -> (r: bool)
    ensures r == met(required, found),
{
    erank_of(found) >= rrank_of(required)
}

pub fn required_max(a: Required, b: Required) -> (r: Required)
    ensures rrank(r) == if rrank(a) >= rrank(b) { rrank(a) } else { rrank(b) },
{
    if rrank_of(a) >= rrank_of(b) { a } else { b }
}

pub proof fn lemma_unknown_meets_nothing(required: Required)
    ensures !met(required, Earned::Unknown),
{
}

pub proof fn lemma_proven_is_never_met(found: Earned)
    ensures !met(Required::Proven, found),
{
}

/// More evidence never fails a requirement that less evidence met.
pub proof fn lemma_met_is_monotone(required: Required, low: Earned, high: Earned)
    requires met(required, low), erank(low) <= erank(high),
    ensures met(required, high),
{
}

pub open spec fn emin(a: nat, b: nat) -> nat {
    if a <= b { a } else { b }
}

/// The rank `run_grade` gives.
pub open spec fn run_rank(entry: Earned, ceiling: Earned, sealed: bool) -> nat {
    let capped = emin(emin(erank(entry), erank(ceiling)), 3);
    if sealed && capped == 3 { 4 } else { capped }
}

pub fn earned_min(a: Earned, b: Earned) -> (r: Earned)
    ensures erank(r) == emin(erank(a), erank(b)),
{
    if erank_of(a) <= erank_of(b) { a } else { b }
}

/// `run_grade`: the entry grade under its ceiling, and `enforced` only when that
/// is `confirmed` and the worker has a live seal now. Same body as the real one.
pub fn run_grade(entry: Earned, ceiling: Earned, sealed: bool) -> (r: Earned)
    ensures
        erank(r) == run_rank(entry, ceiling, sealed),
        // only a live seal over a confirmed, uncapped function gives enforced
        erank(r) == 4 <==> (sealed && erank(entry) >= 3 && erank(ceiling) >= 3),
        // below enforced, the result never passes the entry or the ceiling
        erank(r) < 4 ==> erank(r) <= erank(entry) && erank(r) <= erank(ceiling),
{
    let capped = earned_min(earned_min(entry, ceiling), Earned::Confirmed);
    if sealed && erank_of(capped) == 3 {
        Earned::Enforced
    } else {
        capped
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Link {
    pub earned: Earned,
    pub ceiling: Earned,
    pub sealed: bool,
}

/// The grade of a chain (`CallBuilder`): the lowest `run_grade` of its links,
/// `unknown` with no link.
pub fn chain_grade(links: &Vec<Link>) -> (r: Earned)
    ensures
        links.len() == 0 ==> erank(r) == 0,
        forall|i: int| 0 <= i < links.len()
            ==> erank(r) <= #[trigger] run_rank(links@[i].earned, links@[i].ceiling, links@[i].sealed),
        links.len() > 0 ==> exists|i: int| 0 <= i < links.len()
            && erank(r) == #[trigger] run_rank(links@[i].earned, links@[i].ceiling, links@[i].sealed),
{
    if links.len() == 0 {
        return Earned::Unknown;
    }
    let mut lowest = run_grade(links[0].earned, links[0].ceiling, links[0].sealed);
    let mut i: usize = 1;
    while i < links.len()
        invariant
            1 <= i <= links.len(),
            forall|j: int| 0 <= j < i
                ==> erank(lowest) <= #[trigger] run_rank(links@[j].earned, links@[j].ceiling, links@[j].sealed),
            exists|j: int| 0 <= j < i
                && erank(lowest) == #[trigger] run_rank(links@[j].earned, links@[j].ceiling, links@[j].sealed),
        decreases links.len() - i,
    {
        let g = run_grade(links[i].earned, links[i].ceiling, links[i].sealed);
        if erank_of(g) < erank_of(lowest) {
            lowest = g;
        }
        i += 1;
    }
    lowest
}

} // verus!
