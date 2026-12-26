//! The verified model and `iii-fx-policy` must decide the same. The proofs hold
//! for the model; these tests tie the model to the real code.

use std::collections::HashMap;

use iii_fx_core::grade as g;
use iii_fx_core::policy as m;
use iii_fx_policy as p;
use serde_json::{Value, json};

#[derive(Default)]
struct Ids(HashMap<String, u32>);

impl Ids {
    fn id(&mut self, key: String) -> u32 {
        let next = self.0.len() as u32;
        *self.0.entry(key).or_insert(next)
    }
}

fn earned(text: &str) -> g::Earned {
    match text {
        "unknown" => g::Earned::Unknown,
        "self-declared" => g::Earned::SelfDeclared,
        "declared" => g::Earned::Declared,
        "confirmed" => g::Earned::Confirmed,
        other => panic!("not a file grade: {other}"),
    }
}

fn from_real(grade: p::EarnedGrade) -> g::Earned {
    match grade {
        p::EarnedGrade::Unknown => g::Earned::Unknown,
        p::EarnedGrade::SelfDeclared => g::Earned::SelfDeclared,
        p::EarnedGrade::Declared => g::Earned::Declared,
        p::EarnedGrade::Confirmed => g::Earned::Confirmed,
        p::EarnedGrade::Enforced => g::Earned::Enforced,
    }
}

fn required(text: &str) -> g::Required {
    match text {
        "self-declared" => g::Required::SelfDeclared,
        "declared" => g::Required::Declared,
        "confirmed" => g::Required::Confirmed,
        "enforced" => g::Required::Enforced,
        "proven" => g::Required::Proven,
        other => panic!("not a policy grade: {other}"),
    }
}

fn effect(ids: &mut Ids, text: &str) -> m::Effect {
    let (worker, kind) = text.split_once(':').expect("worker:Type");
    m::Effect {
        worker: ids.id(format!("w:{worker}")),
        kind: ids.id(format!("k:{kind}")),
    }
}

fn selector(ids: &mut Ids, text: &str) -> m::Selector {
    match text.split_once(':') {
        Some((worker, kind)) => {
            m::Selector::Exact(ids.id(format!("w:{worker}")), ids.id(format!("k:{kind}")))
        }
        None => m::Selector::Worker(ids.id(format!("w:{text}"))),
    }
}

fn texts(value: &Value) -> Vec<&str> {
    value
        .as_array()
        .expect("a list")
        .iter()
        .map(|v| v.as_str().expect("a name"))
        .collect()
}

fn selector_grant(ids: &mut Ids, value: Option<&Value>) -> Option<m::SelectorGrant> {
    value.map(|v| match v.as_str() {
        Some("all") => m::SelectorGrant::All,
        _ => m::SelectorGrant::Named(texts(v).into_iter().map(|t| selector(ids, t)).collect()),
    })
}

fn id_grant(ids: &mut Ids, space: &str, value: Option<&Value>) -> Option<m::IdGrant> {
    value.map(|v| match v.as_str() {
        Some("all") => m::IdGrant::All,
        _ => m::IdGrant::Named(
            texts(v)
                .into_iter()
                .map(|t| ids.id(format!("{space}:{t}")))
                .collect(),
        ),
    })
}

fn tier(ids: &mut Ids, value: &Value) -> m::Tier {
    let effects = &value["effects"];
    m::Tier {
        limit: m::Limit {
            read: selector_grant(ids, effects.get("read")),
            write: selector_grant(ids, effects.get("write")),
            delete: selector_grant(ids, effects.get("delete")),
            io: effects.get("io") == Some(&json!(true)),
            connects: id_grant(ids, "c", effects.get("connects")),
        },
        grade: required(value["grade"].as_str().unwrap()),
        unknown: id_grant(ids, "f", value.get("unknown")),
    }
}

fn model_path(ids: &mut Ids, path: &Value) -> Vec<m::Scope> {
    path.as_array()
        .unwrap()
        .iter()
        .map(|scope| m::Scope {
            tiers: scope["tiers"]
                .as_array()
                .unwrap()
                .iter()
                .map(|t| tier(ids, t))
                .collect(),
        })
        .collect()
}

fn model_call_from_json(ids: &mut Ids, call: &Value) -> m::Call {
    let effects = |ids: &mut Ids, key: &str| {
        texts(&call[key])
            .into_iter()
            .map(|t| effect(ids, t))
            .collect()
    };
    m::Call {
        function_id: ids.id(format!("f:{}", call["function_id"].as_str().unwrap())),
        read: effects(ids, "read"),
        write: effects(ids, "write"),
        delete: effects(ids, "delete"),
        connects: texts(&call["connects"])
            .into_iter()
            .map(|t| ids.id(format!("c:{t}")))
            .collect(),
        unnamed_connections: call
            .get("unnamed_connections")
            .map_or(0, |v| v.as_u64().unwrap() as u32),
        io: call["io"].as_bool().unwrap(),
        grade: earned(call["grade"].as_str().unwrap()),
        unknown: texts(&call["unknown"])
            .into_iter()
            .map(|t| ids.id(format!("f:{t}")))
            .collect(),
    }
}

fn real_path(path: &Value) -> Vec<p::ScopeLimit> {
    serde_json::from_value(path.clone()).expect("a valid path")
}

#[test]
fn run_grade_and_is_met_by_match_the_real_code_on_every_input() {
    use p::EarnedGrade as E;
    let all = [
        E::Unknown,
        E::SelfDeclared,
        E::Declared,
        E::Confirmed,
        E::Enforced,
    ];
    for entry in all {
        for ceiling in all {
            for sealed in [false, true] {
                let real = p::run_grade(entry, ceiling, sealed);
                let model = g::run_grade(from_real(entry), from_real(ceiling), sealed);
                assert_eq!(
                    g::erank_of(model),
                    real as u8,
                    "{entry:?} {ceiling:?} {sealed}"
                );
            }
        }
    }
    use p::PolicyGrade as P;
    let policy = [
        (P::SelfDeclared, g::Required::SelfDeclared),
        (P::Declared, g::Required::Declared),
        (P::Confirmed, g::Required::Confirmed),
        (P::Enforced, g::Required::Enforced),
        (P::Proven, g::Required::Proven),
    ];
    for (real, model) in policy {
        for found in all {
            assert_eq!(
                g::is_met_by(model, from_real(found)),
                real.is_met_by(found),
                "{real:?} {found:?}"
            );
        }
    }
}

#[test]
fn the_model_decides_every_shared_fixture_as_expected() {
    let text = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../sdk/fixtures/fx/tier-policy-cases.json"
    ))
    .expect("the shared fixtures");
    let fixtures: Value = serde_json::from_str(&text).unwrap();
    let cases = fixtures["cases"].as_array().unwrap();
    assert!(!cases.is_empty());
    for case in cases {
        let name = case["name"].as_str().unwrap();
        let expect = case["expect"].get("allow").is_some();
        let mut ids = Ids::default();
        let model = m::evaluate(
            &model_path(&mut ids, &case["path"]),
            &model_call_from_json(&mut ids, &case["call"]),
        );
        let call: p::CallSummary = serde_json::from_value(case["call"].clone()).unwrap();
        let real = p::evaluate(&real_path(&case["path"]), &call).is_ok();
        assert_eq!(real, expect, "real code, {name}");
        assert_eq!(model, expect, "model, {name}");
    }
}

// ---- random cases -------------------------------------------------------------

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
    fn chance(&mut self, percent: u64) -> bool {
        self.below(100) < percent
    }
    fn pick<'a>(&mut self, items: &[&'a str]) -> &'a str {
        items[self.below(items.len() as u64) as usize]
    }
    fn subset<'a>(&mut self, items: &[&'a str], percent: u64) -> Vec<&'a str> {
        items
            .iter()
            .copied()
            .filter(|_| self.chance(percent))
            .collect()
    }
}

const SELECTORS: [&str; 5] = ["a", "b", "a:X", "a:Y", "b:X"];
const EFFECTS: [&str; 4] = ["a:X", "a:Y", "b:X", "b:Y"];
const CONNECTIONS: [&str; 2] = ["a:URL", "b:KEY"];
const FUNCTIONS: [&str; 3] = ["f::one", "f::two", "f::three"];
// weighted toward grades a chain can meet, so that allowed cases are common
const POLICY_GRADES: [&str; 8] = [
    "self-declared",
    "self-declared",
    "declared",
    "declared",
    "confirmed",
    "confirmed",
    "enforced",
    "proven",
];

fn grant(rng: &mut Rng, items: &[&str]) -> Option<Value> {
    match rng.below(100) {
        0..20 => None,
        20..55 => Some(json!("all")),
        _ => Some(json!(rng.subset(items, 60))),
    }
}

fn random_tier(rng: &mut Rng, name: usize) -> Value {
    let mut effects = serde_json::Map::new();
    for (key, items) in [
        ("read", &SELECTORS[..]),
        ("write", &SELECTORS[..]),
        ("delete", &SELECTORS[..]),
        ("connects", &CONNECTIONS[..]),
    ] {
        if let Some(v) = grant(rng, items) {
            effects.insert(key.to_owned(), v);
        }
    }
    if rng.chance(30) {
        effects.insert("io".to_owned(), json!(true));
    }
    let mut tier =
        json!({"name": format!("t{name}"), "effects": effects, "grade": rng.pick(&POLICY_GRADES)});
    if rng.chance(30) {
        tier["unknown"] = if rng.chance(40) {
            json!("all")
        } else {
            json!(rng.subset(&FUNCTIONS, 50))
        };
    }
    tier
}

fn random_scope(rng: &mut Rng, origin: usize) -> Value {
    let tiers: Vec<Value> = (0..1 + rng.below(3) as usize)
        .map(|i| random_tier(rng, i))
        .collect();
    json!({"origin": {"worker": format!("s{origin}")}, "tiers": tiers})
}

// About half of what the fixed seed gives, so a weaker generator fails.
const MIN_OPEN_TARGET: u32 = 100;
const MIN_UNNAMED: u32 = 250;
const MIN_LISTED: u32 = 1_200;
const MIN_ABSENCE: u32 = 1_500;
const MIN_CHAINS: u32 = 1_800;
const MIN_ALLOWED: u32 = 5_000;

struct CallDesc {
    function_id: &'static str,
    read: Vec<&'static str>,
    write: Vec<&'static str>,
    delete: Vec<&'static str>,
    connects: Vec<&'static str>,
    unnamed: u32,
    io: bool,
    unknown: Vec<&'static str>,
    link: (p::EarnedGrade, p::EarnedGrade, bool),
    /// Other known functions of the chain, with their grades.
    extra: Vec<(&'static str, (p::EarnedGrade, p::EarnedGrade, bool))>,
}

fn random_call(rng: &mut Rng) -> CallDesc {
    use p::EarnedGrade as E;
    // weighted toward high grades, so that allowed cases are common
    let grades = [
        E::Unknown,
        E::SelfDeclared,
        E::Declared,
        E::Confirmed,
        E::Confirmed,
        E::Enforced,
        E::Enforced,
        E::Enforced,
    ];
    let grade = |rng: &mut Rng| grades[rng.below(grades.len() as u64) as usize];
    let function_id = rng.pick(&FUNCTIONS);
    let mut unknown = if rng.chance(25) {
        rng.subset(&FUNCTIONS, 30)
    } else {
        vec![]
    };
    if rng.chance(15) && !unknown.contains(&function_id) {
        unknown.push(function_id);
    }
    let empty = rng.chance(20);
    CallDesc {
        function_id,
        read: if empty {
            vec![]
        } else {
            rng.subset(&EFFECTS, 25)
        },
        write: if empty {
            vec![]
        } else {
            rng.subset(&EFFECTS, 20)
        },
        delete: if empty {
            vec![]
        } else {
            rng.subset(&EFFECTS, 10)
        },
        connects: if empty {
            vec![]
        } else {
            rng.subset(&CONNECTIONS, 25)
        },
        unnamed: if !empty && rng.chance(15) {
            1 + rng.below(2) as u32
        } else {
            0
        },
        io: !empty && rng.chance(25),
        unknown,
        link: (grade(rng), grade(rng), rng.chance(50)),
        extra: (0..rng.below(3))
            .map(|_| {
                (
                    rng.pick(&FUNCTIONS),
                    (grade(rng), grade(rng), rng.chance(50)),
                )
            })
            .collect(),
    }
}

fn real_call(desc: &CallDesc) -> p::CallSummary {
    let id = p::FunctionId::new(desc.function_id).unwrap();
    let mut b = p::CallBuilder::new(id.clone());
    for (level, list) in [
        (p::Level::Read, &desc.read),
        (p::Level::Write, &desc.write),
        (p::Level::Delete, &desc.delete),
    ] {
        for e in list {
            b = b.effect(level, p::EffectName::new(e).unwrap());
        }
    }
    for c in &desc.connects {
        b = b.connection(p::Connection::new(c).unwrap());
    }
    b = b.unnamed_connections(desc.unnamed);
    if desc.io {
        b = b.io();
    }
    for u in &desc.unknown {
        b = b.unknown(p::FunctionId::new(u).unwrap());
    }
    let (earned, ceiling, sealed) = desc.link;
    b = b.link_sealed(&id, earned, ceiling, sealed);
    for (function, (earned, ceiling, sealed)) in &desc.extra {
        b = b.link_sealed(
            &p::FunctionId::new(function).unwrap(),
            *earned,
            *ceiling,
            *sealed,
        );
    }
    b.build().0
}

fn model_call(ids: &mut Ids, desc: &CallDesc) -> m::Call {
    let mut links = vec![g::Link {
        earned: from_real(desc.link.0),
        ceiling: from_real(desc.link.1),
        sealed: desc.link.2,
    }];
    for (_, (earned, ceiling, sealed)) in &desc.extra {
        links.push(g::Link {
            earned: from_real(*earned),
            ceiling: from_real(*ceiling),
            sealed: *sealed,
        });
    }
    for _ in &desc.unknown {
        links.push(g::Link {
            earned: g::Earned::Unknown,
            ceiling: g::Earned::Unknown,
            sealed: false,
        });
    }
    let effects = |ids: &mut Ids, list: &Vec<&str>| list.iter().map(|t| effect(ids, t)).collect();
    m::Call {
        function_id: ids.id(format!("f:{}", desc.function_id)),
        read: effects(ids, &desc.read),
        write: effects(ids, &desc.write),
        delete: effects(ids, &desc.delete),
        connects: desc
            .connects
            .iter()
            .map(|t| ids.id(format!("c:{t}")))
            .collect(),
        unnamed_connections: desc.unnamed,
        io: desc.io,
        grade: g::chain_grade(&links),
        unknown: desc
            .unknown
            .iter()
            .map(|t| ids.id(format!("f:{t}")))
            .collect(),
    }
}

#[test]
fn the_model_and_the_real_code_decide_the_same_on_random_cases() {
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    let (mut allowed, mut denied) = (0, 0);
    // allowed cases per branch of check_scope, so a weak generator shows
    let (mut open_target, mut unnamed, mut listed, mut absence, mut chains) = (0, 0, 0, 0, 0);
    for case in 0..100_000 {
        // never an empty path: it allows every call and proves nothing
        let path: Value = (0..1 + rng.below(3) as usize)
            .map(|k| random_scope(&mut rng, k))
            .collect();
        let desc = random_call(&mut rng);
        let real = p::evaluate(&real_path(&path), &real_call(&desc)).is_ok();
        let mut ids = Ids::default();
        let model = m::evaluate(&model_path(&mut ids, &path), &model_call(&mut ids, &desc));
        assert_eq!(model, real, "case {case}: path {path}");
        if !real {
            denied += 1;
            continue;
        }
        allowed += 1;
        let known = !(desc.read.is_empty()
            && desc.write.is_empty()
            && desc.delete.is_empty()
            && desc.connects.is_empty()
            && desc.unnamed == 0
            && !desc.io);
        if desc.unknown.contains(&desc.function_id) {
            open_target += 1;
        }
        if desc.unnamed > 0 {
            unnamed += 1;
        }
        if !desc.connects.is_empty() {
            listed += 1;
        }
        if known && desc.connects.is_empty() && desc.unnamed == 0 {
            absence += 1;
        }
        if !desc.extra.is_empty() && desc.unknown.is_empty() {
            chains += 1;
        }
    }
    let counts = format!(
        "allowed {allowed}, denied {denied}, open target {open_target}, unnamed {unnamed}, \
         listed {listed}, absence {absence}, chains {chains}"
    );
    eprintln!("{counts}");
    // every answer and branch must be common, or the comparison says little
    assert!(allowed > 0 && denied > 0, "{counts}");
    for (branch, count, floor) in [
        ("open target", open_target, MIN_OPEN_TARGET),
        ("unnamed", unnamed, MIN_UNNAMED),
        ("listed", listed, MIN_LISTED),
        ("absence", absence, MIN_ABSENCE),
        ("chains", chains, MIN_CHAINS),
        ("allowed", allowed, MIN_ALLOWED),
    ] {
        assert!(count >= floor, "{branch}: {counts}");
    }
}

/// `lemma_more_tiers_never_refuse` is proven on the model; check it on the real code too.
#[test]
fn a_tier_more_never_refuses_in_the_real_code() {
    let mut rng = Rng(0x2545_f491_4f6c_dd1d);
    let mut checked = 0;
    for _ in 0..50_000 {
        let mut scope = random_scope(&mut rng, 0);
        let desc = random_call(&mut rng);
        let call = real_call(&desc);
        if p::evaluate(&real_path(&json!([scope.clone()])), &call).is_err() {
            continue;
        }
        let extra = random_tier(&mut rng, 9);
        scope["tiers"].as_array_mut().unwrap().push(extra);
        assert!(p::evaluate(&real_path(&json!([scope])), &call).is_ok());
        checked += 1;
    }
    assert!(checked > 2_000, "checked {checked}");
}
