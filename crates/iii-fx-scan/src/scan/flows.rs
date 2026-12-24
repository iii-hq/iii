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

use std::collections::{BTreeSet, HashMap, HashSet};
use std::ops::Range;

use super::Scanner;
use super::risks::Uses;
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
const TYPES: &[&str] = &["enum_item", "struct_item", "type_item", "union_item"];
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
        let flow = |root, lang| flow(root, Names::new(root, lang, &self.modules), lang, &own);
        let of = of.map(|(at, (&root, &lang))| (self.name(at).to_string(), flow(root, lang)));
        of.collect()
    }
}

fn flow(root: N, names: Names, lang: Lang, own: &BTreeSet<String>) -> ValueFlow {
    let changes = root.walk().filter(|&node| changes(node, lang, &names));
    let changes: Vec<N> = changes.collect();
    let starts: Vec<usize> = changes.iter().map(|node| node.start()).collect();
    let has_change = |of: &N| {
        let first = starts.partition_point(|start| *start < of.start());
        starts.get(first).is_some_and(|start| *start < of.end())
    };
    let errors = root.walk().flat_map(|node| error_of(node, lang, own));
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
    /// Rust: the names of the imports and the types of the file, and the modules of the worker.
    uses: Uses,
    types: HashSet<String>,
    modules: HashSet<String>,
}

struct Given<'a> {
    start: usize,
    /// `const rows = value`, and not a later `rows = value`.
    is_new: bool,
    value: N<'a>,
}

impl<'a> Names<'a> {
    fn new(root: N<'a>, lang: Lang, modules: &HashSet<String>) -> Names<'a> {
        let mut names = Names {
            given: HashMap::new(),
            functions: Vec::new(),
            uses: Uses::default(),
            types: HashSet::new(),
            modules: modules.clone(),
        };
        if lang == Lang::Rust {
            names.uses = Uses::of_rust(root);
            let types = root.walk().filter(|node| node.is(TYPES));
            names.types = types.map(|node| text(node.field("name"))).collect();
        }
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

    /// The type with this name is the one of `std::fmt`.
    fn is_std_formatter(&self, name: &str) -> bool {
        let path = self.uses.full(name).unwrap_or_default();
        let (krate, _) = path.split_once("::").unwrap_or_default();
        ["core::fmt::Formatter", "std::fmt::Formatter"].contains(&path.as_str())
            && !self.types.contains(name)
            && !self.modules.contains(krate)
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

/// The parts of the node whose value is only in an error that leaves, or in a text of the process.
/// `own`: the names that the worker makes.
fn error_of<'a>(node: N<'a>, lang: Lang, own: &BTreeSet<String>) -> Vec<N<'a>> {
    let one = |is_one: bool| is_one.then_some(node).into_iter().collect();
    match (lang, node.kind()) {
        (Lang::JavaScript, "throw_statement") => one(!is_caught(node)),
        (Lang::JavaScript, "call_expression") => {
            let of = text(node.field("function"));
            let is_log = of.starts_with("console.")
                && !own.contains("console")
                && !node.walk().any(|of| of.is(FUNCTIONS));
            one(is_log)
        }
        (Lang::Rust, "macro_invocation") => {
            let name = text(node.field("macro"));
            let name = last_part(&name, "::");
            let is_one = MACROS.contains(&name) && !own.contains(&format!("{name}!"));
            // They have a `return` in them.
            let stays = ["bail", "ensure"].contains(&name) && !leaves_code(node);
            if stays || !node.walk().all(|of| is_one && !has_closure(of)) {
                return Vec::new();
            }
            match name {
                "ensure" => text_of_ensure(node),
                _ => vec![node],
            }
        }
        (Lang::Rust, "call_expression") if text(node.field("function")) == "Err" => {
            one(leaves(node))
        }
        (Lang::Rust, "call_expression") => {
            let name = method(node);
            let makes = ["context", "map_err", "ok_or", "ok_or_else", "with_context"];
            let is_one = makes.contains(&name.as_str()) && !own.contains(&name) && leaves(node);
            let given = node.field("arguments").filter(|_| is_one);
            given.into_iter().collect()
        }
        _ => Vec::new(),
    }
}

/// A `catch` around the `throw` can use its value: `try { throw f(x) } catch (path) { save(path) }`,
/// `read(x).then(() => { throw f(x) }).catch(save)`.
fn is_caught(node: N) -> bool {
    let (mut at, mut around) = (node, node.parent());
    while let Some(of) = around {
        let is_of = |field: &str| of.field(field).is_some_and(|part| part.same(at));
        let takes = match of.kind() {
            "try_statement" => is_of("body") && of.field("handler").is_some(),
            "call_expression" if is_of("function") => {
                let given = of.field("arguments").map(N::named).unwrap_or_default();
                match method(of).as_str() {
                    "catch" => true,
                    "then" => given.len() > 1,
                    _ => false,
                }
            }
            _ => false,
        };
        if takes {
            return true;
        }
        (at, around) = (of, of.parent());
    }
    false
}

/// `ensure!(is_mine(x), "no {}", name(x))`: the condition says what runs after it. So only the parts
/// after it. None when a `,` of a type can be the first one, or when a part changes something.
fn text_of_ensure(node: N<'_>) -> Vec<N<'_>> {
    let mut parts = node.children().into_iter();
    let parts = parts.find(|part| part.is(&["token_tree"]));
    let parts = parts.map(N::children).unwrap_or_default();
    let end = parts.iter().position(|part| part.kind() == ",");
    let (condition, text) = parts.split_at(end.unwrap_or(parts.len()));
    match has_type(condition) || has_change_name(text) {
        true => Vec::new(),
        false => text.to_vec(),
    }
}

/// In the text of a macro, a `<` starts a type, and it is no `x < y`: `is_one::<A, B>(x)`,
/// `<Map<A, B> as One>::is_one(x)`, `x as *const Map<A, B>`.
fn has_type(tokens: &[N]) -> bool {
    const VALUES: &[&str] = &[
        "?",
        "await",
        "boolean_literal",
        "char_literal",
        "float_literal",
        "identifier",
        "integer_literal",
        "raw_string_literal",
        "self",
        "string_literal",
        "token_tree",
    ];
    let is_open = |token: &N| ["<", "<<"].contains(&token.kind());
    let is_first = |pair: &[N]| is_open(&pair[1]) && !pair[0].is(VALUES);
    let mut after_cast = tokens.iter().skip_while(|token| token.kind() != "as");
    after_cast.any(is_open) || tokens.windows(2).any(is_first)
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
        "try_expression" | "return_expression" => leaves_code(of),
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

/// What a `return` or a `?` at the node gives goes out of the function. It does not in
/// `let read = async { open(x)? }.await;`, and not in a closure that the code calls there.
fn leaves_code(node: N) -> bool {
    let mut around = node.parent();
    while let Some(of) = around {
        let up = of.parent();
        let used = match of.kind() {
            "function_item" => return true,
            "async_block" => up.filter(|up| up.is(&["await_expression"])),
            "closure_expression" => {
                let up = up.filter(|up| up.is(&["parenthesized_expression"]));
                let up = up.and_then(|up| up.parent());
                up.filter(|up| up.is(&["call_expression"]))
            }
            _ => {
                around = up;
                continue;
            }
        };
        return used.is_none_or(leaves);
    }
    true
}

/// In the text of a macro: `&mut x`, `x.paths.push(..)`.
fn has_change_name(tokens: &[N]) -> bool {
    let is_name = |pair: &[N]| pair[1].is(&["token_tree"]) && is_change_name(&pair[0].text());
    let is_change = |part: &N| part.is(&["mutable_specifier"]);
    tokens.iter().any(is_change) || tokens.windows(2).any(is_name)
}

/// It changes something that other code can have.
fn changes(node: N, lang: Lang, names: &Names) -> bool {
    let of = match node.kind() {
        "call_expression" => {
            return is_change(node, lang)
                && !receiver(node).is_some_and(|of| {
                    is_new_here(of, node, names) || is_formatter(of, node, names)
                });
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
            return !to
                .is_some_and(|to| is_new_here(to, node, names) || is_formatter(to, node, names));
        }
        // The text of a macro has no calls.
        "token_tree" => {
            return has_change_name(&node.children());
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

/// The methods of a `Formatter` that give what takes the next part of its text.
const BUILDS_TEXT: &[&str] = &[
    "debug_list",
    "debug_map",
    "debug_set",
    "debug_struct",
    "debug_tuple",
    "entries",
    "entry",
    "field",
];

/// `f: &mut Formatter` of a `Display`: its text goes to the caller, as a value that the function gives.
/// Also what builds the text of a `Debug`: `f.debug_struct("Note").field("id", &self.id)`.
/// Not when something else in the function has the name too: `if let Ok(mut f) = self.file.lock()`.
fn is_formatter(mut of: N, node: N, names: &Names) -> bool {
    while of.is(&["call_expression"]) {
        let is_text = BUILDS_TEXT.contains(&method(of).as_str());
        match receiver(of).filter(|_| is_text) {
            Some(to) => of = to,
            None => return false,
        }
    }
    let name = of.text();
    let mut around = node.parent();
    while let Some(at) = around.filter(|at| !at.is(&["function_item"])) {
        around = at.parent();
    }
    let Some(function) = around.filter(|_| of.is(&["identifier"])) else {
        return false;
    };
    let is_its = |of: Option<N>| of.is_some_and(|of| of.is(&["identifier"]) && of.text() == name);
    let given = function.field("parameters").map(N::named);
    let mut given = given.into_iter().flatten();
    let is_one = given.any(|one| {
        let of = text(one.field("type"));
        let of = of.split('<').next().unwrap_or_default();
        let of = of.rsplit([' ', '&']).next().unwrap_or_default();
        is_its(one.field("pattern")) && names.is_std_formatter(of)
    });
    let is_again = |of: N| {
        let binds = match of.kind() {
            "closure_expression" => of.field("parameters"),
            "for_expression" | "let_condition" | "let_declaration" | "match_arm" => {
                of.field("pattern")
            }
            _ if of.is(ASSIGNS) => of.field("left"),
            _ => None,
        };
        let names = binds.map(|binds| binds.walk().collect::<Vec<_>>());
        let names = names.unwrap_or_default();
        (names.iter()).any(|of| of.children().is_empty() && of.text() == name)
    };
    is_one && !function.walk().any(is_again)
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
        let root = N::new(tree.root_node(), code.as_bytes());
        flow(root, Names::new(root, lang, &HashSet::new()), lang, &own)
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
            ("try { throw f(x) } catch (path) { save(path) }", false),
            (
                "try { rows.map((row) => { throw f(x) }) } catch (path) { save(path) }",
                false,
            ),
            (
                "try { if (x.all) throw x.all ? f(x) : '/one' } catch { } finally { end() }",
                false,
            ),
            ("read(x).then(() => { throw f(x) }).catch(save)", false),
            ("read(x).then(() => { throw f(x) }).then(end, save)", false),
            ("read(x).then(() => { throw f(x) }).then(end)", true),
            ("try { throw f(x) } finally { end() }", true),
            (
                "try { read(x) } catch (error) { throw new Refused(f(x)) }",
                true,
            ),
            ("read(x).catch((error) => { throw f(x) })", true),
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
            ("Err(f(x))", true),
            ("Err(f(x))?;", true),
            ("if x.all { Err(f(x)) } else { Ok(1) }", true),
            ("match x.n { Some(n) => Ok(n), None => Err(f(x)) }", true),
            ("Err(f(x)).context(\"no\")", true),
            ("let path: Result<(), String> = Err(f(x));", false),
            (
                "let path = Err(if x.all { f(x) } else { one() }).unwrap_err();",
                false,
            ),
            ("if let Err(path) = Err(f(x)) { save(path) }", false),
            (
                "x.n.or_else(|_| Err(f(x))).unwrap_or_else(|path| path)",
                false,
            ),
            ("let path = async { Err(f(x))? }.await;", false),
            (
                "let path = async move { return Err(f(x)); }.await.unwrap_err();",
                false,
            ),
            ("let path = async { bail!(\"{}\", f(x)) }.await;", false),
            ("let path = async { x.n.map_err(|e| f(e))? }.await;", false),
            ("let path = (|| { return Err(f(x)); })();", false),
            ("async { x.n.map_err(|e| f(e))? }.await?;", true),
            ("(|| { return Err(f(x)); })()?;", true),
            ("run(|x| async move { x.n.map_err(|e| f(e))? });", true),
            ("rows.map(|x| { x.n.map_err(|e| f(e))? });", true),
            ("bail!(\"{}\", f(x));", true),
            ("tracing::warn!(error = %f(x), \"no\");", true),
            ("ensure!(x.all || f(x), \"no\");", false),
            ("ensure!(f(x));", false),
            ("anyhow::ensure!(x.all, \"no {} {}\", x.n, f(x));", true),
            ("ensure!(x.all, Refused(f(x)));", true),
            ("ensure!(is_one(x.a, x.b), Refused(f(x)));", true),
            ("ensure!(is_one::<A, B>(x) && f(x));", false),
            ("ensure!(<Map<A, B> as One>::is_one(x) && f(x));", false),
            (
                "ensure!(x.all && <Map<A, B> as One>::is_one(x) && f(x));",
                false,
            ),
            ("ensure!(!<Map<A, B>>::new(x).is_empty() && f(x));", false),
            ("ensure!(x.n == <Map<A, B>>::len(x) && f(x));", false),
            (
                "ensure!(<<Map<A, B> as One>::Of as Two>::is_one(x) && f(x));",
                false,
            ),
            (
                "ensure!(x.at as *const Map<A, B> == one(x) && f(x));",
                false,
            ),
            ("ensure!(x.n < 3, \"no {}\", f(x));", true),
            (
                "ensure!(x.rows[0] < x.n && one(x) < 3, \"no {}\", f(x));",
                true,
            ),
            ("ensure!(1 << x.n < 3, \"no {}\", f(x));", true),
            ("ensure!((x.n as u8) < 3, \"no {}\", f(x));", true),
            ("ensure!(x.all, \"no {}\", x.paths.push(f(x)));", false),
            ("ensure!(x.all, \"no {}\", read(&mut x.n, f(x)));", false),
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

    /// The text of a `Display` is a value that the function gives.
    #[test]
    fn what_a_formatter_takes_is_no_change() {
        let is_change = |before: &str, of_type: &str, line: &str| {
            let code = format!(
                "{before}\nimpl Display for Note {{\nfn fmt(&self, f: {of_type}, to: &mut File) -> Result {{\n\
                 {line}\n}}\n}}\n"
            );
            let flow = of("a.rs", Lang::Rust, &code);
            flow.changes
                .contains(&(before.lines().count().max(1) as u32 + 3))
        };
        for (line, wanted) in [
            ("write!(f, \"{}\", self.id)", false),
            ("f.write_str(\"a\")", false),
            (
                "self.all.iter().try_for_each(|one| write!(f, \"{one}\"))",
                false,
            ),
            (
                "f.debug_struct(\"Note\").field(\"id\", &self.id).finish()",
                false,
            ),
            ("f.debug_list().entries(self.all.iter()).finish()", false),
            (
                "f.debug_map().entry(&self.id, &1).entry(&2, &3).finish()",
                false,
            ),
            (
                "self.file.debug_struct(\"Note\").field(\"id\", &self.id).finish()",
                true,
            ),
            ("f.keep(\"Note\").field(\"id\", &self.id).finish()", true),
            (
                "f.debug_struct(\"Note\").field(\"id\", &self.count.fetch_add(1, Relaxed)).finish()",
                true,
            ),
            (
                "let Ok(mut f) = self.log.lock() else { return }; f.debug_list().entry(&1).finish()",
                true,
            ),
            ("write!(self.file, \"a\")", true),
            ("write!(LOG.lock()?, \"a\")", true),
            ("write!(to, \"a\")", true),
            ("self.count.set(1); write!(f, \"a\")", true),
            // Something else has the name.
            ("let f = &mut self.file; write!(f, \"a\")", true),
            ("let (f, g) = self.files(); write!(f, \"a\")", true),
            (
                "let Ok(mut f) = self.log.lock() else { return }; write!(f, \"a\")",
                true,
            ),
            (
                "if let Ok(mut f) = self.log.lock() { write!(f, \"a\") }",
                true,
            ),
            (
                "while let Some(f) = files.next() { f.write_str(\"a\") }",
                true,
            ),
            (
                "match self.log.lock() { Ok(mut f) => write!(f, \"a\"), _ => no() }",
                true,
            ),
            ("match self { Note { f, .. } => write!(f, \"a\") }", true),
            ("for f in self.files.iter() { write!(f, \"a\") }", true),
            ("self.all.iter().try_for_each(|f| write!(f, \"a\"))", true),
            (
                "self.all.iter().try_for_each(|(n, f)| write!(f, \"a\"))",
                true,
            ),
            ("f = self.file; write!(f, \"a\")", true),
            ("fn put(f: &mut File) { write!(f, \"a\") }", true),
        ] {
            for (before, of_type) in [
                ("use std::fmt::{Display, Formatter};", "&mut Formatter<'_>"),
                (
                    "use std::fmt::{self, Display};",
                    "&'a mut fmt::Formatter<'a>",
                ),
                ("use core::{fmt, cell};", "&mut fmt::Formatter"),
                ("", "&mut std::fmt::Formatter"),
                ("", "&mut ::core::fmt::Formatter<'_>"),
            ] {
                assert_eq!(is_change(before, of_type, line), wanted, "{line} {of_type}");
            }
        }
        // Another type.
        for (before, of_type) in [
            ("", "&mut File"),
            ("", "&mut impl Write"),
            ("", "&mut MyFormatter"),
            ("use std::fmt::Formatter;", "&mut MyFormatter"),
            ("struct Formatter { out: File }", "&mut Formatter"),
            (
                "mod out { struct Formatter(File); }\nuse std::fmt::Formatter;",
                "&mut Formatter",
            ),
            ("use crate::out::Formatter;", "&mut Formatter"),
            ("use lib::Formatter;", "&mut Formatter<'_>"),
            ("use lib::*;", "&mut Formatter<'_>"),
            ("use crate::fmt;", "&mut fmt::Formatter<'_>"),
            ("mod fmt;", "&mut fmt::Formatter<'_>"),
            ("use lib::File as Formatter;", "&mut Formatter"),
        ] {
            for line in ["write!(f, \"a\")", "f.write_str(\"a\")"] {
                assert!(
                    is_change(before, of_type, line),
                    "{line} {before} {of_type}"
                );
            }
        }
        // A module of the worker, in another file.
        let code = "fn fmt(f: &mut core::fmt::Formatter) {\nwrite!(f, \"a\")\n}\n";
        let tree = parse(Path::new("a.rs"), code.as_bytes());
        let tree = tree.expect("the grammar").expect("a tree");
        let root = N::new(tree.root_node(), code.as_bytes());
        for (module, wanted) in [("core", true), ("fmt", false)] {
            let names = Names::new(root, Lang::Rust, &HashSet::from([module.to_string()]));
            let flow = flow(root, names, Lang::Rust, &BTreeSet::new());
            assert_eq!(flow.changes.contains(&2), wanted, "{module}");
        }
    }
}
