//! The decision of `iii-fx-policy/src/evaluate.rs`, allow or deny.
//!
//! `scope_allows` states the rule declaratively ("some tier of the scope allows
//! each item at the grade the chain has"). `check_scope` follows the real code:
//! per item it takes the cheapest covering tier and tests that grade. The proofs
//! show the two agree, and give the laws of section "How limits combine" in the
//! crate README.

use crate::grade::*;
use vstd::prelude::*;

verus! {

#[derive(Clone, Copy, Debug)]
pub enum Level {
    Read,
    Write,
    Delete,
}

/// `worker:Type`, both parts interned.
#[derive(Clone, Copy, Debug)]
pub struct Effect {
    pub worker: u32,
    pub kind: u32,
}

/// One item of a read, write or delete list: `worker` or `worker:Type`.
#[derive(Clone, Copy, Debug)]
pub enum Selector {
    Worker(u32),
    Exact(u32, u32),
}

#[derive(Debug)]
pub enum SelectorGrant {
    All,
    Named(Vec<Selector>),
}

#[derive(Debug)]
pub enum IdGrant {
    All,
    Named(Vec<u32>),
}

/// `Limit`. `None` is a key the tier left out: closed.
#[derive(Debug)]
pub struct Limit {
    pub read: Option<SelectorGrant>,
    pub write: Option<SelectorGrant>,
    pub delete: Option<SelectorGrant>,
    pub io: bool,
    pub connects: Option<IdGrant>,
}

/// `NamedTier`, without its name.
#[derive(Debug)]
pub struct Tier {
    pub limit: Limit,
    pub grade: Required,
    pub unknown: Option<IdGrant>,
}

/// `ScopeLimit`: the tiers of one origin.
#[derive(Debug)]
pub struct Scope {
    pub tiers: Vec<Tier>,
}

/// `CallSummary`.
#[derive(Debug)]
pub struct Call {
    pub function_id: u32,
    pub read: Vec<Effect>,
    pub write: Vec<Effect>,
    pub delete: Vec<Effect>,
    pub connects: Vec<u32>,
    pub unnamed_connections: u32,
    pub io: bool,
    pub grade: Earned,
    pub unknown: Vec<u32>,
}

// ---- grants and limits --------------------------------------------------------

pub open spec fn matches(s: Selector, e: Effect) -> bool {
    match s {
        Selector::Worker(w) => w == e.worker,
        Selector::Exact(w, k) => w == e.worker && k == e.kind,
    }
}

pub open spec fn selector_admits(g: Option<SelectorGrant>, e: Effect) -> bool {
    match g {
        None => false,
        Some(SelectorGrant::All) => true,
        Some(SelectorGrant::Named(v)) => named_selectors_admit(v@, e),
    }
}

pub open spec fn named_selectors_admit(v: Seq<Selector>, e: Effect) -> bool {
    exists|i: int| 0 <= i < v.len() && matches(#[trigger] v[i], e)
}

pub open spec fn id_admits(g: Option<IdGrant>, x: u32) -> bool {
    match g {
        None => false,
        Some(IdGrant::All) => true,
        Some(IdGrant::Named(v)) => named_ids_admit(v@, x),
    }
}

pub open spec fn named_ids_admit(v: Seq<u32>, x: u32) -> bool {
    exists|i: int| 0 <= i < v.len() && #[trigger] v[i] == x
}

/// `Limit::covers`: a grant on a higher level covers a lower one.
pub open spec fn covers(l: Limit, level: Level, e: Effect) -> bool {
    match level {
        Level::Read => selector_admits(l.read, e) || selector_admits(l.write, e) || selector_admits(l.delete, e),
        Level::Write => selector_admits(l.write, e) || selector_admits(l.delete, e),
        Level::Delete => selector_admits(l.delete, e),
    }
}

pub open spec fn connects_all(l: Limit) -> bool {
    match l.connects {
        Some(IdGrant::All) => true,
        _ => false,
    }
}

pub open spec fn nmax(a: nat, b: nat) -> nat {
    if a >= b { a } else { b }
}

/// `NamedTier::connection_grade`: a listed connection needs `confirmed` at least.
pub open spec fn connection_rank(t: Tier) -> nat {
    if connects_all(t.limit) { rrank(t.grade) } else { nmax(rrank(t.grade), 3) }
}

fn selector_matches(s: Selector, e: Effect) -> (r: bool)
    ensures r == matches(s, e),
{
    match s {
        Selector::Worker(w) => w == e.worker,
        Selector::Exact(w, k) => w == e.worker && k == e.kind,
    }
}

fn selectors_admit(v: &Vec<Selector>, e: Effect) -> (r: bool)
    ensures r == named_selectors_admit(v@, e),
{
    let mut i: usize = 0;
    while i < v.len()
        invariant
            i <= v.len(),
            forall|j: int| 0 <= j < i ==> !matches(#[trigger] v@[j], e),
        decreases v.len() - i,
    {
        if selector_matches(v[i], e) {
            assert(matches(v@[i as int], e));
            return true;
        }
        i += 1;
    }
    false
}

fn selector_grant_admits(g: &Option<SelectorGrant>, e: Effect) -> (r: bool)
    ensures r == selector_admits(*g, e),
{
    match g {
        None => false,
        Some(SelectorGrant::All) => true,
        Some(SelectorGrant::Named(v)) => selectors_admit(v, e),
    }
}

fn ids_admit(v: &Vec<u32>, x: u32) -> (r: bool)
    ensures r == named_ids_admit(v@, x),
{
    let mut i: usize = 0;
    while i < v.len()
        invariant
            i <= v.len(),
            forall|j: int| 0 <= j < i ==> #[trigger] v@[j] != x,
        decreases v.len() - i,
    {
        if v[i] == x {
            assert(v@[i as int] == x);
            return true;
        }
        i += 1;
    }
    false
}

fn id_grant_admits(g: &Option<IdGrant>, x: u32) -> (r: bool)
    ensures r == id_admits(*g, x),
{
    match g {
        None => false,
        Some(IdGrant::All) => true,
        Some(IdGrant::Named(v)) => ids_admit(v, x),
    }
}

fn limit_covers(l: &Limit, level: Level, e: Effect) -> (r: bool)
    ensures r == covers(*l, level, e),
{
    match level {
        Level::Read => selector_grant_admits(&l.read, e) || selector_grant_admits(&l.write, e)
            || selector_grant_admits(&l.delete, e),
        Level::Write => selector_grant_admits(&l.write, e) || selector_grant_admits(&l.delete, e),
        Level::Delete => selector_grant_admits(&l.delete, e),
    }
}

fn limit_connects_all(l: &Limit) -> (r: bool)
    ensures r == connects_all(*l),
{
    match &l.connects {
        Some(IdGrant::All) => true,
        _ => false,
    }
}

// ---- items and their cheapest requirement -------------------------------------

/// One thing a scope must allow, as the checks of `check_scope` list them.
#[derive(Clone, Copy, Debug)]
pub enum Item {
    Effect(Level, Effect),
    Io,
    Connection(u32),
    UnnamedConnection,
    ChainFloor,
    ConnectionAbsence,
}

/// The grade tier `t` requires for `item`, or `None` when it does not cover it.
pub open spec fn req(t: Tier, item: Item) -> Option<nat> {
    match item {
        Item::Effect(level, e) => if covers(t.limit, level, e) { Some(rrank(t.grade)) } else { None },
        Item::Io => if t.limit.io { Some(rrank(t.grade)) } else { None },
        Item::Connection(c) => if id_admits(t.limit.connects, c) { Some(connection_rank(t)) } else { None },
        Item::UnnamedConnection => if connects_all(t.limit) { Some(rrank(t.grade)) } else { None },
        Item::ChainFloor => Some(rrank(t.grade)),
        Item::ConnectionAbsence => Some(connection_rank(t)),
    }
}

pub open spec fn met_at(r: Option<nat>, found: Earned) -> bool {
    match r {
        Some(g) => erank(found) >= g,
        None => false,
    }
}

/// Some tier allows `item` at the grade the chain has.
pub open spec fn item_ok(tiers: Seq<Tier>, item: Item, found: Earned) -> bool {
    exists|i: int| 0 <= i < tiers.len() && met_at(#[trigger] req(tiers[i], item), found)
}

fn tier_req(t: &Tier, item: Item) -> (r: Option<u8>)
    ensures
        match r {
            Some(g) => req(*t, item) == Some(g as nat),
            None => req(*t, item) == None::<nat>,
        },
{
    let grade = rrank_of(t.grade);
    let connection = if limit_connects_all(&t.limit) || grade >= 3 { grade } else { 3 };
    match item {
        Item::Effect(level, e) => if limit_covers(&t.limit, level, e) { Some(grade) } else { None },
        Item::Io => if t.limit.io { Some(grade) } else { None },
        Item::Connection(c) => if id_grant_admits(&t.limit.connects, c) { Some(connection) } else { None },
        Item::UnnamedConnection => if limit_connects_all(&t.limit) { Some(grade) } else { None },
        Item::ChainFloor => Some(grade),
        Item::ConnectionAbsence => Some(connection),
    }
}

/// `cheapest`: the lowest requirement among the tiers that cover `item`.
fn cheapest(tiers: &Vec<Tier>, item: Item) -> (r: Option<u8>)
    ensures
        match r {
            None => forall|j: int| 0 <= j < tiers.len() ==> #[trigger] req(tiers@[j], item) == None::<nat>,
            Some(g) => (exists|j: int| 0 <= j < tiers.len() && #[trigger] req(tiers@[j], item) == Some(g as nat))
                && forall|j: int| 0 <= j < tiers.len() ==> match #[trigger] req(tiers@[j], item) {
                    Some(h) => g as nat <= h,
                    None => true,
                },
        },
{
    let mut best: Option<u8> = None;
    let mut i: usize = 0;
    while i < tiers.len()
        invariant
            i <= tiers.len(),
            match best {
                None => forall|j: int| 0 <= j < i ==> #[trigger] req(tiers@[j], item) == None::<nat>,
                Some(g) => (exists|j: int| 0 <= j < i && #[trigger] req(tiers@[j], item) == Some(g as nat))
                    && forall|j: int| 0 <= j < i ==> match #[trigger] req(tiers@[j], item) {
                        Some(h) => g as nat <= h,
                        None => true,
                    },
            },
        decreases tiers.len() - i,
    {
        let here = tier_req(&tiers[i], item);
        match here {
            Some(g) => {
                assert(req(tiers@[i as int], item) == Some(g as nat));
                match best {
                    None => { best = Some(g); },
                    Some(b) => { if g < b { best = Some(g); } },
                }
            },
            None => {},
        }
        i += 1;
    }
    best
}

/// The real code's test: the cheapest covering grade is met by `found`.
/// Proven equal to "some covering tier is met".
fn item_passes(tiers: &Vec<Tier>, item: Item, found: Earned) -> (r: bool)
    ensures r == item_ok(tiers@, item, found),
{
    match cheapest(tiers, item) {
        None => {
            assert(!item_ok(tiers@, item, found)) by {
                assert forall|i: int| 0 <= i < tiers@.len() implies !met_at(#[trigger] req(tiers@[i], item), found) by {
                    assert(req(tiers@[i], item) == None::<nat>);
                }
            }
            false
        },
        Some(g) => {
            let ok = erank_of(found) >= g;
            proof {
                if ok {
                    let j = choose|j: int| 0 <= j < tiers.len() && #[trigger] req(tiers@[j], item) == Some(g as nat);
                    assert(met_at(req(tiers@[j], item), found));
                } else {
                    assert forall|i: int| 0 <= i < tiers@.len() implies !met_at(#[trigger] req(tiers@[i], item), found) by {
                        match req(tiers@[i], item) {
                            Some(h) => { assert(g as nat <= h); },
                            None => {},
                        }
                    }
                }
            }
            ok
        },
    }
}

// ---- the call -----------------------------------------------------------------

/// `CallSummary::effective_grade`: any unknown function makes it `unknown`.
pub open spec fn found(c: Call) -> Earned {
    if c.unknown.len() == 0 { c.grade } else { Earned::Unknown }
}

pub open spec fn has_known_effects(c: Call) -> bool {
    !(c.read.len() == 0 && c.write.len() == 0 && c.delete.len() == 0 && c.connects.len() == 0
        && c.unnamed_connections == 0 && !c.io)
}

pub open spec fn explicit_target(c: Call) -> bool {
    exists|i: int| 0 <= i < c.unknown.len() && #[trigger] c.unknown@[i] == c.function_id
}

pub open spec fn unknown_admitted(tiers: Seq<Tier>, f: u32) -> bool {
    exists|i: int| 0 <= i < tiers.len() && id_admits(#[trigger] tiers[i].unknown, f)
}

pub open spec fn unknown_open(tiers: Seq<Tier>, c: Call) -> bool {
    explicit_target(c) && exists|i: int| 0 <= i < tiers.len()
        && connects_all(#[trigger] tiers[i].limit) && id_admits(tiers[i].unknown, c.function_id)
}

pub open spec fn effects_ok(tiers: Seq<Tier>, level: Level, effects: Seq<Effect>, f: Earned) -> bool {
    forall|j: int| 0 <= j < effects.len() ==> item_ok(tiers, Item::Effect(level, #[trigger] effects[j]), f)
}

/// What one scope allows, stated as a rule: every unknown function is admitted
/// by a tier, and every item is allowed by some tier at the chain's grade.
pub open spec fn scope_allows_at(tiers: Seq<Tier>, c: Call, f: Earned) -> bool {
    &&& forall|j: int| 0 <= j < c.unknown.len() ==> unknown_admitted(tiers, #[trigger] c.unknown@[j])
    &&& effects_ok(tiers, Level::Read, c.read@, f)
    &&& effects_ok(tiers, Level::Write, c.write@, f)
    &&& effects_ok(tiers, Level::Delete, c.delete@, f)
    &&& c.io ==> item_ok(tiers, Item::Io, f)
    &&& forall|j: int| 0 <= j < c.connects.len() ==> item_ok(tiers, Item::Connection(#[trigger] c.connects@[j]), f)
    &&& c.unnamed_connections > 0 ==> item_ok(tiers, Item::UnnamedConnection, f)
    &&& (!has_known_effects(c) && !explicit_target(c)) ==> item_ok(tiers, Item::ChainFloor, f)
    &&& (c.connects.len() == 0 && c.unnamed_connections == 0) ==> (unknown_open(tiers, c)
        || item_ok(tiers, Item::UnnamedConnection, f) || item_ok(tiers, Item::ConnectionAbsence, f))
}

pub open spec fn scope_allows(tiers: Seq<Tier>, c: Call) -> bool {
    scope_allows_at(tiers, c, found(c))
}

/// `evaluate`: every scope of the path must allow the call.
pub open spec fn path_allows(path: Seq<Scope>, c: Call) -> bool {
    forall|k: int| 0 <= k < path.len() ==> scope_allows(#[trigger] path[k].tiers@, c)
}

fn contains(v: &Vec<u32>, x: u32) -> (r: bool)
    ensures r == exists|i: int| 0 <= i < v.len() && #[trigger] v@[i] == x,
{
    let mut i: usize = 0;
    while i < v.len()
        invariant
            i <= v.len(),
            forall|j: int| 0 <= j < i ==> #[trigger] v@[j] != x,
        decreases v.len() - i,
    {
        if v[i] == x {
            return true;
        }
        i += 1;
    }
    false
}

fn unknown_admitted_exec(tiers: &Vec<Tier>, f: u32) -> (r: bool)
    ensures r == unknown_admitted(tiers@, f),
{
    let mut i: usize = 0;
    while i < tiers.len()
        invariant
            i <= tiers.len(),
            forall|j: int| 0 <= j < i ==> !id_admits(#[trigger] tiers@[j].unknown, f),
        decreases tiers.len() - i,
    {
        if id_grant_admits(&tiers[i].unknown, f) {
            return true;
        }
        i += 1;
    }
    false
}

fn unknown_open_exec(tiers: &Vec<Tier>, c: &Call) -> (r: bool)
    ensures r == unknown_open(tiers@, *c),
{
    if !contains(&c.unknown, c.function_id) {
        return false;
    }
    let mut i: usize = 0;
    while i < tiers.len()
        invariant
            i <= tiers.len(),
            explicit_target(*c),
            forall|j: int| 0 <= j < i ==> !(connects_all(#[trigger] tiers@[j].limit)
                && id_admits(tiers@[j].unknown, c.function_id)),
        decreases tiers.len() - i,
    {
        if limit_connects_all(&tiers[i].limit) && id_grant_admits(&tiers[i].unknown, c.function_id) {
            assert(connects_all(tiers@[i as int].limit) && id_admits(tiers@[i as int].unknown, c.function_id));
            return true;
        }
        i += 1;
    }
    false
}

fn all_unknown_admitted(tiers: &Vec<Tier>, c: &Call) -> (r: bool)
    ensures r == forall|j: int| 0 <= j < c.unknown.len() ==> unknown_admitted(tiers@, #[trigger] c.unknown@[j]),
{
    let mut i: usize = 0;
    while i < c.unknown.len()
        invariant
            i <= c.unknown.len(),
            forall|j: int| 0 <= j < i ==> unknown_admitted(tiers@, #[trigger] c.unknown@[j]),
        decreases c.unknown.len() - i,
    {
        if !unknown_admitted_exec(tiers, c.unknown[i]) {
            return false;
        }
        i += 1;
    }
    true
}

fn effects_pass(tiers: &Vec<Tier>, level: Level, effects: &Vec<Effect>, f: Earned) -> (r: bool)
    ensures r == effects_ok(tiers@, level, effects@, f),
{
    let mut i: usize = 0;
    while i < effects.len()
        invariant
            i <= effects.len(),
            forall|j: int| 0 <= j < i ==> item_ok(tiers@, Item::Effect(level, #[trigger] effects@[j]), f),
        decreases effects.len() - i,
    {
        if !item_passes(tiers, Item::Effect(level, effects[i]), f) {
            return false;
        }
        i += 1;
    }
    true
}

fn connections_pass(tiers: &Vec<Tier>, connects: &Vec<u32>, f: Earned) -> (r: bool)
    ensures r == forall|j: int| 0 <= j < connects.len() ==> item_ok(tiers@, Item::Connection(#[trigger] connects@[j]), f),
{
    let mut i: usize = 0;
    while i < connects.len()
        invariant
            i <= connects.len(),
            forall|j: int| 0 <= j < i ==> item_ok(tiers@, Item::Connection(#[trigger] connects@[j]), f),
        decreases connects.len() - i,
    {
        if !item_passes(tiers, Item::Connection(connects[i]), f) {
            return false;
        }
        i += 1;
    }
    true
}

/// `check_scope`, allow or deny. A scope holds at least one tier: the real code
/// allows every call over an empty list (`tiers.first()?`) and relies on
/// `ScopeLimit::new` to refuse one, so the model takes it as a precondition.
pub fn check_scope(tiers: &Vec<Tier>, c: &Call) -> (r: bool)
    requires tiers.len() > 0,
    ensures r == scope_allows(tiers@, *c),
{
    let f = if c.unknown.len() == 0 { c.grade } else { Earned::Unknown };
    let known = !(c.read.len() == 0 && c.write.len() == 0 && c.delete.len() == 0 && c.connects.len() == 0
        && c.unnamed_connections == 0 && !c.io);
    let explicit = contains(&c.unknown, c.function_id);
    let no_connection = c.connects.len() == 0 && c.unnamed_connections == 0;

    all_unknown_admitted(tiers, c)
        && effects_pass(tiers, Level::Read, &c.read, f)
        && effects_pass(tiers, Level::Write, &c.write, f)
        && effects_pass(tiers, Level::Delete, &c.delete, f)
        && (!c.io || item_passes(tiers, Item::Io, f))
        && connections_pass(tiers, &c.connects, f)
        && (c.unnamed_connections == 0 || item_passes(tiers, Item::UnnamedConnection, f))
        && (known || explicit || item_passes(tiers, Item::ChainFloor, f))
        && (!no_connection || unknown_open_exec(tiers, c)
            || item_passes(tiers, Item::UnnamedConnection, f)
            || item_passes(tiers, Item::ConnectionAbsence, f))
}

/// `evaluate`, allow or deny.
pub fn evaluate(path: &Vec<Scope>, c: &Call) -> (r: bool)
    requires forall|k: int| 0 <= k < path.len() ==> (#[trigger] path@[k]).tiers.len() > 0,
    ensures r == path_allows(path@, *c),
{
    let mut k: usize = 0;
    while k < path.len()
        invariant
            k <= path.len(),
            forall|j: int| 0 <= j < path.len() ==> (#[trigger] path@[j]).tiers.len() > 0,
            forall|j: int| 0 <= j < k ==> scope_allows(#[trigger] path@[j].tiers@, *c),
        decreases path.len() - k,
    {
        if !check_scope(&path[k].tiers, c) {
            return false;
        }
        k += 1;
    }
    true
}

// ---- laws -----------------------------------------------------------------------

/// `delete` covers `write`, and `write` covers `read`.
pub proof fn lemma_higher_level_covers_lower(l: Limit, e: Effect)
    ensures
        covers(l, Level::Delete, e) ==> covers(l, Level::Write, e),
        covers(l, Level::Write, e) ==> covers(l, Level::Read, e),
{
}

/// Every scope of a path must allow the call: `evaluate(p1 ++ p2)` allows exactly
/// when both parts allow, so a scope added to a given path can only refuse more.
/// How `graph.rs` builds the path (omitted scopes, entry and guard, `joined`) is
/// not modeled.
pub proof fn lemma_path_is_an_intersection(p1: Seq<Scope>, p2: Seq<Scope>, c: Call)
    ensures path_allows(p1 + p2, c) <==> (path_allows(p1, c) && path_allows(p2, c)),
{
    let p = p1 + p2;
    if path_allows(p, c) {
        assert forall|k: int| 0 <= k < p1.len() implies scope_allows(#[trigger] p1[k].tiers@, c) by {
            assert(p[k] == p1[k]);
        }
        assert forall|k: int| 0 <= k < p2.len() implies scope_allows(#[trigger] p2[k].tiers@, c) by {
            assert(p[p1.len() + k] == p2[k]);
        }
    }
    if path_allows(p1, c) && path_allows(p2, c) {
        assert forall|k: int| 0 <= k < p.len() implies scope_allows(#[trigger] p[k].tiers@, c) by {
            if k < p1.len() {
                assert(p[k] == p1[k]);
            } else {
                assert(p[k] == p2[k - p1.len()]);
            }
        }
    }
}

proof fn lemma_item_ok_grows(tiers: Seq<Tier>, t: Tier, item: Item, f: Earned)
    requires item_ok(tiers, item, f),
    ensures item_ok(tiers.push(t), item, f),
{
    let i = choose|i: int| 0 <= i < tiers.len() && met_at(#[trigger] req(tiers[i], item), f);
    assert(tiers.push(t)[i] == tiers[i]);
}

/// Inside one scope, tiers add permissions: a tier more never refuses a call
/// that the scope allowed.
pub proof fn lemma_more_tiers_never_refuse(tiers: Seq<Tier>, t: Tier, c: Call)
    requires scope_allows(tiers, c),
    ensures scope_allows(tiers.push(t), c),
{
    let more = tiers.push(t);
    let f = found(c);
    assert forall|j: int| 0 <= j < c.unknown.len() implies unknown_admitted(more, #[trigger] c.unknown@[j]) by {
        let i = choose|i: int| 0 <= i < tiers.len() && id_admits(#[trigger] tiers[i].unknown, c.unknown@[j]);
        assert(more[i] == tiers[i]);
    }
    assert forall|j: int| 0 <= j < c.read.len() implies item_ok(more, Item::Effect(Level::Read, #[trigger] c.read@[j]), f) by {
        lemma_item_ok_grows(tiers, t, Item::Effect(Level::Read, c.read@[j]), f);
    }
    assert forall|j: int| 0 <= j < c.write.len() implies item_ok(more, Item::Effect(Level::Write, #[trigger] c.write@[j]), f) by {
        lemma_item_ok_grows(tiers, t, Item::Effect(Level::Write, c.write@[j]), f);
    }
    assert forall|j: int| 0 <= j < c.delete.len() implies item_ok(more, Item::Effect(Level::Delete, #[trigger] c.delete@[j]), f) by {
        lemma_item_ok_grows(tiers, t, Item::Effect(Level::Delete, c.delete@[j]), f);
    }
    assert forall|j: int| 0 <= j < c.connects.len() implies item_ok(more, Item::Connection(#[trigger] c.connects@[j]), f) by {
        lemma_item_ok_grows(tiers, t, Item::Connection(c.connects@[j]), f);
    }
    if c.io {
        lemma_item_ok_grows(tiers, t, Item::Io, f);
    }
    if item_ok(tiers, Item::UnnamedConnection, f) {
        lemma_item_ok_grows(tiers, t, Item::UnnamedConnection, f);
    }
    if item_ok(tiers, Item::ChainFloor, f) {
        lemma_item_ok_grows(tiers, t, Item::ChainFloor, f);
    }
    if item_ok(tiers, Item::ConnectionAbsence, f) {
        lemma_item_ok_grows(tiers, t, Item::ConnectionAbsence, f);
    }
    if unknown_open(tiers, c) {
        let i = choose|i: int| 0 <= i < tiers.len()
            && connects_all(#[trigger] tiers[i].limit) && id_admits(tiers[i].unknown, c.function_id);
        assert(more[i] == tiers[i]);
    }
}

proof fn lemma_item_ok_rises(tiers: Seq<Tier>, item: Item, low: Earned, high: Earned)
    requires item_ok(tiers, item, low), erank(low) <= erank(high),
    ensures item_ok(tiers, item, high),
{
    let i = choose|i: int| 0 <= i < tiers.len() && met_at(#[trigger] req(tiers[i], item), low);
}

/// A higher chain grade never refuses a call that a lower one allowed. (Other
/// evidence, such as more effects from `joined`, can refuse; it is not this law.)
pub proof fn lemma_higher_chain_grade_never_refuses(tiers: Seq<Tier>, c: Call, low: Earned, high: Earned)
    requires scope_allows_at(tiers, c, low), erank(low) <= erank(high),
    ensures scope_allows_at(tiers, c, high),
{
    assert forall|j: int| 0 <= j < c.read.len() implies item_ok(tiers, Item::Effect(Level::Read, #[trigger] c.read@[j]), high) by {
        lemma_item_ok_rises(tiers, Item::Effect(Level::Read, c.read@[j]), low, high);
    }
    assert forall|j: int| 0 <= j < c.write.len() implies item_ok(tiers, Item::Effect(Level::Write, #[trigger] c.write@[j]), high) by {
        lemma_item_ok_rises(tiers, Item::Effect(Level::Write, c.write@[j]), low, high);
    }
    assert forall|j: int| 0 <= j < c.delete.len() implies item_ok(tiers, Item::Effect(Level::Delete, #[trigger] c.delete@[j]), high) by {
        lemma_item_ok_rises(tiers, Item::Effect(Level::Delete, c.delete@[j]), low, high);
    }
    assert forall|j: int| 0 <= j < c.connects.len() implies item_ok(tiers, Item::Connection(#[trigger] c.connects@[j]), high) by {
        lemma_item_ok_rises(tiers, Item::Connection(c.connects@[j]), low, high);
    }
    if c.io {
        lemma_item_ok_rises(tiers, Item::Io, low, high);
    }
    if item_ok(tiers, Item::UnnamedConnection, low) {
        lemma_item_ok_rises(tiers, Item::UnnamedConnection, low, high);
    }
    if item_ok(tiers, Item::ChainFloor, low) {
        lemma_item_ok_rises(tiers, Item::ChainFloor, low, high);
    }
    if item_ok(tiers, Item::ConnectionAbsence, low) {
        lemma_item_ok_rises(tiers, Item::ConnectionAbsence, low, high);
    }
}

proof fn lemma_nothing_is_ok_at_unknown(tiers: Seq<Tier>, item: Item)
    ensures !item_ok(tiers, item, Earned::Unknown),
{
    assert forall|i: int| 0 <= i < tiers.len() implies !met_at(#[trigger] req(tiers[i], item), Earned::Unknown) by {
        assert(rrank(tiers[i].grade) >= 1);
    }
}

/// An admitted unknown function admits only itself: a scope allows a chain that
/// reaches an unknown function only when the chain has no known effect, no io
/// and no connection. The exception never authorizes an effect of the chain.
pub proof fn lemma_unknown_admits_no_effect(tiers: Seq<Tier>, c: Call)
    requires scope_allows(tiers, c), c.unknown.len() > 0,
    ensures !has_known_effects(c),
{
    assert(found(c) == Earned::Unknown);
    if c.read.len() > 0 {
        lemma_nothing_is_ok_at_unknown(tiers, Item::Effect(Level::Read, c.read@[0]));
    }
    if c.write.len() > 0 {
        lemma_nothing_is_ok_at_unknown(tiers, Item::Effect(Level::Write, c.write@[0]));
    }
    if c.delete.len() > 0 {
        lemma_nothing_is_ok_at_unknown(tiers, Item::Effect(Level::Delete, c.delete@[0]));
    }
    if c.connects.len() > 0 {
        lemma_nothing_is_ok_at_unknown(tiers, Item::Connection(c.connects@[0]));
    }
    lemma_nothing_is_ok_at_unknown(tiers, Item::Io);
    lemma_nothing_is_ok_at_unknown(tiers, Item::UnnamedConnection);
}

/// A tier that requires `proven` meets no item: no chain earns it.
pub proof fn lemma_proven_tier_meets_no_item(t: Tier, item: Item, f: Earned)
    requires t.grade == Required::Proven,
    ensures !met_at(req(t, item), f),
{
}

/// A scope whose tiers all require `proven` still allows one kind of call: an
/// explicitly admitted unknown target with no known effect, through
/// `unknown_open`, which checks no grade. It allows nothing else.
pub proof fn lemma_proven_scope_allows_only_an_open_unknown_target(tiers: Seq<Tier>, c: Call)
    requires
        scope_allows(tiers, c),
        forall|i: int| 0 <= i < tiers.len() ==> (#[trigger] tiers[i]).grade == Required::Proven,
    ensures
        !has_known_effects(c),
        unknown_open(tiers, c),
{
    let f = found(c);
    assert forall|item: Item| !item_ok(tiers, item, f) by {
        assert forall|i: int| 0 <= i < tiers.len() implies !met_at(#[trigger] req(tiers[i], item), f) by {
            assert(tiers[i].grade == Required::Proven);
        }
    }
    if c.read.len() > 0 {
        assert(!item_ok(tiers, Item::Effect(Level::Read, c.read@[0]), f));
    }
    if c.write.len() > 0 {
        assert(!item_ok(tiers, Item::Effect(Level::Write, c.write@[0]), f));
    }
    if c.delete.len() > 0 {
        assert(!item_ok(tiers, Item::Effect(Level::Delete, c.delete@[0]), f));
    }
    if c.connects.len() > 0 {
        assert(!item_ok(tiers, Item::Connection(c.connects@[0]), f));
    }
    assert(!item_ok(tiers, Item::Io, f));
    assert(!item_ok(tiers, Item::UnnamedConnection, f));
    assert(!item_ok(tiers, Item::ChainFloor, f));
    assert(!item_ok(tiers, Item::ConnectionAbsence, f));
}

} // verus!
