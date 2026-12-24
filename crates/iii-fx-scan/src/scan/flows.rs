// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! Where the value of a call goes, and which lines change something that other code has.
//!
//! ```text
//! const path = input.all ? shared() : mine()     the value of `shared` goes to the lines after it
//! throw refused(shared())                        only to an error
//! state.path = '/work/data/two'                  another function can read `state`
//! ```
//!
//! A call that did not run, with no effect and with a value only for an error, can change nothing of
//! what the function does. Only of Rust and JavaScript: the coverage of the others has no calls.

use std::collections::{BTreeSet, HashMap};
use std::ops::Range;

use super::Scanner;
use super::values::{ASSIGNS, MACROS, is_change, is_change_name, method, receiver};
use crate::counts::range;
use crate::lang::Lang;
use crate::tree::{N, last_part, text};
use crate::{ValueFlow, ValueFlows};

const FUNCTIONS: &[&str] = &[
    "arrow_function",
    "closure_expression",
    "function_declaration",
    "function_expression",
    "function_item",
    "generator_function",
    "generator_function_declaration",
    "method_definition",
];
/// The types whose `new` or `from` makes a value that nobody else has.
const OWNED: [&str; 13] = [
    "Array", "BTreeMap", "BTreeSet", "Error", "HashMap", "HashSet", "Map", "PathBuf", "Set",
    "String", "URL", "Vec", "VecDeque",
];

impl Scanner<'_> {
    pub(super) fn flows(&self) -> ValueFlows {
        let own = self.other_meanings();
        let of = self.roots.iter().zip(&self.langs).enumerate();
        let of = of.filter(|(_, (_, lang))| matches!(lang, Lang::Rust | Lang::JavaScript));
        let of = of.map(|(at, (&root, &lang))| (self.name(at).to_string(), flow(root, lang, &own)));
        of.collect()
    }
}

fn flow(root: N, lang: Lang, own: &BTreeSet<String>) -> ValueFlow {
    let names = Names::new(root);
    let changes = root.walk().filter(|&node| changes(node, lang, &names));
    let changes: Vec<N> = changes.collect();
    let starts: Vec<usize> = changes.iter().map(|node| node.start()).collect();
    let has_change = |of: &N| {
        let first = starts.partition_point(|start| *start < of.start());
        starts.get(first).is_some_and(|start| *start < of.end())
    };
    let errors = root.walk().filter_map(|node| error_of(node, lang, own));
    ValueFlow {
        errors: errors.filter(|of| !has_change(of)).map(range).collect(),
        changes: changes
            .into_iter()
            .map(|node| range(node).start.0)
            .collect(),
    }
}

/// What each function of a file gives a name, in the order of the file.
struct Names<'a> {
    given: HashMap<String, Vec<Given<'a>>>,
    /// The bytes of each function, and the place of the one around it.
    functions: Vec<(Range<usize>, Option<usize>)>,
}

struct Given<'a> {
    start: usize,
    /// `const rows = value`, and not a later `rows = value`.
    is_new: bool,
    value: N<'a>,
}

impl<'a> Names<'a> {
    fn new(root: N<'a>) -> Names<'a> {
        let mut names = Names {
            given: HashMap::new(),
            functions: Vec::new(),
        };
        for node in root.walk() {
            if node.is(FUNCTIONS) {
                let around = names.around(node);
                names.functions.push((node.start()..node.end(), around));
            }
            let (name, is_new) = match node.kind() {
                "let_declaration" => (node.field("pattern"), true),
                "variable_declarator" => (node.field("name"), true),
                _ if node.is(ASSIGNS) => (node.field("left"), false),
                _ => continue,
            };
            if let Some(name) = name.filter(|name| name.is(&["identifier"])) {
                let value = node.field("value").or(node.field("right"));
                names.given.entry(name.text()).or_default().push(Given {
                    start: node.start(),
                    is_new,
                    value: value.unwrap_or(node),
                });
            }
        }
        names
    }

    /// The place of the smallest function around the node.
    fn around(&self, node: N) -> Option<usize> {
        let before = |of: &(Range<usize>, _)| of.0.start <= node.start();
        let mut at = self.functions.partition_point(before).checked_sub(1);
        while let Some(of) = at.map(|at| &self.functions[at])
            && of.0.end < node.end()
        {
            at = of.1;
        }
        at
    }
}

/// The part of the node whose value is only in an error, or in a text of the process.
/// `own`: the names that the worker makes.
fn error_of<'a>(node: N<'a>, lang: Lang, own: &BTreeSet<String>) -> Option<N<'a>> {
    match (lang, node.kind()) {
        (Lang::JavaScript, "throw_statement") => Some(node),
        (Lang::JavaScript, "call_expression") => {
            let of = text(node.field("function"));
            let is_log = of.starts_with("console.")
                && !own.contains("console")
                && !node.walk().any(|of| of.is(FUNCTIONS));
            is_log.then_some(node)
        }
        (Lang::Rust, "macro_invocation") => {
            let name = text(node.field("macro"));
            let name = last_part(&name, "::");
            let is_one = MACROS.contains(&name) && !own.contains(&format!("{name}!"));
            node.walk()
                .all(|of| is_one && !has_closure(of))
                .then_some(node)
        }
        (Lang::Rust, "call_expression") if text(node.field("function")) == "Err" => Some(node),
        (Lang::Rust, "call_expression") => {
            let name = method(node);
            let makes = ["context", "map_err", "ok_or", "ok_or_else", "with_context"];
            let is_one = makes.contains(&name.as_str()) && !own.contains(&name) && leaves(node);
            node.field("arguments").filter(|_| is_one)
        }
        _ => None,
    }
}

/// In the text of a macro, `|` starts a closure. `||` does too, where no value is before it.
fn has_closure(tokens: N) -> bool {
    let parts = tokens.children();
    let is_one = |at: usize| match parts[at].kind() {
        "|" => true,
        "||" => {
            at == 0 || ["(", ",", "[", "{", "=", "move"].contains(&parts[at - 1].text().as_str())
        }
        _ => false,
    };
    tokens.is(&["token_tree"]) && (0..parts.len()).any(is_one)
}

/// `x.map_err(f)?`: the error of the `Result` goes to the caller.
fn leaves(node: N) -> bool {
    let Some(of) = node.parent() else {
        return false;
    };
    match of.kind() {
        "try_expression" | "return_expression" => true,
        "await_expression"
        | "else_clause"
        | "match_arm"
        | "match_block"
        | "parenthesized_expression" => leaves(of),
        "if_expression" | "match_expression" => {
            let is_tested = ["condition", "value"].iter().any(|part| {
                let part = of.field(part);
                part.is_some_and(|part| part.same(node))
            });
            !is_tested && leaves(of)
        }
        "expression_statement" => {
            of.named().len() == 1 && !text(Some(of)).ends_with(';') && leaves(of)
        }
        "block" => {
            let is_last = of.named().last().is_some_and(|last| last.same(node));
            is_last && (of.parent().is_some_and(|of| of.is(&["function_item"])) || leaves(of))
        }
        // `x.ok_or(no)`, and then `.map(read)`: the error stays.
        "field_expression" => {
            let call = of.parent().filter(|call| call.is(&["call_expression"]));
            call.is_some_and(|call| {
                let name = method(call);
                let keeps = ["and_then", "context", "map", "map_err", "with_context"];
                keeps.contains(&name.as_str()) && leaves(call)
            })
        }
        _ => false,
    }
}

/// It changes something that other code can have.
fn changes(node: N, lang: Lang, names: &Names) -> bool {
    let of = match node.kind() {
        "call_expression" => {
            return is_change(node, lang)
                && !receiver(node).is_some_and(|of| is_new_here(of, node, names));
        }
        "reference_expression" => {
            let parts = node.children();
            if !parts.iter().any(|part| part.is(&["mutable_specifier"])) {
                return false;
            }
            return !node
                .field("value")
                .is_some_and(|of| is_new_here(of, node, names));
        }
        "macro_invocation" => {
            let name = text(node.field("macro"));
            if !["write", "writeln"].contains(&last_part(&name, "::")) {
                return false;
            }
            let tokens = node
                .children()
                .into_iter()
                .find(|part| part.is(&["token_tree"]));
            let to = tokens.and_then(|tokens| tokens.named().first().copied());
            return !to.is_some_and(|to| is_new_here(to, node, names));
        }
        // The text of a macro has no calls.
        "token_tree" => {
            let parts = node.children();
            let mut pairs = parts.windows(2);
            return parts.iter().any(|part| part.is(&["mutable_specifier"]))
                || pairs
                    .any(|pair| pair[1].is(&["token_tree"]) && is_change_name(&pair[0].text()));
        }
        "unary_expression" if text(node.field("operator")) == "delete" => node.field("argument"),
        "update_expression" => node.field("argument"),
        _ if node.is(ASSIGNS) => node.field("left"),
        _ => return false,
    };
    let Some(of) = of else { return true };
    match of.kind() {
        "identifier" => !is_made_here(of, node, names, |_| true),
        "field_expression" => !of
            .field("value")
            .is_some_and(|of| is_new_here(of, node, names)),
        "member_expression" | "subscript_expression" => !of
            .field("object")
            .is_some_and(|of| is_new_here(of, node, names)),
        "index_expression" => !of
            .named()
            .first()
            .is_some_and(|of| is_new_here(*of, node, names)),
        _ => true,
    }
}

/// A name of the function around it, for a value that nobody else has.
fn is_new_here(of: N, node: N, names: &Names) -> bool {
    of.is(&["identifier"]) && is_made_here(of, node, names, is_owned)
}

/// The function or the closure around the node makes the name, with such a value.
fn is_made_here(name: N, node: N, names: &Names, is_one: fn(N) -> bool) -> bool {
    let (Some(given), Some(at)) = (names.given.get(&name.text()), names.around(node)) else {
        return false;
    };
    let around = &names.functions[at].0;
    let from = given.partition_point(|given| given.start < around.start);
    let its = given[from..].iter();
    // `rows = state.rows` can give it another value later.
    let its: Vec<_> = its.take_while(|given| given.start < around.end).collect();
    its.iter().any(|given| given.is_new) && its.iter().all(|given| is_one(given.value))
}

fn is_owned(value: N) -> bool {
    let of = match value.kind() {
        "array" | "object" | "string_literal" | "string" | "template_string" => return true,
        "macro_invocation" => {
            let name = text(value.field("macro"));
            return ["format", "json", "vec"].contains(&last_part(&name, "::"));
        }
        "new_expression" => return OWNED.contains(&text(value.field("constructor")).as_str()),
        "call_expression" => text(value.field("function")),
        _ => return false,
    };
    let of = of.rsplit_once("::");
    of.is_some_and(|(of, name)| {
        ["from", "new", "with_capacity"].contains(&name) && OWNED.contains(&last_part(of, "::"))
    })
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;
    use crate::source::parse;

    fn of(file: &str, lang: Lang, code: &str) -> ValueFlow {
        let tree = parse(Path::new(file), code.as_bytes());
        let tree = tree.expect("the grammar").expect("a tree");
        let own = ["log!".to_string()].into();
        flow(N::new(tree.root_node(), code.as_bytes()), lang, &own)
    }

    /// Whether the value of `f` goes only to an error.
    fn is_error(file: &str, lang: Lang, line: &str) -> bool {
        let code = match lang {
            Lang::Rust => format!("fn a(x: X) -> Out {{\n{line}\n}}\n"),
            _ => format!("function a(x) {{\n{line}\n}}\n"),
        };
        let at = line.find("f(").expect("the call") as u32 + 1;
        let flow = of(file, lang, &code);
        flow.errors.iter().any(|range| range.contains(&(2, at)))
    }

    #[test]
    fn a_call_gives_its_value_only_to_an_error() {
        for (line, wanted) in [
            ("throw new Refused(f(x))", true),
            ("console.warn('no', f(x))", true),
            ("throw paths.push(f(x))", false),
            ("console.warn(x.all.map((one) => f(one)))", false),
            ("const path = x.all ? f(x) : '/one'", false),
            ("x.all && f(x)", false),
            ("return f(x)", false),
        ] {
            assert_eq!(is_error("a.ts", Lang::JavaScript, line), wanted, "{line}");
        }
        for (line, wanted) in [
            ("let n = read(x).map_err(|e| f(e))?;", true),
            ("let n = x.n.ok_or_else(|| f(x)).map(|n| n + 1)?;", true),
            ("return x.n.ok_or(f(x));", true),
            ("x.n.ok_or(f(x))", true),
            ("if x.all { x.n.ok_or(f(x)) } else { Ok(1) }", true),
            ("return Err(f(x));", true),
            ("tracing::warn!(error = %f(x), \"no\");", true),
            ("ensure!(x.all || f(x), \"no\");", true),
            ("log!(\"{}\", f(x));", false),
            ("info!(\"{}\", x.n.map(|n| f(n)));", false),
            ("info!(\"{}\", x.n.unwrap_or_else(|| f(x)));", false),
            (
                "let path = x.n.ok_or(f(x)).unwrap_or_else(|path| path);",
                false,
            ),
            ("let path = x.n.ok_or(f(x));", false),
            ("let n = x.n.map_err(|e| { x.seen.push(1); f(e) })?;", false),
            ("let path = x.path.unwrap_or_else(|| f(x));", false),
            ("f(x)", false),
        ] {
            assert_eq!(is_error("a.rs", Lang::Rust, line), wanted, "{line}");
        }
    }

    #[test]
    fn a_line_changes_what_other_code_has() {
        for (line, wanted) in [
            ("state.path = '/two'", true),
            ("path = '/two'", true),
            ("this.path = '/two'", true),
            ("paths[0] = '/two'", true),
            ("paths.push('/two')", true),
            ("delete state.path", true),
            ("let n = 1; n = 2; n++", false),
            ("const all = []; all.push(1); all[0] = 2", false),
            ("const all = x.all; all.push(1)", true),
            ("let all = []; if (x) all = x.all; all.push(1)", true),
            ("const one = { state }; one.state.path = '/two'", true),
            ("return x.path.slice(1)", false),
        ] {
            let flow = of(
                "a.ts",
                Lang::JavaScript,
                &format!("function a(x) {{\n{line}\n}}\n"),
            );
            assert_eq!(flow.changes.contains(&2), wanted, "{line}");
        }
        for (line, wanted) in [
            ("self.path = other;", true),
            ("*path = other;", true),
            ("PATH = other;", true),
            ("self.count.fetch_add(1, Relaxed);", true),
            ("read(&mut self.path);", true),
            ("write!(self.text, \"a\")", true),
            ("self.rows.next()", true),
            ("text.split(' ').next()", false),
            ("let mut n = 1; n += 2;", false),
            (
                "let mut all = Vec::new(); all.push(1); read(&mut all);",
                false,
            ),
            ("let all = &mut self.all; all.push(1);", true),
            ("let mut n = 1; let mut add = || n = 2;", true),
        ] {
            let flow = of(
                "a.rs",
                Lang::Rust,
                &format!("fn a(&self, x: X) {{\n{line}\n}}\n"),
            );
            assert_eq!(flow.changes.contains(&2), wanted, "{line}");
        }
    }
}
