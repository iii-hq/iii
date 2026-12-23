// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! A `macro_rules!` of the worker: a function that uses it reaches the functions that its body
//! calls, and the scan gives the lines of the uses. The scan reads no call in the body.

use std::fs;

use iii_fx_scan::{Scan, scan};

fn scan_of(files: &[(&str, &str)]) -> Scan {
    let folder = tempfile::tempdir().expect("a folder");
    for (file, text) in files {
        let path = folder.path().join(file);
        fs::create_dir_all(path.parent().expect("a parent")).expect("make the folder");
        fs::write(path, text).expect("write the file");
    }
    scan(folder.path(), None).expect("the scan")
}

/// The function `w::run` has the line of `code` with the text `mark`.
fn has(scan: &Scan, file: &str, code: &str, mark: &str) -> bool {
    let mut spans = scan.functions["w::run"].iter();
    let line = line_of(code, mark);
    spans.any(|(name, first, last)| name == file && (*first..=*last).contains(&line))
}

fn line_of(code: &str, mark: &str) -> usize {
    let at = code.lines().position(|line| line.contains(mark));
    at.unwrap_or_else(|| panic!("no {mark}")) + 1
}

/// The lines of `src/main.rs` that use a macro of the worker.
fn uses(scan: &Scan) -> Vec<usize> {
    let of_main = scan
        .macros
        .uses
        .iter()
        .filter(|(file, _)| file == "src/main.rs");
    of_main.map(|(_, line)| *line).collect()
}

const MAIN: &str = "fn main() {\n    \
    iii.register_function(\"w::run\", RegisterFunction::new_async(run));\n}\n";

const MACROS: &str = "macro_rules! maybe {\n    ($urgent:expr) => {\n        if $urgent {\n            \
    save(\"BODY\");\n        }\n    };\n}\n\
    macro_rules! twice {\n    ($x:expr) => {\n        maybe!($x); // OUTER\n    };\n}\n\
    fn save(x: &str) {\n    std::fs::write(x, \"HELPER\").unwrap();\n}\n";

#[test]
fn a_function_reaches_what_the_body_of_its_macro_calls() {
    for (body, used) in [
        ("maybe!(p.urgent);", true),
        ("maybe! { p.urgent }", true),
        ("crate::maybe!(p.urgent);", true),
        ("let x = maybe![p.urgent];", true),
        // In the tokens of another macro.
        ("info!(\"{:?}\", maybe!(p.urgent));", true),
        // A macro of the worker that uses the macro.
        ("twice!(p.urgent);", true),
        ("let maybe = !p.urgent;", false),
        ("maybe(p);", false),
        ("println!(\"{}\", p);", false),
    ] {
        let run = format!("async fn run(p: Value) -> R {{\n    {body}\n    Ok(p)\n}}\n");
        let code = format!("{MACROS}{run}{MAIN}");
        let scan = scan_of(&[("src/main.rs", &code)]);
        let has = |mark| has(&scan, "src/main.rs", &code, mark);
        assert_eq!(has("HELPER"), used, "{body}");
        assert_eq!(has("BODY"), used, "{body}");
        let first = |mark| line_of(&code, mark) - 2;
        let bodies: Vec<usize> = scan.macros.bodies.iter().map(|body| body.1).collect();
        assert_eq!(bodies, [first("if $urgent"), first("OUTER")]);
        let mut lines = vec![line_of(&code, "OUTER")];
        lines.extend(used.then(|| line_of(&code, body)));
        assert_eq!(uses(&scan), lines, "{body}");
    }
}

/// The macro is in a module, and two modules have one with the name: the function reaches what
/// both call. A macro of the tests is not one of the worker.
#[test]
fn a_macro_of_another_module() {
    let main = format!(
        "#[macro_use]\nmod a;\nmod b;\nasync fn run(p: Value) -> R {{\n    maybe!(p);\n    \
         checked!(p);\n    Ok(p)\n}}\n{MAIN}"
    );
    let a = "macro_rules! maybe {\n    ($x:expr) => { of_a($x) };\n}\nfn of_a(x: V) {} // A\n";
    let b = "macro_rules! maybe {\n    ($x:expr) => { of_b($x) };\n}\nfn of_b(x: V) {} // B\n\
        #[cfg(test)]\nmod tests {\n    macro_rules! checked {\n        () => { 1 }\n    }\n}\n";
    let scan = scan_of(&[("src/main.rs", &main), ("src/a.rs", a), ("src/b.rs", b)]);
    assert!(has(&scan, "src/a.rs", a, "// A"));
    assert!(has(&scan, "src/b.rs", b, "// B"));
    assert_eq!(uses(&scan), [line_of(&main, "maybe!")]);
}

/// The start uses the macro: the call of the helper stays a call of no function. The scan does not
/// know a handler in the body, `iii.register_function($id, ..)`.
#[test]
fn the_start_does_not_reach_the_body_of_a_macro() {
    let code = "macro_rules! register {\n    ($iii:expr) => { save($iii) };\n}\n\
        async fn save(iii: &III) -> R {\n    \
        iii.trigger(TriggerRequest::new(\"db::a\", json!({}))).await\n}\n\
        async fn run(p: Value) -> R {\n    Ok(p)\n}\n\
        fn main() {\n    register!(iii);\n    \
        iii.register_function(\"w::run\", RegisterFunction::new_async(run));\n}\n";
    let scan = scan_of(&[("src/main.rs", code)]);
    assert_eq!(scan.calls.len(), 1, "{:?}", scan.calls);
    assert!(scan.calls[0].functions.is_empty(), "{:?}", scan.calls);
}
