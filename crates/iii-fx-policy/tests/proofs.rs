//! Asks the evaluator about calls made up at random, in a world so small that every rule is met
//! often, and compares what it says with `proofs/effects.trace`. `proofs/check.sh` asks the model in
//! `proofs/Effects.lean`, of which the rules are proved, whether it says the same.
//!
//! Regenerate with `UPDATE_PROOFS=1`, and then run that script.

use iii_fx_policy::{CallBuilder, EarnedGrade, FunctionId, Level, ScopeLimit, evaluate};
use serde_json::{Map, Value, json};

struct Any(u64);

impl Any {
    fn below(&mut self, below: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % below as u64) as usize
    }

    fn some<'a>(&mut self, of: &[&'a str], chance: usize) -> Vec<&'a str> {
        of.iter()
            .filter(|_| self.below(chance) == 0)
            .copied()
            .collect()
    }
}

/// The model has numbers for names: `1_0` is the type 0 of the worker 1, and `1` all of them.
const EFFECTS: [&str; 4] = ["0_0", "0_1", "1_0", "1_1"];
const SELECTORS: [&str; 6] = ["0_0", "0_1", "1_0", "1_1", "0", "1"];
const PLACES: [&str; 2] = ["0", "1"];
const FUNCTIONS: [&str; 3] = ["0", "1", "2"];
const GRADES: [&str; 5] = [
    "self-declared",
    "declared",
    "confirmed",
    "enforced",
    "proven",
];

fn effect(name: &str) -> String {
    match name.split_once('_') {
        Some((worker, kind)) => format!("w{worker}:T{kind}"),
        None => format!("w{name}"),
    }
}

fn function(name: &str) -> String {
    format!("w0::f{name}")
}

fn list(names: &[&str]) -> String {
    match names {
        [] => "-".into(),
        names => names.join("+"),
    }
}

/// A grant as JSON, and as the model reads it.
fn grant(any: &mut Any, of: &[&str], name: fn(&str) -> String) -> (Option<Value>, String) {
    match any.below(4) {
        0 => (Some(json!("all")), "*".into()),
        1 => (None, "-".into()),
        _ => {
            let some = any.some(of, 2);
            let named: Vec<_> = some.iter().map(|one| name(one)).collect();
            ((!named.is_empty()).then(|| json!(named)), list(&some))
        }
    }
}

fn effect_set(any: &mut Any, name: usize) -> (Value, String) {
    let grade = any.below(20).min(19) * 3 / 19 + usize::from(any.below(12) == 0);
    let mut effects = Map::new();
    let mut shown = vec![(grade + 1).to_string()];
    for level in ["read", "write", "delete"] {
        let (value, text) = grant(any, &SELECTORS, effect);
        effects.extend(value.map(|value| (level.to_string(), value)));
        shown.push(text);
    }
    let io = any.below(2) == 0;
    if io {
        effects.insert("io".into(), json!(true));
    }
    shown.push(u8::from(io).to_string());
    let (connects, text) = grant(any, &PLACES, |place| format!("w0:C{place}"));
    effects.extend(connects.map(|value| ("connects".to_string(), value)));
    shown.push(text);
    let (unknown, text) = grant(any, &FUNCTIONS, function);
    shown.push(text);
    let mut set = json!({"name": format!("s{name}"), "grade": GRADES[grade], "effects": effects});
    if let Some(unknown) = unknown {
        set["unknown"] = unknown;
    }
    (set, shown.join(":"))
}

#[test]
fn the_evaluator_says_what_the_proven_model_says() {
    let mut any = Any(0x9e37_79b9_7f4a_7c15);
    let mut trace = String::new();
    for _ in 0..4_000 {
        let mut path = Vec::new();
        let mut scopes = Vec::new();
        for _ in 0..1 + any.below(2) {
            let sets: Vec<_> = (0..1 + any.below(3))
                .map(|n| effect_set(&mut any, n))
                .collect();
            let values: Vec<_> = sets.iter().map(|(value, _)| value).collect();
            let scope = json!({"origin": {"worker": "w9"}, "allowed_effects": values});
            path.push(serde_json::from_value::<ScopeLimit>(scope).expect("a scope"));
            let shown: Vec<_> = sets.into_iter().map(|(_, shown)| shown).collect();
            scopes.push(shown.join(","));
        }
        let id = |name: &str| -> FunctionId {
            serde_json::from_value(json!(function(name))).expect("an id")
        };
        // One in four does nothing that is known.
        let chance = [3, 3, 5, usize::MAX][any.below(4)];
        let mut call = CallBuilder::new(id("0"));
        let mut shown = Vec::new();
        for level in Level::ALL {
            let some = any.some(&EFFECTS, chance);
            for name in &some {
                call = call.effect(
                    level,
                    serde_json::from_value(json!(effect(name))).expect("an effect"),
                );
            }
            shown.push(list(&some));
        }
        let connects = any.some(&PLACES, chance);
        for place in &connects {
            call = call.connection(
                serde_json::from_value(json!(format!("w0:C{place}"))).expect("a connection"),
            );
        }
        shown.push(list(&connects));
        let (unnamed, io) = (any.below(chance) == 0, any.below(chance) == 0);
        if unnamed {
            call = call.unnamed_connection();
        }
        if io {
            call = call.io();
        }
        shown.push(u8::from(unnamed).to_string());
        shown.push(u8::from(io).to_string());
        let grade = any.below(5);
        let earned = [
            EarnedGrade::Unknown,
            EarnedGrade::SelfDeclared,
            EarnedGrade::Declared,
            EarnedGrade::Confirmed,
            EarnedGrade::Enforced,
        ][grade];
        call = call.link_sealed(&id("0"), earned, EarnedGrade::Confirmed, grade == 4);
        shown.push(grade.to_string());
        let unknown = any.some(&FUNCTIONS, 8);
        for name in &unknown {
            call = call.unknown(id(name));
        }
        shown.push(list(&unknown));
        let allowed = evaluate(&path, &call.build().0).is_ok();
        let answer = ["refused", "allowed"][usize::from(allowed)];
        trace += &format!("{answer} {} {}\n", shown.join(":"), scopes.join("/"));
    }
    let allowed = trace
        .lines()
        .filter(|line| line.starts_with("allowed"))
        .count();
    assert!(allowed > 400, "only {allowed} calls of these are allowed");
    let kept = concat!(env!("CARGO_MANIFEST_DIR"), "/../../proofs/effects.trace");
    if std::env::var_os("UPDATE_PROOFS").is_some() {
        std::fs::write(kept, &trace).unwrap();
    }
    let kept = std::fs::read_to_string(kept).unwrap();
    for (place, (kept, did)) in kept.lines().zip(trace.lines()).enumerate() {
        assert_eq!(did, kept, "line {}", place + 1);
    }
    assert_eq!(trace.lines().count(), kept.lines().count());
}
