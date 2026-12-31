// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The Rust code that a build gives no count.
//!
//! rustc gives a count to each statement of a function. It gives none to code
//! that a macro moves into a block of its own with another place: the body of a
//! method of `#[async_trait]`, of an `async fn` with `#[instrument]`, or in
//! `stream! { .. }`. The coverage has no such line, so it does not say that the
//! line did not run.

use std::collections::{BTreeSet, HashSet};
use std::ops::Range;
use std::path::Path;

use anyhow::Result;

use crate::access::is_inert;
use crate::source::{parse_rust, sometimes_by, test_item};
use crate::tree::{N, text};

/// A place in a file: its line and its column in bytes, from 1.
pub type Place = (u32, u32);

/// What a block holds that is no statement.
const ITEMS: [&str; 20] = [
    "attribute_item",
    "block_comment",
    "const_item",
    "empty_statement",
    "enum_item",
    "extern_crate_declaration",
    "foreign_mod_item",
    "function_item",
    "function_signature_item",
    "impl_item",
    "inner_attribute_item",
    "label",
    "line_comment",
    "macro_definition",
    "mod_item",
    "static_item",
    "struct_item",
    "trait_item",
    "type_item",
    "use_declaration",
];

/// A statement that only holds others: rustc counts the ones in it.
const HOLDS: [&str; 6] = [
    "async_block",
    "block",
    "closure_expression",
    "const_block",
    "loop_expression",
    "unsafe_block",
];

/// The code in a statement with counts of its own.
const INNER: [&str; 4] = ["block", "closure_expression", "match_block", "token_tree"];

/// The macros of Rust that make a literal.
const LITERALS: [&str; 11] = [
    "cfg",
    "column",
    "concat",
    "env",
    "file",
    "include_bytes",
    "include_str",
    "line",
    "module_path",
    "option_env",
    "stringify",
];

/// The tokens of code that does not always run, or not in full.
const BRANCHES: [&str; 12] = [
    "&&", "=>", "?", "async", "await", "else", "for", "if", "while", "yield", "|", "||",
];

/// The macros that `files`, the Rust files of a worker, define with a branch in their code, and
/// the ones that use such a macro.
///
/// rustc gives one count to all the code that a macro makes, and one to an argument that is
/// in it two times: the coverage does not know which part ran.
pub fn branching_macros<'a>(
    files: impl IntoIterator<Item = (&'a Path, &'a [u8])>,
) -> Result<BTreeSet<String>> {
    let (mut found, mut uses) = (BTreeSet::new(), Vec::new());
    for (path, code) in files {
        let tree = parse_rust(path, code)?;
        for node in N::new(tree.root_node(), code).walk() {
            if node.is(&["use_as_clause"]) {
                // `use save as keep;`: `keep!` uses `save!`.
                let [path, alias] = ["path", "alias"].map(|name| text(node.field(name)));
                uses.push((alias, vec![last_part(&path).to_string()]));
            } else if node.is(&["token_tree"]) {
                // A macro that a macro defines (`cfg_if!`): it can have a branch.
                let tokens: Vec<String> = node.children().into_iter().map(N::text).collect();
                let names = tokens
                    .windows(3)
                    .filter(|t| t[0] == "macro_rules" && t[1] == "!");
                found.extend(names.map(|t| t[2].clone()));
            } else if node.is(&["macro_definition"]) {
                let name = text(node.field("name"));
                let rules = node.named().into_iter();
                let (mut used, mut tokens) = (Vec::new(), Vec::new());
                tokens.extend(rules.filter_map(|rule| rule.field("right")));
                while let Some(list) = tokens.pop() {
                    let of_it = list.children();
                    for (i, token) in of_it.iter().enumerate() {
                        if token.is(&["token_tree", "token_repetition"]) {
                            tokens.push(*token);
                            continue;
                        }
                        let token = token.text();
                        // The `?` of `$( .. )?` is the last part of a repetition.
                        let of_macro = list.is(&["token_repetition"]) && i + 1 == of_it.len();
                        if BRANCHES.contains(&token.as_str()) && !of_macro {
                            found.insert(name.clone());
                        }
                        if token == "!" && i > 0 {
                            used.push(of_it[i - 1].text());
                        }
                    }
                }
                uses.push((name, used));
            }
        }
    }
    loop {
        let before = found.len();
        for (name, used) in &uses {
            if used.iter().any(|name| found.contains(name)) {
                found.insert(name.clone());
            }
        }
        if found.len() == before {
            return Ok(found);
        }
    }
}

/// The name of `a::b`: `b`.
pub(crate) fn last_part(path: &str) -> &str {
    path.rsplit("::").next().unwrap_or(path).trim()
}

/// The first line of each statement of `code`, a Rust file, that has no part in
/// `counted`: the parts of the file with a count, sorted, none on another. The
/// coverage does not know if it ran.
///
/// In a macro (`stream! { .. }`), a call is a statement. The use of a macro of `branching`
/// (see [`branching_macros`]) is a line too, with a count or not.
pub fn no_count(
    path: &Path,
    code: &[u8],
    counted: &[Range<Place>],
    branching: &BTreeSet<String>,
) -> Result<BTreeSet<u32>> {
    let tree = parse_rust(path, code)?;
    let counted = Counted(counted);
    let (mut out, mut left_out) = (BTreeSet::new(), HashSet::new());
    let mut walk = N::new(tree.root_node(), code).walk();
    while let Some(node) = walk.next() {
        let no_code = node.is(&["attribute_item", "macro_definition"]) || of_compiler(node);
        if no_code || left_out.contains(&node.node.id()) {
            walk.pass();
            continue;
        }
        left_out.extend(counted.left_out(node));
        if node.is(&["block", "ERROR"]) {
            // In an ERROR, the grammar found no block around the statements.
            let missing = node.named_without(&ITEMS).into_iter().filter(|&statement| {
                has_code(statement)
                    && !counted.has(statement)
                    && !left_out.contains(&statement.node.id())
            });
            out.extend(missing.map(|statement| range(statement).start.0));
        } else if node.is(&["token_tree"]) {
            left_out.extend(after_hash(&node.children()).map(|list| list.node.id()));
            let calls = calls_in(node).into_iter().filter(|call| {
                let of_macro = call.name.strip_suffix('!');
                of_macro.is_some_and(|name| branching.contains(last_part(name)))
                    || !counted.on(&call.place)
            });
            out.extend(calls.map(|call| call.place.start.0));
        } else if node.is(&["macro_invocation"])
            && branching.contains(last_part(&text(node.field("macro"))))
        {
            out.insert(range(node).start.0);
        }
    }
    Ok(out)
}

struct Counted<'a>(&'a [Range<Place>]);

impl Counted<'_> {
    /// A part with a count is on `code`.
    fn on(&self, code: &Range<Place>) -> bool {
        let next = self.0.partition_point(|part| part.end <= code.start);
        self.0.get(next).is_some_and(|part| part.start < code.end)
    }

    /// The statement has a count, without the ones of the code in it.
    fn has(&self, statement: N) -> bool {
        let mut own = range(statement);
        let mut walk = statement.walk();
        walk.next();
        while let Some(node) = walk.next() {
            if node.is(&INNER) {
                let inner = range(node);
                if self.on(&(own.start..inner.start)) {
                    return true;
                }
                own.start = inner.end;
                walk.pass();
            }
        }
        self.on(&own)
    }

    /// The children of `parent` that the build does not have: tests, and the ones with a `cfg`
    /// and no count, when rustc gives one to them and code next to them has one.
    fn left_out(&self, parent: N) -> Vec<usize> {
        let (mut tests, mut off, mut next_to) = (Vec::new(), Vec::new(), [false; 2]);
        for (node, attributes) in parts(parent) {
            let item = usize::from(node.is(&ITEMS));
            if self.on(&range(node)) {
                next_to[item] = true;
            } else if test_item(&attributes) {
                tests.push(node.node.id());
            } else if sometimes_by(&attributes)
                && attributes.into_iter().all(is_inert)
                && is_counted(node)
            {
                off.push((item, node.node.id()));
            }
        }
        off.retain(|(item, _)| next_to[*item]);
        tests.extend(off.into_iter().map(|(_, id)| id));
        tests
    }
}

/// The children of `list`, each with its attributes. In one pass: the siblings of a node are
/// slow to find.
fn parts(list: N) -> Vec<(N, Vec<N>)> {
    let attribute = |n: &N| n.is(&["attribute"]);
    let (mut out, mut attributes) = (Vec::new(), Vec::new());
    for node in list.named_without(&["comment"]) {
        if node.is(&["attribute_item"]) {
            attributes.extend(node.named().into_iter().filter(attribute));
            continue;
        }
        if node.is(&["match_arm"]) {
            // Its attributes are in it.
            let own = node.named_without(&["comment"]).into_iter();
            let own = own.take_while(|n| n.is(&["attribute_item"]));
            attributes = own.flat_map(N::named).filter(attribute).collect();
        }
        out.push((node, std::mem::take(&mut attributes)));
    }
    out
}

/// rustc gives a count to `part` in each build that has it. Not sure of a macro, as it can make
/// only items (`thread_local!`), and of a part with an attribute (`#[coverage(off)]`).
fn is_counted(part: N) -> bool {
    let in_it = |list: N| {
        let parts = parts(list);
        !parts.iter().any(|(n, _)| n.is(&["inner_attribute_item"]))
            && (parts.iter()).any(|(n, attributes)| attributes.is_empty() && is_counted(*n))
    };
    match part.kind() {
        "function_item" => true,
        "impl_item" | "mod_item" | "trait_item" => part.field("body").is_some_and(in_it),
        "expression_statement" => in_it(part),
        "macro_invocation" => false,
        _ if part.is(&HOLDS) => in_it(part),
        _ => !part.is(&ITEMS) && !part.has_error(),
    }
}

/// A constant that the compiler makes: no function is in it, and no macro but the ones of a
/// literal.
pub(crate) fn of_compiler(node: N) -> bool {
    let runs = |n: N| match n.field("macro") {
        Some(name) => !LITERALS.contains(&name.text().as_str()),
        None => n.is(&["closure_expression", "function_item"]),
    };
    node.is(&["const_block", "const_item", "static_item"]) && !node.walk().any(runs)
}

fn has_code(statement: N) -> bool {
    let code = match statement.kind() {
        "expression_statement" => statement.named().first().copied().unwrap_or(statement),
        _ => statement,
    };
    !code.is(&HOLDS) && !(code.is(&["let_declaration"]) && code.field("value").is_none())
}

/// The macro only makes a literal.
pub(crate) fn is_literal(name: &str) -> bool {
    LITERALS.contains(&name)
}

/// The `[..]` of the attributes in the tokens of a macro: `#[cfg(unix)]` is no call.
pub(crate) fn after_hash<'a>(tokens: &[N<'a>]) -> impl Iterator<Item = N<'a>> {
    let two = tokens.windows(2).filter(|two| two[0].is(&["#"]));
    two.map(|two| two[1])
}

/// A call in the tokens of a macro.
pub(crate) struct TokenCall {
    /// `save`, `.save`, `store::save`, `warn!`.
    pub(crate) name: String,
    /// From the last part of the name to the arguments.
    pub(crate) place: Range<Place>,
}

/// The calls right in the tokens of a macro: `save(`, `run::<T>(` and `write!(`.
pub(crate) fn calls_in(tokens: N) -> Vec<TokenCall> {
    let tokens = tokens.children();
    let text = |i: usize| match tokens.get(i) {
        Some(token) if !token.is(&["token_tree"]) => token.text(),
        _ => String::new(),
    };
    let name_of = |arguments: usize, of_types: Option<usize>| {
        let before = arguments.checked_sub(1)?;
        match text(before).as_str() {
            "!" => {
                let name = before.checked_sub(1)?;
                (!is_literal(&text(name))).then_some(name)
            }
            _ if !tokens[arguments].children().first()?.is(&["("]) => None,
            ">" | ">>" => of_types,
            _ => Some(before),
        }
    };
    let is_call = |name: &usize| {
        tokens[*name].is(&["identifier", "token_tree"])
            && !text(*name).starts_with(char::is_uppercase)
    };
    // `store::save`, or `.save`.
    let full = |name: usize| {
        let mut out = text(name);
        if out.is_empty() {
            return "a function".to_string();
        }
        let mut at = name;
        while at > 1 && text(at - 1) == "::" {
            at -= 2;
            out = format!("{}::{out}", text(at));
        }
        match at > 0 && text(at - 1) == "." {
            true => format!(".{out}"),
            false => out,
        }
    };
    let (mut out, mut of_types) = (Vec::new(), None);
    for i in 0..tokens.len() {
        if i > 1 && text(i) == "<" && text(i - 1) == "::" {
            of_types = Some(i - 2);
        }
        if tokens[i].is(&["token_tree"])
            && let Some(name) = name_of(i, of_types).filter(is_call)
        {
            let mark = if text(i - 1) == "!" { "!" } else { "" };
            out.push(TokenCall {
                name: full(name) + mark,
                place: range(tokens[name]).start..range(tokens[i]).start,
            });
        }
    }
    out
}

pub(crate) fn range(node: N) -> Range<Place> {
    place(node.node.start_position())..place(node.node.end_position())
}

fn place(point: tree_sitter::Point) -> Place {
    let from_one = |n: usize| u32::try_from(n + 1).unwrap_or(u32::MAX);
    (from_one(point.row), from_one(point.column))
}

#[cfg(test)]
mod tests {
    use super::*;

    const NONE: [u32; 0] = [];

    /// The lines of `code` that `no_count` gives. `«` and `»` hold each part with a
    /// count.
    fn lines(code: &str) -> Vec<u32> {
        let (mut text, mut counted, mut start) = (String::new(), Vec::new(), (0, 0));
        let mut at = (1, 1);
        for c in code.chars() {
            match c {
                '«' => start = at,
                '»' => counted.push(start..at),
                _ => {
                    text.push(c);
                    at = if c == '\n' {
                        (at.0 + 1, 1)
                    } else {
                        (at.0, at.1 + u32::try_from(c.len_utf8()).unwrap())
                    };
                }
            }
        }
        let (path, code) = (Path::new("a.rs"), text.as_bytes());
        let branching = branching_macros([(path, code)]).unwrap();
        let found = no_count(path, code, &counted, &branching).unwrap();
        found.into_iter().collect()
    }

    #[test]
    fn a_moved_body_has_no_count() {
        let body = "#[async_trait]\nimpl Keep for S {\n    «async fn keep(&self, urgent: bool)» «{»\n        \
                    let now = 1;\n        if urgent {\n            write(|| «now»);\n        }\n    «}»\n}\n";
        assert_eq!(lines(body), [4, 5, 6]);
        assert_eq!(lines("«async fn keep()» «{» write() «}»"), [1]);
        assert_eq!(lines("«async fn keep()» «{» «write()» «}»"), NONE);
    }

    /// The grammar does not read each new syntax of Rust.
    #[test]
    fn code_next_to_a_syntax_error() {
        for body in [
            "let x = = 1;\n    save();",
            "save();\n    } } fn",
            "save();\n    if x {",
        ] {
            let found = lines(&format!("«async fn keep()» «{{»\n    {body}\n"));
            assert!(!found.is_empty(), "{body}");
        }
    }

    /// A place with no code: a type, an item, a brace, the rest of a statement.
    #[test]
    fn a_counted_body_has_a_count() {
        let body = "«fn keep() {»\n    // a comment\n    use std::fs;\n    let late;\n    \
                    const LIMIT: u32 = 3;\n    {\n        «late = Limits {»\n            \
                    of: LIMIT,\n        };\n    }\n    loop {\n        «break»;\n    }\n    \
                    let _ =\n        «run»(late);\n«}»\n";
        assert_eq!(lines(body), NONE);
    }

    #[test]
    fn a_call_in_a_macro_needs_a_count() {
        let body =
            |tokens: &str| format!("«fn keep() {{»\n    «items!» {{\n{tokens}\n    }}\n«}}»\n");
        for call in [
            "yield 1; save(a)",
            "fs::write(a, b)",
            "x.save()",
            "x.save::<Vec<u8>>(a)",
            "println!(\"a\")",
            "if urgent { [save(a)] }",
            "save(a)(«b»)",
        ] {
            assert_eq!(lines(&body(call)), [3], "{call}");
        }
        for other in [
            "yield 1;",
            "Some(a)",
            "a > (b)",
            "include_str!(concat!(\"a\", \"b\"))",
            "«save»(a)",
            "«x.save»::<Vec<u8>>(a)",
        ] {
            assert_eq!(lines(&body(other)), NONE, "{other}");
        }
        assert_eq!(lines("macro_rules! m { () => { save() } }\n"), NONE);
    }

    /// The compiler runs the code of a constant; a closure in it runs later.
    #[test]
    fn a_constant_has_no_code() {
        let of = |value: &str| format!("static WAIT: u32 = {value};\n«fn keep() {{}}»\n");
        assert_eq!(
            lines(&of("if TEST {\n    of(1)\n} else {\n    of(2)\n}")),
            NONE
        );
        assert_eq!(lines(&of("if cfg!(test) {\n    of(1)\n} else { 2 }")), NONE);
        assert_eq!(lines(&of("lazy(|| {\n    save()\n})")), [2]);
        assert_eq!(lines(&of("lazy!(\n    save()\n)")), [2]);
        assert_eq!(
            lines(&of("{\n    fn keep() {\n        save()\n    }\n}")),
            [3]
        );
        let traced =
            "«fn keep() {»\n    async move {\n        «save()»\n    }\n    «.traced(span)»\n«}»\n";
        assert_eq!(lines(traced), NONE);
        let ends = "«fn keep() {»\n    move |a| {\n        «save()»\n    }\n«}»\n";
        assert_eq!(lines(ends), NONE);
    }

    /// The build does not have the code of a `cfg` that is off. It has the one of `not(test)`,
    /// and a moved body can start with a `cfg` that is on.
    #[test]
    fn code_that_the_build_leaves_out() {
        let both = |unix: &str, end: &str| {
            format!(
                "«fn keep() {{»\n    #[cfg(unix)]\n    {{\n        {unix};\n    }}\n    \
                 #[cfg(not(unix))]\n    {{\n        other();\n    }}{end}\n«}}»\n"
            )
        };
        assert_eq!(lines(&both("«save()»", "")), NONE);
        assert_eq!(lines(&both("save()", "")), [4, 8]);
        assert_eq!(lines(&both("save()", "\n    done()")), [4, 8, 10]);
        let arm = "«fn keep() {»\n    «match a» {\n        «1 => save()»,\n        #[cfg(windows)]\n        \
                   2 => {\n            save()\n        }\n    }\n«}»\n";
        assert_eq!(lines(arm), NONE);
        let item = "#[cfg(windows)]\nfn a() {\n    save()\n}\n«fn b()» {}\n";
        assert_eq!(lines(item), NONE);
        let module =
            "#[cfg(windows)]\nmod a {\n    fn b() {\n        save()\n    }\n}\n«fn c()» {}\n";
        assert_eq!(lines(module), NONE);
        let tests = "#[cfg(test)]\nmod a {\n    #[test]\n    fn b() {\n        save()\n    }\n}\n#[test]\nfn c() {\n    save()\n}\n";
        assert_eq!(lines(tests), NONE);
        let on = "«fn keep() {»\n    #[cfg(not(test))]\n    save();\n    «done()»;\n«}»\n";
        assert_eq!(lines(on), [3]);
        let nested = "«fn keep() {»\n    #[cfg(unix)]\n    save();\n    «fn done() {}»\n«}»\n";
        assert_eq!(lines(nested), [3]);
    }

    /// With a `cfg` that is on, such code has no count too.
    #[test]
    fn code_that_the_build_can_have_with_no_count() {
        for (item, line) in [
            ("#[cfg(unix)]\n#[coverage(off)]\nfn a() {\n    save()\n}", 4),
            ("#[coverage(off)]\n#[cfg(unix)]\nfn a() {\n    save()\n}", 4),
            (
                "#[cfg_attr(a, cfg(unix), coverage(off))]\nfn a() {\n    save()\n}",
                3,
            ),
            (
                "#[cfg(unix)]\nmod a {\n    #![coverage(off)]\n    fn b() {\n        save()\n    }\n}",
                5,
            ),
            (
                "#[cfg(unix)]\nmod a {\n    #[cfg(test)]\n    fn b() {}\n    items! {\n        save()\n    }\n}",
                6,
            ),
            (
                "#[cfg(unix)]\nthread_local! {\n    static A: u32 = save();\n}",
                3,
            ),
        ] {
            assert_eq!(
                lines(&format!("{item}\n«fn b()» {{}}\nm! {{ «c» }}\n")),
                [line],
                "{item}"
            );
        }
        let statement =
            "«fn a() {»\n    #[cfg(unix)]\n    items! {\n        save()\n    }\n    «b()»;\n«}»\n";
        assert_eq!(lines(statement), [3, 4]);
    }

    #[test]
    fn code_that_the_grammar_does_not_read_or_a_macro_defines() {
        let error = "«fn a() {»\n    #[cfg(unix)]\n    let x = = save();\n    «b()»;\n«}»\n";
        assert_eq!(lines(error), [3]);
        let by_macro = "«fn a() {»\n    «o!()»;\n«}»\ncfg_if! { if #[cfg(unix)] { macro_rules! o { () => { 1 } } } }\n";
        assert_eq!(lines(by_macro), [2]);
    }

    /// One count for all the code of a macro, and for each copy of an argument.
    #[test]
    fn a_use_of_a_macro_with_a_branch() {
        let of = |rule: &str, of_use: &str| {
            lines(&format!(
                "«fn a() {{»\n    «{of_use}»;\n«}}»\nmacro_rules! m {{ {rule} }}\n"
            ))
        };
        for rule in [
            "($a:expr) => { if x { $a } else { $a } }",
            "() => { 1 }; ($a:expr) => { { let b = || $a; } }",
            "($a:expr) => { save($a)? }",
            "($a:expr) => { select! { b = c() => $a } }",
            // A wait that nobody ends: the rest does not run.
            "($a:expr) => { { let _held = lock().await; $a } }",
            "($a:expr) => { save($a).await }",
            "($a:expr) => { o!($a) } } macro_rules! o { ($a:expr) => { $a && $a }",
        ] {
            for of_use in ["m!(save())", "crate::m!(save())", "vec![m!(save())]"] {
                assert_eq!(of(rule, of_use), [2], "{rule} {of_use}");
            }
        }
        let alias = "($a:expr) => { $a && $a } } use m as other; mod b {";
        assert_eq!(of(alias, "other!(save())"), [2]);
        for rule in [
            "($a:expr) => { save($a); save($a) }",
            "($($a:expr),* $(,)?) => { $( save($a, \"?\"); )? }",
            "(if $a:expr) => { save($a) }",
        ] {
            assert_eq!(of(rule, "m!(save())"), NONE, "{rule}");
        }
        assert_eq!(of("($a:expr) => { $a && $a }", "vec![m(save())]"), NONE);
        // The `.await` of an argument is not in the code of the macro.
        assert_eq!(of("($a:expr) => { save($a) }", "m!(wait().await)"), NONE);
    }
}
