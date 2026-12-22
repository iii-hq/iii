// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! An attribute `#[cfg(test)]` on a part of an item: an arm, a statement, a
//! field, a parameter, an element. The part is not in a normal build, so its
//! code is not the worker's. Each other code stays: the next part, a part with
//! another predicate, and the code after an attribute that the grammar puts
//! before it.
//!
//! In each case `mock` calls `state::set`, `real` calls `db::write`, and `T` is
//! the place of the attribute.

use std::fs;

use iii_fx_scan::{Scan, scan};

const TEST: &str = "#[cfg(test)]";
const TARGETS: [&str; 2] = ["db::write", "state::set"];

fn scan_of(items: &str, body: &str) -> Scan {
    let base = tempfile::tempdir().expect("a temp folder");
    let folder = base.path().join("w");
    fs::create_dir_all(folder.join("src")).expect("make the folder");
    let main = format!(
        "fn mock(x: In) -> Out {{ iii.call(CallRequest::new(\"state::set\", x)) }}\n\
         fn real(x: In) -> Out {{ iii.call(CallRequest::new(\"db::write\", x)) }}\n\
         fn save(x: In) -> Out {{ x }}\n\
         {items}\n\
         fn run(x: In) -> Out {{ {body} }}\n\
         fn main() {{ iii.register_function(\"w::run\", RegisterFunction::new(run)); }}\n"
    );
    fs::write(folder.join("src/main.rs"), main).expect("write the file");
    scan(&folder, None).expect("the scan")
}

/// The calls of `w::run`: `db`, `state`; and `unread`.
fn says(found: &Scan) -> Vec<&str> {
    let run = |ids: &[String]| ids.iter().any(|id| id == "w::run");
    let mut out: Vec<&str> = (TARGETS.into_iter())
        .filter(|target| {
            let mut calls = found.calls.iter();
            calls.any(|c| c.target.as_deref() == Some(target) && run(&c.functions))
        })
        .collect();
    if found
        .unread
        .iter()
        .any(|u| u.id.as_deref() == Some("w::run"))
    {
        out.push("unread");
    }
    out
}

fn check(cases: &[(&str, &str, &str)], attribute: &str, want: &[&str]) {
    let mut wrong = Vec::new();
    for (name, items, body) in cases {
        let put = |text: &str| text.replace("T ", &format!("{attribute} "));
        let found = scan_of(&put(items), &put(body));
        let found = says(&found);
        if found != want {
            wrong.push(format!("{name}, {attribute}: {found:?}, not {want:?}"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// A part with `mock`, and `real` in the parts beside it.
const PARTS: [(&str, &str, &str); 33] = [
    (
        "an arm",
        "",
        "match k { A => real(x), T B => mock(x), C => 1 }",
    ),
    (
        "the first arm",
        "",
        "match k { T B => mock(x), C => real(x) }",
    ),
    (
        "the last arm",
        "",
        "match k { A => real(x), T _ => mock(x) }",
    ),
    (
        "an arm with no comma",
        "",
        "match k { T A => { mock(x) } (B) => real(x), C => { real(x) } }",
    ),
    (
        "an arm after a block",
        "",
        "match k { A => { real(x) } T B(y) => { mock(x) } C => real(x) }",
    ),
    (
        "the guard of an arm",
        "",
        "match k { T A if mock(x) => 1, B => real(x) }",
    ),
    (
        "an arm with more attributes",
        "",
        "match k { #[allow(a)] /* c */ T // d\n #[allow(b)] A => mock(x), B => real(x) }",
    ),
    (
        "an arm in an arm",
        "",
        "match k { T A => match j { B => mock(x), _ => 1 }, C => real(x) }",
    ),
    ("a let", "", "T let a = mock(x); real(x)"),
    (
        "a let with else",
        "",
        "T let Some(a) = b else { return mock(x) }; real(x)",
    ),
    ("a statement", "", "T mock(x); real(x)"),
    (
        "a statement with a method",
        "",
        "T a.b(1).c(mock(x)); real(x)",
    ),
    ("a return", "", "T return mock(x); real(x)"),
    ("a block", "", "T { mock(x); } real(x)"),
    (
        "a method of a block",
        "",
        "T { a(1) }.max(mock(x)); real(x)",
    ),
    ("a try of a block", "", "T { mock(x) }?; real(x)"),
    ("an if", "", "T if a { mock(x); } else { mock(x); } real(x)"),
    ("a loop", "", "T for a in b { mock(x); } real(x)"),
    ("a last expression", "", "real(x); T mock(x)"),
    ("a last block", "", "real(x); T { mock(x) }"),
    (
        "a last block in a closure",
        "",
        "let f = || { real(x); T mock(x) }; f()",
    ),
    (
        "a field initializer",
        "",
        "send(S { a: real(x), T b: mock(x), c: 1 })",
    ),
    (
        "the first field initializer",
        "",
        "send(S { T b: mock(x), a: real(x), ..c })",
    ),
    ("an argument", "", "send(1, T mock(x), real(x))"),
    ("an argument of a method", "", "a.send(real(x), T mock(x))"),
    (
        "an element of an array",
        "",
        "send([real(x), T mock(x), real(x)])",
    ),
    (
        "the first element of a tuple",
        "",
        "send((T mock(x), real(x), 1))",
    ),
    (
        "a field",
        "",
        "struct S { a: [u8; real(1)], T b: [u8; mock(1)], c: [u8; real(1)] } 1",
    ),
    (
        "a field of a tuple",
        "",
        "struct S([u8; real(1)], T pub [u8; mock(1)], [u8; real(1)]); 1",
    ),
    (
        "a variant",
        "",
        "enum E { A = real(1), T B = mock(1), C = real(1) } 1",
    ),
    (
        "a variant with fields",
        "",
        "enum E { T A { a: [u8; mock(1)] }, T B([u8; mock(1)]), C([u8; real(1)]) } 1",
    ),
    (
        "a parameter",
        "",
        "fn f(a: [u8; real(1)], T b: [u8; mock(1)], c: [u8; real(1)]) {} 1",
    ),
    (
        "a generic parameter",
        "",
        "fn f<const A: usize = { real(1) }, T const B: usize = { mock(1) }, C>() {} 1",
    ),
];

#[test]
fn a_part_of_the_tests_is_not_in_the_worker() {
    for attribute in [
        TEST,
        "#[cfg(all(test, unix))]",
        "#[cfg(any(test, all(unix, test)))]",
    ] {
        check(&PARTS, attribute, &["db::write"]);
    }
    // The grammar reads one attribute of a parameter only.
    let more = PARTS.into_iter().filter(|part| part.0 != "a parameter");
    let attribute = "#[allow(a)] #[cfg(test)] #[allow(b)]";
    check(&more.collect::<Vec<_>>(), attribute, &["db::write"]);
}

/// A normal build can have the part.
#[test]
fn a_part_of_another_build_stays() {
    for attribute in [
        "#[cfg(not(test))]",
        "#[cfg(any(test, feature = \"x\"))]",
        "#[cfg(all(unix, not(test)))]",
        "#[cfg(any())]",
        "#[cfg(feature = \"test\")]",
        "#[cfg(test = \"x\")]",
        "#[cfg_attr(test, allow(a))]",
        "#[cfg_attr(unix, cfg(test))]",
        "#[allow(test)]",
    ] {
        check(&PARTS, attribute, &TARGETS);
    }
}

/// A block or a `m!{..}` at the start of a statement is all of the statement:
/// the next token starts another one.
#[test]
fn the_statement_after_a_block_stays() {
    let mut cases = Vec::new();
    for first in [
        "{ mock(x); }",
        "if a { mock(x); }",
        "match a { _ => mock(x) }",
        "loop { mock(x); }",
        "unsafe { mock(x); }",
        "m!{ a }",
    ] {
        for next in [
            "(real)(x);",
            "*a = real(x);",
            "&real(x);",
            "-real(x);",
            "[real(x)];",
            "&& real(x);",
            "|y| real(x);",
            "..real(x);",
            "= real(x);",
            "(real)(x)",
            "*real(x)",
            "+ real(x)",
        ] {
            cases.push(format!("T {first} {next}"));
        }
    }
    let cases: Vec<_> = cases
        .iter()
        .map(|body| (body.as_str(), "", body.as_str()))
        .collect();
    check(&cases, TEST, &["db::write"]);
}

/// The grammar does not read an attribute in a pattern or on a parameter of a
/// closure. After such an error, the attribute can be before code that it is not on.
/// (An attribute in the pattern of a `for`, also `#[allow(..)]`, is a limit that
/// this test does not have: the grammar ends the function there.)
#[test]
fn an_attribute_that_the_grammar_does_not_read_hides_nothing() {
    let mut cases = Vec::new();
    for pattern in [
        "S { a, T b }",
        "S { T b, a }",
        "S { a, T b, .. }",
        "S { a, T b: _ }",
        "S { a, T b: c, d }",
        "S { T b: Some(c), .. }",
        "(a, S { T b, c })",
    ] {
        for body in [
            "let P = real(x); 1",
            "let P = a else { return real(x) }; 1",
            "match a { P => real(x), _ => 1 }",
            "match a { c => 1, P if real(x) => 1 }",
            "if let P = real(x) { 1 }",
            "while let P = real(x) {}",
            "let f = |P| real(x); f(1)",
            "let P = a; real(x)",
            "send(|P| 1, real(x))",
        ] {
            cases.push(body.replace('P', pattern));
        }
    }
    for body in [
        "let f = |a: u8, T b: u8| real(x); f(1)",
        "let f = |T b, a| { real(x) }; f(1)",
        "send(|T b| 1, real(x))",
        "send((1, T b, real(x)))",
        "T ; real(x)",
        "send(S { a, T ..b }, real(x))",
        "match a { T b | T c => 1, _ => real(x) }",
    ] {
        cases.push(body.to_string());
    }
    let cases: Vec<_> = cases
        .iter()
        .map(|body| (body.as_str(), "", body.as_str()))
        .collect();
    check(&cases, TEST, &["db::write"]);
}

/// The arm of the tests in `iii-directory`: it calls the function that a variant holds.
#[test]
fn an_arm_of_the_tests_that_calls_a_held_function() {
    let items = "enum Transport { Bus(Client), T Mock(Box<dyn Fn(In) -> Out>) }\n\
                 struct Judge { transport: Transport }\n\
                 impl Judge { fn go(&self, x: In) -> Out { match &self.transport {\n\
                 Transport::Bus(iii) => real(x),\n\
                 T\n Transport::Mock(evaluator) => evaluator(x),\n} } }";
    let case = [("the judge", items, "judge.go(x)")];
    check(&case, TEST, &["db::write"]);
    check(&case, "#[cfg(not(test))]", &["db::write", "unread"]);
}

/// Each value that a normal build gives a function: `real`, and not `mock`. The
/// handler itself does not name `real`.
#[test]
fn a_value_is_the_one_of_a_normal_build() {
    let held = "type Held = Box<dyn Fn(In) -> Out>;\n";
    let field = |given: &str| {
        format!(
            "struct R {{ f: Held }}\nimpl R {{ fn go(&self, x: In) -> Out {{ (self.f)(x) }} }}\n\
             fn make() -> R {{ {given} }}"
        )
    };
    let handler = |make: &str| format!("fn pick() -> Held {{ {make} }}");
    let ask =
        "fn ask(T m: u8, id: &str, x: In, y: In) -> Out { iii.call(CallRequest::new(id, x)) }";
    let ask_two = "fn ask(id: &str, x: In) -> Out { iii.call(CallRequest::new(id, x)) }";
    let id = "\"db::write\"";
    let cases = [
        (
            "a field, first",
            field("R { T f: Box::new(mock), U f: Box::new(real) }"),
            "r.go(x)",
        ),
        (
            "a field, last",
            field("R { U f: Box::new(real), T f: Box::new(mock) }"),
            "r.go(x)",
        ),
        (
            "a short field",
            field("let f = Box::new(real); R { U f, T f: Box::new(mock) }"),
            "r.go(x)",
        ),
        (
            "two lets",
            field("U let f = Box::new(real); T let f = Box::new(mock); R { f }"),
            "r.go(x)",
        ),
        (
            "a let of the tests",
            field("let f = Box::new(real); T let f = Box::new(mock); R { f }"),
            "r.go(x)",
        ),
        (
            "two blocks",
            handler("U { Box::new(real) } T { Box::new(mock) }"),
            "pick()(x)",
        ),
        (
            "a tail",
            handler("U { return Box::new(real); } T Box::new(mock)"),
            "pick()(x)",
        ),
        (
            "a parameter",
            format!(
                "fn new(T m: u8, f: Held, g: Held) -> R {{ R {{ f }} }}\n{}",
                field("new(Box::new(real), Box::new(mock))")
            ),
            "r.go(x)",
        ),
        (
            "an argument",
            format!(
                "fn new(f: Held, g: Held) -> R {{ R {{ f }} }}\n{}",
                field("new(T Box::new(mock), Box::new(real), Box::new(mock))")
            ),
            "r.go(x)",
        ),
        (
            "a field in a request",
            String::new(),
            "iii.call(CallRequest { T function_id: \"state::set\", U function_id: \"db::write\", x })",
        ),
        (
            "a short field in a request",
            format!("const function_id: &str = {id};"),
            "iii.call(CallRequest { U function_id, x })",
        ),
        (
            "an argument of a request",
            String::new(),
            "iii.call(CallRequest::new(T \"state::set\", U \"db::write\", x))",
        ),
        (
            "a parameter of a wrapper",
            ask.to_string(),
            "ask(\"db::write\", \"state::set\", x)",
        ),
        (
            "an argument of a wrapper",
            ask_two.to_string(),
            "ask(T \"state::set\", \"db::write\", x)",
        ),
        (
            "a parameter with the name of a function",
            "fn go(T real: Held, x: In) -> Out { real(x) }".to_string(),
            "go(x)",
        ),
    ];
    let cases = cases.each_ref().map(|(name, items, body)| {
        let put = |text: &str| text.replace("U ", "#[cfg(not(test))] ");
        (*name, put(&format!("{held}{items}")), put(body))
    });
    let cases = cases
        .each_ref()
        .map(|(name, items, body)| (*name, items.as_str(), body.as_str()));
    check(&cases, TEST, &["db::write"]);
}

/// Two normal builds have two values: the function has the two, or it is unread.
#[test]
fn a_value_of_some_builds_is_never_lost() {
    let field = |given: &str| {
        format!(
            "type Held = Box<dyn Fn(In) -> Out>;\n\
             struct R {{ f: Held }}\nimpl R {{ fn go(&self, x: In) -> Out {{ (self.f)(x) }} }}\n\
             fn pick() -> Held {{ {given} }}\nfn make() -> R {{ R {{ f: pick() }} }}"
        )
    };
    let cases = [
        (
            "two blocks",
            "T { Box::new(real) } #[cfg(windows)] { Box::new(save) }",
        ),
        (
            "two lets",
            "T let f = Box::new(real); #[cfg(windows)] let f = Box::new(save); f",
        ),
        (
            "a return",
            "T { return Box::new(real); } #[cfg(windows)] { Box::new(save) }",
        ),
        (
            "two fields",
            "let r = R { T f: Box::new(real), #[cfg(windows)] f: Box::new(save) }; r.f",
        ),
    ];
    for (name, given) in cases {
        let found = scan_of(&field(&given.replace("T ", "#[cfg(unix)] ")), "r.go(x)");
        let found = says(&found);
        assert!(
            found.contains(&"unread") || found.contains(&"db::write"),
            "{name}: {found:?}"
        );
    }
}
