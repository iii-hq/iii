// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! Go.

use std::collections::{BTreeMap, HashMap, HashSet};

use anyhow::{Result, anyhow};

use super::{Key, Lang, Site, TypeDefinition, bound, fn_id, is_field, walk_down};
use crate::Bindings;
use crate::tree::{N, last_part, strip_chars, text, unquote};
use crate::value::{dict_set, effect_field, value_of};

/// The module of the library of `fx::generate`: one package per worker, `worker-clients/<worker>`.
const LIBRARY: &str = "worker-clients";
/// The function of a package of the library that gives its calls with one client.
const WITH: &str = "With";
/// The package of the SDK, which exports `Fn`.
pub(super) const SDK: &str = "github.com/iii-hq/iii/sdk/packages/go/iii";

pub(super) fn engine_calls<'a>(root: N<'a>) -> Vec<(N<'a>, Option<N<'a>>)> {
    let mut out = Vec::new();
    for node in root.walk() {
        if node.kind() != "composite_literal" {
            continue;
        }
        let Some(kind) = node.field("type") else {
            continue;
        };
        if !["CallRequest", "TriggerRequest"].contains(&last_part(&kind.text(), ".")) {
            continue;
        }
        for element in node.field("body").map(|b| b.named()).unwrap_or_default() {
            if element.kind() != "keyed_element" {
                continue;
            }
            let parts = element.named_without(&["comment"]);
            if parts.len() == 2 && parts[0].text() == "FunctionID" {
                let value = parts[1];
                let first = value.named().first().copied();
                let expression = match first {
                    Some(first) if value.kind() == "literal_element" => first,
                    _ => value,
                };
                out.push((node, Some(expression)));
            }
        }
    }
    out
}

/// Whether an import of the file has the name `name`: its alias, or the last part of its
/// path, `ids` of `"example.com/w/ids"` and of `"example.com/w/ids/v2"`.
pub(crate) fn imports(root: N, name: &str) -> bool {
    let is_version = |part: &&str| {
        let number = part.strip_prefix('v').unwrap_or_default();
        !number.is_empty() && number.chars().all(|c| c.is_ascii_digit())
    };
    let mut specs = root.walk().filter(|node| node.kind() == "import_spec");
    specs.any(|spec| match spec.field("name") {
        Some(alias) => alias.text() == name,
        None => unquote(spec.field("path"))
            .is_some_and(|path| path.rsplit('/').find(|part| !is_version(part)) == Some(name)),
    })
}

pub(super) fn constants<'a>(root: N<'a>) -> Vec<(N<'a>, String, String)> {
    let mut out = Vec::new();
    for node in root.walk() {
        if !node.is(&["const_spec", "var_spec"]) {
            continue;
        }
        let names = node.fields("name");
        let items = node.field("value").map(|v| v.named()).unwrap_or_default();
        for (name, value) in names.into_iter().zip(items) {
            if let Some(value) = unquote(Some(value)) {
                out.push((node, name.text(), value));
            }
        }
    }
    out
}

pub(super) fn function_name(node: N) -> Option<String> {
    if let Some(name) = of_var(node) {
        return Some(name.text());
    }
    let mut parent = node.parent();
    while let Some(p) = parent.filter(|p| p.kind() == "expression_list") {
        parent = p.parent();
    }
    let parent = parent.filter(|p| p.is(&["short_var_declaration", "assignment_statement"]))?;
    let left = parent.field("left")?;
    left.named().first().map(|first| first.text())
}

/// The key of `save` in `save[Note](x)`, which the grammar reads as a conversion to a type. Not
/// of `fx.Do[..](x)`, which only gives its value.
pub(super) fn generic_call(node: N) -> Option<Key> {
    let of = node
        .field("type")
        .filter(|_| node.kind() == "type_conversion_expression")?;
    let name = of.field("type").filter(|_| of.kind() == "generic_type")?;
    match name.kind() {
        "qualified_type" if text(name.field("package")) == "fx" => None,
        "qualified_type" => Some(Key::Member(Lang::Go, text(name.field("name")))),
        _ => Some(Key::Name(name.text())),
    }
}

/// The name of the `var` whose value is the function, or a call that gets it:
/// `var save = func() {}`, `var save = sync.OnceFunc(func() {})`.
pub(super) fn of_var(function: N) -> Option<N> {
    if function.kind() != "func_literal" {
        return None;
    }
    let (mut inside, mut up) = (function, function.parent()?);
    while up.is(&[
        "argument_list",
        "call_expression",
        "type_conversion_expression",
    ]) {
        // `var limits = func() map[string]int { .. }()` ran at the start.
        if up
            .field("function")
            .is_some_and(|callee| callee.same(inside))
        {
            return None;
        }
        (inside, up) = (up, up.parent()?);
    }
    let spec = up.parent().filter(|spec| spec.kind() == "var_spec")?;
    let values = up.named_without(&["comment"]);
    let at = values.iter().position(|value| value.same(inside))?;
    let names = spec.fields("name");
    // `var save, load = both(func() {})`
    names.get(if values.len() == 1 { 0 } else { at }).copied()
}

/// The names that a `var` of the package takes its function from: `load` for the name `first` of
/// `var first = sync.OnceValue(load)`.
pub(crate) fn held_by_vars(root: N) -> Vec<(String, Key)> {
    let mut out = Vec::new();
    let mut todo = root.named();
    while let Some(node) = todo.pop() {
        if node.is(&["var_declaration", "var_spec_list"]) {
            todo.extend(node.named());
            continue;
        }
        let values = node.field("value").filter(|_| node.kind() == "var_spec");
        let Some(values) = values.map(|values| values.named_without(&["comment"])) else {
            continue;
        };
        let names = node.fields("name");
        for (at, name) in names.iter().enumerate() {
            let is_pair = names.len() == values.len();
            let value = values.get(if is_pair { at } else { 0 });
            if let Some(first) = names.first().filter(|_| at > 0 && !is_pair) {
                out.push((name.text(), Key::Name(first.text())));
            }
            let mut parts: Vec<N> = value.into_iter().copied().collect();
            while let Some(part) = parts.pop() {
                let key = match part.kind() {
                    "identifier" => Key::Name(part.text()),
                    "selector_expression" => Key::Member(Lang::Go, text(part.field("field"))),
                    "call_expression" => {
                        parts.extend(part.field("arguments").map(N::named).unwrap_or_default());
                        continue;
                    }
                    // `sync.OnceValue[Config](read)`
                    "type_conversion_expression" => {
                        parts.extend(part.field("operand"));
                        continue;
                    }
                    "parenthesized_expression" => {
                        parts.extend(part.named());
                        continue;
                    }
                    _ => continue,
                };
                out.push((name.text(), key));
            }
        }
    }
    out
}

/// The names that the file uses as a value (see `Held::values`): each name
/// but the callee of a call and the name of a `func`.
pub(super) fn values(root: N, handler: &dyn Fn(N) -> bool, out: &mut HashSet<String>) {
    for (node, parent, _) in walk_down(root, &[]) {
        if node.kind() != "identifier"
            || is_field(node, parent, "call_expression", "function")
            || is_field(node, parent, "function_declaration", "name")
        {
            continue;
        }
        if handler(node) {
            continue;
        }
        out.insert(node.text());
    }
}

/// The name in the `package` clause of the file.
pub(super) fn package_clause(root: N) -> Option<String> {
    let clause = root
        .named()
        .into_iter()
        .find(|n| n.kind() == "package_clause")?;
    clause
        .named()
        .into_iter()
        .find(|n| n.kind() == "package_identifier")
        .map(|n| n.text())
}

pub(super) fn params(node: N) -> Vec<String> {
    let params = node
        .field("parameters")
        .map(|p| p.named())
        .unwrap_or_default();
    params
        .into_iter()
        .flat_map(|p| p.fields("name"))
        .map(|name| name.text())
        .collect()
}

pub(super) fn binding_calls<'a>(root: N<'a>, bindings: &Bindings) -> Vec<(N<'a>, String)> {
    // A call through the library, one package per worker:
    //   import "worker-clients/state"        state.Set(ctx, input)
    //   import st "worker-clients/state"     st.Set(ctx, input)
    //   import . "worker-clients/state"      Set(ctx, input)
    // And with one client: state.With(other).Set(ctx, input).
    // A call through the demo package `workers`:
    //   import "stock/workers"      workers.Audit.Log(ctx, input)
    //   import w "stock/workers"    w.Audit.Log(ctx, input)
    //   import . "stock/workers"    Audit.Log(ctx, input)
    let empty = BTreeMap::new();
    let mut library: HashMap<String, &BTreeMap<String, String>> = HashMap::new(); // {a name of the file: the calls of its worker}
    let mut library_dot = Vec::new();
    let mut packages = HashSet::new();
    let mut dot = false;
    for node in root.walk() {
        if node.kind() != "import_spec" {
            continue;
        }
        let Some(path) = string_value(node.field("path")) else {
            continue;
        };
        let path = path.as_str();
        if let Some(worker) = path
            .strip_prefix(LIBRARY)
            .and_then(|rest| rest.strip_prefix('/'))
        {
            let calls = bindings.packages.get(worker).unwrap_or(&empty);
            match node.field("name") {
                None => {
                    library.insert(package_name(worker), calls);
                }
                Some(name) if name.kind() == "dot" => library_dot.push(calls),
                Some(name) if name.kind() != "blank_identifier" => {
                    library.insert(name.text(), calls);
                }
                Some(_) => {}
            }
            continue;
        }
        if last_part(path, "/") != "workers" {
            continue;
        }
        match node.field("name") {
            None => {
                packages.insert("workers".to_string());
            }
            Some(name) if name.kind() == "dot" => dot = true,
            Some(name) if name.kind() != "blank_identifier" => {
                packages.insert(name.text());
            }
            Some(_) => {}
        }
    }
    let mut out = Vec::new();
    for node in root.walk() {
        if node.kind() != "call_expression" {
            continue;
        }
        let Some(id) = demo_call(node, bindings, &packages, dot)
            .or_else(|| library_call(node, &library, &library_dot))
        else {
            continue;
        };
        // A local name hides the package: `func f(state *Local) { state.Set(..) }`.
        if !head(node).is_some_and(|head| shadowed(head, &head.text())) {
            out.push((node, id));
        }
    }
    out
}

/// Each `fn` definition: a call of `Fn` of the SDK package:
///
/// ```text
/// import "github.com/iii-hq/iii/sdk/packages/go/iii"        iii.Fn(create, iii.RegisterFunctionOptions{..})
/// import sdk "github.com/iii-hq/iii/sdk/packages/go/iii"    sdk.Fn(create), sdk.Fn[In, Out](create)
/// ```
///
/// The id is `FunctionID` of the options, else the name of the handler, when
/// it is a name: a function literal or a selector (`s.create`) has none for
/// the scan.
pub(super) fn fn_sites<'a>(root: N<'a>) -> Vec<Site<'a>> {
    let mut names = Vec::new(); // the names of the SDK package in the file
    for node in root.walk() {
        if node.kind() != "import_spec" || string_value(node.field("path")).as_deref() != Some(SDK)
        {
            continue;
        }
        match node.field("name") {
            None => names.push(last_part(SDK, "/").to_string()),
            Some(name) if name.kind() == "package_identifier" => names.push(name.text()),
            Some(_) => {}
        }
    }
    if names.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    for call in root.walk() {
        let Some((package, field, args)) = fn_call(call) else {
            continue;
        };
        // A local name hides the package.
        if field != "Fn" || !names.contains(&package.text()) || shadowed(package, &package.text()) {
            continue;
        }
        let Some(&handler) = args.first() else {
            continue;
        };
        let name = (handler.kind() == "identifier" && !shadowed(handler, &handler.text()))
            .then(|| handler.text());
        out.push(Site {
            call,
            id: fn_id(args.get(1).copied(), "FunctionID", name),
            handler,
        });
    }
    out
}

/// The package, the name, and the arguments of a call `pkg.Name(..)`. A call
/// with type arguments has three forms in the tree:
///
/// ```text
/// iii.Fn[In, Out](h, o)    call_expression, type_arguments
/// iii.Fn[In](h, o)         call_expression of an index_expression
/// iii.Fn[In](h)            type_conversion_expression of a generic_type
/// ```
fn fn_call(call: N) -> Option<(N, String, Vec<N>)> {
    match call.kind() {
        "call_expression" => {
            let mut function = call.field("function")?;
            if function.kind() == "index_expression" {
                function = function.field("operand")?;
            }
            let package = function
                .field("operand")
                .filter(|o| function.kind() == "selector_expression" && o.kind() == "identifier")?;
            Some((
                package,
                text(function.field("field")),
                Lang::Go.call_args(call),
            ))
        }
        "type_conversion_expression" => {
            let generic = call.field("type").filter(|t| t.kind() == "generic_type")?;
            let qualified = generic
                .field("type")
                .filter(|t| t.kind() == "qualified_type")?;
            let package = qualified.field("package")?;
            Some((
                package,
                text(qualified.field("name")),
                call.field("operand").into_iter().collect(),
            ))
        }
        _ => None,
    }
}

/// The name that a chain of calls and selectors starts at: `state` in
/// `state.With(c).Set(..)`.
fn head(call: N) -> Option<N> {
    let mut part = call.field("function");
    while let Some(p) = part {
        part = match p.kind() {
            "identifier" => return Some(p),
            "selector_expression" => p.field("operand"),
            "call_expression" => p.field("function"),
            _ => return None,
        };
    }
    None
}

/// A scope around `node` declares `name` before it (see [`declaring`]).
pub(super) fn shadowed(node: N, name: &str) -> bool {
    declaring(node, name).is_some()
}

/// The nearest scope around `node` that declares `name` before it: a parameter, a
/// receiver, a named result, `:=`, `var`, `const`, `type`, a variable of
/// `for`, `range`, `select` or a type switch.
pub(super) fn declaring<'a>(node: N<'a>, name: &str) -> Option<N<'a>> {
    let at = node.start();
    let mut part = node.parent();
    while let Some(scope) = part {
        let mut local = Vec::new();
        if scope.is(&["function_declaration", "method_declaration", "func_literal"]) {
            for list in ["receiver", "parameters", "result"] {
                let list = scope.field(list).filter(|l| l.kind() == "parameter_list");
                for parameter in list.map(|l| l.named()).unwrap_or_default() {
                    local.extend(parameter.fields("name").into_iter().map(N::text));
                }
            }
        }
        if scope.kind() == "type_switch_statement" {
            identifiers(scope.field("alias"), &mut local);
        }
        for child in scope.named() {
            if child.end() <= at {
                declared(child, &mut local);
            }
        }
        if local.iter().any(|declared| declared == name) {
            return Some(scope);
        }
        part = scope.parent();
    }
    None
}

/// The names that a statement declares in its block.
fn declared(node: N, out: &mut Vec<String>) {
    let defines = || node.children().iter().any(|c| c.kind() == ":=");
    match node.kind() {
        "short_var_declaration" => identifiers(node.field("left"), out),
        "range_clause" | "receive_statement" if defines() => identifiers(node.field("left"), out),
        "for_clause" => {
            if let Some(initializer) = node.field("initializer") {
                declared(initializer, out);
            }
        }
        // `type state = Local`: `state.Set(&l, ctx, x)` is a method expression.
        "var_spec" | "const_spec" | "type_spec" | "type_alias" => {
            out.extend(node.fields("name").into_iter().map(N::text));
        }
        // A spec of a group binds its names for the specs after it.
        "var_declaration" | "const_declaration" | "var_spec_list" | "type_declaration" => {
            for spec in node.named() {
                declared(spec, out);
            }
        }
        _ => {}
    }
}

/// The names of an expression list: `a, b` in `a, b := f()`.
fn identifiers(node: Option<N>, out: &mut Vec<String>) {
    for part in node.map(|n| n.named()).unwrap_or_default() {
        if part.kind() == "identifier" {
            out.push(part.text());
        }
    }
}

/// The value of a Go string literal: a raw string as it is (with no
/// carriage return), an interpreted one with its escapes decoded.
fn string_value(node: Option<N>) -> Option<String> {
    let node = node?;
    match node.kind() {
        "raw_string_literal" => Some(strip_chars(&node.text(), &['`']).replace('\r', "")),
        "interpreted_string_literal" => {
            let mut bytes = Vec::new();
            for part in node.named() {
                match part.kind() {
                    "interpreted_string_literal_content" => {
                        bytes.extend(part.text().as_bytes());
                    }
                    "escape_sequence" => bytes.extend(escape(&part.text())?),
                    _ => return None,
                }
            }
            String::from_utf8(bytes).ok()
        }
        _ => None,
    }
}

/// The bytes of one escape sequence of an interpreted string.
fn escape(sequence: &str) -> Option<Vec<u8>> {
    let body = sequence.strip_prefix('\\')?;
    let code = |digits: &str, radix| u32::from_str_radix(digits, radix).ok();
    let utf8 = |code: u32| Some(char::from_u32(code)?.to_string().into_bytes());
    let first = body.chars().next()?;
    let rest = &body[first.len_utf8()..];
    // `\x`, `\u`, `\U` and octal have a fixed count of digits; the grammar
    // can take more, which are plain text.
    let fixed = |count: usize, radix| {
        let digits = rest.get(..count)?;
        Some((code(digits, radix)?, &rest[count..]))
    };
    let (mut out, tail) = match first {
        'x' => {
            let (byte, tail) = fixed(2, 16)?;
            (vec![u8::try_from(byte).ok()?], tail)
        }
        'u' => {
            let (code, tail) = fixed(4, 16)?;
            (utf8(code)?, tail)
        }
        'U' => {
            let (code, tail) = fixed(8, 16)?;
            (utf8(code)?, tail)
        }
        '0'..='7' => {
            let (byte, tail) = fixed(2, 8)?;
            let byte = code(&first.to_string(), 8)? * 64 + byte;
            (vec![u8::try_from(byte).ok()?], tail)
        }
        'a' => (vec![0x07], rest),
        'b' => (vec![0x08], rest),
        'f' => (vec![0x0c], rest),
        'n' => (vec![b'\n'], rest),
        'r' => (vec![b'\r'], rest),
        't' => (vec![b'\t'], rest),
        'v' => (vec![0x0b], rest),
        '\\' | '"' => (vec![first as u8], rest),
        _ => return None,
    };
    out.extend(tail.as_bytes());
    Some(out)
}

/// The name of the package of a worker in the library: the worker name in lower
/// case, with only its letters and digits: `iii-http` is `iiihttp`.
fn package_name(worker: &str) -> String {
    worker
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

/// The id of a call through the demo package `workers`.
fn demo_call(
    node: N,
    bindings: &Bindings,
    packages: &HashSet<String>,
    dot: bool,
) -> Option<String> {
    let mut names = Vec::new();
    let mut part = node.field("function");
    while let Some(p) = part.filter(|p| p.kind() == "selector_expression") {
        names.insert(0, text(p.field("field")));
        part = p.field("operand");
    }
    let start = part.filter(|p| p.kind() == "identifier")?;
    let path: Vec<String> = if packages.contains(&start.text()) {
        names
    } else if dot {
        std::iter::once(start.text()).chain(names).collect()
    } else {
        return None;
    };
    bound(bindings, &path)
}

/// The id of a call through a package of the library: `state.Set(..)`,
/// `state.With(c).Set(..)`, and `Set(..)`, `With(c).Set(..)` with a dot import.
fn library_call(
    node: N,
    library: &HashMap<String, &BTreeMap<String, String>>,
    dot: &[&BTreeMap<String, String>],
) -> Option<String> {
    let function = node.field("function")?;
    let in_dot = |name: &str| dot.iter().find_map(|calls| calls.get(name).cloned());
    if function.kind() == "identifier" {
        return in_dot(&function.text());
    }
    if function.kind() != "selector_expression" {
        return None;
    }
    let name = text(function.field("field"));
    let operand = function.field("operand")?;
    if operand.kind() == "identifier" {
        return library.get(&operand.text())?.get(&name).cloned();
    }
    // `state.With(c)` gives the calls with one client.
    if operand.kind() != "call_expression" {
        return None;
    }
    let maker = operand.field("function")?;
    match maker.kind() {
        "selector_expression" if text(maker.field("field")) == WITH => {
            let package = maker
                .field("operand")
                .filter(|p| p.kind() == "identifier")?;
            library.get(&package.text())?.get(&name).cloned()
        }
        "identifier" if maker.text() == WITH => in_dot(&name),
        _ => None,
    }
}

pub(super) fn markers<'a>(root: N<'a>) -> Vec<(N<'a>, N<'a>)> {
    // fx.Do[E](value), fx.Do2[E](a, b). The grammar reads `X[T](y)` as a conversion.
    let mut out = Vec::new();
    for node in root.walk() {
        let (base, args, marked) = if node.kind() == "generic_type"
            && let Some(parent) = node
                .parent()
                .filter(|p| p.kind() == "type_conversion_expression")
        {
            (node.field("type"), node.field("type_arguments"), parent)
        } else if node.kind() == "call_expression" && node.field("type_arguments").is_some() {
            (node.field("function"), node.field("type_arguments"), node)
        } else {
            continue;
        };
        if !["Do", "Do2"].contains(&last_part(&text(base), ".")) {
            continue;
        }
        let Some(effect) = args.and_then(|a| a.named_without(&["comment"]).first().copied()) else {
            continue;
        };
        let inner = effect.named_without(&["comment"]).first().copied();
        out.push((
            marked,
            match inner {
                Some(inner) if effect.kind() == "type_elem" => inner,
                _ => effect,
            },
        ));
    }
    out
}

/// The type of the one result of a function: `string`, `(string)`, `(id string)`. Or None.
fn result_type(node: N) -> Option<N> {
    let result = node.field("result")?;
    if result.kind() != "parameter_list" {
        return Some(result);
    }
    match result.named_without(&["comment"]).as_slice() {
        [one] if one.kind() == "parameter_declaration" && one.fields("name").len() <= 1 => {
            one.field("type")
        }
        _ => None,
    }
}

pub(super) fn type_definitions(root: N) -> Result<Vec<TypeDefinition>> {
    // func (AuditLog) ID() string { return "audit::log" }
    // func (SoldOut) Code() string { return "SOLD_OUT" }
    // func (Stock) Place() fx.Place { return fx.Memory{Name: "stock"} }
    // func (Pg) Address() fx.Address { return fx.Fixed{Host: "pg.internal", Port: 5432} }
    let mut out = Vec::new();
    for node in root.walk() {
        if node.kind() != "method_declaration" {
            continue;
        }
        let params = node
            .field("receiver")
            .map(|r| r.named())
            .unwrap_or_default();
        let name = match params.first() {
            Some(first) => text(first.field("type"))
                .trim_start_matches('*')
                .to_string(),
            None => String::new(),
        };
        // The signature names the effect method: `ID() string`, `Address() fx.Address`,
        // `Place() fx.Place`. Another `ID() uint64` is not a function.
        let method = text(node.field("name"));
        let result = text(result_type(node));
        let no_params = node
            .field("parameters")
            .is_none_or(|p| p.named_without(&["comment"]).is_empty());
        let effect = no_params
            && match method.as_str() {
                "ID" | "Code" => result == "string",
                "Address" | "Place" => last_part(&result, ".") == method,
                _ => false,
            };
        if !effect {
            continue;
        }
        let body = node
            .field("body")
            .ok_or_else(|| anyhow!("a method without a body at line {}", node.first_line()))?;
        let first_return = body.walk().find(|n| n.kind() == "return_statement");
        let values = match first_return.and_then(|r| r.named().first().copied()) {
            Some(list) => list.named(),
            None => Vec::new(),
        };
        if ["ID", "Code", "Address"].contains(&method.as_str()) {
            let mut found = Vec::new();
            for value in values {
                found.push(value_of(Some(value))?);
            }
            let kind = match method.as_str() {
                "ID" => "Function",
                "Code" => "ErrorCode",
                _ => "Host",
            };
            out.push((name, kind.to_string(), Vec::new(), found));
        } else if let Some(&place) = values.first()
            && place.kind() == "composite_literal"
        {
            let kind = last_part(&text(place.field("type")), ".").to_string();
            let mut fields = Vec::new();
            let elements = place.field("body").map(|b| b.named()).unwrap_or_default();
            for element in elements {
                let key = text(element.field("key")).to_lowercase();
                if element.kind() == "keyed_element" && effect_field(&kind, &key) {
                    let value = value_of(element.field("value"))?;
                    dict_set(&mut fields, &key, value);
                }
            }
            out.push((name, kind, fields, Vec::new()));
        }
    }
    Ok(out)
}
