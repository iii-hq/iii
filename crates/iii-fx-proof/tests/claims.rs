// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.
//! What a proof file can and cannot make this iii believe. The file is the proof of
//! `stock::count` in `proofs/lean/examples/Stock.lean`.

use std::collections::BTreeSet;
use std::io::Read as _;
use std::path::PathBuf;
use std::process::Command;

use iii_fx_proof::{Access, Checker, Export, Law, ProofError, Verdict};
use serde_json::{Value, json};

/// The lines of the proof, to change them.
#[derive(Clone)]
struct File(Vec<Value>);

impl File {
    fn new() -> Self {
        let mut text = String::new();
        flate2::read::GzDecoder::new(&include_bytes!("stock.gz")[..])
            .read_to_string(&mut text)
            .unwrap();
        Self(
            text.lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect(),
        )
    }

    fn bytes(&self) -> Vec<u8> {
        self.0
            .iter()
            .flat_map(|line| format!("{line}\n").into_bytes())
            .collect()
    }

    fn claims(&self) -> Result<Vec<iii_fx_proof::Claim>, ProofError> {
        Export::read(&self.bytes())?.claims()
    }

    fn next(&self, index: &str) -> usize {
        let last = self.0.iter().filter_map(|line| line[index].as_u64()).max();
        last.unwrap() as usize + 1
    }

    /// The index of a name, by its last two parts.
    fn name(&self, dotted: &str) -> usize {
        dotted.split('.').fold(0, |pre, part| {
            let is = |line: &&Value| line["str"] == json!({ "pre": pre, "str": part });
            self.0.iter().find(is).expect(dotted)["in"]
                .as_u64()
                .unwrap() as usize
        })
    }

    fn add_name(&mut self, pre: usize, part: &str) -> usize {
        let index = self.next("in");
        self.0
            .push(json!({ "in": index, "str": { "pre": pre, "str": part } }));
        index
    }

    fn add_term(&mut self, kind: &str, term: Value) -> usize {
        let index = self.next("ie");
        self.0.push(json!({ "ie": index, kind: term }));
        index
    }

    fn decl(&mut self, kind: &str, name: &str) -> &mut Value {
        let name = self.name(name);
        let is = |line: &&mut Value| line[kind]["name"] == name;
        self.0
            .iter_mut()
            .find(is)
            .expect("declared")
            .get_mut(kind)
            .unwrap()
    }
}

#[test]
fn the_claims_are_read_out_of_the_theorems() {
    let claims = File::new().claims().unwrap();
    let on = |access| (access, "stock:Stock".to_owned());
    let [count, adjust, clear] = &claims[..] else {
        panic!("{claims:?}")
    };
    assert_eq!(count.function, "stock::count");
    assert_eq!(count.effects, BTreeSet::from([on(Access::Read)]));
    assert_eq!(count.laws, BTreeSet::from([Law::Retry, Law::Silent]));
    assert_eq!(adjust.function, "stock::adjust");
    assert_eq!(
        adjust.effects,
        BTreeSet::from([on(Access::Read), on(Access::Write)])
    );
    assert!(adjust.laws.is_empty());
    assert_eq!(clear.function, "stock::clear");
    assert_eq!(
        clear.effects,
        BTreeSet::from([on(Access::Read), on(Access::Delete)])
    );
    assert!(count.program.starts_with("sha256:") && count.program != adjust.program);
    // The proof has the store of `stock::count`, and says nothing of the one of the others.
    let stores: Vec<_> = count.stores.iter().collect();
    let [(entity, program)] = stores[..] else {
        panic!("{stores:?}")
    };
    assert_eq!(entity, "stock:Stock");
    assert!(program.starts_with("sha256:") && *program != count.program);
    assert!(adjust.stores.is_empty() && clear.stores.is_empty());
}

#[test]
fn the_checkers_get_what_was_read() {
    let export = Export::read(&File::new().bytes()).unwrap();
    let again = Export::read(export.canonical()).unwrap();
    assert_eq!(export.canonical(), again.canonical());
    assert_eq!(export.claims(), again.claims());
}

#[test]
fn a_proof_cannot_bring_its_own_meaning_of_proven() {
    // `Proven` with another value, and a law of the library with another one.
    for of in ["Iii.Proven", "Iii.Law.Holds", "Iii.Stands", "Iii.Keeps"] {
        let mut file = File::new();
        let decl = file.decl("def", of);
        decl["value"] = json!(0);
        assert!(
            matches!(file.claims(), Err(ProofError::Library { .. })),
            "{of}"
        );
    }
    let mut file = File::new();
    let theorems = ["count", "adjust", "clear"];
    let theorems = theorems.map(|name| file.name(&format!("Stock.{name}_proven")));
    let is = |line: &Value| {
        theorems
            .iter()
            .any(|theorem| line["thm"]["name"] == *theorem)
    };
    file.0.retain(|line| !is(line));
    // A store alone claims nothing of any function.
    assert!(
        matches!(file.claims(), Err(ProofError::Claim { reason, .. })
        if reason.contains("no theorem Iii.Proven is about its handler"))
    );
    let stands = file.name("Stock.count_stands");
    file.0.retain(|line| line["thm"]["name"] != stands);
    assert_eq!(file.claims(), Err(ProofError::NoClaim));
}

#[test]
fn a_proof_cannot_assume_what_it_claims() {
    let mut file = File::new();
    let r#type = file.decl("thm", "Stock.count_proven")["type"].clone();
    let name = file.add_name(0, "trust_me");
    file.0.push(json!({ "axiom":
        { "isUnsafe": false, "levelParams": [], "name": name, "type": r#type } }));
    assert_eq!(file.claims(), Err(ProofError::Axiom("trust_me".into())));

    // With the name of one of Lean's own.
    let mut file = File::new();
    file.decl("axiom", "propext")["type"] = r#type;
    assert_eq!(file.claims(), Err(ProofError::Axiom("propext".into())));
}

#[test]
fn another_program_has_another_fingerprint() {
    let before = File::new().claims().unwrap().remove(0);
    let mut file = File::new();
    // Other code in the handler. This crate does not see that the proof no longer fits.
    let value = file.decl("def", "Stock.count")["value"].clone();
    let made = file.0.iter_mut().find(|line| line["ie"] == value).unwrap();
    made["app"]["arg"] = made["app"]["fn"].clone();
    let after = file.claims().unwrap().remove(0);
    assert_eq!(
        (&after.function, &after.laws),
        (&before.function, &before.laws)
    );
    assert_ne!(after.program, before.program);
}

#[test]
fn a_file_that_can_be_read_in_two_ways_is_refused() {
    let line = |change: fn(&mut File)| {
        let mut file = File::new();
        change(&mut file);
        match file.claims() {
            Err(ProofError::Line { reason, .. }) => reason,
            other => panic!("{other:?}"),
        }
    };
    let twice = line(|file| {
        let again = file
            .0
            .iter()
            .find(|line| line.get("thm").is_some())
            .unwrap()
            .clone();
        file.0.push(again);
    });
    assert!(twice.contains("declared twice"), "{twice}");
    let both = line(|file| {
        let index = file.next("ie");
        file.0.push(json!({ "ie": index, "bvar": 0, "sort": 0 }));
    });
    assert!(both.contains("not one record"), "{both}");
    let skipped = line(|file| file.0.push(json!({ "ie": 1 << 30, "bvar": 0 })));
    assert!(skipped.contains("the next one is"), "{skipped}");
    let extra = line(|file| {
        let index = file.next("ie");
        file.0
            .push(json!({ "ie": index, "bvar": 0, "note": "trusted" }));
    });
    assert!(extra.contains("unknown field"), "{extra}");
    let not_safe = line(|file| file.decl("def", "Stock.count")["safety"] = json!("unsafe"));
    assert!(not_safe.contains("unknown variant"), "{not_safe}");
    let meta = line(|file| {
        let meta = file.0[0].clone();
        file.0.push(meta);
    });
    assert!(meta.contains("first line"), "{meta}");

    // The same key twice in one line, which JSON leaves open.
    let mut bytes = File::new().bytes();
    let index = File::new().next("ie");
    bytes.extend(format!("{{\"ie\":{index},\"bvar\":0,\"bvar\":1}}\n").bytes());
    assert!(matches!(Export::read(&bytes), Err(ProofError::Line { .. })));
    assert!(matches!(Export::read(b""), Err(ProofError::Line { .. })));
}

/// `con-ron` and `con-leche` say how many declarations they accepted, and they do not count these.
#[test]
fn the_quotients_of_lean_are_not_counted() {
    let mut file = File::new();
    let count = |file: &File| Export::read(&file.bytes()).unwrap().declarations();
    let before = count(&file);
    let quotients = file.0.len();
    // Nothing else refers to the last of the four.
    let last = file
        .0
        .iter()
        .rposition(|line| line["quot"]["kind"] == "ind");
    file.0.remove(last.unwrap());
    assert_eq!(file.0.len(), quotients - 1);
    assert_eq!(count(&file), before);
}

/// A claim that is false, with the proof of the one that is true.
fn a_false_claim() -> File {
    let mut file = File::new();
    let theorem = file.decl("thm", "Stock.count_proven").clone();
    let get = |file: &File, index: &Value| -> Value {
        file.0
            .iter()
            .find(|line| line["ie"] == *index)
            .unwrap()
            .clone()
    };
    // Proven total effects laws, with laws := [sameReply]
    let claim = get(&file, &theorem["type"]);
    let laws = get(&file, &claim["app"]["arg"]);
    let cons = get(&file, &laws["app"]["fn"]);
    let nil = {
        let rest = get(&file, &laws["app"]["arg"]);
        rest["app"]["arg"].clone()
    };
    let name = file.name("Iii.Law.sameReply");
    let law = file.add_term("const", json!({ "name": name, "us": [] }));
    let cons = file.add_term("app", json!({ "fn": cons["app"]["fn"], "arg": law }));
    let laws = file.add_term("app", json!({ "fn": cons, "arg": nil }));
    let r#type = file.add_term("app", json!({ "fn": claim["app"]["fn"], "arg": laws }));
    let parent = file.name("Stock");
    let name = file.add_name(parent, "false_claim");
    file.0.push(json!({ "thm": {
        "all": [name], "levelParams": [], "name": name, "type": r#type,
        "value": theorem["value"],
    } }));
    file
}

/// Set `III_FX_CHECKERS` to the folder of the checkers: without them, there is nothing to test.
#[test]
fn the_checkers_accept_the_proof_and_refuse_a_false_one() {
    let Some(folder) = std::env::var_os("III_FX_CHECKERS").map(PathBuf::from) else {
        return;
    };
    let checkers = Checker::installed(&[folder]);
    assert_eq!(checkers.len(), 3, "{checkers:?}");
    let lied = a_false_claim();
    let claims = lied.claims().unwrap();
    // This crate reads what is claimed, and never says that it is true.
    assert_eq!(claims[3].laws, BTreeSet::from([Law::SameReply]));

    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("proof.ndjson");
    for checker in &checkers {
        for (file, right) in [(File::new(), true), (lied.clone(), false)] {
            let export = Export::read(&file.bytes()).unwrap();
            std::fs::write(&path, export.canonical()).unwrap();
            let arguments = checker.arguments(&path, folder.path()).unwrap();
            let ran = Command::new(&checker.program)
                .args(arguments)
                .output()
                .unwrap();
            let said = [ran.stdout, ran.stderr].concat();
            let said = String::from_utf8_lossy(&said);
            let verdict = checker.verdict(ran.status.success(), &said, export.declarations());
            assert_eq!(
                verdict == Verdict::Accepted,
                right,
                "{}: {verdict:?}",
                checker.kind
            );
        }
    }
}
