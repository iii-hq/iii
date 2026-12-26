// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The calls of a file, so that the check can ask the coverage of each one if it ran: a line can
//! run with a call on it that did not, as `discard` in `save(&note).map_err(|e| discard(e))?;`.

use std::collections::{BTreeSet, HashSet};
use std::ops::Range;
use std::path::Path;

use anyhow::Result;

use crate::counts::{Place, after_hash, calls_in, is_literal, last_part, of_compiler, range};
use crate::source::{language_of, parse};
use crate::tree::{N, text};

/// The macros that only make a value of their arguments.
const MACROS: [&str; 5] = ["anyhow", "format", "json", "matches", "vec"];
/// The crates that have them.
const CRATES: [&str; 5] = ["alloc", "anyhow", "core", "serde_json", "std"];
/// The methods that only read their value, or copy it.
const METHODS: [&str; 14] = [
    "as_ref",
    "as_str",
    "clone",
    "cmp",
    "display",
    "ends_with",
    "is_empty",
    "is_none",
    "is_some",
    "starts_with",
    "to_owned",
    "to_path_buf",
    "to_string",
    "trim",
];
/// The functions of a type that these calls run with no sign of their name.
const BEHIND: [(&str, &[&str]); 3] = [
    ("clone", &["to_owned", "vec!"]),
    ("fmt", &["anyhow!", "format!", "to_string"]),
    ("serialize", &["json!"]),
];
/// The methods of `std` that say that a panic left the lock.
const LOCKS: [&str; 5] = ["get_mut", "into_inner", "lock", "read", "write"];
/// The lists for JavaScript and TypeScript, as `String(x)` and `new Error(text)`.
const JS_VALUES: [&str; 2] = ["Error", "String"];
/// One that changes its value must be in `CHANGES` of `scan/values.rs` too.
const JS_METHODS: [&str; 4] = ["endsWith", "startsWith", "toString", "trim"];

/// Nothing but its count shows that a call of a deeper expression ran.
const MOST_DEEP: usize = 256;

/// The names that the worker gives to its functions and macros (`save`, `save!`).
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Own(pub(crate) BTreeSet<String>);

/// A call that can have an effect.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallPlace {
    /// As the code has it: `discard`, `std::fs::remove_file`, `warn!`, `.await`.
    pub name: String,
    /// The place of the last part of its name: its count is the one of the call.
    pub at: Place,
    pub open: Option<Open>,
}

/// A Rust call that does not run each time that its statement does, or that has other code on the
/// lines of its statement. rustc gives no count to the name of some of them, as `with` in
/// `open(path)?.with(|note| 3)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Open {
    pub statement: Range<Place>,
    /// The code that runs only with the call. When none of it has a count above zero, nothing
    /// shows that the call ran.
    pub with: Vec<Range<Place>>,
}

/// A `?` of Rust with the name of the call that it belongs to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Question {
    pub at: Place,
    pub call: Place,
}

/// What the check asks of the coverage of a file.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Calls {
    pub calls: Vec<CallPlace>,
    pub questions: Vec<Question>,
}

/// The names of `files`, the files of a worker in Rust, or in JavaScript and TypeScript.
pub fn own_names<'a>(files: impl IntoIterator<Item = (&'a Path, &'a [u8])>) -> Result<Own> {
    let mut own = Own::default();
    for (path, code) in files {
        let Some(tree) = parse(path, code)? else {
            continue;
        };
        let root = N::new(tree.root_node(), code);
        match language(path) {
            Some("rust") => rust_names(root, &mut own.0),
            _ => js_names(root, &mut own.0),
        }
    }
    Ok(own)
}

/// The calls of `code`, a file in Rust, or in JavaScript and TypeScript, that can have an effect:
/// not the ones of the short lists above. A name of the worker is on no list. In Rust,
/// `Error::Handler(..)` is no call: a name with a capital makes a value, when it is not a function
/// of the worker.
pub fn calls(path: &Path, code: &[u8], own: &Own) -> Result<Calls> {
    let Some(tree) = parse(path, code)? else {
        return Ok(Calls::default());
    };
    let root = N::new(tree.root_node(), code);
    let mut out = Calls::default();
    match language(path) {
        Some("rust") => {
            out = Reader::read(root, own);
            out.calls.retain(|call| !own.lists(call));
        }
        Some("javascript") => {
            out = js_calls(root);
            out.calls.retain(|call| !own.lists_js(call));
        }
        _ => {}
    }
    out.calls.sort_by_key(|call| call.at);
    Ok(out)
}

fn language(path: &Path) -> Option<&'static str> {
    let suffix = path.extension()?.to_string_lossy();
    Some(language_of(&format!(".{suffix}"))?.0)
}

impl Own {
    pub(crate) fn has(&self, name: &str) -> bool {
        self.0.contains(name)
    }

    fn lists(&self, call: &CallPlace) -> bool {
        self.is_value(&call.name)
    }

    /// The call is on the lists for Rust. Its name is `.clone` for a method, and else a path.
    pub(crate) fn is_value(&self, name: &str) -> bool {
        if let Some(path) = name.strip_suffix('!') {
            let (of, name) = path.rsplit_once("::").unwrap_or(("std", path));
            let of = of.trim_start_matches("::");
            return MACROS.contains(&name)
                && CRATES.contains(&of.split("::").next().unwrap_or_default())
                && !self.has(&format!("{name}!"));
        }
        let Some(name) = name.strip_prefix('.') else {
            return false;
        };
        METHODS.contains(&name) && !self.has(name)
    }

    fn lists_js(&self, call: &CallPlace) -> bool {
        self.is_js_value(&call.name)
    }

    pub(crate) fn is_js_value(&self, name: &str) -> bool {
        match name.strip_prefix('.') {
            Some(name) => JS_METHODS.contains(&name) && !self.has(name),
            None => JS_VALUES.contains(&name) && !self.has(name),
        }
    }
}

/// The names of functions and macros in a Rust file. A macro of a list that comes from another
/// crate than its own (`use logs::format;`) is one of them.
pub(crate) fn rust_names(root: N, own: &mut BTreeSet<String>) {
    for node in root.walk() {
        match node.kind() {
            "function_item" | "function_signature_item" => {
                let name = text(node.field("name"));
                // An effect type (`save(x).fx::<Write<Notes>>()`), or a call to the engine.
                let does = |n: N| {
                    let method = text(n.field("field"));
                    n.is(&["field_expression"]) && ["fx", "trigger"].contains(&method.as_str())
                };
                let of = BEHIND.iter().find(|(of, _)| *of == name);
                if let Some((_, calls)) = of.filter(|_| node.walk().any(does)) {
                    own.extend(calls.iter().map(|call| call.to_string()));
                }
                own.insert(name);
            }
            "macro_definition" => {
                own.insert(format!("{}!", text(node.field("name"))));
            }
            "use_as_clause" => {
                let alias = text(node.field("alias"));
                own.extend([format!("{alias}!"), alias]);
            }
            "use_declaration" => {
                let path = text(node.field("argument"));
                let of = path.trim_start_matches("::").split("::").next();
                if !of.is_some_and(|of| CRATES.contains(&of.trim())) {
                    let names = node.walk().filter(|n| n.is(&["identifier"]));
                    let names = names.map(N::text);
                    let names = names.filter(|name| MACROS.contains(&name.as_str()));
                    own.extend(names.map(|name| format!("{name}!")));
                }
            }
            "token_tree" => {
                let tokens = node.children();
                for two in tokens.windows(2).filter(|two| two[0].text() == "fn") {
                    own.insert(two[1].text());
                }
                let macros = tokens.windows(3).filter(|t| t[0].text() == "macro_rules");
                own.extend(macros.map(|t| format!("{}!", t[2].text())));
            }
            _ => {}
        }
    }
}

/// The names that a JavaScript or TypeScript file gives to anything.
pub(crate) fn js_names(root: N, own: &mut BTreeSet<String>) {
    for node in root.walk() {
        let names = ["name", "alias", "key", "parameter", "pattern"].map(|name| node.field(name));
        own.extend(names.into_iter().flatten().map(N::text));
        if node.is(&["shorthand_property_identifier_pattern"]) {
            own.insert(node.text());
        }
        if node.is(&["assignment_expression"])
            && let Some(left) = node.field("left")
        {
            let name = left.field("property").unwrap_or(left);
            own.insert(name.text());
        }
        if node.is(&["assignment_pattern", "for_in_statement", "pair_pattern"]) {
            let name = node.field("left").or(node.field("value"));
            own.extend(name.map(N::text));
        }
        let all = [
            "array_pattern",
            "formal_parameters",
            "import_alias",
            "import_clause",
            "import_require_clause",
            "namespace_import",
            "rest_pattern",
        ];
        if node.is(&all) {
            own.extend(node.named().into_iter().map(N::text));
        }
    }
}

/// The calls of a JavaScript or TypeScript file: V8 has a count for each character.
fn js_calls(root: N) -> Calls {
    let mut out = Calls::default();
    for node in root.walk() {
        let of = match node.kind() {
            "call_expression" => node.field("function"),
            "new_expression" => node.field("constructor"),
            "await_expression" | "yield_expression" => Some(node),
            "for_in_statement" => {
                let waits = node.children().iter().any(|n| n.is(&["await"]));
                waits.then_some(node)
            }
            _ => None,
        };
        let Some(mut of) = of else { continue };
        // The grammar reads `await save<T>(x)` as `(await save<T>)(x)`.
        while !of.same(node)
            && of.is(&["await_expression", "non_null_expression"])
            && let Some(inner) = of.named_without(&["comment"]).first()
        {
            of = *inner;
        }
        let (name, at) = match of.kind() {
            "await_expression" => ("await".to_string(), of),
            "yield_expression" => ("yield".to_string(), of),
            "for_in_statement" => ("for await".to_string(), of),
            "member_expression" => {
                let name = of.field("property").unwrap_or(of);
                (format!(".{}", name.text()), name)
            }
            _ => (short(of), of),
        };
        out.calls.push(CallPlace {
            name,
            at: range(at).start,
            open: None,
        });
    }
    out
}

/// The name of an expression that is called: its text, when it is a name.
pub(crate) fn short(node: N) -> String {
    let name: String = node.text().split_whitespace().collect();
    match name.len() <= 80 && !name.contains(['(', '{', '|']) {
        true => name,
        false => "a function".into(),
    }
}

/// Reads the calls of Rust code in the order in which it runs.
struct Reader<'a> {
    own: &'a Own,
    out: Calls,
    deep: usize,
    /// The statement of the code, and the part of it that runs or not as one: an operand of `&&`,
    /// the body of a closure, a block.
    statement: Range<Place>,
    part: Range<Place>,
    /// The statement has its lines alone, so they say it when it did not run.
    alone: bool,
    /// The end of the last code before that can leave the part (`?`, `.await`, `return`), or its
    /// start; and the number of them.
    from: Place,
    leaves: usize,
    /// The closures until now.
    closures: Vec<Range<Place>>,
    /// In code that a `cfg` can take out.
    sometimes: bool,
}

impl<'a> Reader<'a> {
    fn read(root: N, own: &'a Own) -> Calls {
        let all = range(root);
        let mut reader = Reader {
            own,
            out: Calls::default(),
            deep: 0,
            from: all.start,
            statement: all.clone(),
            part: all,
            alone: true,
            leaves: 0,
            closures: Vec::new(),
            sometimes: false,
        };
        reader.visit(root);
        reader.out
    }

    fn visit(&mut self, node: N) {
        if node.is(&["attribute_item", "inner_attribute_item", "macro_definition"])
            || of_compiler(node)
        {
            return;
        }
        if self.deep == MOST_DEEP {
            return self.visit_deep(node);
        }
        self.deep += 1;
        match node.kind() {
            "block" => self.block(node),
            "closure_expression" => {
                let body = node.field("body").unwrap_or(node);
                self.later(body);
            }
            "async_block" => {
                for block in node.named() {
                    self.later(block);
                }
            }
            "function_item" => {
                if let Some(body) = node.field("body") {
                    self.later(body);
                    self.closures.pop();
                }
            }
            "match_arm" => {
                let was = self.sometimes;
                self.sometimes |= node.named().iter().any(|n| n.is(&["attribute_item"]));
                let guard = node.field("pattern").and_then(|p| p.field("condition"));
                if let Some(guard) = guard {
                    self.maybe(guard, range(guard).start..range(node).end);
                }
                if let Some(value) = node.field("value") {
                    self.maybe(value, range(value));
                }
                self.sometimes = was;
            }
            "binary_expression"
                if ["&&", "||"].contains(&text(node.field("operator")).as_str()) =>
            {
                self.field(node, "left");
                if let Some(right) = node.field("right") {
                    self.maybe(right, range(right));
                }
            }
            "let_chain" => {
                for (i, one) in node.named_without(&["comment"]).into_iter().enumerate() {
                    match i {
                        0 => self.visit(one),
                        _ => self.maybe(one, range(one).start..range(node).end),
                    }
                }
            }
            "else_clause" => {
                for one in node.named() {
                    self.maybe(one, range(one));
                }
            }
            "try_expression" => {
                self.children(node);
                let of = node.named_without(&["comment"]).first().copied();
                let end = range(node).end;
                if let Some(call) = of.and_then(called) {
                    let at = (end.0, end.1.saturating_sub(1));
                    self.out.questions.push(Question { at, call });
                }
                self.leave(end);
            }
            "await_expression" => {
                self.children(node);
                if let Some(token) = await_of(node) {
                    self.add(".await".into(), token, node, None);
                }
                self.leave(range(node).end);
            }
            "return_expression" | "break_expression" | "continue_expression" => {
                self.children(node);
                self.leave(range(node).end);
            }
            "call_expression" => self.call(node),
            "macro_invocation" => self.macro_call(node),
            _ => self.children(node),
        }
        self.deep -= 1;
    }

    fn children(&mut self, node: N) {
        for child in node.named() {
            self.visit(child);
        }
    }

    fn field(&mut self, node: N, name: &str) {
        if let Some(child) = node.field(name) {
            self.visit(child);
        }
    }

    fn leave(&mut self, at: Place) {
        self.from = at;
        self.leaves += 1;
    }

    /// Code that does not always run: `part` runs or not as one.
    fn maybe(&mut self, node: N, part: Range<Place>) {
        let (from, leaves) = (self.from, self.leaves);
        self.from = part.start;
        let was = std::mem::replace(&mut self.part, part);
        self.visit(node);
        self.part = was;
        self.from = match self.leaves == leaves {
            true => from,
            false => range(node).end,
        };
    }

    /// Code that another call runs, so a `?` in it does not leave the code around it.
    fn later(&mut self, body: N) {
        let (from, leaves) = (self.from, self.leaves);
        self.maybe(body, range(body));
        (self.from, self.leaves) = (from, leaves);
        self.closures.push(range(body));
    }

    fn block(&mut self, node: N) {
        let (from, leaves) = (self.from, self.leaves);
        let all = range(node);
        // The end of a function has the count of its start.
        let part = all.start..(all.end.0, all.end.1.saturating_sub(1));
        let part = std::mem::replace(&mut self.part, part);
        let mut code = node.children();
        code.retain(|n| !n.is(&["line_comment", "block_comment"]));
        for (n, &statement) in code.iter().enumerate() {
            if !statement.node.is_named() {
                continue;
            }
            let here = range(statement);
            let before = n.checked_sub(1).map(|n| range(code[n]).end.0);
            let after = code.get(n + 1).map(|&next| range(next).start.0);
            let alone = before.is_none_or(|line| line < here.start.0)
                && after.is_none_or(|line| line > here.end.0);
            let alone = std::mem::replace(&mut self.alone, alone);
            self.from = here.start;
            let was = std::mem::replace(&mut self.statement, here);
            self.visit(statement);
            (self.statement, self.alone) = (was, alone);
        }
        self.part = part;
        self.from = match self.leaves == leaves {
            true => from,
            false => all.end,
        };
    }

    fn call(&mut self, node: N) {
        let Some((name, at)) = name_of(node) else {
            return self.children(node);
        };
        // The code that gives the function: `store.open()?` in `store.open()?.save(note)`.
        match node.field("function").map(without_types) {
            Some(of) if of.is(&["field_expression"]) => self.field(of, "value"),
            Some(of) if !of.is(&["scoped_identifier"]) => self.visit(of),
            _ => {}
        }
        let arguments = node.field("arguments").filter(|_| !unlocks(node, self.own));
        if self.is_value(&name) {
            arguments.into_iter().for_each(|list| self.visit(list));
        } else {
            self.add(name, at, node, arguments);
        }
    }

    /// `Error::Handler` of `Error::Handler(text)`.
    fn is_value(&self, name: &str) -> bool {
        let last = last_part(name);
        last.starts_with(char::is_uppercase) && !self.own.has(last)
    }

    /// The call `node`, with the name `at`.
    fn add(&mut self, name: String, at: N, node: N, arguments: Option<N>) {
        let (at, end) = (range(at).start, range(node).end);
        let always = self.alone && self.from == self.statement.start || self.sometimes;
        let before = self.from..at;
        let (closures, leaves) = (self.closures.len(), self.leaves);
        arguments.into_iter().for_each(|list| self.visit(list));
        let from = if self.leaves == leaves { at } else { self.from };
        let open = (!always).then(|| Open {
            statement: self.statement.clone(),
            with: [before, from..end, end..self.part.end]
                .into_iter()
                .chain(self.closures[closures..].iter().cloned())
                .collect(),
        });
        self.out.calls.push(CallPlace { name, at, open });
    }

    /// A macro: its code is a list of tokens.
    fn macro_call(&mut self, node: N) {
        let Some(of) = node.field("macro") else {
            return;
        };
        let mut found = Vec::new();
        if !is_literal(last_part(&of.text())) {
            let at = range(of.field("name").unwrap_or(of)).start;
            found.push((format!("{}!", short(of)), at));
        }
        let (mut leaves, mut attributes) = (false, HashSet::new());
        let mut walk = node.walk();
        while let Some(list) = walk.next() {
            if attributes.contains(&list.node.id()) {
                walk.pass();
            } else if list.is(&["token_tree"]) {
                let tokens = list.children();
                attributes.extend(after_hash(&tokens).map(|tokens| tokens.node.id()));
                found.extend(
                    calls_in(list)
                        .into_iter()
                        .map(|call| (call.name, call.place.start)),
                );
                for token in &tokens {
                    let word = token.text();
                    if word == "await" {
                        found.push((".await".into(), range(*token).start));
                    }
                    leaves |=
                        ["await", "?", "return", "break", "continue"].contains(&word.as_str());
                }
            }
        }
        let calls = found.into_iter().filter(|(name, _)| !self.is_value(name));
        let calls: Vec<CallPlace> = calls
            .map(|(name, at)| CallPlace {
                name,
                at,
                open: None,
            })
            .collect();
        self.out.calls.extend(calls);
        if leaves {
            self.leave(range(node).end);
        }
    }

    fn visit_deep(&mut self, node: N) {
        for call in node.walk() {
            if let Some((name, at)) = name_of(call).filter(|(name, _)| !self.is_value(name)) {
                let at = range(at).start;
                let open = Some(Open {
                    statement: self.statement.clone(),
                    with: Vec::new(),
                });
                self.out.calls.push(CallPlace { name, at, open });
            }
        }
    }
}

/// `store.lock().unwrap_or_else(|p| p.into_inner())`: the closure gives the value of a lock that
/// a panic left, and no case can make one.
pub(crate) fn unlocks(node: N, own: &Own) -> bool {
    let parts = || {
        let (lock, method, arguments) = method_of(node)?;
        let [closure] = arguments[..] else {
            return None;
        };
        let parameters = closure.field("parameters")?.named_without(&["comment"]);
        let [parameter] = parameters[..] else {
            return None;
        };
        let (value, inner, none) = method_of(closure.field("body")?)?;
        let is_closure = closure.is(&["closure_expression"])
            && parameter.is(&["identifier"])
            && value.is(&["identifier"])
            && value.text() == parameter.text();
        let names = method == "unwrap_or_else" && inner == "into_inner";
        Some(names && is_closure && is_lock(lock) && none.is_empty())
    };
    !own.has("into_inner") && parts() == Some(true)
}

/// `store.lock()`, with a method that says that a panic left the lock.
pub(crate) fn is_lock(call: N) -> bool {
    method_of(call).is_some_and(|(_, by, nothing)| LOCKS.contains(&&*by) && nothing.is_empty())
}

/// The value, the method and the arguments of `value.method(..)`.
fn method_of(call: N) -> Option<(N, String, Vec<N>)> {
    let of = call
        .field("function")
        .filter(|_| call.is(&["call_expression"]))?;
    let method = of.field("field").filter(|_| of.is(&["field_expression"]))?;
    let arguments = call.field("arguments")?.named_without(&["comment"]);
    Some((of.field("value")?, method.text(), arguments))
}

/// The name of a call, with the node of its last part: `.save` for a method, else its path.
pub(crate) fn name_of(call: N) -> Option<(String, N)> {
    if !call.is(&["call_expression"]) {
        return None;
    }
    let of = without_types(call.field("function")?);
    Some(match of.kind() {
        "field_expression" => {
            let name = of.field("field").unwrap_or(of);
            (format!(".{}", name.text()), name)
        }
        "scoped_identifier" => (short(of), of.field("name").unwrap_or(of)),
        _ => (short(of), of),
    })
}

/// `save` of `save::<Note>`.
fn without_types(of: N) -> N {
    match of.is(&["generic_function"]) {
        true => of.field("function").unwrap_or(of),
        false => of,
    }
}

/// The place whose count says that the value of `node` is there: the name of its call.
fn called(mut node: N) -> Option<Place> {
    while node.is(&["parenthesized_expression"]) {
        node = *node.named_without(&["comment"]).first()?;
    }
    let at = match node.kind() {
        "call_expression" => name_of(node)?.1,
        "macro_invocation" => node
            .field("macro")
            .map(|of| of.field("name").unwrap_or(of))?,
        "await_expression" => await_of(node)?,
        "identifier" | "self" => node,
        _ => return None,
    };
    Some(range(at).start)
}

/// The token `await` of `x.await`.
pub(crate) fn await_of(node: N) -> Option<N> {
    node.children()
        .into_iter()
        .rfind(|token| token.is(&["await"]))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn found(file: &str, code: &str) -> Calls {
        let path = Path::new(file);
        let own = own_names([(path, code.as_bytes())]).unwrap();
        calls(path, code.as_bytes(), &own).unwrap()
    }

    fn names(file: &str, code: &str) -> Vec<String> {
        let calls = found(file, code).calls.into_iter();
        calls.map(|call| call.name).collect()
    }

    #[test]
    fn a_call_has_its_name_and_the_place_of_the_last_part_of_it() {
        let code = "fn f() {
            store::Notes::<T>::open(p)?
                .save::<Note>(&x)
                .await;
            warn!(\"{}\", a.len());
        }";
        let calls = found("a.rs", code).calls.into_iter();
        let calls: Vec<_> = calls.map(|call| (call.name, call.at)).collect();
        let expected = [
            ("store::Notes::<T>::open", (2, 32)),
            (".save", (3, 18)),
            (".await", (4, 18)),
            ("warn!", (5, 13)),
            (".len", (5, 27)),
        ];
        assert_eq!(calls, expected.map(|(name, at)| (name.to_string(), at)));
        // In the tokens of a macro, and the function that a call or a block gives.
        for (code, expected) in [
            (
                "emit! { x => fs::write(p), y.save()?.run::<T>().await, keep!(z) }",
                &["emit!", "fs::write", ".save", ".run", ".await", "keep!"][..],
            ),
            (
                "pick(1)(2); (|x| go(x))(3)",
                &["pick", "a function", "go", "a function"],
            ),
            (
                "#[cfg(unix)] keep! { #[cfg(windows)] save() }",
                &["keep!", "save"],
            ),
            ("let x = concat!(\"a\", line!());", &[]),
        ] {
            let mut found = names("a.rs", &format!("fn f() {{ {code} }}"));
            let mut expected = expected.to_vec();
            found.sort_unstable();
            expected.sort_unstable();
            assert_eq!(found, expected, "{code}");
        }
        assert_eq!(names("a.go", "func f() { save() }"), NONE);
    }

    const NONE: [&str; 0] = [];

    #[test]
    fn a_call_that_only_makes_a_value_is_no_call() {
        for code in [
            "Err(StoreError::Read(format!(\"{}: {e}\", path.display())))",
            "a.key.cmp(&b.key).then(x.clone() == y.to_string()).is_none()",
            "serde_json::json!({ \"a\": std::vec![x.trim(), y.as_str()] })",
            "::std::matches!(x, Some(y) if y.is_empty())",
            "|e| anyhow!(\"no client: {e}\")",
        ] {
            assert!(!names("a.rs", &format!("fn f() {{ {code}; }}")).contains(&"format!".into()));
            let found = names("a.rs", &format!("fn f() {{ {code}; }}"));
            assert_eq!(
                found.iter().filter(|name| *name != ".then").count(),
                0,
                "{code}: {found:?}"
            );
        }
        // Not on the lists, or not one of them.
        for (code, expected) in [
            ("p.into_inner()", ".into_inner"),
            ("fs::display(p)", "fs::display"),
            ("logs::format!(p)", "logs::format!"),
            ("write!(f, p)", "write!"),
            ("Client::new()", "Client::new"),
            ("format!(\"{}\", save(x))", "save"),
        ] {
            assert_eq!(names("a.rs", &format!("fn f() {{ {code}; }}")), [expected]);
        }
    }

    #[test]
    fn the_value_of_a_lock_that_a_panic_left_is_no_call() {
        let of = |code: &str| names("a.rs", &format!("fn f() {{ {code}; }}"));
        for (code, lock) in [
            ("s.a.lock().unwrap_or_else(|p| p.into_inner())", ".lock"),
            ("s.read()\n.unwrap_or_else(|e| e.into_inner())", ".read"),
            (
                "s.write().unwrap_or_else(move |p| p.into_inner(),)",
                ".write",
            ),
            ("s.get_mut().unwrap_or_else(|p| p.into_inner())", ".get_mut"),
            (
                "s.into_inner().unwrap_or_else(|p| p.into_inner())",
                ".into_inner",
            ),
        ] {
            assert_eq!(of(code), [lock, ".unwrap_or_else"], "{code}");
        }
        for code in [
            "s.lock().unwrap_or_else(|p| { p.clear_poison(); p.into_inner() })",
            "s.lock().unwrap_or_else(|p| s.into_inner())",
            "s.lock().unwrap_or_else(|p| p.a.into_inner())",
            "s.lock().unwrap_or_else(|p| p.into_inner(s))",
            "s.lock().unwrap_or_else(|p| p.into_inner().next())",
            "s.lock().unwrap_or_else(|p, q| p.into_inner())",
            "s.lock().map_or_else(|p| p.into_inner())",
            "s.lock(1).unwrap_or_else(|p| p.into_inner())",
            "s.open().unwrap_or_else(|p| p.into_inner())",
            "s.lock()?.unwrap_or_else(|p| p.into_inner())",
            "lock().unwrap_or_else(|p| p.into_inner())",
            "s.lock().unwrap_or_else(|p| p.into_inner()); fn into_inner() {}",
        ] {
            assert!(of(code).contains(&".into_inner".into()), "{code}");
        }
    }

    #[test]
    fn a_name_of_the_worker_is_on_no_list() {
        for (own, code, expected) in [
            ("impl Note { fn trim(&self) {} }", "x.trim()", ".trim"),
            ("trait Keep { fn clone(&self); }", "x.clone()", ".clone"),
            (
                "macro_rules! format { () => { save() } }",
                "format!()",
                "format!",
            ),
            ("use fs::remove_file as json;", "json!()", "json!"),
            ("use logs::{self, format};", "format!()", "format!"),
            ("make! { fn trim(x: Note) { } }", "x.trim()", ".trim"),
            ("fn Save(x: Note) {}", "Save(x)", "Save"),
            // `format!` runs it, and the type says that it has an effect.
            (
                "impl Display for Note { fn fmt(&self, f: &mut F) -> R { save(self).fx::<Write<Notes>>(); } }",
                "format!()",
                "format!",
            ),
            (
                "impl Clone for Note { fn clone(&self) -> Note { self.iii.trigger(request) } }",
                "x.to_owned()",
                ".to_owned",
            ),
        ] {
            let found = names("a.rs", &format!("{own} fn f() {{ {code}; }}"));
            assert!(found.contains(&expected.to_string()), "{own}: {found:?}");
        }
        for own in [
            "impl Display for Note { fn fmt(&self, f: &mut F) -> R { write!(f, \"{}\", self.0) } }",
            "use anyhow::{Result, anyhow}; use serde_json::json; use std::format;",
        ] {
            let found = names("a.rs", &format!("{own} fn f() {{ format!(\"{{x}}\") }}"));
            assert!(!found.contains(&"format!".to_string()), "{own}: {found:?}");
        }
    }

    #[test]
    fn a_question_has_the_name_of_its_call() {
        let code = "fn f() {
            two(
                bad()?,
            )?;
            store.open(p)
                .await?;
            (save(x))?;
            keep!(x)?;
            note?;
            // No name says that these ran.
            match x { _ => save(x) }?;
            open(p)?.note?;
            two(x)??;
        }";
        let found = found("a.rs", code).questions.into_iter();
        let mut found: Vec<_> = found.map(|question| (question.at, question.call)).collect();
        found.sort_unstable();
        assert_eq!(
            found,
            [
                ((3, 22), (3, 17)),
                ((4, 14), (2, 13)),
                ((6, 23), (6, 18)),
                ((7, 22), (7, 14)),
                ((8, 21), (8, 13)),
                ((9, 17), (9, 13)),
                ((12, 20), (12, 13)),
                ((13, 19), (13, 13)),
            ]
        );
    }

    /// The parts of `code` that show that `with` ran. `«` is before the call.
    fn shows(code: &str) -> Option<Vec<String>> {
        let at = code.find('«').expect("a mark");
        let code = code.replace('«', "");
        let line = |to: usize| code[..to].matches('\n').count() as u32 + 1;
        let column = |to: usize| (to - code[..to].rfind('\n').map_or(0, |n| n + 1)) as u32 + 1;
        let place = |to: usize| (line(to), column(to));
        let calls = found("a.rs", &code).calls.into_iter();
        let call = calls
            .into_iter()
            .find(|call| call.at == place(at))
            .expect("a call");
        let open = call.open?;
        let offset = |of: Place| {
            (0..=code.len())
                .find(|&to| place(to) == of)
                .expect("a place")
        };
        let with = open.with.into_iter().filter(|part| part.start < part.end);
        let with = with.map(|part| {
            code[offset(part.start)..offset(part.end)]
                .trim()
                .to_string()
        });
        Some(with.filter(|text| !text.is_empty()).collect())
    }

    #[test]
    fn a_call_that_does_not_always_run_has_what_shows_that_it_did() {
        // It runs with its statement.
        for code in [
            "fn f() {\n «save(|t| 3); // three\n}",
            "fn f() {\n let n = items.iter().«map(|t| 3).min();\n}",
            "fn f() { if q {\n items\n.«map(|t| 3);\n} }",
            "fn f() {\n a(|x| b(x)?).«map(|t| 3);\n}",
        ] {
            assert_eq!(shows(code), None, "{code}");
        }
        for (code, expected) in [
            (
                "fn f() { let n = open(p)?.«with(|t| t.len()).min(3); keep(n); }",
                &[".", "with(|t| t.len())", ".min(3); keep(n);", "t.len()"][..],
            ),
            (
                "fn f() { Ok(open(p)?.«with(|t| 3)) }",
                &[".", "with(|t| 3)", ")", "3"],
            ),
            (
                "fn f() { q && items.«any(|t| 3) && r; }",
                &["items.", "any(|t| 3)", "3"],
            ),
            // The argument can end the function: what ran before it does not show the call.
            ("fn f() { a?.«with(|t| 3, b, c?); }", &[".", ")", ";", "3"]),
            (
                "fn f() { match x { A => y.«with(|t| 3), _ => z } }",
                &["y.", "with(|t| 3)", "3"],
            ),
            (
                "fn f() { x.map_err(|e| a.«with(|t| 3)).run(); }",
                &["a.", "with(|t| 3)", "3"],
            ),
            (
                "fn f() { if let Some(x) = y && a.«with(|t| 3) { z() } }",
                &["a.", "with(|t| 3)", "3"],
            ),
            // Other code on the lines of the statement can run without it.
            (
                "fn f() {\n let n = if q { s.«with(|t| 3) } else { 0 };\n}",
                &["s.", "with(|t| 3)", "3"],
            ),
            (
                "fn f() {\n if q { s.«with(|t| 3);\n}\n}",
                &["s.", "with(|t| 3)", ";", "3"],
            ),
            (
                "fn f() {\n let n = if q {\n s\n.«with(|t| 3) } else { 0 };\n}",
                &["s\n.", "with(|t| 3)", "3"],
            ),
            (
                "fn f() {\n a(); s.«with(|t| 3)\n}",
                &["s.", "with(|t| 3)", "3"],
            ),
        ] {
            assert_eq!(shows(code).expect(code), expected, "{code}");
        }
        // A `cfg` can take the arm out of the build.
        let code = "fn f() { match x { #[cfg(windows)] A => a?.«with(|t| 3), _ => z } }";
        assert_eq!(shows(code), None);
    }

    #[test]
    fn a_deep_expression_does_not_end_the_check() {
        let deep = |n: usize| format!("fn f() {{ {}save(){}; }}", "(".repeat(n), ")".repeat(n));
        assert_eq!(names("a.rs", &deep(20_000)), ["save"]);
        let open = found("a.rs", &deep(MOST_DEEP)).calls.remove(0).open;
        assert!(open.expect("open").with.is_empty());
        let sum = format!("fn f() {{ keep({}save()); }}", "1 + ".repeat(20_000));
        assert_eq!(names("a.rs", &sum), ["keep", "save"]);
        // The levels that take the most stack.
        for (open, close) in [
            ("{ ", " }"),
            ("|| ", ""),
            ("async { ", " }"),
            ("if q { ", " }"),
            ("match q { _ => ", " }"),
            ("Some(", ")"),
            ("Some(|| { let x = ", "; })"),
            ("q && (", ")"),
        ] {
            let (open, close) = (open.repeat(2_000), close.repeat(2_000));
            let code = format!("fn f() {{ {open}save(){close}; }}");
            assert_eq!(names("a.rs", &code), ["save"], "{}", &open[..8]);
        }
    }

    #[test]
    fn the_calls_of_a_typescript_file() {
        let code = "
            const save = async (x: Note) => {
              if (!x) throw new Error(String(x))
              const kept = x.urgent && await store?.save<Note>(x.name.trim())
              new Note(kept).toString().padEnd(3)
              tag`a`
              import('./a.js')
            }";
        let expected = ["await", ".save", ".padEnd", "Note", "tag", "import"];
        let mut found = names("a.ts", code);
        found.sort_unstable();
        let mut expected = expected.to_vec();
        expected.sort_unstable();
        assert_eq!(found, expected);
        for own in [
            "class Note { trim() {} }",
            "const note = { trim: save }",
            "note.trim = save",
            "class Note { trim = () => save() }",
        ] {
            assert_eq!(
                names("a.ts", &format!("{own}; x.trim()")).last().unwrap(),
                ".trim"
            );
        }
        for own in [
            "import { Error } from './e.js'",
            "import Error from './e.js'",
            "const { Error } = x",
            "const f = Error => {}",
            "const f = (Error = x) => {}",
            "const f = (...Error) => {}",
            "const [Error] = x",
            "const [y, Error = 1] = x",
            "const { y: Error } = x",
            "for (const Error of x) {}",
            "try {} catch (Error) {}",
        ] {
            assert_eq!(
                names("a.ts", &format!("{own}; new Error()")),
                ["Error"],
                "{own}"
            );
        }
        // A default value gives no name to anything.
        for own in ["const f = (y = Error) => y", "const { y = Error } = x"] {
            assert_eq!(names("a.ts", &format!("{own}; new Error()")), NONE, "{own}");
        }
        assert_eq!(
            names("a.js", "import { a as String } from './e.js'; String(1)"),
            ["String"]
        );
    }
}
