// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! A Rust function that only gives back what it gets, as the one of an event that others observe:
//!
//! ```text
//! fn register(iii: &IIIClient) {
//!     iii.register_function(ID, RegisterFunction::new(|sent: Sent| Ok::<_, Error>(sent)).private());
//! }
//! ```
//!
//! A call of it can run code that no line of the handler shows. So the scan has to know all of these:
//!
//! ```text
//! the registration   the client and the builder of `iii_sdk`, and nothing else: `new(tidy(..))` and
//!                    `new(..).tidy()` can put code around the handler
//! the type `Sent`    `serde` reads and writes it, and it can have a `drop`: a type of `std` or of
//!                    `serde_json`, or one of the worker with only the derives of `std` and `serde`
//! ```
//!
//! The answer is the code of the worker that runs there ([`Around`]): the functions that the
//! registration calls for a text or a JSON value, and the ones that `serde` and `schemars` run for the
//! type. None for each other form.

use super::receiver::is_one_of;
use super::*;
use crate::access::inert_but;
use crate::lang::is_of_rust_sdk;
use crate::source::rust_string;

const COMMENTS: &[&str] = &["comment"];
/// The methods of `RegisterFunction` that only describe the function. Not `trace_payloads_when`: a
/// call runs its code.
const BUILDER: &str = "
    args_format args_format_value description local_dispatch metadata private request_format
    response_format trace_error_details trace_payloads";
const DERIVED: &str = "Clone Copy Debug Default Eq Hash Ord PartialEq PartialOrd";
/// The traits of `std` that `serde` can run: `#[serde(default)]`, or a key of a map.
const RUN: &str = "Clone Default Eq Hash Ord PartialEq PartialOrd";
/// The keys of `serde` and `schemars` that name no code.
const PLAIN_KEYS: &str = "
    alias bound content deny_unknown_fields description deserialize expecting flatten other rename
    rename_all rename_all_fields serialize skip skip_deserializing skip_serializing tag title
    transparent untagged";
/// The ones that name a function.
const CODE_KEYS: &str = "
    default deserialize_with schema_with serialize_with skip_serializing_if";
const LIBRARIES: [&str; 4] = ["alloc", "core", "serde_json", "std"];
/// Functions of these libraries, by the last two names of their paths.
const HARMLESS: &str = "
    BTreeMap::is_empty BTreeMap::new BTreeSet::is_empty BTreeSet::new Default::default
    HashMap::is_empty HashMap::new HashSet::is_empty HashSet::new Map::is_empty Map::new
    Not::not Option::is_none String::is_empty String::new Value::is_null Vec::is_empty Vec::new
    str::is_empty";

/// The registration of a function.
#[derive(Clone, Copy)]
pub(in crate::scan) struct Registration<'a> {
    pub(in crate::scan) file: usize,
    pub(in crate::scan) call: N<'a>,
    pub(in crate::scan) handler: N<'a>,
    /// The call of the helper that has the registration, when that one gives the id.
    pub(in crate::scan) caller: Option<At<'a>>,
}

/// The code of the worker around a handler.
#[derive(Default)]
pub(in crate::scan) struct Around<'a> {
    /// The code that only the registration runs.
    pub(in crate::scan) registered: Vec<At<'a>>,
    /// The code that a call of the function can run.
    pub(in crate::scan) called: Vec<At<'a>>,
    /// Each `schema_for!(Sent)` in it, with the code of the worker that it runs.
    pub(in crate::scan) schemas: Vec<(At<'a>, Vec<At<'a>>)>,
}

impl<'a> Around<'a> {
    pub(in crate::scan) fn add(&mut self, other: Around<'a>) {
        self.registered.extend(other.registered);
        self.called.extend(other.called);
        self.schemas.extend(other.schemas);
    }

    pub(in crate::scan) fn code(&self) -> impl Iterator<Item = &At<'a>> {
        self.registered.iter().chain(&self.called)
    }
}

struct Echo<'s, 'a> {
    search: Search<'s, 'a>,
    of: Registration<'a>,
    around: Around<'a>,
    seen: HashSet<Span>,
}

impl<'a> Scanner<'a> {
    /// See the module text.
    pub(in crate::scan) fn echo(&self, of: Registration<'a>) -> Option<Around<'a>> {
        let mut echo = Echo::new(self, of);
        echo.registration()?;
        Some(echo.around)
    }
}

impl<'s, 'a> Echo<'s, 'a> {
    fn new(scanner: &'s Scanner<'a>, of: Registration<'a>) -> Self {
        Echo {
            search: scanner.search(),
            of,
            around: Around::default(),
            seen: HashSet::new(),
        }
    }

    fn registration(&mut self) -> Option<()> {
        let Registration {
            file,
            call,
            handler,
            ..
        } = self.of;
        let has_attribute = || call.walk().any(|n| n.kind() == "attribute_item");
        if call.has_error() || has_attribute() || !self.is_plain(call) {
            return None;
        }
        self.is_client(call)?;
        self.value(file, *given(call)?.first()?)?;
        let mut at = handler;
        let passed = loop {
            let callee = callee_of(at)?;
            let given = given(at)?;
            if callee.kind() != "field_expression" {
                let is_new = text(callee.field("name")) == "new"
                    && self.is_of_sdk(callee.field("path")?, "RegisterFunction");
                let [one] = given[..] else {
                    return None;
                };
                break is_new.then_some(one)?;
            }
            is_one_of(BUILDER, &text(callee.field("field"))).then_some(())?;
            for one in given {
                self.value(file, one)?;
            }
            at = callee.field("value")?;
        };
        let (file, function) = match passed.kind() {
            "closure_expression" => (file, passed),
            _ => self.handler(file, passed)?,
        };
        let written = self.given_back(file, function)?;
        self.data(file, written)
    }

    /// `iii.register_function(..)`, with a parameter `iii: &IIIClient`, or with a
    /// `let iii = register_worker(..)`. On another type, such as `&Arc<IIIClient>`, a trait can have a
    /// method that goes first.
    fn is_client(&self, call: N<'a>) -> Option<()> {
        let callee = call.field("function")?;
        let client = callee
            .field("value")
            .filter(|_| callee.kind() == "field_expression")?;
        let is_name = client.kind() == "identifier";
        let is_of_sdk = match self.search.binding(client).filter(|_| is_name)? {
            Binding::Parameter(parameter) => {
                let written = parameter.field("type")?;
                let written = written
                    .field("type")
                    .filter(|_| written.kind() == "reference_type");
                self.is_of_sdk(written?, "IIIClient")
            }
            Binding::Value(value) => {
                let made = callee_of(value)?;
                let names = ["register_worker", "register_worker_from_env"];
                names.iter().any(|name| self.is_of_sdk(made, name))
            }
            _ => false,
        };
        let is_same = !(self.search).changed_by_macro(enclosing_item(call)?, &client.text());
        (is_of_sdk && is_same && !self.has_item("register_function")).then_some(())
    }

    fn is_of_sdk(&self, written: N<'a>, name: &str) -> bool {
        let path = self.search.path(written);
        path.is_some_and(|path| path == ["iii_sdk", name])
            && !self.search.scanner.modules.contains("iii_sdk")
            && !self.search.scanner.shapes.renames.gives("iii_sdk")
            && bounds_of(name, written).is_none()
    }

    /// The one function that the handler names.
    fn handler(&self, file: usize, name: N<'a>) -> Option<At<'a>> {
        let is_name = name.is(&["identifier", "scoped_identifier"]);
        let same = |function| !self.search.changed_by_macro(function, &name.text());
        let is_same = is_name && enclosing_item(name).is_some_and(same);
        match self.named(file, name, &name.text())?[..] {
            // `tracing` writes what the function gets.
            [one] if is_same && !attributes(one.1).into_iter().any(is_of_tracing) => Some(one),
            _ => None,
        }
    }

    /// No attribute of the item, or of one around it, changes its code. The name of one can be the
    /// name of a macro of another library: `use keystore::instrument`.
    fn is_plain(&self, item: N<'a>) -> bool {
        const LIBRARIES: [&str; 4] = ["async_trait", "instrument", "tokio", "tracing"];
        let scanner = self.search.scanner;
        let is_known = |attribute: N<'a>| {
            let path = text(attribute.named().first().copied());
            let first = path
                .split("::")
                .next()
                .unwrap_or_default()
                .trim()
                .to_string();
            !LIBRARIES.contains(&&*first)
                || match scanner.shapes.renames.named(attribute, &first) {
                    Name::Import(from, _, sure) => {
                        let of = &from[0];
                        sure && of != "instrument" && LIBRARIES.contains(&&**of)
                    }
                    Name::Item => false,
                    Name::Globs(_) => !scanner.modules.contains(&first),
                }
        };
        let around = std::iter::successors(Some(item), |node| node.parent());
        inert_but(item, is_of_rust_sdk) && (around.flat_map(attributes)).all(is_known)
    }

    /// The type of what `function` gets, when `Ok(..)` of it is all of its code.
    fn given_back(&self, file: usize, function: N<'a>) -> Option<N<'a>> {
        let has = |kind: &str| function.children().iter().any(|n| n.kind() == kind);
        if has("async") || has("function_modifiers") || !type_parameters(function).is_empty() {
            return None;
        }
        let parameters = function.field("parameters")?.named_without(COMMENTS);
        let [parameter] = parameters[..] else {
            return None;
        };
        let name = parameter
            .field("pattern")
            .filter(|p| p.kind() == "identifier")?;
        let mut body = function.field("body")?;
        if body.kind() == "block" {
            let [one] = body.named_without(COMMENTS)[..] else {
                return None;
            };
            body = one;
        }
        let ok = callee_of(body)?;
        let [back] = given(body)?[..] else {
            return None;
        };
        let is_it = back.kind() == "identifier" && back.text() == name.text();
        let written = parameter
            .field("type")
            .filter(|_| is_it && self.is_ok(file, ok))?;
        // `Result<Box<dyn Step>, Error>` and `Ok(sent)` with a `Box<Sent>`: the SDK writes another type.
        let stated = [function.field("return_type"), body.field("function")];
        let is_same = |of: N| {
            let all = of
                .field("type_arguments")
                .map(|all| all.named_without(COMMENTS));
            let first = all.and_then(|all| all.first().copied());
            first.is_some_and(|one| one.text() == "_" || one.text() == written.text())
        };
        let mut stated = stated.into_iter().flatten();
        stated
            .all(|of| of.same(ok) || is_same(of))
            .then_some(written)
    }

    /// The `Ok` of `std`.
    fn is_ok(&self, file: usize, name: N<'a>) -> bool {
        let scanner = self.search.scanner;
        let named = scanner.shapes.renames.named(name, "Ok");
        name.kind() == "identifier"
            && name.text() == "Ok"
            && self.are_local(&named)
            && self.search.is_of_prelude(file, name, "Ok")
            && !self.has_item("Ok")
    }

    /// The worker has a value or a function with the name. Not a variant of an `enum`: the SDK takes
    /// a handler that gives a `Result` of `std`, and no other type.
    fn has_item(&self, name: &str) -> bool {
        const KINDS: &[&str] = &[
            "const_item",
            "function_item",
            "function_signature_item",
            "static_item",
        ];
        let places = self.search.types.places.get(name);
        let mut items = places
            .into_iter()
            .flatten()
            .filter_map(|(_, name)| name.parent());
        items.any(|item| item.is(KINDS))
    }

    /// Nothing gives the name but a `use` with `*` of a module of the worker, if any.
    fn are_local(&self, named: &Name) -> bool {
        let renames = &self.search.scanner.shapes.renames;
        matches!(named, Name::Globs(globs) if globs.iter().all(|glob| renames.is_local(glob)))
    }

    /// A text or a JSON value: names, literals and functions of the worker.
    fn value(&mut self, file: usize, node: N<'a>) -> Option<()> {
        match node.kind() {
            "boolean_literal" | "identifier" | "integer_literal" | "raw_string_literal"
            | "scoped_identifier" | "string_literal" => Some(()),
            "reference_expression" => self.value(file, node.field("value")?),
            "macro_invocation" => self.is_json(node).then_some(()),
            "call_expression" => {
                let callee = node.field("function")?;
                let is_name = callee.is(&["identifier", "scoped_identifier"]);
                let own = self
                    .named(file, callee, &callee.text())
                    .filter(|_| is_name)?;
                for &(file, function) in &own {
                    self.schemas(file, function)?;
                }
                self.around.registered.extend(own);
                given(node)?
                    .into_iter()
                    .try_for_each(|one| self.value(file, one))
            }
            _ => None,
        }
    }

    /// The types whose `JsonSchema` the function `function` runs: `schema_for!(Sent)`.
    fn schemas(&mut self, file: usize, function: N<'a>) -> Option<()> {
        for call in function.walk().filter(|n| n.kind() == "macro_invocation") {
            let path = call.field("macro").and_then(|name| self.search.path(name));
            if path.is_none_or(|path| path != ["schemars", "schema_for"]) {
                continue;
            }
            let scanner = self.search.scanner;
            let is_own = scanner.modules.contains("schemars")
                || self.search.types.items.macros.contains("schema_for");
            let list = call
                .named()
                .into_iter()
                .find(|n| n.kind() == "token_tree")?;
            let [_, written, _] = list.children()[..] else {
                return None;
            };
            let mut of = Echo::new(scanner, self.of);
            of.data(file, (!is_own).then_some(written)?)?;
            let code = of.around.code().copied().collect();
            self.around.schemas.push(((file, call), code));
            self.around.add(of.around);
        }
        Some(())
    }

    /// `json!` with literals and names, and no call.
    fn is_json(&self, node: N<'a>) -> bool {
        let is_macro = node.field("macro").is_some_and(|name| {
            let path = self.search.path(name);
            path.is_some_and(|path| path == ["serde_json", "json"])
                && !self.search.scanner.modules.contains("serde_json")
                && !self.search.types.items.macros.contains("json")
        });
        let tokens = node
            .named()
            .into_iter()
            .filter(|n| n.kind() == "token_tree");
        let tokens = tokens.flat_map(N::walk).filter(|n| n.children().is_empty());
        let tokens: Vec<String> = tokens.map(N::text).collect();
        let is_code = |token: &String| ["!", "(", ".", "|"].contains(&token.as_str());
        // Not the ones around the value: `json!(..)`.
        let inner = tokens.get(1..tokens.len().saturating_sub(1));
        is_macro && inner.is_some_and(|inner| !inner.iter().any(is_code))
    }

    /// The functions of the worker that the path `path`, written at `at`, can be. None when it can be
    /// one of a library, or when an attribute can change one of them.
    fn named(&self, file: usize, at: N<'a>, path: &str) -> Option<Vec<At<'a>>> {
        let scanner = self.search.scanner;
        let renames = &scanner.shapes.renames;
        if at.kind() == "identifier" && scanner.is_local(at) {
            return None;
        }
        let mut parts: Vec<String> = path.split("::").map(|part| part.trim().into()).collect();
        let is_here = match renames.named(at, &parts[0]) {
            Name::Import(import, _, true) => {
                parts.splice(..1, import);
                false
            }
            Name::Import(..) => return None,
            Name::Item => true,
            Name::Globs(globs) => {
                parts.len() == 1 && !globs.is_empty() && globs.iter().all(|of| renames.is_local(of))
            }
        };
        let (name, before) = parts.split_last()?;
        // `pub use other::read` in a module of the worker.
        let is_of_other = |part: &String| self.search.is_of_other_crate(file, part);
        let is_own = is_here && before.is_empty()
            || (is_here || renames.is_local(&parts)) && !parts.iter().any(is_of_other);
        let key = match before.last().filter(|owner| starts_upper(owner)) {
            Some(owner) => Key::Path(Some(owner.clone()), name.clone()),
            None => Key::Fn(name.clone()),
        };
        let all = scanner.definitions.get(&key).filter(|_| is_own)?;
        let is_plain = |&(_, one): &At<'a>| one.kind() == "function_item" && self.is_plain(one);
        (self.search.is_clear(name) && all.iter().all(is_plain)).then(|| all.clone())
    }

    /// `serde`, `schemars` and the `drop` of a value of the type run only code of `around`, or of a
    /// library that keeps data.
    fn data(&mut self, file: usize, written: N<'a>) -> Option<()> {
        match written.kind() {
            "primitive_type" | "unit_type" => return Some(()),
            "array_type" => return self.data(file, written.field("element")?),
            "tuple_type" => {
                let mut all = written.named_without(COMMENTS).into_iter();
                return all.try_for_each(|one| self.data(file, one));
            }
            // `schema_for!(Sent)`: the grammar has no types in a macro.
            "generic_type" | "identifier" | "scoped_type_identifier" | "type_identifier" => {}
            _ => return None,
        }
        let name = written.text();
        if let Some((item, _)) = bounds_of(&name, written) {
            // The type argument of a struct has its own check, where the code writes it.
            if item.is(&["enum_item", "struct_item"]) {
                return Some(());
            }
            let (file, given) = self.given_type(item, &name)?;
            return self.data(file, given);
        }
        let given = written
            .field("type_arguments")
            .map(|all| all.named_without(COMMENTS));
        for one in given.unwrap_or_default() {
            self.data(file, one)?;
        }
        if self.search.of_std(file, written).is_some() {
            return Some(());
        }
        let (file, item) = self.search.item_with_deref(file, written)?;
        if !self.seen.insert(span_of(file, item)) {
            return Some(());
        }
        match item.kind() {
            "type_item" => self.data(file, item.field("type")?),
            "enum_item" | "struct_item" => self.own_type(file, item),
            _ => None,
        }
    }

    /// The type that the caller of the helper `function` gives its type parameter `name`.
    fn given_type(&self, function: N<'a>, name: &str) -> Option<At<'a>> {
        let (file, call) = self.of.caller?;
        let lines = function.start()..function.end();
        // A helper that calls itself gives its own parameter on: `event::<E>(iii, id)`.
        if file == self.of.file && lines.contains(&call.start()) {
            return None;
        }
        let callee = call
            .field("function")
            .filter(|of| of.kind() == "generic_function")?;
        let named = callee.field("function")?;
        let is_it = match self.named(file, named, &named.text())?[..] {
            [(to, one)] => to == self.of.file && one.same(function),
            _ => false,
        };
        let is_plain = is_it && self.is_plain(call);
        let at = type_parameters(function)
            .iter()
            .position(|one| one == name)?;
        let given = callee.field("type_arguments").filter(|_| is_plain)?;
        let mut given = given.named_without(&["comment", "lifetime"]).into_iter();
        Some((file, given.nth(at)?))
    }

    fn own_type(&mut self, file: usize, item: N<'a>) -> Option<()> {
        let name = text(item.field("name"));
        if item.has_error() || self.search.scanner.has_drop(&name) {
            return None;
        }
        let mut traits = Vec::new();
        for attribute in attributes(item) {
            if text(attribute.named().first().copied()) == "derive" {
                let all = text(attribute.field("arguments"));
                for one in all.trim_matches(['(', ')']).split(',') {
                    traits.extend(self.derived(file, item, one.trim())?);
                }
            }
        }
        let inner = item.walk().filter(|n| n.kind() == "attribute");
        for attribute in attributes(item).into_iter().chain(inner) {
            self.attribute(file, attribute)?;
        }
        self.by_hand(&name, &mut traits)?;
        let has = |name: &str| traits.iter().any(|one| one == name);
        (has("Deserialize") && has("Serialize")).then_some(())?;
        // `struct Held<T = Part>`: the code writes `Held`.
        let parameters = item.field("type_parameters").map(N::named);
        for parameter in parameters.unwrap_or_default() {
            if let Some(written) = parameter.field("default_type") {
                self.data(file, written)?;
            }
        }
        for node in item.walk() {
            if node.is(&["field_declaration", "ordered_field_declaration_list"]) {
                for one in node.fields("type") {
                    self.data(file, one)?;
                }
            }
        }
        Some(())
    }

    /// The trait of the derive `written`, of `std` or of `serde`: another crate can have a macro with
    /// the same name.
    fn derived(&self, file: usize, item: N<'a>, written: &str) -> Option<Option<String>> {
        if written.is_empty() {
            return Some(None);
        }
        let mut path: Vec<String> = written.split("::").map(|part| part.trim().into()).collect();
        let scanner = self.search.scanner;
        match scanner.shapes.renames.named(item, &path[0]) {
            Name::Import(import, _, true) => {
                path.splice(..1, import);
            }
            Name::Import(..) | Name::Item => return None,
            named => (path.len() > 1 || self.are_local(&named)).then_some(())?,
        }
        let is_known = match &path[..] {
            [name] => is_one_of(DERIVED, name) && self.search.is_of_prelude(file, item, name),
            [of, name] => {
                let known = match of.as_str() {
                    "schemars" => name == "JsonSchema",
                    "serde" => name == "Deserialize" || name == "Serialize",
                    "thiserror" => name == "Error",
                    _ => false,
                };
                known && !scanner.modules.contains(of)
            }
            _ => false,
        };
        is_known.then(|| path.pop())
    }

    fn attribute(&mut self, file: usize, attribute: N<'a>) -> Option<()> {
        let of = text(attribute.named().first().copied());
        match of.as_str() {
            "default" | "derive" | "error" | "non_exhaustive" | "repr" => return Some(()),
            "schemars" | "serde" => {}
            _ => return is_inert(attribute).then_some(()),
        }
        let lists = attribute.field("arguments")?.walk();
        for list in lists.filter(|n| n.kind() == "token_tree") {
            let tokens = list.children();
            let is = |at: usize, sign: &str| tokens.get(at).is_some_and(|n| n.text() == sign);
            for (at, token) in tokens.iter().enumerate() {
                let key = token.text();
                let is_key = key.starts_with(|c: char| c.is_ascii_alphabetic());
                if !is_key || at > 0 && is(at - 1, "=") {
                    continue;
                }
                let has_value = is(at + 1, "=");
                let is_plain = is_one_of(PLAIN_KEYS, &key);
                if (is_plain || key == "default") && !has_value {
                    continue;
                }
                // `description = text()` runs `text`.
                let value = tokens.get(at + 2).filter(|_| has_value);
                let path = value.and_then(|value| rust_string(*value))?;
                if is_plain {
                    continue;
                }
                if is_one_of(CODE_KEYS, &key) {
                    self.called(file, attribute, &path)?;
                } else if key == "with" && of == "serde" {
                    self.called(file, attribute, &format!("{path}::deserialize"))?;
                    self.called(file, attribute, &format!("{path}::serialize"))?;
                } else {
                    return None;
                }
            }
        }
        Some(())
    }

    /// The function that an attribute names.
    fn called(&mut self, file: usize, attribute: N<'a>, path: &str) -> Option<()> {
        if !self.is_harmless(file, attribute, path) {
            let own = self.named(file, attribute, path)?;
            self.around.called.extend(own);
        }
        Some(())
    }

    /// A function of [`HARMLESS`].
    fn is_harmless(&self, file: usize, at: N<'a>, path: &str) -> bool {
        let scanner = self.search.scanner;
        let parts: Vec<&str> = path.split("::").map(str::trim).collect();
        let [.., owner, name] = parts[..] else {
            return false;
        };
        let is_library = |of: &str| LIBRARIES.contains(&of) && !scanner.modules.contains(of);
        let is_known = match scanner.shapes.renames.named(at, parts[0]) {
            Name::Import(import, _, true) => {
                is_library(&import[0]) && import.last().is_some_and(|last| last == parts[0])
            }
            Name::Import(..) | Name::Item => false,
            _ if parts.len() > 2 => is_library(parts[0]),
            named => self.are_local(&named) && self.search.is_of_prelude(file, at, owner),
        };
        is_known && is_one_of(HARMLESS, &format!("{owner}::{name}"))
    }

    /// The `impl` that the worker writes for the type: their traits in `traits`, their code in `around`.
    /// Not one of a trait that no code of `serde` runs.
    fn by_hand(&mut self, name: &str, traits: &mut Vec<String>) -> Option<()> {
        let types = self.search.types;
        for &(file, item) in types.items.of_traits.get(name).into_iter().flatten() {
            let path = self.search.path(item.field("trait")?)?;
            let is_run = match &path[..] {
                [.., of] if is_one_of(RUN, of) => true,
                [from, of] if !self.search.scanner.modules.contains(from) => match &**from {
                    "schemars" => of == "JsonSchema",
                    "serde" => of == "Deserialize" || of == "Serialize",
                    _ => false,
                },
                _ => false,
            };
            if !is_run {
                continue;
            }
            inert(item).then_some(())?;
            // The SDK makes the schemas at the registration.
            let is_schema = path.last().is_some_and(|of| of == "JsonSchema");
            let code = match is_schema {
                true => &mut self.around.registered,
                false => &mut self.around.called,
            };
            for part in item.field("body")?.named_without(COMMENTS) {
                match part.kind() {
                    "function_item" => code.push((file, part)),
                    "associated_type" | "const_item" | "type_item" => {}
                    _ => return None,
                }
            }
            traits.extend(path.last().cloned());
        }
        Some(())
    }
}

fn is_of_tracing(attribute: N) -> bool {
    let path = text(attribute.named().first().copied());
    path.rsplit("::").next().map(str::trim) == Some("instrument")
}

/// What a call names, without its type arguments.
fn callee_of(call: N) -> Option<N> {
    let callee = call
        .field("function")
        .filter(|_| call.kind() == "call_expression")?;
    match callee.kind() {
        "generic_function" => callee.field("function"),
        _ => Some(callee),
    }
}

fn given(call: N) -> Option<Vec<N>> {
    Some(call.field("arguments")?.named_without(COMMENTS))
}
