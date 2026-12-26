// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! Python.

use std::collections::{BTreeMap, HashMap, HashSet};

use anyhow::{Result, anyhow};

use super::classes::Makes;
use super::scopes::{Declared, Origins, Own, Scopes, Uses};
use super::{
    Asked, Bound, Id, Lang, Param, Part, REQUEST_STEPS, Site, TypeDefinition, bound, is_field,
    walk_down,
};
use crate::Bindings;
use crate::tree::{N, called, last_part, starts_upper, text, unquote, within};
use crate::value::{dict_set, effect_field, effect_kind, value_of};

/// The package of the library of `fx::generate`.
const LIBRARY: &str = "worker_clients";
/// The package of the SDK, which exports `fn`.
pub(super) const SDK: &str = "iii";

/// The methods of the client that call a function.
pub(super) const CALLS: [&str; 4] = ["call", "trigger", "call_async", "trigger_async"];

pub(super) fn engine_calls<'a>(scopes: &Scopes<'a>) -> Vec<(N<'a>, Vec<Asked<'a>>)> {
    let mut out = Vec::new();
    for node in scopes.root.walk() {
        if node.kind() != "call" {
            continue;
        }
        let Some(function) = called(node) else {
            continue;
        };
        if !is_client_call(scopes, function) {
            continue;
        }
        let args = Lang::Python.call_args(node);
        let request = args.first().copied();
        let Some(request) = request.or_else(|| keyword_argument(node, "request")) else {
            continue;
        };
        // The code of `bump.call` is in the file: a request that `bump.call(r)` names is one
        // of the code there. One that the call makes counts, as with another object.
        let names = ["identifier", "attribute", "subscript"];
        if inside(request).is(&names) && own_method(scopes, function).is_some_and(|own| own.sure) {
            continue;
        }
        // `client.call(*args, **kwargs)`
        if request.is(&["list_splat", "dictionary_splat"]) {
            out.push((node, vec![Asked::Unread(request)]));
            continue;
        }
        // The client takes one argument: `client.call("a::b", x)` is a wrapper.
        let mut asked = asked(scopes, request, REQUEST_STEPS);
        if args.len() > 1 {
            asked.retain(|part| matches!(part, Asked::Id(_)));
        }
        out.push((node, asked));
    }
    out
}

/// The modules of Python with a `call` that is not the one of a client.
const OTHER_CALLS: [&str; 2] = ["subprocess", "unittest"];

/// The function of a call is `call` or another of [`CALLS`] of an object, or a
/// name that can hold it (`send = iii.call`). Not of a module of [`OTHER_CALLS`]
/// (`subprocess.call`).
fn is_client_call<'a>(scopes: &Scopes<'a>, function: N<'a>) -> bool {
    let of_client = |name: N<'a>| !of_other_module(scopes, name);
    let is_call = |part: &Part<'a>| match part {
        Part::Member(name, object) => {
            let (start, _) = attributes(*object);
            (CALLS.contains(&name.as_str()) || scopes.client(name))
                && start.is_none_or(|start| start.kind() != "identifier" || of_client(start))
        }
        // `call` that a caller, another file or a function gives.
        Part::Passed(name) => CALLS.contains(&name.text().as_str()),
        Part::Unknown(name) => {
            name.is_some_and(|name| CALLS.contains(&name.text().as_str()) && of_client(name))
        }
        Part::Name(_) | Part::Maker(_) => false,
    };
    parts(function).iter().any(|part| match part {
        Part::Name(name) => of_client(*name) && origins(scopes, *name).iter().any(is_call),
        part => is_call(part),
    })
}

/// The parts of an expression that can be its value, and the functions that a call in it
/// gets, as `save` of `partial(save, 1)`: its result can call them.
pub(super) fn parts(value: N) -> Vec<Part> {
    let mut out = Vec::new();
    let mut todo = vec![value];
    while let Some(node) = todo.pop() {
        let node = inside(node);
        match node.kind() {
            "identifier" => out.push(Part::Name(node)),
            "attribute" | "subscript" => {
                let object = node.field("object").or(node.field("value"));
                out.push(match member(node) {
                    Some(name) => Part::Member(name, object),
                    None => Part::Unknown(None),
                });
            }
            "boolean_operator" => {
                todo.extend([node.field("left"), node.field("right")].iter().flatten())
            }
            "conditional_expression" => {
                let parts = node.named_without(&["comment"]);
                todo.extend(parts.first());
                todo.extend(parts.last());
            }
            "named_expression" => todo.extend(node.field("value")),
            "call" => {
                let args = Lang::Python.call_args(node);
                let name = args.get(1).copied().and_then(|name| unquote(Some(name)));
                match name.filter(|_| text(node.field("function")) == "getattr") {
                    Some(name) => out.push(Part::Member(name, args.first().copied())),
                    None => {
                        out.push(Part::Unknown(None));
                        out.extend(called(node).map(Part::Maker));
                        let args = args.into_iter().map(inside);
                        todo.extend(args.filter(|a| a.is(&["attribute", "call", "identifier"])));
                    }
                }
            }
            "dictionary"
            | "list"
            | "tuple"
            | "set"
            | "string"
            | "concatenated_string"
            | "integer"
            | "float"
            | "true"
            | "false"
            | "none"
            | "lambda"
            | "function_definition"
            | "comparison_operator"
            | "not_operator"
            | "binary_operator"
            | "unary_operator"
            | "list_comprehension"
            | "dictionary_comprehension"
            | "set_comprehension"
            | "generator_expression" => {}
            _ => out.push(Part::Unknown(None)),
        }
    }
    out
}

/// The name in `x.name` and `x["name"]`. None for a computed one.
pub(super) fn member(node: N) -> Option<String> {
    match node.kind() {
        "attribute" => node.field("attribute").map(|name| nfkc(&name.text())),
        "subscript" => unquote(node.field("subscript")),
        _ => None,
    }
}

/// What the name `name` can hold (see [`Scopes::origins`]).
pub(super) fn origins<'a>(scopes: &Scopes<'a>, name: N<'a>) -> Origins<'a> {
    let scope: fn(&Scopes<'a>, N<'a>) -> N<'a> =
        |scopes, name| scope_of(name).unwrap_or(scopes.root);
    scopes.origins(name, scope, values_of)
}

/// The parts of each value that the name `name` can have.
fn values_of<'a>(scopes: &Scopes<'a>, name: N<'a>) -> Vec<Part<'a>> {
    let written = name.text();
    let unknown = Part::Unknown(Some(name));
    let of_value = |value: N<'a>| {
        parts(value).into_iter().map(|part| match part {
            Part::Unknown(_) => Part::Unknown(Some(name)),
            part => part,
        })
    };
    let imports = || {
        let from = imported(scopes, &written).into_iter().flatten();
        // `from iii import call as send` is the client.
        let own = |(module, original): &&(String, String)| {
            CALLS.contains(&original.as_str()) || scopes.own_module(Lang::Python, module)
        };
        let from = from.filter(own);
        from.map(|(_, original)| Part::Member(original.clone(), None))
    };
    let mut out = Vec::new();
    match bound_to(scopes, name, &written) {
        Bound::Value(value, _) => out.extend(of_value(value)),
        Bound::Parameter(parameter) => {
            out.push(Part::Passed(name));
            out.extend(parameter.field("value").into_iter().flat_map(of_value));
        }
        Bound::Field(_) => out.push(unknown),
        Bound::Other => {
            // Each value that the code in a scope around gives it.
            let written = nfkc(&written);
            let mut only_passed = false;
            let functions = scopes.around(name).into_iter();
            for scope in functions.filter(|p| p.kind() == "module" || p.is(&SCOPE_KINDS)) {
                let declared = scopes.of(scope, declared_in);
                let bindings = declared.bindings.get(&written);
                for bound in declared.parameters.get(&written).into_iter().flatten() {
                    if let Bound::Parameter(parameter) = bound {
                        only_passed |= out.is_empty() && bindings.is_none();
                        out.push(Part::Passed(name));
                        out.extend(parameter.field("value").into_iter().flat_map(of_value));
                    }
                }
                for bound in bindings.into_iter().flatten() {
                    if let Bound::Value(value, _) = bound {
                        out.extend(of_value(*value));
                    }
                }
            }
            out.extend(imports());
            if !only_passed {
                out.push(unknown);
            }
        }
        Bound::Outside => {
            out.push(unknown);
            out.extend(imports());
        }
    }
    out
}

/// The code only reads the name as data, or binds it: `current.result`, `p == q`. It does
/// not call the name, and gives it to no other code.
pub(super) fn is_data<'a>(scopes: &Scopes<'a>, name: N<'a>) -> bool {
    let (node, around) = whole_value(scopes, name);
    let Some(parent) = around.first() else {
        return false;
    };
    let is = |field: &str| parent.field(field).is_some_and(|f| f.same(node));
    match parent.kind() {
        "assignment" | "augmented_assignment" => is("left"),
        "keyword_argument" | "default_parameter" | "typed_default_parameter" => is("name"),
        "attribute" => text(parent.field("attribute")) != "__call__",
        "parameters"
        | "lambda_parameters"
        | "typed_parameter"
        | "subscript"
        | "unary_operator"
        | "not_operator"
        | "comparison_operator"
        | "interpolation"
        | "if_statement"
        | "elif_clause"
        | "if_clause"
        | "match_statement"
        | "assert_statement"
        | "raise_statement"
        | "while_statement"
        | "for_statement"
        | "for_in_clause"
        | "list_splat"
        | "dictionary_splat"
        | "pattern_list"
        | "tuple_pattern"
        | "list_pattern"
        | "as_pattern_target"
        | "dotted_name"
        | "aliased_import"
        | "function_definition"
        | "class_definition"
        | "type"
        | "expression_statement" => true,
        _ => false,
    }
}

/// `isinstance(x, kind)` calls no function of its arguments. A file can have its own `callable`.
pub(super) fn is_checked<'a>(scopes: &Scopes<'a>, name: N<'a>) -> bool {
    let call = name.parent().filter(|list| list.kind() == "argument_list");
    let function = call.and_then(N::parent);
    let function = function.and_then(|call| call.field("function"));
    let Some(function) = function else {
        return false;
    };
    let written = function.text();
    ["callable", "isinstance", "issubclass"].contains(&written.as_str())
        && matches!(bound_to(scopes, function, &written), Bound::Outside)
        && imported(scopes, &written).is_none()
}

/// Each import that gives `name`, in the nearest scope that binds it, is of a module of
/// [`OTHER_CALLS`]. The same name in another function can be the client.
fn of_other_module<'a>(scopes: &Scopes<'a>, name: N<'a>) -> bool {
    let (bound, scope) = bound_in(scopes, name, &name.text());
    let declared = scopes.of(scope, declared_in);
    let modules = declared.modules.get(&nfkc(&name.text()));
    let other = |module: &String| {
        let package = module.split('.').next().unwrap_or_default();
        OTHER_CALLS.contains(&package)
    };
    matches!(bound, Bound::Outside) && modules.is_some_and(|modules| modules.iter().all(other))
}

/// The method that the file writes for the object of a call: `bump.call` after
/// `bump = Bump()`, with a class `Bump` that has a method `call`, and `self.call`.
fn own_method<'a>(scopes: &Scopes<'a>, function: N<'a>) -> Option<Own<'a>> {
    let object = function.field("object")?;
    let method = nfkc(&function.field("attribute")?.text());
    if object.kind() != "identifier" {
        return None;
    }
    let mut bodies = Vec::new();
    if ["self", "cls"].contains(&object.text().as_str()) {
        let mut around = scopes.around(object).into_iter();
        let class = around.find(|part| part.kind() == "class_definition");
        bodies.extend(class.and_then(|class| class.field("body")));
    } else if let Bound::Value(made, _) = bound_to(scopes, object, &object.text()) {
        let class = name_of(made.field("function")).filter(|_| made.kind() == "call");
        let classes = &scopes.uses(uses).classes;
        let found = class.and_then(|class| classes.get(&nfkc(&class.text())));
        bodies.extend(found.into_iter().flatten());
    }
    let mut methods = Vec::new();
    let mut once = true;
    for body in bodies {
        let mut found = 0;
        for part in body.named() {
            let made = part.field("definition").unwrap_or(part);
            let name = nfkc(&text(made.field("name")));
            if made.kind() == "function_definition" && name == method {
                found += 1;
                methods.push(made);
                once &= part.kind() != "decorated_definition";
            }
            once &= name != "__new__";
        }
        once &= found == 1;
    }
    let sure = once && !scopes.method_written(&method, scopes.uses(uses));
    (!methods.is_empty()).then_some(Own { methods, sure })
}

/// What the function `code` of a call starts at, and the number of the names after it: `http`
/// and 2 of `http.server.serve`. And whether `code` is a method that the file writes.
pub(super) fn callee<'a>(scopes: &Scopes<'a>, code: N<'a>) -> (N<'a>, usize, bool) {
    let code = inside(code);
    let (start, names) = attributes(Some(code));
    let start = start.map_or(code, inside);
    (start, names.len(), own_method(scopes, code).is_some())
}

/// The scope that gives `name` its value declares it one time.
pub(super) fn declared_once<'a>(scopes: &Scopes<'a>, name: N<'a>) -> bool {
    let text = nfkc(&name.text());
    let declared = scopes.of(bound_in(scopes, name, &text).1, declared_in);
    declared
        .bindings
        .get(&text)
        .is_some_and(|all| all.len() == 1)
}

/// The function of a call only reads the object of its first argument: it is the client, or
/// a method of the file that does no more.
fn call_reads<'a>(scopes: &Scopes<'a>, function: N<'a>) -> bool {
    // `self.call(r)`: a class of another file can extend this one, and change the request.
    let object = text(function.field("object"));
    if ["self", "cls"].contains(&object.as_str()) || object.starts_with("super(") {
        return false;
    }
    let Some(own) = own_method(scopes, function) else {
        return true;
    };
    let reads = |method: &N<'a>| {
        scopes.reads(*method, || {
            let names = params(*method);
            let request = names.first().filter(|param| param.at == Some(0)); // not `self`
            let (Some(request), Some(body)) = (request, method.field("body")) else {
                return false;
            };
            let names = scopes.uses(uses).named(&nfkc(&request.name), body);
            names.into_iter().all(|name| only_read(scopes, name))
        })
    };
    own.sure && own.methods.iter().all(reads)
}

/// `node`, when it is a name. The text of another expression can be long.
fn name_of(node: Option<N>) -> Option<N> {
    node.filter(|node| node.kind() == "identifier")
}

/// The members that `target` of an assignment writes. See [`Uses::members`].
fn written_members(target: N) -> Vec<String> {
    let parts = walk_down(target, &[]).into_iter().map(|(part, ..)| part);
    let attributes = parts.filter_map(|part| part.field("attribute"));
    attributes.map(|name| nfkc(&name.text())).collect()
}

/// The statements that write a member. The parser reads `type(self).SAVE = ..` as `type X = ..`.
const WRITES: [&str; 4] = [
    "assignment",
    "augmented_assignment",
    "for_statement",
    "type_alias_statement",
];

/// The members of objects that the file writes: `SAVE` of `ids.SAVE = ..` and of
/// `setattr(ids, "SAVE", ..)`. Not `self.SAVE = ..`, which only the one object has.
pub(super) fn member_writes(root: N) -> HashSet<String> {
    let mut out = HashSet::new();
    for node in root.walk() {
        if node.is(&WRITES) {
            let mut todo: Vec<N> = node.field("left").into_iter().collect();
            while let Some(part) = todo.pop() {
                match part.kind() {
                    "attribute" if text(part.field("object")) == "self" => {}
                    "attribute" => {
                        out.insert(text(part.field("attribute")));
                    }
                    "subscript" => {} // `cache[ids.SAVE] = ..` reads `ids.SAVE`
                    _ => todo.extend(part.named()),
                }
            }
        } else if node.kind() == "call" && text(node.field("function")) == "setattr" {
            let args = node.field("arguments").map(N::named).unwrap_or_default();
            out.extend(unquote(args.get(1).copied()));
        }
    }
    out
}

/// The names that an import gives, each with its module and its name there (`*` for all of
/// it): (`a`, `.ids`, `A`) of `from .ids import A as a`. The name `*`: all the names there.
pub(super) fn import_names(node: N) -> Vec<(String, String, String)> {
    let all = || "*".to_string();
    if node.kind() == "import_statement" {
        let names = node.named().into_iter().map(|part| {
            let module = part.field("name").unwrap_or(part).text();
            (import_clause(part).0, nfkc(&module), all())
        });
        return names.collect();
    }
    let module = nfkc(&text(node.field("module_name")));
    let names = node.named().into_iter().skip(1).map(|part| {
        let original = match part.kind() {
            "wildcard_import" => all(),
            _ => nfkc(&part.field("name").unwrap_or(part).text()),
        };
        let local = part.field("alias").map(|alias| nfkc(&alias.text()));
        let local = local.unwrap_or_else(|| original.clone());
        (local, module.clone(), original)
    });
    names.collect()
}

/// What gets the value `node`, when the scan can follow it. `Some(None)`: another name or an
/// attribute. `Some(Some(serve))`: a named argument or a field that the function `serve` gets:
/// `serve(send=send)`, `serve({"send": send})`.
pub(super) fn gets<'a>(scopes: &Scopes<'a>, node: N<'a>) -> Option<Option<N<'a>>> {
    let (_, around) = whole_value(scopes, node);
    let parent = around.first()?;
    match parent.kind() {
        "assignment" => {
            let left = parent.field("left")?;
            left.is(&["identifier", "attribute"]).then_some(None)
        }
        "named_expression" => Some(None),
        "pair" | "keyword_argument" => {
            let held = [
                "pair",
                "dictionary",
                "list",
                "tuple",
                "keyword_argument",
                "parenthesized_expression",
            ];
            let mut around = around.iter().skip_while(|p| p.is(&held));
            match around.next() {
                Some(list) if list.kind() == "argument_list" => {
                    Some(around.next().and_then(|call| called(*call)))
                }
                _ => Some(None),
            }
        }
        _ => None,
    }
}

/// Each member that gets a value, and the value: `store.put = save`, `{"put": save}`,
/// `Store(put=save)`, and a name in the body of a class.
pub(super) fn fields(root: N) -> Vec<(String, N)> {
    let mut out = Vec::new();
    for node in root.walk() {
        let (name, value) = match node.kind() {
            "assignment" => {
                out.extend(unpacked(node));
                let left = node.field("left");
                let name = left.and_then(|l| l.field("attribute")).or(left);
                let name = name.filter(|name| name.kind() == "identifier");
                (name.map(N::text), node.field("right"))
            }
            "keyword_argument" => (node.field("name").map(N::text), node.field("value")),
            "pair" => (unquote(node.field("key")), node.field("value")),
            // `setattr(self, "put", save)`
            "call" if text(node.field("function")) == "setattr" => {
                let args = Lang::Python.call_args(node);
                (unquote(args.get(1).copied()), args.get(2).copied())
            }
            _ => continue,
        };
        // `put = staticmethod(save)`
        let is_plain = |call: &N| {
            call.kind() == "call"
                && ["classmethod", "staticmethod"].contains(&text(call.field("function")).as_str())
        };
        let value = value.map(|value| match is_plain(&value) {
            true => Lang::Python
                .call_args(value)
                .first()
                .copied()
                .unwrap_or(value),
            false => value,
        });
        out.extend(name.map(|name| nfkc(&name)).zip(value));
    }
    out
}

/// The members of `self.put, self.get = put, get`, each one with its value.
fn unpacked(assignment: N) -> Vec<(String, N)> {
    let parts = |side: &str, kinds: [&str; 2]| {
        let side = assignment.field(side).filter(|side| side.is(&kinds));
        side.map(|side| side.named_without(&["comment"]))
            .unwrap_or_default()
    };
    let (names, values) = (
        parts("left", ["pattern_list", "tuple_pattern"]),
        parts("right", ["expression_list", "tuple"]),
    );
    if names.len() != values.len() {
        return vec![];
    }
    let names = names.iter().map(|name| name.field("attribute"));
    let pairs = names.zip(values);
    pairs
        .filter_map(|(name, value)| Some((nfkc(&name?.text()), value)))
        .collect()
}

/// See [`Lang::typed_fields`].
pub(super) fn typed_fields(node: N) -> Vec<(String, N)> {
    let is_typed = |of: &N| of.kind() == "assignment" && of.field("type").is_some();
    let fields = node.walk().filter(is_typed);
    // Not the ones that the constructor does not get.
    let is_given = |of: &N| {
        !text(of.field("type")).contains("ClassVar")
            && !text(of.field("type")).ends_with("KW_ONLY")
            && !text(of.field("right"))
                .replace(' ', "")
                .contains("init=False")
    };
    let names = fields.filter(is_given).filter_map(|of| of.field("left"));
    let names = names.filter(|left| left.kind() == "identifier" && in_class_body(*left));
    names.map(|name| (nfkc(&name.text()), name)).collect()
}

/// The value is the one of a name of a function, and not of a class or of a module.
pub(super) fn of_local(value: N) -> bool {
    let assignment = value.parent().filter(|of| of.kind() == "assignment");
    let left = assignment.and_then(|of| of.field("left"));
    left.is_some_and(|left| left.kind() == "identifier") && !at_top(value) && !in_class_body(value)
}

/// The uses of each name of a file, its imports and its classes.
fn uses(root: N) -> Uses {
    let mut out = Uses::default();
    for node in root.walk() {
        match node.kind() {
            "identifier" => {
                let uses = out.names.entry(nfkc(&node.text())).or_default();
                uses.push(node);
            }
            "import_statement" | "import_from_statement" => {
                for (name, module, original) in import_names(node) {
                    let from = out.imports.entry(name).or_default();
                    from.push((module, original));
                }
            }
            "class_definition" => {
                let bodies = out.classes.entry(nfkc(&text(node.field("name"))));
                bodies.or_default().extend(node.field("body"));
                // `call = iii.call` in a class
                let parts = node.field("body").map(N::named).unwrap_or_default();
                for part in parts.iter().flat_map(|part| part.named()) {
                    let name = part
                        .field("left")
                        .filter(|left| left.kind() == "identifier");
                    out.members.extend(name.map(|name| nfkc(&name.text())));
                }
            }
            "assignment" => {
                let left = node.field("left");
                out.members
                    .extend(left.map(written_members).unwrap_or_default());
            }
            "call" if text(name_of(node.field("function"))) == "setattr" => {
                let args = node.field("arguments").map(N::named).unwrap_or_default();
                match unquote(args.get(1).copied()) {
                    Some(name) => out.members.insert(nfkc(&name)),
                    None => out
                        .objects
                        .insert(nfkc(&text(name_of(args.first().copied())))),
                };
            }
            "attribute" if text(node.field("attribute")) == "__dict__" => {
                let object = name_of(node.field("object"));
                out.objects.insert(nfkc(&text(object)));
            }
            _ => {}
        }
    }
    out
}

/// The uses of a file (see [`uses`]).
pub(super) fn all_uses<'s, 'a>(scopes: &'s Scopes<'a>) -> &'s Uses<'a> {
    scopes.uses(uses)
}

/// The modules that give `name` to a file, and the name there (see [`Uses::imports`]).
pub(super) fn imported<'s>(scopes: &'s Scopes, name: &str) -> Option<&'s [(String, String)]> {
    let imports = &scopes.uses(uses).imports;
    let from = imports.get(&nfkc(name)).or_else(|| imports.get("*"));
    from.map(Vec::as_slice)
}

/// An import of the file has the name `name`, and not only a `*`.
pub(crate) fn imports_name(scopes: &Scopes, name: N) -> bool {
    let imports = &scopes.uses(uses).imports;
    imports.contains_key(&nfkc(&name.text()))
}

/// The body of the class has one value for the name `name`.
pub(crate) fn binds_once<'a>(scopes: &Scopes<'a>, class: N<'a>, name: &str) -> bool {
    let declared = scopes.of(class, declared_in);
    declared.bindings.get(&nfkc(name)).map_or(0, Vec::len) == 1
}

/// The function at the top of the file that `node` names: the only value of the name.
pub(super) fn function_at_top<'a>(scopes: &Scopes<'a>, node: N<'a>) -> Option<N<'a>> {
    let name = nfkc(&node.text());
    let (_, scope) = bound_in(scopes, node, &name);
    // `global rule` in a function can give the name another value.
    let other = scopes.of(scope, declared_in).shared.contains(&name);
    if !scope.same(scopes.root) || other || !binds_once(scopes, scope, &name) {
        return None;
    }
    let is_it =
        |item: &N| item.kind() == "function_definition" && nfkc(&text(item.field("name"))) == name;
    scope.named().into_iter().find(is_it)
}

/// The name `node` is a class of the file: no parameter, variable or import has it there.
pub(crate) fn names_class<'a>(scopes: &Scopes<'a>, node: N<'a>) -> bool {
    let name = nfkc(&node.text());
    let (_, scope) = bound_in(scopes, node, &name);
    let declared = scopes.of(scope, declared_in);
    let bodies = scopes.uses(uses).classes.get(&name).into_iter().flatten();
    let of_scope = |body: &&N<'a>| {
        let class = body.parent().and_then(scope_of);
        class.unwrap_or(scopes.root).same(scope)
    };
    let classes = bodies.filter(of_scope).count();
    let bound = declared.bindings.get(&name).map_or(0, Vec::len);
    // `global Ids` in a function can give the name another value.
    let other = declared.parameters.contains_key(&name) || declared.shared.contains(&name);
    classes > 0 && classes == bound && !other
}

/// The value in parentheses or `await`.
fn inside(node: N) -> N {
    let mut node = node;
    while node.is(&["parenthesized_expression", "await"]) {
        match node.named_without(&["comment"]).first() {
            Some(part) => node = *part,
            None => break,
        }
    }
    node
}

/// What `expression` gives as a request: a dict, `CallRequest(..)`, or a name
/// with one value that no code changes. `steps`: the names and the values that
/// it can go through.
pub(super) fn asked<'a>(scopes: &Scopes<'a>, expression: N<'a>, steps: usize) -> Vec<Asked<'a>> {
    let unread = vec![Asked::Unread(expression)];
    let Some(steps) = steps.checked_sub(1) else {
        return unread;
    };
    let node = inside(expression);
    match node.kind() {
        "dictionary" => id_of(scopes, node, steps),
        // `CallRequest(function_id="a::b", ..)`, `dict(function_id="a::b", ..)`
        "call"
            if ["CallRequest", "dict"].contains(&last_part(&text(node.field("function")), ".")) =>
        {
            let none = |id: &N| id.kind() == "none";
            let id = keyword_argument(node, "function_id").filter(|id| !none(id));
            let parts = node
                .field("arguments")
                .map(|a| a.named_without(&["comment"]));
            let named = parts
                .unwrap_or_default()
                .iter()
                .all(|part| part.kind() == "keyword_argument");
            match id {
                Some(id) => vec![Asked::Id(id)],
                // `CallRequest(observer=o, ..)` runs the target of the observer: no id here.
                None if named && keyword_argument(node, "observer").is_some() => {
                    vec![Asked::Nothing]
                }
                None => unread,
            }
        }
        "identifier" => match bound_to(scopes, node, &node.text()) {
            Bound::Value(value, scope) if !changed(scopes, scope, node) => {
                asked(scopes, value, steps)
            }
            Bound::Parameter(parameter) => {
                if text(parameter.field("type")) == "str" {
                    vec![Asked::Text]
                } else if scope_of(node).is_none_or(|scope| changed(scopes, scope, node)) {
                    unread
                } else {
                    vec![Asked::Passed(node)]
                }
            }
            _ => unread,
        },
        "conditional_expression" => match node.named_without(&["comment"]).as_slice() {
            [yes, _, no] => [asked(scopes, *yes, steps), asked(scopes, *no, steps)].concat(),
            _ => unread,
        },
        "boolean_operator" => ["left", "right"]
            .into_iter()
            .filter_map(|part| node.field(part))
            .flat_map(|part| asked(scopes, part, steps))
            .collect(),
        "string" | "concatenated_string" => vec![Asked::Text],
        "integer"
        | "float"
        | "true"
        | "false"
        | "none"
        | "list"
        | "tuple"
        | "set"
        | "lambda"
        | "not_operator"
        | "comparison_operator"
        | "list_comprehension" => vec![Asked::Nothing],
        _ => unread,
    }
}

/// The ids that a dict gives: the last `function_id` of its keys, in their
/// order. A `**` after it can give another one.
fn id_of<'a>(scopes: &Scopes<'a>, dict: N<'a>, steps: usize) -> Vec<Asked<'a>> {
    let mut found = vec![Asked::Nothing];
    for part in dict.named_without(&["comment"]) {
        if part.kind() == "pair" {
            match (key_name(part.field("key")), part.field("value")) {
                (Some(key), _) if key != "function_id" => {}
                (Some(_), Some(value)) => found = vec![Asked::Id(value)],
                _ => found.push(Asked::Unread(part)),
            }
        } else {
            let more = match part.named_without(&["comment"]).first() {
                Some(value) => asked(scopes, *value, steps),
                None => vec![Asked::Unread(part)],
            };
            if more.iter().all(|part| matches!(part, Asked::Id(_))) {
                found.clear();
            }
            found.extend(more);
        }
    }
    found
}

/// The text of a key. None for one that the code computes, or with an escape.
fn key_name(key: Option<N>) -> Option<String> {
    unquote(key).filter(|name| !name.contains('\\'))
}

/// What `name` is at `node`, in the nearest scope that binds it.
pub(super) fn bound_to<'a>(scopes: &Scopes<'a>, node: N<'a>, name: &str) -> Bound<'a> {
    bound_in(scopes, node, name).0
}

/// [`bound_to`], and the scope that binds the name.
pub(super) fn bound_in<'a>(scopes: &Scopes<'a>, node: N<'a>, name: &str) -> (Bound<'a>, N<'a>) {
    let name = nfkc(name);
    let mut nested = false; // the name is in a function in the scope
    let around = scopes.around(node);
    let mut scopes_around = around.into_iter().filter(|p| p.is(&SCOPES));
    loop {
        let around = scopes_around.next();
        let scope = around.unwrap_or(scopes.root);
        let declared = scopes.of(scope, declared_in);
        // A default value, an annotation, and the first iterable of a comprehension
        // run in the scope around: not known here.
        if around.is_some() && !scope.is(&SCOPE_KINDS) {
            if declared.names.contains(&name) {
                return (Bound::Other, scope);
            }
            nested = true;
            continue;
        }
        let class = scope.kind() == "class_definition";
        let body = match around {
            None => Some(scope),
            Some(scope) => scope.field("body"),
        };
        let mut found = Vec::new();
        if !(class && nested) && body.is_some_and(|body| within(node, body)) {
            if declared.shared.contains(&name) {
                return (Bound::Other, scope);
            }
            for parameter in declared.parameters.get(&name).into_iter().flatten() {
                found.push(if nested { Bound::Other } else { *parameter });
            }
            found.extend(declared.bindings.get(&name).into_iter().flatten());
        }
        // `r: CallRequest` makes `r` a name of the function. A class reads the one around it.
        let no_value = scope.kind() == "function_definition"
            && body.is_some_and(|body| within(node, body))
            && declared.bindings.contains_key(&name);
        match found.as_slice() {
            [one] => return (*one, scope),
            [] if around.is_none() => return (Bound::Outside, scope),
            [] if no_value => return (Bound::Other, scope),
            [] => {}
            // `try: from .ids import SAVE`, `except ImportError: from ids import SAVE`
            all if all.iter().all(|bound| matches!(bound, Bound::Outside)) => {
                return (Bound::Outside, scope);
            }
            _ => return (Bound::Other, scope),
        }
        nested |= !class;
    }
}

/// The scope that has the name `name` of `node`. With `global name` or `nonlocal name` in a function,
/// it is one around the function.
pub(super) fn declaring<'a>(scopes: &Scopes<'a>, node: N<'a>, name: &str) -> N<'a> {
    let name = nfkc(name);
    let mut at = node;
    loop {
        let scope = bound_in(scopes, at, &name).1;
        let names = |of: N| of.named().iter().any(|one| nfkc(&one.text()) == name);
        let is_outer = |of: N| {
            of.is(&["global_statement", "nonlocal_statement"])
                && names(of)
                && scope_around(of).is_some_and(|around| around.same(scope))
        };
        let is_shared = scopes.of(scope, declared_in).shared.contains(&name);
        if scope.same(scopes.root) || !is_shared || !scope.walk().any(is_outer) {
            return scope;
        }
        at = scope;
    }
}

/// The names that a scope binds: a module, a function, a class or a comprehension.
fn declared_in(scope: N) -> Declared {
    let mut out = Declared::default();
    let body = match scope.kind() {
        "module" => Some(scope),
        _ if scope.is(&SCOPE_KINDS) => scope.field("body"),
        _ => {
            let mut names = Vec::new();
            for clause in scope.named() {
                if clause.kind() == "for_in_clause" {
                    targets(clause.field("left"), &mut names);
                }
            }
            out.names.extend(names);
            return out;
        }
    };
    let mut names = Vec::new();
    parameter_names(scope.field("parameters"), &mut names);
    let parameters = scope.field("parameters").map(|p| p.named());
    let parameters = parameters.unwrap_or_default();
    for name in names {
        let parameter = parameters
            .iter()
            .find(|p| nfkc(&parameter_name(**p)) == name);
        let bound = parameter.map_or(Bound::Other, |p| Bound::Parameter(*p));
        out.parameters.insert(name, vec![bound]);
    }
    let names = |n: N, out: &mut HashSet<String>| {
        let names = n.walk().filter(|i| i.kind() == "identifier");
        out.extend(names.map(|i| nfkc(&i.text())));
    };
    let mut todo: Vec<N> = body.into_iter().collect();
    while let Some(n) = todo.pop() {
        let mut bound = Vec::new();
        let value = match n.kind() {
            // The name is of another scope, or another function changes it. `case r:` binds `r`.
            "global_statement" | "nonlocal_statement" | "case_pattern" => {
                names(n, &mut out.shared);
                Some(Bound::Other)
            }
            "import_statement" | "import_from_statement" => {
                binds(n, &mut bound);
                bound.sort();
                bound.dedup();
                for (name, module, _) in import_names(n) {
                    out.modules.entry(name).or_default().push(module);
                }
                Some(Bound::Outside)
            }
            "assignment" if n.field("left").is_some_and(|l| l.kind() == "identifier") => {
                binds(n, &mut bound);
                // `r: CallRequest` gives no value.
                n.field("right").map(|value| match value.kind() {
                    "assignment" => Bound::Other,
                    _ => Bound::Value(value, scope),
                })
            }
            _ => {
                binds(n, &mut bound);
                Some(Bound::Other)
            }
        };
        for name in bound {
            out.bindings.entry(name).or_default().extend(value);
        }
        // A nested function or class has its own scope. It can write the
        // name with `global` and `nonlocal`.
        if !n.is(&SCOPE_KINDS) {
            todo.extend(n.named());
        } else if scope.kind() != "class_definition" {
            for statement in n.walk() {
                if statement.is(&["global_statement", "nonlocal_statement"]) {
                    names(statement, &mut out.shared);
                }
            }
        }
    }
    out
}

/// The name of a parameter: `a` of `a`, `a=1`, `a: int` and `a: int = 1`.
pub(super) fn parameter_name(parameter: N) -> String {
    let named = || (parameter.kind() == "typed_parameter").then(|| parameter.named());
    let first = parameter
        .field("name")
        .or_else(|| named()?.first().copied());
    first.unwrap_or(parameter).text()
}

/// Code in `scope` can change the object that the name `name` holds: it writes
/// `function_id` or a computed key, or gives the object to other code. Not the
/// use `name`, which the scan follows.
fn changed<'a>(scopes: &Scopes<'a>, scope: N<'a>, name: N<'a>) -> bool {
    let written = nfkc(&name.text());
    scopes.changed(scope, &written, name, || {
        let uses = scopes.uses(uses).named(&written, scope);
        scopes.step(uses.len());
        let uses = uses.into_iter().filter(|_| !scopes.over());
        let changes =
            |node: &N<'a>| !only_read(scopes, *node) && !bound_elsewhere(scopes, *node, scope);
        // One of two is not `name`.
        uses.filter(changes).take(2).collect()
    })
}

/// The name is of a scope in `scope`, and not of `scope`.
fn bound_elsewhere<'a>(scopes: &Scopes<'a>, node: N<'a>, scope: N<'a>) -> bool {
    match bound_to(scopes, node, &node.text()) {
        Bound::Value(_, of) => !of.same(scope),
        Bound::Parameter(_) => scope_of(node).is_some_and(|of| !of.same(scope)),
        _ => false,
    }
}

/// The largest expression around `node` whose value can be the one of `node`, as
/// `(r)`, `r if p else q` and `r or q`, and the nodes around it.
fn whole_value<'a>(scopes: &Scopes<'a>, mut node: N<'a>) -> (N<'a>, Vec<N<'a>>) {
    let mut around = scopes.around(node);
    let part_of = |p: &&N| {
        p.is(&[
            "parenthesized_expression",
            "await",
            "boolean_operator",
            "conditional_expression",
        ])
    };
    let parts = around.iter().take_while(part_of).count();
    if let Some(last) = parts.checked_sub(1) {
        node = around[last];
    }
    scopes.step(parts / 2);
    around.drain(..parts);
    (node, around)
}

/// The use of a name reads the object, or writes a key that is not `function_id`.
fn only_read<'a>(scopes: &Scopes<'a>, name: N<'a>) -> bool {
    let (node, around) = whole_value(scopes, name);
    let Some(&parent) = around.first() else {
        return false;
    };
    let is = |field: &str| parent.field(field).is_some_and(|f| f.same(node));
    let client = |arguments: Option<N<'a>>| {
        let call = arguments.filter(|a| a.kind() == "argument_list");
        call.and_then(N::parent).is_some_and(|call| {
            call.field("function").is_some_and(|function| {
                is_client_call(scopes, function) && call_reads(scopes, function)
                    || ["print", "len", "str", "repr", "json.dumps"]
                        .contains(&function.text().as_str())
            })
        })
    };
    match parent.kind() {
        "assignment" => is("left"),
        "attribute" if is("attribute") => true, // `x.r` is another name
        "attribute" | "subscript" => {
            let around = parent.parent();
            let key = match parent.kind() {
                "attribute" => Some(nfkc(&text(parent.field("attribute")))),
                _ => key_name(parent.field("subscript")),
            };
            let around_is = |field: &str| {
                around.is_some_and(|a| a.field(field).is_some_and(|f| f.same(parent)))
            };
            let kind = around.map(N::kind).unwrap_or_default();
            if parent.kind() == "subscript" && !is("value") {
                return true;
            }
            match kind {
                // `r.update(..)` changes the dict.
                "call" => key.is_some_and(|key| {
                    ["get", "items", "keys", "values", "copy", "model_dump"].contains(&key.as_str())
                }),
                "assignment" | "augmented_assignment" | "for_statement" if around_is("left") => {
                    key.is_some_and(|key| key != "function_id")
                }
                "delete_statement" | "pattern_list" | "tuple_pattern" | "list_pattern"
                | "expression_list" | "as_pattern_target" => {
                    key.is_some_and(|key| key != "function_id")
                }
                _ => true,
            }
        }
        "keyword_argument" => is("name") || client(parent.parent()),
        "argument_list" => client(Some(parent)),
        "parameters"
        | "lambda_parameters"
        | "typed_parameter"
        | "dictionary_splat"
        | "comparison_operator"
        | "not_operator"
        | "if_statement"
        | "expression_statement"
        | "interpolation" => true,
        "default_parameter" | "typed_default_parameter" => is("name"),
        _ => false,
    }
}

pub(super) fn constants<'a>(root: N<'a>) -> Vec<(N<'a>, String, String)> {
    let mut out = Vec::new();
    for node in root.walk() {
        if node.kind() != "assignment" {
            continue;
        }
        let value = unquote(node.field("right"));
        let left = node.field("left");
        if let (Some(value), Some(left)) = (value, left)
            && left.kind() == "identifier"
        {
            out.push((node, left.text(), value));
        }
    }
    out
}

pub(super) fn function_name(node: N) -> Option<String> {
    let parent = node.parent()?;
    // `{"send": lambda x: ..}`
    if parent.kind() == "pair" && parent.field("value").is_some_and(|value| value.same(node)) {
        return unquote(parent.field("key"));
    }
    let left = Some(parent).filter(|p| p.kind() == "assignment")?;
    let left = left.field("left")?;
    // `self.send = lambda x: ..` is a method of the object.
    Some(text(left.field("attribute").or(Some(left))))
}

/// The condition with the `lambda` as one of its values: `other or (lambda x: ..)`. Without one,
/// the node.
pub(super) fn value_with(node: N) -> N {
    let mut out = node;
    while let Some(up) = out.parent() {
        let is_test = |of: &N| of.same(out);
        match up.kind() {
            "boolean_operator" | "parenthesized_expression" => {}
            "conditional_expression" if !up.named().get(1).is_some_and(is_test) => {}
            _ => break,
        }
        out = up;
    }
    out
}

/// The `lambda` is the value of an attribute or of a key: `self.send = lambda x: ..`.
pub(super) fn of_attribute(node: N) -> bool {
    let left = node.parent().and_then(|p| p.field("left"));
    left.is_some_and(|left| left.kind() == "attribute")
        || node.parent().is_some_and(|p| p.kind() == "pair")
}

/// The function, lambda or class around a node, or None at the top of the module.
/// The scope runs the node: it is in the body. A default value, an
/// annotation or a base class runs in the scope around.
fn scope_around(node: N) -> Option<N> {
    let mut part = node.parent();
    while let Some(p) = part {
        if p.is(&SCOPE_KINDS) && p.field("body").is_some_and(|body| within(node, body)) {
            return Some(p);
        }
        part = p.parent();
    }
    None
}

const SCOPE_KINDS: [&str; 3] = ["function_definition", "lambda", "class_definition"];

/// The `def` or `lambda` is in a class body, and in no function of it: a method.
pub(super) fn in_class_body(node: N) -> bool {
    scope_around(node).is_some_and(|scope| scope.kind() == "class_definition")
}

/// What the node says about the class that it names (see [`Makes`]).
pub(super) fn makes<'a>(scopes: &Scopes<'a>, node: N<'a>) -> Option<Makes> {
    if !node.is(&["identifier", "attribute"]) {
        return None;
    }
    let around = scopes.around(node);
    let parent = *around.first()?;
    let is = |field: &str| parent.field(field).is_some_and(|f| f.same(node));
    let is_called = parent.kind() == "call" && is("function");
    let written = node.text();
    if written == "cls" || written == "self.__class__" {
        let is_given = parent.kind() == "argument_list" && written == "cls";
        return (is_called || is_given).then_some(Makes::Own);
    }
    if written == "type" && is_called {
        // `type(self)()`
        let call = around.get(1)?;
        let is_made =
            call.kind() == "call" && call.field("function").is_some_and(|f| f.same(parent));
        return is_made.then_some(Makes::Own);
    }
    if is_called {
        return Some(Makes::Object);
    }
    // `fx[Write[Notes]](x)` only gives its value.
    if parent.kind() == "subscript" && is("value") && written == "fx" {
        return None;
    }
    if parent.kind() == "attribute" && is("object") {
        let call = around.get(1)?;
        let is_called =
            call.kind() == "call" && call.field("function").is_some_and(|f| f.same(parent));
        return is_called.then_some(Makes::Member);
    }
    // `x: Store`, `except Store:`, `isinstance(x, Store)`, `type(x) is Store`.
    let is_name = |part: &&N| {
        part.is(&[
            "case_pattern",
            "class_pattern",
            "comparison_operator",
            "dotted_name",
            "except_clause",
            "global_statement",
            "nonlocal_statement",
            "parameters",
            "type",
        ])
    };
    let is_whole = |part: &&N| !part.is(&["as_pattern", "binary_operator", "list", "tuple"]);
    if around.iter().find(is_whole).as_ref().is_some_and(is_name) {
        return None;
    }
    let only_reads = around
        .iter()
        .find(|part| part.kind() == "call")
        .is_some_and(|call| {
            let name = text(call.field("function"));
            around.iter().any(|part| part.kind() == "argument_list")
                && [
                    "cast",
                    "getattr",
                    "hasattr",
                    "isinstance",
                    "issubclass",
                    "typing.cast",
                ]
                .contains(&name.as_str())
        });
    let is_new_name = (parent.is(&[
        "class_definition",
        "function_definition",
        "keyword_argument",
    ]) && is("name"))
        || parent.is(&["assignment", "augmented_assignment", "for_statement"]) && is("left")
        || parent.is(&["default_parameter", "typed_default_parameter"]) && is("name");
    let is_data = node.kind() == "attribute" && !starts_upper(&member(node)?);
    (!only_reads && !is_new_name && !is_data).then_some(Makes::Object)
}

/// See [`Lang::decorators`].
pub(super) fn decorators(function: N) -> Vec<N> {
    let mut out = Vec::new();
    let mut up = Some(function);
    while let Some(node) = up {
        let of = node.parent().filter(|p| p.kind() == "decorated_definition");
        out.extend((of.map(N::named).into_iter().flatten()).filter(|n| n.kind() == "decorator"));
        // The class with the method.
        let class = scope_around(node).filter(|scope| scope.kind() == "class_definition");
        up = class.filter(|_| node.kind() != "lambda");
    }
    out
}

/// The `def` has a decorator, which gets the function as a value and can put
/// it in an object; not the `fn` decorator of the SDK (`sdk`).
pub(super) fn decorated(node: N, sdk: impl Fn(N) -> bool) -> bool {
    node.parent().is_some_and(|p| {
        p.kind() == "decorated_definition"
            && p.named()
                .into_iter()
                .any(|d| d.kind() == "decorator" && !sdk(d))
    })
}

/// The names in a class body, and in no function of it, into `out` as
/// (file, start, end): a class body reads the functions of the class by
/// their bare names. Not the name of a `def` or a `class`. One walk per file.
pub(super) fn class_body_names(root: N, file: usize, out: &mut HashSet<(usize, usize, usize)>) {
    // (node, in a class body, the name of a `def` or a `class`)
    let mut todo = vec![(root, false, false)];
    while let Some((node, in_class, name)) = todo.pop() {
        if in_class && !name && node.kind() == "identifier" {
            out.insert((file, node.start(), node.end()));
        }
        let scope = node.is(&SCOPE_KINDS);
        let body = scope.then(|| node.field("body")).flatten();
        let own_name = scope.then(|| node.field("name")).flatten();
        for child in node.children() {
            let in_class = match body {
                Some(body) if body.same(child) => node.kind() == "class_definition",
                _ => in_class,
            };
            let name = own_name.is_some_and(|n| n.same(child));
            todo.push((child, in_class, name));
        }
    }
}

/// The node is at the top of its module: in no function and no class.
pub(super) fn at_top(node: N) -> bool {
    scope_around(node).is_none()
}

/// The names that the file uses as a value (see `Held::values`): each name
/// but the callee of a call, a member name, the name of a `def`, a `class`, a
/// keyword argument or of the target of an assignment, and a name in an import.
pub(super) fn values(root: N, handler: &dyn Fn(N) -> bool, out: &mut HashSet<String>) {
    for (node, parent, import) in walk_down(root, &IMPORTS) {
        if node.kind() != "identifier"
            || import.is_some()
            || is_field(node, parent, "call", "function")
            || is_field(node, parent, "attribute", "attribute")
            || is_field(node, parent, "function_definition", "name")
            || is_field(node, parent, "class_definition", "name")
            || is_field(node, parent, "keyword_argument", "name")
            || is_field(node, parent, "assignment", "left")
        {
            continue;
        }
        if handler(node) {
            continue;
        }
        out.insert(node.text());
    }
}

const IMPORTS: [&str; 3] = [
    "import_statement",
    "import_from_statement",
    "future_import_statement",
];

/// The names in the imports of the file, into `imported`. True when the file
/// imports a module by a computed name (see `Held::dynamic`).
pub(crate) fn imports(root: N, imported: &mut HashSet<String>) -> bool {
    let mut dynamic = false;
    for (node, parent, import) in walk_down(root, &IMPORTS) {
        if node.kind() != "identifier" {
            continue;
        }
        let name = node.text();
        if import.is_some() {
            imported.insert(name.clone());
        }
        // `sys.modules`, `from sys import modules`.
        let sys_modules = name == "modules"
            && ((is_field(node, parent, "attribute", "attribute")
                && parent.is_some_and(|p| text(p.field("object")) == "sys"))
                || import.is_some_and(|statement| {
                    statement.kind() == "import_from_statement"
                        && text(statement.field("module_name")) == "sys"
                }));
        dynamic |= sys_modules
            || [
                "importlib",
                "import_module",
                "__import__",
                "runpy",
                "__main__",
            ]
            .contains(&name.as_str());
    }
    dynamic
}

/// The names that an import can give the module of the file `name` (a path
/// from the worker folder): `helpers` for `app/helpers.py`, `app` for
/// `app/__init__.py`. Empty at the top of the worker: no import names it.
pub(super) fn module_names(name: &str) -> Vec<String> {
    let path = std::path::Path::new(name);
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or_default();
    if stem != "__init__" {
        return vec![stem.to_string()];
    }
    path.parent()
        .and_then(|folder| folder.file_name())
        .and_then(|folder| folder.to_str())
        .map(|folder| vec![folder.to_string()])
        .unwrap_or_default()
}

/// The parameters of a function, without `self` and `cls`. A parameter after
/// `*args` or a bare `*` has no place: a caller gives it only by its name. `/`,
/// `**kwargs` and comments are not parameters that a caller fills by place.
pub(super) fn params(node: N) -> Vec<Param> {
    let mut out = Vec::new();
    let mut keyword_only = false;
    for p in node
        .field("parameters")
        .map(|p| p.named())
        .unwrap_or_default()
    {
        // `*args: int` and `**kw: dict` are typed parameters around the splat.
        let inner = if p.kind() == "typed_parameter" {
            p.named().first().copied().unwrap_or(p)
        } else {
            p
        };
        match inner.kind() {
            "list_splat_pattern" | "keyword_separator" => {
                keyword_only = true;
                continue;
            }
            "dictionary_splat_pattern" | "positional_separator" | "comment" => continue,
            _ => {}
        }
        let name = parameter_name(p);
        if name == "self" || name == "cls" {
            continue;
        }
        let at = (!keyword_only).then(|| out.iter().filter(|q: &&Param| q.at.is_some()).count());
        out.push(Param {
            name,
            at,
            by_name: true,
            omissible: p.is(&["default_parameter", "typed_default_parameter"]),
        });
    }
    out
}

/// The parameter of a method that has its object or its class: `self` of `def tool(self, run)`.
pub(super) fn receiver(function: N) -> Option<String> {
    let first = function.field("parameters")?.named().first().copied()?;
    in_class_body(function).then(|| parameter_name(first))
}

/// The value of the argument `key=value` of a call, or None.
pub(super) fn keyword_argument<'a>(call: N<'a>, key: &str) -> Option<N<'a>> {
    call.field("arguments")?
        .named()
        .into_iter()
        .filter(|arg| arg.kind() == "keyword_argument")
        .find(|arg| text(arg.field("name")) == key)
        .and_then(|arg| arg.field("value"))
}

pub(super) fn binding_calls<'a>(root: N<'a>, bindings: &Bindings) -> Vec<(N<'a>, String)> {
    // A call through a binding, with each form of import, of the library or of the demo module:
    //   from worker_clients import state         state.set(payload), state.set_async(payload)
    //   from worker_clients import state as s    s.set(payload)
    //   import worker_clients                    worker_clients.state.set(payload)
    //   import worker_clients as w               w.state.set(payload)
    //   from worker_clients import *             state.set(payload)
    //   from worker_clients.state import set     set(payload), with `as`
    //   import worker_clients.state as s         s.set(payload)
    //   from workers import notes                notes.get(payload)
    //   from .workers import notes               notes.get(payload)
    // And with one client: with_client(other).state.set(payload).
    // Python reads each name in NFKC: `ｓｔａｔｅ` is `state`.
    let bindings = nfkc_bindings(bindings);
    // The names that `from worker_clients import *` binds: the modules and `with_client`.
    let exported: HashSet<String> = bindings
        .names
        .keys()
        .filter_map(|path| path.first().cloned())
        .chain(["with_client".to_string()])
        .collect();
    // What the top level of the file does to its names, in order. An import
    // of the library in a function is that function's (see `local_binding`).
    let mut events: Vec<(usize, Event)> = Vec::new();
    let mut in_functions: HashSet<String> = HashSet::new(); // the names of those imports
    for node in root.walk() {
        let bound = bindings_of(node);
        let star = node.kind() == "import_from_statement"
            && library_path(&nfkc(&text(node.field("module_name"))))
                .is_some_and(|prefix| prefix.is_empty())
            && node
                .named()
                .iter()
                .any(|part| part.kind() == "wildcard_import");
        if bound.is_empty() && !star {
            continue;
        }
        if scope_of(node).is_some() {
            in_functions.extend(
                bound
                    .into_iter()
                    .filter_map(|(_, name, path)| path.map(|_| name)),
            );
            continue;
        }
        events.extend(bound.into_iter().map(|(at, name, path)| match path {
            Some(path) => (at, Event::Library(name, path)),
            None => (at, Event::Other(name)),
        }));
        if star {
            events.push((bound_at(node), Event::Star));
        }
    }
    // A node binds at its end, and a node in it can end before: the events go
    // in the order of their places.
    events.sort_by_key(|(at, _)| *at);
    let library_names: HashSet<&str> = events
        .iter()
        .filter_map(|(_, event)| match event {
            Event::Library(name, _) => Some(name.as_str()),
            _ => None,
        })
        .collect();
    let star = events.iter().any(|(_, event)| matches!(event, Event::Star));
    if library_names.is_empty() && !star && in_functions.is_empty() {
        return Vec::new();
    }
    let module_at = |at: usize| {
        let mut module = Module::default();
        for (_, event) in events.iter().take_while(|(end, _)| *end <= at) {
            module.apply(event, &exported);
        }
        module
    };
    let end = module_at(usize::MAX);
    // The path of a name of the file in the module of the bindings, when
    // `wanted` takes it. The top level runs in order; a function runs after it.
    let path_of = |first: N, rest: Vec<String>, wanted: &dyn Fn(&[String]) -> bool| {
        let name = nfkc(&first.text());
        // Most calls are no call of the library: the module and the scopes are
        // read for the others only.
        if !library_names.contains(name.as_str())
            && !(star && exported.contains(&name))
            && !in_functions.contains(&name)
        {
            return None;
        }
        let now;
        let module = if runs_at_load(first) {
            now = module_at(first.start());
            &now
        } else {
            &end
        };
        let from_module = module.path(&name, &rest).filter(|path| wanted(path));
        if from_module.is_none() && !in_functions.contains(&name) {
            return None;
        }
        match local_binding(first, &name, bindings_of) {
            Some(Local::Hidden) => None,
            Some(Local::Library(prefix)) => Some(prefix.into_iter().chain(rest).collect())
                .filter(|path: &Vec<String>| wanted(path)),
            None => from_module,
        }
    };
    let mut out = Vec::new();
    for node in root.walk() {
        if node.kind() != "call" {
            continue;
        }
        // `set(payload)` after `from worker_clients.state import set` has no members.
        let (part, members) = attributes(node.field("function"));
        if let Some(p) = part.filter(|p| p.kind() == "call") {
            // The chain starts at a call. `with_client(other)` gives the bindings with one client.
            let Some(id) = bound(&bindings, &members) else {
                continue;
            };
            let (maker, made) = attributes(p.field("function"));
            let made = maker
                .filter(|m| m.kind() == "identifier")
                .and_then(|m| path_of(m, made, &|path| path == ["with_client"]));
            if made.is_some() {
                out.push((node, id));
            }
            continue;
        }
        let Some(start) = part.filter(|p| p.kind() == "identifier") else {
            continue;
        };
        let wanted = |path: &[String]| bound(&bindings, path).is_some();
        if let Some(path) = path_of(start, members, &wanted)
            && let Some(id) = bound(&bindings, &path)
        {
            out.push((node, id));
        }
    }
    out
}

/// Each `fn` definition: a `def` or `async def` with the decorator `fn` of the SDK:
///
/// ```text
/// from iii import fn               @fn, @fn(description="x")
/// from iii import fn as define     @define(function_id="orders::create")
/// import iii                       @iii.fn, @iii.fn(...), with `as`
/// ```
///
/// The import is at the top of the file, or in a function or a class around
/// the definition. The id is `function_id=`, else the name of the function.
/// A `**options` argument can hold `function_id`, and a decorator under `@fn`
/// gives it another function, with another `__name__`: then the id is not known.
pub(super) fn fn_sites<'a>(root: N<'a>) -> Vec<Site<'a>> {
    let mut names = Vec::new(); // the names of `fn` at the top of the file
    let mut modules = Vec::new(); // the names of the SDK module at the top of the file
    let mut imported = false; // the file imports the SDK
    for node in root.walk() {
        let imports = sdk_imports(node);
        imported |= imports.iter().any(|(_, path)| path.is_some());
        if imports.is_empty() || in_scope(node) {
            continue;
        }
        for (bound, path) in imports {
            match path.as_deref() {
                Some([_]) => modules.push(bound),
                Some(_) => names.push(bound),
                None => {}
            }
        }
    }
    if !imported {
        return Vec::new();
    }
    let fn_path = [SDK.to_string(), "fn".to_string()];
    let mut out = Vec::new();
    for node in root.walk() {
        if node.kind() != "decorated_definition" {
            continue;
        }
        let Some(handler) = node
            .field("definition")
            .filter(|d| d.kind() == "function_definition")
        else {
            continue;
        };
        let decorators: Vec<N> = node
            .named()
            .into_iter()
            .filter(|d| d.kind() == "decorator")
            .collect();
        for (index, &decorator) in decorators.iter().enumerate() {
            let Some(&expression) = decorator.named().first() else {
                continue;
            };
            let call = (expression.kind() == "call").then_some(expression);
            let callee = call.map_or(Some(expression), |call| call.field("function"));
            // The name that the decorator starts at: `fn` or `define`, or the module of
            // `iii.fn`; its path in the SDK, and whether the top of the file imports it.
            let (head, wanted, at_top) = match callee {
                Some(f) if f.kind() == "identifier" => {
                    (f, &fn_path[..], names.contains(&nfkc(&f.text())))
                }
                Some(f) if f.kind() == "attribute" && nfkc(&text(f.field("attribute"))) == "fn" => {
                    match f.field("object") {
                        Some(o) if o.kind() == "identifier" => {
                            (o, &fn_path[..1], modules.contains(&nfkc(&o.text())))
                        }
                        _ => continue,
                    }
                }
                _ => continue,
            };
            // A function or a class around the definition can import the SDK, or
            // bind the name to another value.
            match local_binding(head, &nfkc(&head.text()), sdk_bindings_of) {
                Some(Local::Library(path)) if path == wanted => {}
                None if at_top => {}
                _ => continue,
            }
            let arguments = call
                .and_then(|call| call.field("arguments"))
                .map(|args| args.named())
                .unwrap_or_default();
            let innermost = index + 1 == decorators.len();
            let id = match call.and_then(|call| keyword_argument(call, "function_id")) {
                Some(value) => Id::Written(value),
                None if arguments.iter().any(|a| a.kind() == "dictionary_splat") => Id::Unknown,
                None if !innermost => Id::Unknown,
                None => Id::Inferred(nfkc(&text(handler.field("name")))),
            };
            out.push(Site {
                call: decorator,
                id,
                handler,
            });
        }
    }
    out
}

/// The names that an import binds, with the path in the SDK of each one:
/// `["iii"]` for the module, `["iii", "fn"]` for `fn`, None for another value.
fn sdk_imports(node: N) -> Vec<(String, Option<Vec<String>>)> {
    let mut out = Vec::new();
    if node.kind() == "import_from_statement" {
        let from_sdk = nfkc(&text(node.field("module_name"))) == SDK;
        for part in node.fields("name") {
            let (name, alias) = match part.kind() {
                "aliased_import" => (part.field("name"), part.field("alias")),
                _ => (Some(part), Some(part)),
            };
            let name = nfkc(&text(name));
            let path = (from_sdk && name == "fn").then(|| vec![SDK.to_string(), name]);
            out.push((nfkc(&text(alias)), path));
        }
    } else if node.kind() == "import_statement" {
        // `import iii` and `import iii.fx` bind `iii`; `import iii as sdk` binds `sdk`.
        for part in node.fields("name") {
            let (bound, sdk) = match part.kind() {
                "aliased_import" => (
                    nfkc(&text(part.field("alias"))),
                    nfkc(&text(part.field("name"))) == SDK,
                ),
                _ => {
                    let module = nfkc(&part.text());
                    let first = module.split('.').next().unwrap_or_default().to_string();
                    let sdk = first == SDK;
                    (first, sdk)
                }
            };
            out.push((bound, sdk.then(|| vec![SDK.to_string()])));
        }
    }
    out
}

/// The names that a statement binds, as [`bindings_of`] gives them, with the
/// path in the SDK of each import of it.
fn sdk_bindings_of(node: N) -> Vec<Binding> {
    let at = bound_at(node);
    if node.is(&["import_statement", "import_from_statement"]) {
        return sdk_imports(node)
            .into_iter()
            .map(|(name, path)| (at, name, path))
            .collect();
    }
    let mut other = Vec::new();
    binds(node, &mut other);
    other.into_iter().map(|name| (at, name, None)).collect()
}

/// The node is in a function or a class: a name that it binds is not one of the file.
fn in_scope(node: N) -> bool {
    let mut part = node.parent();
    while let Some(p) = part {
        if p.is(&["function_definition", "lambda", "class_definition"]) {
            return true;
        }
        part = p.parent();
    }
    false
}

/// What a statement at the top level of the file does to one of its names.
enum Event {
    /// The name is the library at this path.
    Library(String, Vec<String>),
    /// The name is another value: an import of another module, an assignment, a `def`.
    Other(String),
    /// `from worker_clients import *`.
    Star,
}

/// The names of the top level of the file at one place.
#[derive(Default)]
struct Module {
    /// {a name: its path in the module of the bindings}
    names: HashMap<String, Vec<String>>,
    star: bool,
    /// The names bound again after the `*`.
    rebound: HashSet<String>,
}

impl Module {
    fn apply(&mut self, event: &Event, exported: &HashSet<String>) {
        match event {
            Event::Library(name, path) => {
                self.names.insert(name.clone(), path.clone());
            }
            Event::Other(name) => {
                self.names.remove(name);
                self.rebound.insert(name.clone());
            }
            Event::Star => {
                // The `*` binds again each name that it exports.
                self.star = true;
                self.rebound.clear();
                self.names.retain(|name, _| !exported.contains(name));
            }
        }
    }

    fn path(&self, name: &str, rest: &[String]) -> Option<Vec<String>> {
        let prefix = match self.names.get(name) {
            Some(prefix) => prefix.clone(),
            None if self.star && !self.rebound.contains(name) => vec![name.to_string()],
            None => return None,
        };
        Some(prefix.into_iter().chain(rest.iter().cloned()).collect())
    }
}

/// A name that a statement binds: (where, the name, its path in the library
/// or the SDK, None for another value).
type Binding = (usize, String, Option<Vec<String>>);

/// How a function around a node binds a name.
enum Local {
    /// To another value: a parameter, an assignment, an import of another module.
    Hidden,
    /// To the library, with an import in the function.
    Library(Vec<String>),
}

/// The code of a node runs when the module loads: it is in the body of no
/// function. A default value runs when its `def` runs.
fn runs_at_load(node: N) -> bool {
    let mut part = node.parent();
    while let Some(p) = part {
        if p.is(&["function_definition", "lambda"])
            && p.field("body").is_some_and(|body| within(node, body))
        {
            return false;
        }
        part = p.parent();
    }
    true
}

/// The names that a node binds, in their order, each with its place and its
/// path in the library (None: another value). The clauses of `import a as s,
/// b as s` are in their order: the last one binds `s`.
fn bindings_of(node: N) -> Vec<Binding> {
    let at = bound_at(node);
    if node.kind() == "import_statement" {
        return node
            .named()
            .into_iter()
            .map(|part| {
                let (name, path) = import_clause(part);
                (at, name, path)
            })
            .collect();
    }
    let mut other = Vec::new();
    binds(node, &mut other);
    let mut library = HashMap::new();
    library_imports(node, &mut library);
    other
        .into_iter()
        .map(|name| (at, name, None))
        .chain(
            library
                .into_iter()
                .map(|(name, path)| (at, name, Some(path))),
        )
        .collect()
}

/// The name that one clause of `import` binds, and its path in the library
/// (None: another module).
fn import_clause(part: N) -> (String, Option<Vec<String>>) {
    let aliased = part.kind() == "aliased_import";
    let name = nfkc(&if aliased {
        text(part.field("name"))
    } else {
        part.text()
    });
    let path = import_of(&name, aliased);
    let bound = if aliased {
        nfkc(&text(part.field("alias")))
    } else {
        name.split('.').next().unwrap_or_default().to_string()
    };
    (bound, path)
}

/// The place where a node binds its names: its end. A `for` binds its target
/// before its body, after the value it reads.
fn bound_at(node: N) -> usize {
    match node
        .field("right")
        .filter(|_| node.kind() == "for_statement")
    {
        Some(right) => right.end(),
        None => node.end(),
    }
}

/// A name in NFKC, as Python reads it.
pub(crate) fn nfkc(name: &str) -> String {
    if name.is_ascii() {
        return name.to_string();
    }
    icu_normalizer::ComposingNormalizerBorrowed::new_nfkc()
        .normalize(name)
        .into_owned()
}

/// The bindings with each name in NFKC. Two ids of one NFKC path give no name.
fn nfkc_bindings(bindings: &Bindings) -> Bindings {
    let mut names: BTreeMap<Vec<String>, Option<String>> = BTreeMap::new();
    for (path, id) in &bindings.names {
        let path = path.iter().map(|part| nfkc(part)).collect();
        names
            .entry(path)
            .and_modify(|known| {
                if known.as_ref() != Some(id) {
                    *known = None;
                }
            })
            .or_insert_with(|| Some(id.clone()));
    }
    names
        .into_iter()
        .filter_map(|(path, id)| Some((path, id?)))
        .collect()
}

/// The function, lambda, class or comprehension around a node, or None in
/// the module.
fn scope_of(node: N) -> Option<N> {
    let mut part = node.parent();
    while let Some(p) = part {
        if p.is(&SCOPES) {
            return Some(p);
        }
        part = p.parent();
    }
    None
}

const SCOPES: [&str; 7] = [
    "function_definition",
    "lambda",
    "class_definition",
    "list_comprehension",
    "set_comprehension",
    "dictionary_comprehension",
    "generator_expression",
];

/// The names that one node binds in its scope: an assignment, a `for`, an
/// `as` (of `with`, `except` and `case`), `:=`, a `def` or `class`, an
/// import of another module.
fn binds(node: N, out: &mut Vec<String>) {
    match node.kind() {
        "assignment" | "augmented_assignment" | "for_statement" => targets(node.field("left"), out),
        "named_expression" => out.push(nfkc(&text(node.field("name")))),
        "as_pattern" => targets(
            node.field("alias")
                .and_then(|alias| alias.named().first().copied()),
            out,
        ),
        "function_definition" | "class_definition" => out.push(nfkc(&text(node.field("name")))),
        "import_statement" => {
            for part in node.named() {
                if let (name, None) = import_clause(part) {
                    out.push(name);
                }
            }
        }
        "import_from_statement"
            if library_path(&nfkc(&text(node.field("module_name")))).is_none() =>
        {
            for part in node.named().into_iter().skip(1) {
                match part.kind() {
                    "aliased_import" => out.push(nfkc(&text(part.field("alias")))),
                    "wildcard_import" => {}
                    _ => out.push(nfkc(&part.text())),
                }
            }
        }
        _ => {}
    }
}

/// The names of an assignment target: `a`, `a, b`, `[a, *b]`. Not `a.b` or `a[0]`.
pub(super) fn targets(node: Option<N>, out: &mut Vec<String>) {
    let Some(node) = node else {
        return;
    };
    match node.kind() {
        "identifier" => out.push(nfkc(&node.text())),
        "pattern_list"
        | "tuple_pattern"
        | "list_pattern"
        | "list_splat_pattern"
        | "parenthesized_expression"
        | "tuple"
        | "list" => {
            for part in node.named() {
                targets(Some(part), out);
            }
        }
        _ => {}
    }
}

/// The names of the parameters of a function or a lambda.
fn parameter_names(parameters: Option<N>, out: &mut Vec<String>) {
    for part in parameters.map(|p| p.named()).unwrap_or_default() {
        names_of_parameter(part, out);
    }
}

/// The name of a parameter, into `out`.
pub(super) fn names_of_parameter(part: N, out: &mut Vec<String>) {
    let name = match part.kind() {
        "identifier" => Some(part),
        "default_parameter" | "typed_default_parameter" => part.field("name"),
        "typed_parameter" | "list_splat_pattern" | "dictionary_splat_pattern" => part
            .named()
            .into_iter()
            .find(|n| n.kind() != "type")
            .and_then(|n| {
                if n.kind() == "identifier" {
                    Some(n)
                } else {
                    n.named().into_iter().find(|i| i.kind() == "identifier")
                }
            }),
        _ => None,
    };
    if let Some(name) = name.filter(|n| n.kind() == "identifier") {
        out.push(nfkc(&name.text()));
    }
}

/// How a scope around `node` binds `name`, or None when the name is the
/// module's. A function or a class body binds it with a parameter, an
/// assignment, a `for`, an `as`, a `def` or an import, unless `global` or
/// `nonlocal`. Its code runs in order: a node in it reads the last binding
/// before the node, and a node in a function in it, which runs later, the
/// last one. A comprehension binds its variables. A default value, an
/// annotation and the first iterable of a comprehension run in the scope
/// around it. A function or a comprehension does not see a class body.
fn local_binding(node: N, name: &str, bindings: fn(N) -> Vec<Binding>) -> Option<Local> {
    let at = node.start();
    let mut later = false; // the node is in a function in the scope
    let mut nested = false; // the node is in a function or a comprehension in the scope
    let mut part = node.parent();
    while let Some(scope) = part {
        part = scope.parent();
        match scope.kind() {
            "function_definition" | "lambda" | "class_definition" => {
                let Some(body) = scope.field("body").filter(|body| within(node, *body)) else {
                    continue;
                };
                let class = scope.kind() == "class_definition";
                if class && nested {
                    continue;
                }
                // The bindings of the name in the scope: None is another value.
                let mut found: Vec<(usize, Option<Vec<String>>)> = Vec::new();
                let mut parameters = Vec::new();
                parameter_names(scope.field("parameters"), &mut parameters);
                if parameters.iter().any(|bound| bound == name) {
                    found.push((scope.start(), None));
                }
                let mut todo = vec![body];
                while let Some(n) = todo.pop() {
                    let names = || n.named().into_iter().map(|i| nfkc(&i.text()));
                    if n.kind() == "global_statement" && names().any(|i| i == name) {
                        return None;
                    }
                    if n.kind() == "nonlocal_statement" && names().any(|i| i == name) {
                        found.clear();
                        break;
                    }
                    found.extend(
                        bindings(n)
                            .into_iter()
                            .filter(|(_, bound, _)| bound == name)
                            .map(|(at, _, path)| (at, path)),
                    );
                    // A nested function, class or comprehension has its own scope;
                    // its name is bound here, and `:=` in a comprehension is too.
                    if !n.is(&["function_definition", "lambda", "class_definition"]) {
                        todo.extend(n.named());
                    }
                }
                found.sort_by_key(|(bound, _)| *bound);
                if !found.is_empty() {
                    let last = if later {
                        found.last()
                    } else {
                        found.iter().rev().find(|(bound, _)| *bound <= at)
                    };
                    match last {
                        Some((_, Some(path))) => return Some(Local::Library(path.clone())),
                        Some((_, None)) => return Some(Local::Hidden),
                        // A class body reads the module for a name that it has not bound yet.
                        None if class => {}
                        // A function has no value yet for its own name.
                        None => return Some(Local::Hidden),
                    }
                }
                // Out of a scope, an outer class body is not seen: not from a
                // function, and not from a class body in it.
                nested = true;
                later |= !class;
            }
            "list_comprehension"
            | "set_comprehension"
            | "dictionary_comprehension"
            | "generator_expression" => {
                let clauses: Vec<N> = scope
                    .named()
                    .into_iter()
                    .filter(|clause| clause.kind() == "for_in_clause")
                    .collect();
                let outside = clauses
                    .first()
                    .and_then(|clause| clause.field("right"))
                    .is_some_and(|first| within(node, first));
                let mut local = Vec::new();
                for clause in clauses {
                    targets(clause.field("left"), &mut local);
                }
                if !outside && local.iter().any(|bound| bound == name) {
                    return Some(Local::Hidden);
                }
                nested |= !outside;
            }
            _ => {}
        }
    }
    None
}

/// The names that an import of the library binds, and their paths.
fn library_imports(node: N, out: &mut HashMap<String, Vec<String>>) {
    if node.kind() == "import_from_statement" {
        let Some(prefix) = library_path(&nfkc(&text(node.field("module_name")))) else {
            return;
        };
        for part in node.named().into_iter().skip(1) {
            let (name, alias) = match part.kind() {
                "aliased_import" => (part.field("name"), part.field("alias")),
                "wildcard_import" => continue,
                _ => (Some(part), Some(part)),
            };
            let path = prefix.iter().cloned().chain([nfkc(&text(name))]).collect();
            out.insert(nfkc(&text(alias)), path);
        }
    } else if node.kind() == "import_statement" {
        for part in node.named() {
            if let (name, Some(path)) = import_clause(part) {
                out.insert(name, path);
            }
        }
    }
}

/// The path in the bindings of the name that `import <name>` binds (`as`:
/// `aliased`). `import worker_clients.state` binds `worker_clients`, and
/// `import worker_clients.state as s` binds `s` to `state`. None for another module.
fn import_of(name: &str, aliased: bool) -> Option<Vec<String>> {
    if aliased {
        return library_path(name);
    }
    let dotted = name.starts_with(&format!("{LIBRARY}."));
    (name == "workers" || name == LIBRARY || dotted).then(Vec::new)
}

/// The path in the bindings of a module: `worker_clients` and the demo module
/// are `[]`, `worker_clients.state` is `[state]`. None for another module.
fn library_path(module: &str) -> Option<Vec<String>> {
    match module {
        LIBRARY | "workers" | ".workers" => Some(Vec::new()),
        _ => module
            .strip_prefix(LIBRARY)?
            .strip_prefix('.')
            .map(|rest| rest.split('.').map(str::to_string).collect()),
    }
}

/// The names of a chain of attributes, in NFKC, and the node it starts at:
/// `a.b.c` is (`a`, [b, c]).
fn attributes(node: Option<N>) -> (Option<N>, Vec<String>) {
    let mut names = Vec::new();
    let mut part = node;
    while let Some(p) = part.filter(|p| p.kind() == "attribute") {
        names.insert(0, nfkc(&text(p.field("attribute"))));
        part = p.field("object");
    }
    (part, names)
}

pub(super) fn markers<'a>(root: N<'a>) -> Vec<(N<'a>, N<'a>)> {
    // fx[E](value)
    let mut out = Vec::new();
    for node in root.walk() {
        if node.kind() != "call" {
            continue;
        }
        if let Some(function) = node.field("function")
            && function.kind() == "subscript"
            && text(function.field("value")) == "fx"
            && let Some(effect) = function.field("subscript")
        {
            out.push((node, effect));
        }
    }
    out
}

pub(super) fn type_definitions(root: N) -> Result<Vec<TypeDefinition>> {
    // class AuditLog(File):
    //     path = "/work/audit.log"
    // class Pg(Host):
    //     address = Fixed("pg.internal", 5432)
    let mut out = Vec::new();
    for node in root.walk() {
        if node.kind() != "class_definition" {
            continue;
        }
        let kind = node
            .field("superclasses")
            .and_then(|bases| bases.named().first().copied())
            .map(|base| last_part(&base.text(), ".").to_string());
        let Some(kind) = kind else {
            continue;
        };
        // Only the fields of an effect definition are read: `MAX = 18446744073709551615`
        // in another class does not stop the scan.
        let mut fields = Vec::new();
        if effect_kind(&kind) {
            let body = node
                .field("body")
                .ok_or_else(|| anyhow!("a class without a body at line {}", node.first_line()))?;
            for statement in body.named() {
                let assignment = if statement.kind() == "expression_statement" {
                    statement.named().first().copied()
                } else {
                    None
                };
                if let Some(assignment) = assignment.filter(|a| a.kind() == "assignment") {
                    let key = text(assignment.field("left"));
                    if effect_field(&kind, &key) {
                        let value = value_of(assignment.field("right"))?;
                        dict_set(&mut fields, &key, value);
                    }
                }
            }
        }
        out.push((text(node.field("name")), kind, fields, Vec::new()));
    }
    Ok(out)
}
