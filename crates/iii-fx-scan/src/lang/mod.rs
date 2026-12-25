// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The shapes of each language in its tree-sitter grammar.

mod classes;
mod go;
mod hooks;
mod javascript;
mod library;
mod names;
mod packages;
pub(crate) mod predicates;
mod python;
mod scopes;

#[cfg(test)]
pub(crate) use classes::READ;
pub(crate) use classes::{Form, Makes, runs_for_object};
pub(crate) use go::{held_by_vars, imports as go_imports};
pub(crate) use hooks::{
    Hook, Of as HookOf, Use as HookUse, When, hook_name, object_of_hook as hook_object,
    uses as hook_uses,
};
pub(crate) use javascript::string_value;
pub(crate) use python::imports as python_imports;
pub(crate) use python::nfkc as python_name;
pub(crate) use python::{binds_once, imports_name, names_class};
mod rust;
pub(crate) use library::Library;
pub(crate) use names::{Name, Renamed, Renames, used};
pub use packages::is_setting;
pub(crate) use packages::{Packages, settings};
pub(crate) use rust::{
    Piece, field_of_type, format_pieces, impl_of, impl_trait_path, impl_type, in_use,
    is_of_sdk as is_of_rust_sdk, is_value_name, named_type, shorthand, type_name, typed_field,
    varied_constants,
};
pub(crate) use scopes::{Members, Scopes, Work, module_name, module_path};

use std::collections::{HashMap, HashSet};

use anyhow::Result;

use crate::source::elements;
use crate::tree::{N, called, keyed, object_of, starts_upper, strip_chars, text, unquote};
use crate::value::{Dict, Value};
use crate::{Bindings, HELPER_STEPS};

/// A parameter of a function, as a caller fills it.
pub(crate) struct Param {
    pub(crate) name: String,
    /// Its place among the arguments of a call, or None when a caller gives it only by its name.
    pub(crate) at: Option<usize>,
    /// A caller can give it by its name: Python `send(id="state::get")`.
    pub(crate) by_name: bool,
    /// A caller can leave it out: it has a default value.
    pub(crate) omissible: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Lang {
    /// JavaScript, and TypeScript with its own grammar.
    JavaScript,
    Python,
    Go,
    Rust,
}

/// A key that finds a function from a name in the code.
///
/// JavaScript, Python and Go find a function by its name, or by a member
/// access of its language (see [`Lang::definition_keys`]). Rust finds it as
/// rustc does (see `rust::definition_keys`).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Key {
    Name(String),
    /// JavaScript, Python, Go: `x.save` of that language.
    Member(Lang, String),
    Fn(String),
    Method(String),
    Path(Option<String>, String),
}

/// What the code of a worker does that lets an object hold one of its free
/// functions (see [`Lang::definition_keys`]).
#[derive(Default)]
pub(crate) struct Held {
    /// The names that the code uses as a value, and not only as the name of a
    /// call, of a definition or of an import: `save` in `SimpleNamespace(save=save)`.
    pub(crate) values: HashSet<(Lang, String)>,
    /// Python: each name in an import: `app`, `helpers` and `f` in `from app.helpers import f`.
    pub(crate) imported: HashSet<String>,
    /// Python: an import by a computed name (`importlib`, `__import__`,
    /// `sys.modules`, `__main__`): each module of the worker can be an object.
    pub(crate) dynamic: bool,
    /// The handlers of the registrations (`iii.register_function("a::b", save)`)
    /// and the decorators of the `fn` definitions (`@fn`): there the SDK gets
    /// the function, and no object of the worker holds it by its name. So a
    /// handler named `environ` is not `os.environ`.
    pub(crate) registered: HashSet<Span>,
}

/// A node by its place: (file, first byte, end byte).
pub(crate) type Span = (usize, usize, usize);

/// Where the names of the code are, for their keys (see [`Lang::reference_keys`]).
/// One walk of each file finds them: a walk up from each name that a reach
/// visits costs too much.
#[derive(Default)]
pub(crate) struct Shapes {
    /// JavaScript, Python, Go: each member name, as `save` in `x.save`.
    pub(crate) members: HashSet<Span>,
    /// Python: each name in a class body, and in no function of it.
    pub(crate) class_body: HashSet<Span>,
    /// JavaScript, Python: the functions that a member of another name holds: `put` is `save`
    /// after `export { save as put }`, `store.put = save` and `{ put: client.save }`.
    pub(crate) others: HashMap<(Lang, String), Vec<Key>>,
    /// Rust: what each `use .. as ..` gives a new name to.
    pub(crate) renames: Renames,
}

/// JavaScript, Python: where the value of a member comes from, by the name of the member. Each
/// node has its file.
#[derive(Default)]
pub(crate) struct Kept<'a> {
    /// The function of each call that gives it: `logged` for `put` of `self.put = logged(save)` and
    /// of `{ put: logged(save) }`.
    pub(crate) makers: HashMap<(Lang, String), Vec<(usize, N<'a>)>>,
    /// Each parameter that gives it, at a place where the code uses it: `self.put = put`.
    pub(crate) passed: HashMap<(Lang, String), Vec<(usize, N<'a>)>>,
    /// The names that are the value of a member: (file, `run`) for `{ run }`.
    pub(crate) names: HashSet<(usize, String)>,
}

/// What a value can be.
#[derive(Default)]
pub(crate) struct ValueOf<'a> {
    pub(crate) keys: Vec<Key>,
    /// The functions of the calls that give it.
    pub(crate) makers: Vec<N<'a>>,
    /// The parameters that give it, each one where the code uses it.
    pub(crate) passed: Vec<N<'a>>,
}

/// Each node under `root`, with its parent and the nearest node of the kinds
/// `inside` that holds it (or None): one walk down, and no walk up from each node.
pub(super) fn walk_down<'a>(
    root: N<'a>,
    inside: &[&str],
) -> Vec<(N<'a>, Option<N<'a>>, Option<N<'a>>)> {
    let mut out = Vec::new();
    let mut todo = vec![(root, None, None)];
    while let Some((node, parent, held)) = todo.pop() {
        let held_by = if node.is(inside) { Some(node) } else { held };
        for child in node.children() {
            todo.push((child, Some(node), held_by));
        }
        out.push((node, parent, held));
    }
    out
}

/// `node` is the field `field` of `parent`, of the kind `kind`.
pub(super) fn is_field(node: N, parent: Option<N>, kind: &str, field: &str) -> bool {
    parent.is_some_and(|p| p.kind() == kind && p.field(field).is_some_and(|f| f.same(node)))
}

/// A thing that the types name: (name, kind, fields, values).
pub(crate) type TypeDefinition = (String, String, Dict, Vec<Option<Value>>);

/// How a function site gives its id.
#[derive(Clone)]
pub(crate) enum Id<'a> {
    /// The id expression of a registration, or the `function_id` of an `fn` definition.
    Written(N<'a>),
    /// An `fn` definition without `function_id`: the name of its handler.
    Inferred(String),
    /// An `fn` definition whose id the scan cannot know: an anonymous handler,
    /// or options that are not a literal.
    Unknown,
}

/// A function site: a registration call, or an `fn` definition.
pub(crate) struct Site<'a> {
    /// The call, or the decorator or the attribute of the definition.
    pub(crate) call: N<'a>,
    pub(crate) id: Id<'a>,
    /// The handler: where the reach of the function starts.
    pub(crate) handler: N<'a>,
}

/// What an expression gives as the request of a call of the client.
#[derive(Clone, Copy)]
pub(crate) enum Asked<'a> {
    /// The expression of the id.
    Id(N<'a>),
    /// The name of a parameter of the function around: its callers give the request.
    Passed(N<'a>),
    /// A text: the id of a wrapper (`client.call("a::b", x)`), and no request.
    Text,
    /// No id: a request by an observer, or a value that is no request.
    Nothing,
    /// The part of the request that the scan does not know.
    Unread(N<'a>),
}

/// What the nearest declaration of a name gives it, in JavaScript and Python.
#[derive(Clone, Copy)]
pub(crate) enum Bound<'a> {
    /// The only value of the name, and the scope that declares it.
    Value(N<'a>, N<'a>),
    /// The parameter of the function directly around the name, and no other value.
    Parameter(N<'a>),
    /// The key of a pattern that takes a field: `call` of `const { call: send } = iii`.
    Field(N<'a>),
    /// More than one value, or a value that the scan does not know.
    Other,
    /// An import, or no declaration in the file.
    Outside,
}

/// A part of an expression that can be its value: the two of `client.save || noop`.
#[derive(Clone)]
pub(super) enum Part<'a> {
    /// A member, and its object (None: of a pattern or an import).
    Member(String, Option<N<'a>>),
    /// Another name.
    Name(N<'a>),
    /// The function of a call, whose result is the value: its code can be in the result.
    Maker(N<'a>),
    /// A parameter, whose value a caller gives.
    Passed(N<'a>),
    /// A value that the scan does not know, as the result of a call, and the name that has it.
    Unknown(Option<N<'a>>),
}

/// The last name of the function of a call: `serve` of `http.serve`.
fn last_name(function: N) -> String {
    let name = text(Some(function));
    let last = |c: char| !(c.is_alphanumeric() || c == '_' || c == '$');
    name.rsplit(last).next().unwrap_or_default().to_string()
}

/// What the code does with a name whose functions [`Lang::held_keys`] finds.
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Use {
    /// The code of a function has the name: the functions that make its value can run too.
    /// The code of `wrap` runs in the function `s` of `const s = wrap(save)`.
    Reach,
    /// The code calls it.
    Call,
    /// The code keeps it as a value. A parameter is no new value: its caller kept it.
    Keep,
}

/// The names and the values that a request can go through, from the call to its literal.
const REQUEST_STEPS: usize = 8;

impl Lang {
    pub(crate) fn of(language: &str) -> Lang {
        match language {
            "python" => Lang::Python,
            "go" => Lang::Go,
            "rust" => Lang::Rust,
            _ => Lang::JavaScript,
        }
    }

    pub(crate) fn function_types(self) -> &'static [&'static str] {
        match self {
            Lang::JavaScript => &[
                "function_declaration",
                "generator_function_declaration",
                "arrow_function",
                "function_expression",
                "generator_function",
                "method_definition",
                "function",
            ],
            Lang::Python => &["function_definition", "lambda"],
            Lang::Go => &["function_declaration", "method_declaration", "func_literal"],
            Lang::Rust => &["function_item", "closure_expression"],
        }
    }

    /// Code that can go on for a long time after the lines before it ran: the loops, and in Rust the
    /// `async` blocks, which a function gives to a task.
    pub(crate) fn loop_types(self) -> &'static [&'static str] {
        match self {
            Lang::JavaScript => &[
                "for_statement",
                "for_in_statement",
                "while_statement",
                "do_statement",
            ],
            Lang::Python => &["for_statement", "while_statement"],
            Lang::Go => &["for_statement"],
            Lang::Rust => &[
                "async_block",
                "for_expression",
                "loop_expression",
                "while_expression",
            ],
        }
    }

    pub(crate) fn call_types(self) -> &'static [&'static str] {
        match self {
            Lang::Python => &["call"],
            _ => &["call_expression"],
        }
    }

    /// (call node, what its request can be) for each engine call.
    pub(crate) fn engine_calls<'a>(self, scopes: &Scopes<'a>) -> Vec<(N<'a>, Vec<Asked<'a>>)> {
        let calls = match self {
            Lang::JavaScript => return javascript::engine_calls(scopes),
            Lang::Python => return python::engine_calls(scopes),
            Lang::Go => go::engine_calls(scopes.root),
            Lang::Rust => rust::engine_calls(scopes.root),
        };
        calls
            .into_iter()
            .map(|(call, id)| (call, vec![id.map_or(Asked::Unread(call), Asked::Id)]))
            .collect()
    }

    /// What `expression` gives as a request. JavaScript and Python only.
    pub(crate) fn asked<'a>(self, scopes: &Scopes<'a>, expression: N<'a>) -> Vec<Asked<'a>> {
        match self {
            Lang::JavaScript => javascript::asked(scopes, expression, REQUEST_STEPS),
            Lang::Python => python::asked(scopes, expression, REQUEST_STEPS),
            Lang::Go | Lang::Rust => vec![Asked::Unread(expression)],
        }
    }

    /// What the nearest declaration of a name gives it. None for another
    /// expression, and in Go and Rust.
    pub(crate) fn bound<'a>(self, scopes: &Scopes<'a>, name: N<'a>) -> Option<Bound<'a>> {
        match self {
            Lang::JavaScript if name.is(&["identifier", "shorthand_property_identifier"]) => {
                Some(javascript::bound_to(scopes, name, &name.text()))
            }
            Lang::Python if name.kind() == "identifier" => {
                Some(python::bound_to(scopes, name, &name.text()))
            }
            _ => None,
        }
    }

    /// The scope of the nearest declaration of a name, or the file. JavaScript and Python only.
    pub(crate) fn scope_of<'a>(self, scopes: &Scopes<'a>, name: N<'a>) -> Option<N<'a>> {
        match self {
            _ if name.kind() != "identifier" => None,
            Lang::JavaScript => Some(javascript::declaring(scopes, name, &name.text())),
            Lang::Python => Some(python::declaring(scopes, name, &name.text())),
            _ => None,
        }
    }

    /// The parameter of a Python method that has its object or its class (see [`python::receiver`]).
    pub(crate) fn receiver(self, function: N) -> Option<String> {
        (self == Lang::Python).then(|| python::receiver(function))?
    }

    /// What the top of a file declares `name` as. JavaScript and Python only.
    pub(crate) fn at_top<'a>(self, scopes: &Scopes<'a>, name: &str) -> Bound<'a> {
        match self {
            Lang::JavaScript => javascript::bound_to(scopes, scopes.root, name),
            Lang::Python => python::bound_to(scopes, scopes.root, name),
            Lang::Go | Lang::Rust => Bound::Other,
        }
    }

    /// The modules that give a file the name `name`, and the name there. None for a name
    /// that no import of the file gives.
    pub(crate) fn imported<'s>(
        self,
        scopes: &'s Scopes,
        name: &str,
    ) -> Option<&'s [(String, String)]> {
        match self {
            Lang::JavaScript => javascript::imported(scopes, name),
            Lang::Python => python::imported(scopes, name),
            Lang::Go | Lang::Rust => None,
        }
    }

    /// The modules that a file takes the name `name` of its exports from, each one with the
    /// name there: `export { SAVE } from './ids'`. None as the module: the file itself.
    pub(crate) fn exports(self, scopes: &Scopes, name: &str) -> Vec<(Option<String>, String)> {
        match self {
            Lang::JavaScript => javascript::exports(scopes, name),
            _ => vec![],
        }
    }

    /// The statement at the top of a file that declares `name` exports it: `export const SAVE`.
    /// Also when the scan does not know the statement: `export const { SAVE } = all`.
    pub(crate) fn declares_export(self, scopes: &Scopes, name: &str) -> bool {
        let value = match self.at_top(scopes, name) {
            Bound::Value(value, _) => value,
            Bound::Outside => return false,
            _ => return true,
        };
        let around = scopes.around(value);
        around.iter().any(|p| p.kind() == "export_statement")
    }

    /// The object and the name of a member, `ids.SAVE`. Not of Rust.
    pub(crate) fn member<'a>(self, node: N<'a>) -> Option<(N<'a>, String)> {
        match (self, node.kind()) {
            (Lang::JavaScript, "member_expression") => Some((
                javascript::inside(node.field("object")?),
                javascript::member(node)?,
            )),
            (Lang::Python, "attribute") => {
                let name = python::nfkc(&text(node.field("attribute")));
                Some((node.field("object")?, name))
            }
            (Lang::Go, "selector_expression") => {
                Some((node.field("operand")?, text(node.field("field"))))
            }
            _ => None,
        }
    }

    /// The value is a module (see [`javascript::is_module`]).
    pub(crate) fn is_module(self, value: N) -> bool {
        self == Lang::JavaScript && javascript::is_module(value)
    }

    /// The name that has the value of a key of an object (see [`javascript::name_in`]).
    pub(crate) fn name_in<'a>(self, value: N<'a>, name: &str) -> Option<N<'a>> {
        match self {
            Lang::JavaScript => javascript::name_in(value, name),
            _ => None,
        }
    }

    /// The members that the file writes: `SAVE` of `ids.SAVE = ..`, `setattr(ids, "SAVE", ..)`.
    /// Not the ones that a class gives its own objects. `*`: one that the file computes, of a
    /// module or of a class of another file.
    pub(crate) fn written_members(self, scopes: &Scopes) -> HashSet<String> {
        let (mut out, uses) = match self {
            Lang::JavaScript => (
                javascript::member_writes(scopes),
                javascript::all_uses(scopes),
            ),
            Lang::Python => (python::member_writes(scopes.root), python::all_uses(scopes)),
            _ => return HashSet::new(),
        };
        let from = uses
            .objects
            .iter()
            .filter_map(|name| uses.imports.get(name));
        let whole = |(_, original): &(String, String)| self == Lang::Python || original == "*";
        if from.flatten().any(whole) {
            out.insert("*".to_string());
        }
        out
    }

    /// Code in `scope` gives the object of the name `at` to other code, which can write a
    /// member of it: `fill(ids)`, `export { ids }`. JavaScript only.
    pub(crate) fn gives<'a>(self, scopes: &Scopes<'a>, scope: N<'a>, at: N<'a>) -> bool {
        self == Lang::JavaScript && javascript::changed(scopes, scope, at)
    }

    /// The file writes a member of `object` that it computes: `setattr(Ids, key, ..)`. Python only.
    pub(crate) fn writes_any_of(self, scopes: &Scopes, object: &str) -> bool {
        self == Lang::Python && python::all_uses(scopes).objects.contains(object)
    }

    /// The constants of a file with a text value, in the order of the source: the
    /// declaration, the name and the value.
    pub(crate) fn constants<'a>(self, root: N<'a>) -> Vec<(N<'a>, String, String)> {
        match self {
            Lang::JavaScript => javascript::constants(root),
            Lang::Python => python::constants(root),
            Lang::Go => go::constants(root),
            Lang::Rust => rust::constants(root),
        }
    }

    pub(crate) fn unwrap(self, node: Option<N>) -> Option<N> {
        match self {
            Lang::Rust => rust::unwrap(node),
            _ => node,
        }
    }

    /// The id in a side of an observer, and its `args`: of an object, or of the builder of Rust.
    /// `None`: the side is an id by itself.
    pub(crate) fn side_of_observer<'a>(self, side: N<'a>) -> Option<(N<'a>, Option<N<'a>>)> {
        let id = keyed(side, &["function_id", "FunctionID"]);
        let of_object = id.map(|id| (id, keyed(side, &["args", "Args"])));
        of_object.or_else(|| rust::side_of_observer(side).filter(|_| self == Lang::Rust))
    }

    /// The name a call calls: `save` in save(x), self.save(x), mod::save(x).
    pub(crate) fn callee_name(self, call: N) -> Option<String> {
        let mut function = called(call)?;
        // Rust `fetch::<T>(..)`, `x.get::<T>(..)`: the callee is in a `generic_function`.
        if self == Lang::Rust && function.kind() == "generic_function" {
            function = function.field("function")?;
        }
        let name = match (self, function.kind()) {
            (_, "identifier") => return Some(function.text()),
            (Lang::JavaScript, "member_expression") => "property",
            (Lang::Python, "attribute") => "attribute",
            (Lang::Go, "selector_expression") => "field",
            (Lang::Rust, "field_expression") => "field",
            (Lang::Rust, "scoped_identifier") => "name",
            _ => return None,
        };
        Some(text(function.field(name)))
    }

    pub(crate) fn call_args(self, call: N) -> Vec<N> {
        let Some(arguments) = call.field("arguments") else {
            return vec![];
        };
        match self {
            Lang::Python => arguments.named_without(&["comment", "keyword_argument"]),
            Lang::Rust => elements(arguments),
            _ => arguments.named_without(&["comment"]),
        }
    }

    pub(crate) fn function_name(self, node: N) -> Option<String> {
        if let Some(name) = node.field("name") {
            return Some(name.text());
        }
        match self {
            Lang::JavaScript => javascript::function_name(node),
            Lang::Python => python::function_name(node),
            Lang::Go => go::function_name(node),
            Lang::Rust => rust::function_name(node),
        }
    }

    /// The keys of the functions that a call can call: the keys of the name
    /// it calls (see [`Lang::reference_keys`]).
    /// A Rust call of a function of another crate (`events::register(..)`) has none.
    pub(crate) fn callee_keys(self, call: N, file: usize, shapes: &Shapes) -> Vec<(Key, bool)> {
        let Some(mut function) = called(call) else {
            return vec![];
        };
        if self == Lang::Rust && function.kind() == "generic_function" {
            match function.field("function") {
                Some(inner) => function = inner,
                None => return vec![],
            }
        }
        let name = match (self, function.kind()) {
            (_, "identifier") => Some(function),
            (Lang::JavaScript, "member_expression") => function.field("property"),
            (Lang::Python, "attribute") => function.field("attribute"),
            (Lang::Go, "selector_expression") => function.field("field"),
            (Lang::Rust, "field_expression") => function.field("field"),
            // Rust reads the whole path: `Store::save`, `store::save`.
            (Lang::Rust, "scoped_identifier") if !self.foreign(function, file, shapes) => {
                Some(function)
            }
            _ => None,
        };
        let Some(name) = name else {
            return vec![];
        };
        if self == Lang::Rust {
            return rust::reference_keys(name, file, &shapes.renames);
        }
        let keys = self.reference_keys(name, file, shapes);
        keys.into_iter().map(|key| (key, true)).collect()
    }

    /// The call is a member call on the object itself: `this.f()`, `self.f()`, `cls.f()`.
    pub(crate) fn on_self(self, call: N) -> bool {
        let Some(mut function) = called(call) else {
            return false;
        };
        if self == Lang::Rust && function.kind() == "generic_function" {
            match function.field("function") {
                Some(inner) => function = inner,
                None => return false,
            }
        }
        let object = match (self, function.kind()) {
            (Lang::JavaScript, "member_expression") => function.field("object"),
            (Lang::Python, "attribute") => function.field("object"),
            (Lang::Rust, "field_expression") => function.field("value"),
            _ => None,
        };
        let receivers: &[&str] = match self {
            Lang::JavaScript => &["this"],
            Lang::Python => &["self", "cls"],
            Lang::Rust => &["self"],
            Lang::Go => &[],
        };
        object.is_some_and(|object| receivers.contains(&object.text().as_str()))
    }

    /// The keys that find a function from a name in the code.
    ///
    /// JavaScript, Python and Go: a free function has the key of its name,
    /// which a bare name finds (`save()`). A method, and a free function that
    /// an object can hold, have the key of a member too, which a member access
    /// finds (`x.save()`). An object holds a free function when the code uses
    /// its name as a value (`held.values`), when a Python decorator gets it,
    /// or when it is in a module that another one imports (`exported`, and an
    /// `export` in JavaScript).
    /// So `Path(p).read_text()` does not find a local `def read_text`.
    pub(crate) fn definition_keys(
        self,
        node: N,
        file: usize,
        exported: bool,
        held: &Held,
    ) -> Vec<Key> {
        if self == Lang::Rust {
            return rust::definition_keys(node);
        }
        let default = self == Lang::JavaScript && javascript::is_default(node);
        // `const save = other ?? ((x) => ..)`
        let node = match (self, node.field("name")) {
            (Lang::JavaScript, None) => javascript::value_with(node),
            (Lang::Python, None) => python::value_with(node),
            _ => node,
        };
        let name = match self.function_name(node) {
            Some(name) if !name.is_empty() => name,
            // `export default (x) => ..`
            _ if default => return vec![Key::Member(self, "default".to_string())],
            _ => return vec![],
        };
        let (method, in_module) = match self {
            Lang::Python => (
                python::in_class_body(node) || python::of_attribute(node),
                (exported && python::at_top(node))
                    || python::decorated(node, |decorator| {
                        held.registered
                            .contains(&(file, decorator.start(), decorator.end()))
                    }),
            ),
            Lang::Go => (
                node.kind() == "method_declaration",
                exported
                    && (node.kind() == "function_declaration" || go::of_var(node).is_some())
                    && starts_upper(&name),
            ),
            _ => (
                !javascript::is_declaration(node),
                javascript::exported(node),
            ),
        };
        if method {
            // A method of JavaScript can be a bare name: `const { save } = store`. The function
            // of `ref.current = () => ..` is only a member: `current` is a common name, and a
            // name that can hold it has the key of the member (see [`Lang::held_keys`]).
            return match self {
                Lang::JavaScript if !javascript::of_member(node) => {
                    vec![Key::Name(name.clone()), Key::Member(self, name)]
                }
                _ => vec![Key::Member(self, name)],
            };
        }
        let mut keys = vec![Key::Name(name.clone())];
        if in_module || held.values.contains(&(self, name.clone())) {
            keys.push(Key::Member(self, name));
        }
        if default {
            keys.push(Key::Member(self, "default".to_string()));
        }
        keys
    }

    /// The keys of the other functions that a name can hold in JavaScript and Python: the
    /// member that the code takes from an object (`const { save: s } = client`,
    /// `s = client.save || noop`, `import { save as s }`), and the function of another name
    /// (`const s = save`). A name whose value the scan does not know can hold a member of
    /// that name. A name that the code only reads as data holds no function. A member can hold
    /// a function of another name too: see [`Shapes::others`].
    pub(crate) fn held_keys<'a>(self, scopes: &Scopes<'a>, node: N<'a>, by: Use) -> Vec<Key> {
        let todo = match (self, node.kind()) {
            (
                Lang::JavaScript,
                "property_identifier" | "subscript_expression" | "member_expression",
            ) => {
                let name = javascript::member_name(node);
                name.map(|name| Part::Member(name, None))
                    .into_iter()
                    .collect()
            }
            (Lang::Python, "attribute" | "subscript") => {
                let name = python::member(node);
                name.map(|name| Part::Member(name, None))
                    .into_iter()
                    .collect()
            }
            (Lang::JavaScript, "identifier" | "shorthand_property_identifier")
                if !javascript::is_data(scopes, node) =>
            {
                javascript::origins(scopes, node).to_vec()
            }
            (Lang::Python, "identifier") if !python::is_data(scopes, node) => {
                python::origins(scopes, node).to_vec()
            }
            _ => return vec![],
        };
        self.keys_of(scopes, todo, by)
    }

    /// The code can run the value of `node`, which [`Lang::held_keys`] has keys for: it calls it,
    /// or gives it to other code. It does not only read a field of it, as `self.db` of
    /// `self.db.query(x)`.
    pub(crate) fn can_run<'a>(self, scopes: &Scopes<'a>, node: N<'a>) -> bool {
        match self {
            Lang::JavaScript => !javascript::is_data(scopes, node),
            Lang::Python => !python::is_data(scopes, node),
            Lang::Go | Lang::Rust => false,
        }
    }

    /// The code asks only for the kind of the value of `node`: `isinstance(x, self.kind)`.
    pub(crate) fn is_checked<'a>(self, scopes: &Scopes<'a>, node: N<'a>) -> bool {
        self == Lang::Python && python::is_checked(scopes, node)
    }

    /// The keys of the functions that the parts of a value can be, without the ones of the
    /// names in them.
    fn keys_of<'a>(self, scopes: &Scopes<'a>, mut todo: Vec<Part<'a>>, by: Use) -> Vec<Key> {
        let mut keys = Vec::new();
        let mut known = HashSet::new();
        let mut makers = HashSet::new();
        while let Some(part) = todo.pop() {
            let key = match part {
                Part::Member(name, _) => Key::Member(self, name),
                Part::Name(name) if !self.names_function(scopes, name) => continue,
                Part::Name(name) => Key::Name(name.text()),
                Part::Passed(_) if by == Use::Keep => continue,
                Part::Passed(name) | Part::Unknown(Some(name)) => Key::Member(self, name.text()),
                Part::Unknown(None) => continue,
                Part::Maker(function) => {
                    if by == Use::Reach && makers.insert(function.node.id()) {
                        todo.extend(self.origins_of(scopes, function));
                    }
                    continue;
                }
            };
            if known.insert(key.clone()) {
                keys.push(key);
            }
        }
        keys
    }

    /// What the value `value` can be.
    pub(crate) fn value_of<'a>(self, scopes: &Scopes<'a>, value: N<'a>) -> ValueOf<'a> {
        // `{ put }`: the value has the name of the member.
        let mut parts = match value.kind() {
            "shorthand_property_identifier" => self.origins_of_name(scopes, value).to_vec(),
            _ => self.origins_of(scopes, value),
        };
        let mut out = ValueOf::default();
        for part in &parts {
            match part {
                Part::Maker(function) => out.makers.push(*function),
                Part::Passed(name) => out.passed.push(*name),
                _ => {}
            }
        }
        parts.retain(|part| matches!(part, Part::Member(..) | Part::Name(_)));
        out.keys = self.keys_of(scopes, parts, Use::Keep);
        out
    }

    /// The parameters whose value the name `name` can have.
    pub(crate) fn passed_to_name<'a>(self, scopes: &Scopes<'a>, name: N<'a>) -> Vec<N<'a>> {
        let is_name = name.is(&["identifier", "shorthand_property_identifier"]);
        if !is_name || !matches!(self, Lang::JavaScript | Lang::Python) {
            return vec![];
        }
        let origins = self.origins_of_name(scopes, name);
        let passed = |part: &Part<'a>| match part {
            Part::Passed(name) => Some(*name),
            _ => None,
        };
        origins.iter().filter_map(passed).collect()
    }

    /// The name that the code writes for a member: of `x.put` and `x['put']`, not of `x[name]`.
    pub(crate) fn member_key(self, member: N) -> Option<String> {
        match self {
            Lang::JavaScript => javascript::member(member),
            Lang::Python => python::member(member),
            Lang::Go | Lang::Rust => None,
        }
    }

    /// The name that the code writes for the key of an object or a dictionary: not of `[name]`.
    pub(crate) fn key_of(self, key: N) -> Option<String> {
        match self {
            Lang::JavaScript => javascript::key_name(key),
            Lang::Python => crate::tree::unquote(Some(key)),
            Lang::Go | Lang::Rust => None,
        }
    }

    /// The function that has the parameter or the variable `name`.
    pub(crate) fn function_of<'a>(self, scopes: &Scopes<'a>, name: N<'a>) -> Option<N<'a>> {
        let scope = match self {
            Lang::JavaScript => javascript::declaring(scopes, name, &name.text()),
            Lang::Python => python::bound_in(scopes, name, &name.text()).1,
            Lang::Go | Lang::Rust => return None,
        };
        scope.is(self.function_types()).then_some(scope)
    }

    /// The fields with a type in the bodies of the Python classes under `node`, each one with its
    /// name: `put: object`.
    pub(crate) fn typed_fields(self, node: N) -> Vec<(String, N)> {
        match self {
            Lang::Python => python::typed_fields(node),
            _ => vec![],
        }
    }

    /// The parts of the value `value`, and of the names in it.
    fn origins_of<'a>(self, scopes: &Scopes<'a>, value: N<'a>) -> Vec<Part<'a>> {
        let mut out = match self {
            Lang::JavaScript => javascript::parts(scopes, value),
            _ => python::parts(value),
        };
        for at in 0..out.len() {
            if let Part::Name(name) = out[at] {
                let origins = match self {
                    Lang::JavaScript => javascript::origins(scopes, name),
                    _ => python::origins(scopes, name),
                };
                out.extend(origins.iter().cloned());
            }
        }
        scopes.step(out.len());
        out
    }

    /// The parts of each value that the name `name` can have.
    fn origins_of_name<'a>(self, scopes: &Scopes<'a>, name: N<'a>) -> scopes::Origins<'a> {
        match self {
            Lang::JavaScript => javascript::origins(scopes, name),
            _ => python::origins(scopes, name),
        }
    }

    /// The functions of the calls that make the value of the name `name`.
    pub(crate) fn makers_of_name<'a>(self, scopes: &Scopes<'a>, name: N<'a>) -> Vec<N<'a>> {
        let is_name = name.is(&["identifier", "shorthand_property_identifier"]);
        if !is_name || !matches!(self, Lang::JavaScript | Lang::Python) {
            return vec![];
        }
        let origins = self.origins_of_name(scopes, name);
        let maker = |part: &Part<'a>| match part {
            Part::Maker(function) => Some(*function),
            _ => None,
        };
        origins.iter().filter_map(maker).collect()
    }

    /// The name can be the one of a function of the worker: not a parameter, or a variable
    /// whose value has no function in it (`const said = failed ? text : ''`).
    fn names_function<'a>(self, scopes: &Scopes<'a>, name: N<'a>) -> bool {
        scopes.functions(name, || self.can_name_function(scopes, name))
    }

    fn can_name_function<'a>(self, scopes: &Scopes<'a>, name: N<'a>) -> bool {
        let origins = match self.bound(scopes, name) {
            Some(Bound::Value(value, _)) => {
                return value.walk().any(|node| {
                    scopes.step(1);
                    node.is(self.function_types()) || scopes.over()
                });
            }
            Some(Bound::Parameter(_) | Bound::Field(_)) => return false,
            _ if self == Lang::JavaScript => javascript::origins(scopes, name),
            _ => python::origins(scopes, name),
        };
        let name = name.text();
        let passed = |part: &Part| matches!(part, Part::Passed(passed) if passed.text() == name);
        !origins.iter().any(passed)
    }

    /// The keys of the functions that the code keeps as a value at `node`: `send` of
    /// `requests.map(send)`, `client.send` of `client.send.bind(client)`. The scan follows
    /// another name (`const s = send`) and a member (`store.send = send`): they keep nothing
    /// here. But not the field of an object that code outside the worker can get:
    /// `serve({ send })`, when `serve` is not surely of the worker (see [`Lang::of_worker`]).
    /// `own`: the worker has a function or a class of the name, or the file has it. `module`: a
    /// module of an import is a file of the worker.
    pub(crate) fn kept_keys<'a>(
        self,
        scopes: &Scopes<'a>,
        node: N<'a>,
        own: &dyn Fn(&str, bool) -> bool,
        module: &dyn Fn(&str) -> bool,
    ) -> Vec<Key> {
        let (data, gets) = match (self, node.kind()) {
            (
                Lang::JavaScript,
                "identifier"
                | "shorthand_property_identifier"
                | "member_expression"
                | "subscript_expression",
            ) => (
                javascript::is_data(scopes, node),
                javascript::gets(scopes, node),
            ),
            (Lang::Python, "identifier" | "attribute" | "subscript") => {
                (python::is_data(scopes, node), python::gets(scopes, node))
            }
            _ => return vec![],
        };
        let of_worker = |code: N<'a>| {
            own(&last_name(code), false) && self.of_worker(scopes, code, own, module, HELPER_STEPS)
        };
        if data || gets.is_some_and(|gets| gets.is_none_or(of_worker)) {
            return vec![];
        }
        let mut keys = self.held_keys(scopes, node, Use::Keep);
        let name = node.is(&["identifier", "shorthand_property_identifier"]);
        if name && self.names_function(scopes, node) {
            keys.push(Key::Name(node.text()));
        }
        keys
    }

    /// The function that the code calls as `code` is surely of the worker: a function or a class
    /// of the file, a method that the file writes for the object, or `serve` of
    /// `import { serve } from './a'` and `a.serve` of `import * as a from './a'`. The scan does
    /// not know another object: `server` of `import { server } from './a'` can be of a package.
    fn of_worker<'a>(
        self,
        scopes: &Scopes<'a>,
        code: N<'a>,
        own: &dyn Fn(&str, bool) -> bool,
        module: &dyn Fn(&str) -> bool,
        steps: usize,
    ) -> bool {
        let (start, names, own_method) = match self {
            Lang::JavaScript => javascript::callee(scopes, code),
            Lang::Python => python::callee(scopes, code),
            Lang::Go | Lang::Rust => return false,
        };
        let Some(steps) = steps.checked_sub(1).filter(|_| !own_method) else {
            return own_method;
        };
        let required = |value| match self {
            Lang::JavaScript => javascript::required(Some(value)),
            _ => None,
        };
        if let Some(call) = required(start) {
            let from = self.call_args(call).first().copied();
            let from = javascript::string_value(from);
            return names < 2 && from.is_some_and(|from| module(&from));
        }
        let whole = names == 0;
        match self.bound(scopes, start) {
            None => whole && start.is(self.function_types()),
            Some(Bound::Value(value, _)) if whole => {
                value.is(self.function_types()) || self.of_worker(scopes, value, own, module, steps)
            }
            Some(Bound::Value(value, _)) => {
                names < 2
                    && required(value).is_some()
                    && self.of_worker(scopes, value, own, module, steps)
            }
            Some(Bound::Outside) => {
                let from = self.imported(scopes, &start.text()).unwrap_or_default();
                // A name of `from a import *` is no module.
                let of_star = self == Lang::Python && !python::imports_name(scopes, start);
                let sure = |(from, name): &(String, String)| match self {
                    _ if whole => module(from),
                    Lang::Python if name != "*" => {
                        // `from app import store`: the file `app/store.py`.
                        let dot = if from.ends_with('.') { "" } else { "." };
                        names < 2 && module(&format!("{from}{dot}{name}"))
                    }
                    _ => names < 2 && name == "*" && !of_star && module(from),
                };
                !from.is_empty() && from.iter().all(sure)
            }
            Some(Bound::Other) => whole && self.declares_code(scopes, start, own),
            Some(Bound::Parameter(_) | Bound::Field(_)) => false,
        }
    }

    /// The only declaration of `name` is a class of the file, or a function of Python.
    fn declares_code<'a>(
        self,
        scopes: &Scopes<'a>,
        name: N<'a>,
        own: &dyn Fn(&str, bool) -> bool,
    ) -> bool {
        match self {
            Lang::JavaScript => javascript::declares_class(scopes, name),
            _ => python::declared_once(scopes, name) && own(&name.text(), true),
        }
    }

    /// The keys of the functions that a node can name. JavaScript, Python and
    /// Go: a member (`x.save`) finds a method or a held free function, a bare
    /// name (`save`) a free function (see [`Lang::definition_keys`]).
    pub(crate) fn reference_keys(self, node: N, file: usize, shapes: &Shapes) -> Vec<Key> {
        match self {
            Lang::Go if node.kind() == "type_conversion_expression" => {
                go::generic_call(node).into_iter().collect()
            }
            Lang::Rust => {
                let keys = rust::reference_keys(node, file, &shapes.renames);
                keys.into_iter().map(|(key, _)| key).collect()
            }
            _ if node.is(&[
                "identifier",
                "property_identifier",
                "private_property_identifier",
                "field_identifier",
            ]) =>
            {
                let name = node.text();
                let at = (file, node.start(), node.end());
                if shapes.members.contains(&at) {
                    vec![Key::Member(self, name)]
                } else if shapes.class_body.contains(&at) {
                    // A class body reads the functions of the class by their bare names.
                    vec![Key::Name(name.clone()), Key::Member(self, name)]
                } else {
                    vec![Key::Name(name)]
                }
            }
            _ => vec![],
        }
    }

    /// The member names and the class-body names of a file, into `out` (see [`Shapes`]), and the
    /// functions that make the value of a member, into `makers`.
    pub(crate) fn shapes<'a>(
        self,
        scopes: &Scopes<'a>,
        file: usize,
        out: &mut Shapes,
        kept: &mut Kept<'a>,
    ) {
        let (access, field) = match self {
            Lang::JavaScript => ("member_expression", "property"),
            Lang::Python => ("attribute", "attribute"),
            Lang::Go => ("selector_expression", "field"),
            Lang::Rust => return,
        };
        for node in scopes.root.walk() {
            if node.kind() == access
                && let Some(member) = node.field(field)
            {
                out.members.insert((file, member.start(), member.end()));
            }
        }
        let mut hold = |name: String, keys: Vec<Key>| {
            let own = Key::Member(self, name.clone());
            for key in keys.into_iter().filter(|key| *key != own) {
                let others = out.others.entry((self, name.clone())).or_default();
                if !others.contains(&key) {
                    others.push(key);
                }
            }
        };
        let fields = match self {
            Lang::JavaScript => javascript::fields(scopes.root),
            Lang::Python => python::fields(scopes.root),
            _ => vec![],
        };
        for (name, value) in fields {
            let of = self.value_of(scopes, value);
            // `put = logged(save)` in a function of Python is no member.
            if !(self == Lang::Python && python::of_local(value)) {
                let at = (self, name.clone());
                if !of.makers.is_empty() {
                    let makers = kept.makers.entry(at.clone()).or_default();
                    makers.extend(of.makers.into_iter().map(|of| (file, of)));
                }
                if !of.passed.is_empty() {
                    let passed = kept.passed.entry(at).or_default();
                    passed.extend(of.passed.into_iter().map(|of| (file, of)));
                }
                if value.is(&["identifier", "shorthand_property_identifier"]) {
                    kept.names.insert((file, value.text()));
                }
            }
            hold(name, of.keys);
        }
        for (name, field) in self.typed_fields(scopes.root) {
            let passed = kept.passed.entry((self, name)).or_default();
            passed.push((file, field));
        }
        if self == Lang::JavaScript {
            for (name, local) in javascript::local_exports(scopes) {
                hold(
                    name,
                    vec![Key::Name(local.clone()), Key::Member(self, local)],
                );
            }
        }
        if self == Lang::Python {
            python::class_body_names(scopes.root, file, &mut out.class_body);
        }
    }

    /// The members that the files write.
    fn written(files: &[(Lang, &Scopes)]) -> Members {
        let mut out = Members::default();
        for (lang, scopes) in files {
            let uses = match lang {
                Lang::JavaScript => javascript::all_uses(scopes),
                Lang::Python => python::all_uses(scopes),
                Lang::Go | Lang::Rust => continue,
            };
            out.written.extend(uses.members.iter().cloned());
            if uses
                .objects
                .iter()
                .any(|name| uses.imports.contains_key(name))
            {
                out.written.insert("*".to_string());
            }
        }
        out
    }

    /// What the files of a worker say of its members.
    pub(crate) fn members(files: &[(Lang, &Scopes)], shapes: &Shapes) -> Members {
        let mut out = Lang::written(files);

        let mut names: HashMap<&Key, Vec<&str>> = HashMap::new();
        for ((_, name), keys) in &shapes.others {
            for key in keys {
                names.entry(key).or_default().push(name);
            }
        }
        let js = javascript::CALLS.map(|name| Key::Member(Lang::JavaScript, name.to_string()));
        let py = python::CALLS.map(|name| Key::Member(Lang::Python, name.to_string()));
        let mut todo: Vec<Key> = js.into_iter().chain(py).collect();
        while let Some(key) = todo.pop() {
            for name in names.get(&key).into_iter().flatten() {
                if out.clients.insert(name.to_string()) {
                    let langs = [Lang::JavaScript, Lang::Python];
                    todo.extend(langs.map(|lang| Key::Member(lang, name.to_string())));
                }
            }
        }
        out
    }

    /// The names that the imports of a file bind to a module that is not the
    /// SDK: a registration on one of them (`functions.register_function(..)`
    /// of SQLAlchemy) does not give its handler to the SDK.
    pub(crate) fn other_imports(self, root: N) -> HashSet<String> {
        let mut out = HashSet::new();
        for node in root.walk() {
            match (self, node.kind()) {
                (Lang::Python, "import_statement") => {
                    for part in node.named() {
                        let (module, bound) = match part.kind() {
                            "aliased_import" => {
                                (text(part.field("name")), text(part.field("alias")))
                            }
                            _ => {
                                let module = part.text();
                                let first =
                                    module.split('.').next().unwrap_or_default().to_string();
                                (module, first)
                            }
                        };
                        if module.split('.').next() != Some(python::SDK) {
                            out.insert(bound);
                        }
                    }
                }
                (Lang::Python, "import_from_statement") => {
                    let module = text(node.field("module_name"));
                    if module.split('.').next() == Some(python::SDK) {
                        continue;
                    }
                    for part in node.named().into_iter().skip(1) {
                        match part.kind() {
                            "aliased_import" => out.insert(text(part.field("alias"))),
                            "dotted_name" => out.insert(part.text()),
                            _ => continue,
                        };
                    }
                }
                (Lang::JavaScript, "import_statement") => {
                    if unquote(node.field("source")).as_deref() == Some(javascript::SDK) {
                        continue;
                    }
                    for clause in node
                        .named()
                        .into_iter()
                        .filter(|n| n.kind() == "import_clause")
                    {
                        for part in clause.walk() {
                            if part.kind() == "identifier" {
                                out.insert(part.text());
                            }
                        }
                    }
                }
                (Lang::JavaScript, "variable_declarator") => {
                    let Some(value) = node.field("value") else {
                        continue;
                    };
                    let required = value.kind() == "call_expression"
                        && text(value.field("function")) == "require";
                    let source = value
                        .field("arguments")
                        .and_then(|args| args.named_without(&["comment"]).first().copied())
                        .and_then(|first| unquote(Some(first)));
                    if !required || source.as_deref() == Some(javascript::SDK) {
                        continue;
                    }
                    for part in node.field("name").map(N::walk).into_iter().flatten() {
                        if part.is(&["identifier", "shorthand_property_identifier_pattern"]) {
                            out.insert(part.text());
                        }
                    }
                }
                (Lang::Go, "import_spec") => {
                    let path = unquote(node.field("path")).unwrap_or_default();
                    if path == go::SDK {
                        continue;
                    }
                    let bound = match node.field("name") {
                        Some(alias) => alias.text(),
                        None => path.rsplit('/').next().unwrap_or_default().to_string(),
                    };
                    out.insert(bound);
                }
                _ => {}
            }
        }
        out
    }

    /// The name at the start of the receiver of a call: `iii` of
    /// `iii.register_function(..)`, `self` of `self.client.registerFunction(..)`.
    pub(crate) fn receiver_root(self, call: N) -> Option<String> {
        let mut part = called(call)?;
        loop {
            let object = match (self, part.kind()) {
                (Lang::Python, "attribute") => part.field("object"),
                (Lang::JavaScript, "member_expression") => part.field("object"),
                (Lang::Go, "selector_expression") => part.field("operand"),
                (Lang::Rust, "field_expression") => part.field("value"),
                _ => return part.is(&["identifier", "this"]).then(|| part.text()),
            };
            part = object?;
        }
    }

    /// The names that the code of a file uses as a value, into `out` (see
    /// [`Held`]); not the handler of a registration (`held.registered`).
    pub(crate) fn values(
        self,
        root: N,
        file: usize,
        registered: &HashSet<Span>,
        out: &mut HashSet<(Lang, String)>,
    ) {
        let mut names = HashSet::new();
        let handler = |node: N| registered.contains(&(file, node.start(), node.end()));
        match self {
            Lang::JavaScript => javascript::values(root, &handler, &mut names),
            Lang::Python => python::values(root, &handler, &mut names),
            Lang::Go => go::values(root, &handler, &mut names),
            Lang::Rust => {}
        }
        out.extend(names.into_iter().map(|name| (self, name)));
    }

    /// The free functions at the top of the file `name` are in a module that
    /// another one can import: Python, a module that an import names (or any
    /// one, with `held.dynamic`, and the package of the worker folder, whose
    /// name the scan does not know); Go, a package that is not `main`.
    pub(crate) fn exported(self, root: N, name: &str, held: &Held) -> bool {
        match self {
            Lang::Python => {
                let names = python::module_names(name);
                held.dynamic
                    || names.is_empty()
                    || names.iter().any(|module| held.imported.contains(module))
            }
            Lang::Go => go::package_clause(root).is_none_or(|package| package != "main"),
            _ => false,
        }
    }

    /// The parameters of a function, in their order.
    /// A Rust function with a `self` parameter (a method). False in other languages.
    pub(crate) fn has_self(self, node: N) -> bool {
        self == Lang::Rust && rust::has_self(node)
    }

    pub(crate) fn params(self, node: N) -> Vec<Param> {
        let names = match self {
            Lang::JavaScript => javascript::params(node),
            Lang::Python => return python::params(node),
            Lang::Go => go::params(node),
            Lang::Rust => rust::params(node),
        };
        // Go and Rust have no default values.
        let omissible = match self {
            Lang::JavaScript => javascript::omissible(node),
            _ => vec![],
        };
        names
            .into_iter()
            .enumerate()
            .map(|(at, name)| Param {
                name,
                at: Some(at),
                by_name: false,
                omissible: omissible.get(at).copied().unwrap_or(false),
            })
            .collect()
    }

    /// Each registration call, then each `fn` definition.
    pub(crate) fn registrations<'a>(self, root: N<'a>) -> Vec<Site<'a>> {
        let mut out = Vec::new();
        for node in root.walk() {
            let found = match self {
                Lang::JavaScript => {
                    let function = called(node);
                    let registers = node.kind() == "call_expression"
                        && function.is_some_and(|f| f.kind() == "member_expression")
                        && text(function.and_then(|f| f.field("property"))) == "registerFunction";
                    registers.then(|| self.call_args(node)).and_then(first_two)
                }
                Lang::Python => {
                    let function = node.field("function");
                    let registers = node.kind() == "call"
                        && function.is_some_and(|f| f.kind() == "attribute")
                        && text(function.and_then(|f| f.field("attribute"))) == "register_function";
                    // register_function(function_id, handler_or_invocation), by place or by name.
                    registers
                        .then(|| {
                            let args = self.call_args(node);
                            let named = |key: &str| python::keyword_argument(node, key);
                            let id = args.first().copied().or_else(|| named("function_id"));
                            let handler = args
                                .get(1)
                                .copied()
                                .or_else(|| named("handler_or_invocation"));
                            id.zip(handler)
                        })
                        .flatten()
                }
                // client.RegisterFunction(id, handler), iii.RegisterFunctionTyped(client, id, handler)
                Lang::Go if node.kind() == "call_expression" => {
                    // With one type argument, `iii.RegisterFunctionTyped[Req](..)` is an index expression.
                    let function = node.field("function").map(|f| {
                        if f.kind() == "index_expression" {
                            f.field("operand").unwrap_or(f)
                        } else {
                            f
                        }
                    });
                    let name = match function {
                        Some(f) if f.kind() == "selector_expression" => text(f.field("field")),
                        _ => text(function),
                    };
                    match name.as_str() {
                        "RegisterFunction" => first_two(self.call_args(node)),
                        "RegisterFunctionTyped" => {
                            first_two(self.call_args(node).into_iter().skip(1).collect())
                        }
                        _ => None,
                    }
                }
                Lang::Go => None,
                Lang::Rust => {
                    let registers = node.kind() == "call_expression"
                        && self.callee_name(node).as_deref() == Some("register_function");
                    registers.then(|| self.call_args(node)).and_then(first_two)
                }
            };
            if let Some((id, handler)) = found {
                out.push(Site {
                    call: node,
                    id: Id::Written(id),
                    handler,
                });
            }
        }
        out.extend(match self {
            Lang::JavaScript => javascript::fn_sites(root),
            Lang::Python => python::fn_sites(root),
            Lang::Go => go::fn_sites(root),
            Lang::Rust => rust::fn_sites(root),
        });
        out
    }

    /// (marked expression, effect type node) for each effect type.
    pub(crate) fn markers<'a>(self, root: N<'a>) -> Vec<(N<'a>, N<'a>)> {
        match self {
            Lang::JavaScript => javascript::markers(root),
            Lang::Python => python::markers(root),
            Lang::Go => go::markers(root),
            Lang::Rust => rust::markers(root),
        }
    }

    /// (name, kind, fields, values) for each thing that the types name.
    pub(crate) fn type_definitions(self, root: N) -> Result<Vec<TypeDefinition>> {
        match self {
            Lang::JavaScript => javascript::type_definitions(root),
            Lang::Python => python::type_definitions(root),
            Lang::Go => go::type_definitions(root),
            Lang::Rust => rust::type_definitions(root),
        }
    }

    /// True when the node names an item of another package: it is not a local function.
    pub(crate) fn foreign(self, node: N, file: usize, shapes: &Shapes) -> bool {
        match self {
            Lang::Rust => rust::foreign(node, file, &shapes.renames),
            _ => false,
        }
    }

    /// (call node, function id) for each call through a generated binding,
    /// such as `notes.save(...)`.
    pub(crate) fn binding_calls<'a>(
        self,
        root: N<'a>,
        bindings: &Bindings,
    ) -> Vec<(N<'a>, String)> {
        match self {
            Lang::JavaScript => javascript::binding_calls(root, bindings),
            Lang::Python => python::binding_calls(root, bindings),
            Lang::Go => go::binding_calls(root, bindings),
            // Of all the files together: see [`Library`].
            Lang::Rust => vec![],
        }
    }
}

/// The id of an `fn` definition from its options, `key` being the key of the id
/// (`function_id`, `FunctionID`): its value, else the name of the handler. The
/// fields are read in order, as the object is built: the last one that can
/// set the key gives the id. The options can hold the key when they are not a
/// literal, or when a field spreads another value (`{ ...base }`), has a
/// computed key (`[k]: v`) or an escape in its key, or is a method or an
/// accessor of the key: then the id is not known, as with no name.
fn fn_id<'a>(options: Option<N<'a>>, key: &str, name: Option<String>) -> Id<'a> {
    let inferred = || name.clone().map_or(Id::Unknown, Id::Inferred);
    let Some(options) = options else {
        return inferred();
    };
    let Some(object) = object_of(options) else {
        return Id::Unknown;
    };
    let fields = match object.field("body") {
        Some(body) if object.kind() == "composite_literal" => body.named(),
        _ => object.named(),
    };
    // A key names `key`, or another key; None when the scan cannot tell: a
    // computed key, an escape in the name.
    let names_key = |name: N| {
        let written = name.text();
        let unknown = name.kind() == "computed_property_name" || written.contains('\\');
        (!unknown).then(|| strip_chars(&written, &['\'', '"']) == key)
    };
    let mut id = None;
    for field in fields {
        match field.kind() {
            "spread_element" => id = Some(Id::Unknown),
            // `{ function_id }`: the value of the name `function_id`.
            "shorthand_property_identifier" => match names_key(field) {
                Some(true) => id = Some(Id::Written(field)),
                Some(false) => {}
                None => id = Some(Id::Unknown),
            },
            // A method or an accessor named `function_id` computes its value.
            "method_definition" if field.field("name").and_then(names_key) != Some(false) => {
                id = Some(Id::Unknown);
            }
            "pair" | "keyed_element" => {
                let parts = field.named_without(&["comment"]);
                let [name, value] = parts[..] else {
                    continue;
                };
                match names_key(name) {
                    Some(true) => {
                        // Go `FunctionID: "x"` is a literal element around the value.
                        let value = match value.named().first() {
                            Some(&inner) if value.kind() == "literal_element" => inner,
                            _ => value,
                        };
                        id = Some(Id::Written(value));
                    }
                    Some(false) => {}
                    None => id = Some(Id::Unknown),
                }
            }
            _ => {}
        }
    }
    id.unwrap_or_else(inferred)
}

/// The id of the names `path`, when the path is there.
fn bound(bindings: &Bindings, path: &[String]) -> Option<String> {
    bindings.names.get(path).cloned()
}

/// The first two arguments, when there are two or more.
fn first_two(args: Vec<N>) -> Option<(N, N)> {
    match args.as_slice() {
        [first, second, ..] => Some((*first, *second)),
        _ => None,
    }
}

/// The value of the argument `key=value` of a Python call, or None.
pub(crate) fn keyword_argument<'a>(call: N<'a>, key: &str) -> Option<N<'a>> {
    python::keyword_argument(call, key)
}
