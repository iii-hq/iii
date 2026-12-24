// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The code that a Rust call `(self.f)(..)` runs: the functions that the code
//! of the worker gives the field `f`.
//!
//! ```text
//! Reload { f: Arc::new(move || reload()) }   each value of the field, in each file: a struct
//!                                            expression, or an assignment `x.f = value`
//! reload                                     a parameter of a function: the argument of each caller
//! let f = ..; f, SAVE, self.g, make(x)       a local variable, a constant, another field, a function
//!                                            that returns a function
//! ```
//!
//! The call then reaches this code. The scan must have each value, so it follows
//! only the forms of [`Search::function`]. In all other cases it gives no answer,
//! and the call stays unread: a field that a `&mut`, a pattern or a macro can
//! change, a type with an attribute macro (`#[derive(TypedBuilder)]`), a helper
//! that the code uses as a value or in a macro, a parameter of a closure, a
//! module that the scan does not read and that has the name of the type or the
//! field.
//!
//! `(x.f)(..)` after `let x = self.clone();` is a call `(self.f)(..)`.

mod client;
mod echo;
mod ended;
mod hooks;
mod kept;
mod receiver;
pub(super) mod shape;
mod taken;
mod tasks;

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use super::structs::{Named, change};
use super::{At, Scanner, enclosing_function, span_of, starts_upper};
use crate::access::{Access, arguments, field_access, inert, is_inert, of_trait, parameters};
use crate::lang::{
    Key, Lang, Name, Renamed, Span, field_of_type, impl_of, impl_type, in_use, is_value_name,
    named_type, shorthand, type_name, typed_field, used,
};
use crate::source::{attributes, built, built_parts, elements, in_test_code, of_tests, sometimes};
use crate::tree::{N, last_part, text, within};

/// The derives that make no value of a field that is not a copy of another.
const DERIVES: [&str; 9] = [
    "Clone",
    "Copy",
    "Debug",
    "Default",
    "Eq",
    "Hash",
    "Ord",
    "PartialEq",
    "PartialOrd",
];

/// The types and the traits that are not of the worker and are, or hold, no
/// function by themselves: a function in one is in its type arguments.
const DATA: &str = "
    Arc AsRef AtomicBool AtomicU32 AtomicU64 AtomicUsize BTreeMap BTreeSet Borrow Box
    Cell Clone Copy Cow Debug Default DeserializeOwned Deserialize Display Duration Eq
    Error From Future Hash HashMap HashSet IIIClient Instant Into IntoIterator Item
    Iterator JsonSchema Map Mutex Number OnceCell OnceLock Option Ord OsStr OsString
    Output PartialEq PartialOrd Path PathBuf Pin Rc Receiver RefCell Regex Result RwLock
    Self Send Sender Serialize Sized String Sync SystemTime ToOwned ToString TryFrom
    TryInto Unpin Uuid Value Vec VecDeque";

pub(super) use echo::{Around, Registration};
pub(super) use kept::Kept;
pub(super) use receiver::Known;

/// The code that a field holds, by its type and its name (see [`Scanner::field_code`]).
pub(super) type Fields<'a> = HashMap<(String, String), Kept<'a>>;

/// Whether a value of a type can be a function.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Function {
    No,
    /// A type that is not of the worker, as `other_crate::Callback`, or a trait
    /// of the worker that a function can have.
    Maybe,
    Yes,
}

/// A field of a struct or of an enum variant; the ones of a tuple are one place.
struct Place<'a> {
    owner: String,
    /// Of an enum variant: only a pattern reads it.
    of_variant: bool,
    file: usize,
    access: Access,
    types: Vec<N<'a>>,
}

/// What the Rust code of the worker defines, by its name.
#[derive(Default)]
pub(super) struct Types<'a> {
    /// `type Name = ..;`, and the bounds of `trait Name: Fn()`.
    aliases: HashMap<String, Vec<N<'a>>>,
    /// The structs, the enums and the traits.
    named: HashSet<String>,
    /// The traits with an `impl` for each type or for functions: `impl<F: Fn()> Job for F`.
    of_functions: HashSet<String>,
    structs: HashMap<String, Vec<At<'a>>>,
    /// The types of each field, by its name; `0` has the ones of each tuple struct.
    fields: HashMap<String, Vec<N<'a>>>,
    /// Each place, by the name of the field.
    owners: HashMap<String, Vec<Place<'a>>>,
    /// The constants and the statics.
    globals: HashMap<String, Vec<At<'a>>>,
    /// The bounds that an `impl` gives a type parameter of a struct or an enum,
    /// by the name of the type and the place of the parameter: `F: Fn()` of
    /// `impl<F: Fn()> Job<F>`. With where the bound is written.
    bounds: HashMap<(String, usize), Vec<(N<'a>, N<'a>)>>,
    /// Each place that has a name, by the name.
    places: HashMap<String, Vec<At<'a>>>,
    /// The nodes that can give a field a value (see [`field_values`]), by each
    /// field that they name; the tokens of a macro by each name.
    setters: HashMap<String, Vec<At<'a>>>,
    /// Whether a place with this field name can hold a function.
    holds: RefCell<HashMap<String, Function>>,
    /// The names in code that the grammar does not read.
    broken: HashSet<String>,
    /// The code has an `include!`: a file can be missing here.
    includes: bool,
    /// The methods that make an error (see [`ended`]) and that the code can define.
    own_methods: HashSet<&'static str>,
    items: receiver::Items<'a>,
}

impl<'a> Types<'a> {
    pub(super) fn new(scanner: &Scanner<'a>) -> Self {
        let mut out = Types::default();
        // The trait and the type of `impl<F> Job for F`, `impl<T> Job for Page<T>`.
        let mut of_parameters: Vec<(String, Option<String>)> = Vec::new();
        for (file, root) in scanner.rust_files() {
            for node in root.walk() {
                let name = || text(node.field("name"));
                for field in fields_named(node) {
                    out.setters.entry(field).or_default().push((file, node));
                }
                out.items.read(scanner, file, node);
                match node.kind() {
                    "type_item" => {
                        out.aliases
                            .entry(name())
                            .or_default()
                            .extend(node.field("type"));
                    }
                    "struct_item" | "enum_item" | "enum_variant" | "union_item" | "trait_item" => {
                        if node.kind() != "enum_variant" {
                            out.named.insert(name());
                        }
                        let bounds = node.field("bounds");
                        if let Some(bounds) = bounds.filter(|_| node.kind() == "trait_item") {
                            out.aliases.entry(name()).or_default().push(bounds);
                        }
                        if node.kind() == "struct_item" {
                            out.structs.entry(name()).or_default().push((file, node));
                        }
                        let fields = match of_tests(node) {
                            true => vec![],
                            false => fields_of(node),
                        };
                        for field in fields {
                            let name = match field.field("name") {
                                Some(name) => name.text(),
                                None => "0".to_string(),
                            };
                            // Of a tuple struct, the first type of a normal build.
                            let mut types = field.fields("type");
                            types.retain(|one| !of_tests(*one));
                            types.truncate(1);
                            out.fields
                                .entry(name.clone())
                                .or_default()
                                .extend(types.iter());
                            out.owners.entry(name).or_default().push(Place {
                                owner: text(node.field("name")),
                                of_variant: node.kind() == "enum_variant",
                                file,
                                access: field_access(node, field),
                                types,
                            });
                        }
                    }
                    "impl_item" => {
                        out.bounds_of_impl(node);
                        let own: HashSet<String> = (node.field("type_parameters").into_iter())
                            .flat_map(N::named)
                            .map(|p| text(p.field("name")))
                            .collect();
                        let of_trait = || type_name(node.field("trait"));
                        for part in node.field("type").into_iter().flat_map(N::walk) {
                            if part.kind() == "function_type" {
                                out.of_functions.extend(of_trait());
                            } else if part.kind() == "type_identifier" && own.contains(&part.text())
                            {
                                let written = node.field("type").and_then(named_type);
                                let of = type_name(written).filter(|of| !own.contains(of));
                                of_parameters.extend(of_trait().map(|name| (name, of)));
                            }
                        }
                    }
                    "const_item" | "static_item" => {
                        out.globals.entry(name()).or_default().push((file, node));
                    }
                    "identifier" | "field_identifier" => {
                        out.own_methods.extend(ended::defined_method(node));
                        out.places
                            .entry(node.text())
                            .or_default()
                            .push((file, node));
                    }
                    "ERROR" => out.broken.extend(node.walk().map(N::text)),
                    "macro_invocation" if !in_test_code(node) => {
                        let called = text(node.field("macro"));
                        out.includes |= called.rsplit("::").next() == Some("include");
                    }
                    _ => {}
                }
            }
        }
        // A `Page` of the worker is no function: the function is in its fields.
        let named = &out.named;
        let of_functions = (of_parameters.into_iter())
            .filter(|(_, of)| !of.as_ref().is_some_and(|of| named.contains(of)));
        out.of_functions.extend(of_functions.map(|(name, _)| name));
        out
    }

    /// Whether a field with this name can hold a function.
    fn holds(&self, name: &str) -> Function {
        if let Some(&known) = self.holds.borrow().get(name) {
            return known;
        }
        let types = self.fields.get(name).into_iter().flatten();
        let each = types.map(|&written| self.function(written, written, &mut HashSet::new()));
        let holds = each.max().unwrap_or(Function::No);
        self.holds.borrow_mut().insert(name.to_string(), holds);
        holds
    }

    pub(super) fn structs_named(&self, name: &str) -> &[At<'a>] {
        self.structs.get(name).map(Vec::as_slice).unwrap_or(&[])
    }

    /// `type name = ..;`
    pub(super) fn has_alias(&self, name: &str) -> bool {
        self.aliases.contains_key(name)
    }

    /// Whether a value of the type `written` can be a function. `scope`: where
    /// it is written, for its type parameters.
    fn function(&self, written: N<'a>, scope: N<'a>, seen: &mut HashSet<String>) -> Function {
        let mut out = Function::No;
        for node in written.walk() {
            if node.kind() == "function_type" {
                return Function::Yes;
            }
            if node.kind() != "type_identifier" {
                continue;
            }
            let name = node.text();
            if !seen.insert(name.clone()) {
                continue;
            }
            let bounds = self.bounds_of(&name, scope);
            let known = if let Some(bounds) = bounds {
                let each = bounds.into_iter().map(|(b, at)| self.function(b, at, seen));
                each.max().unwrap_or(Function::No)
            } else if self.of_functions.contains(&name) {
                Function::Yes
            } else if let Some(aliases) = self.aliases.get(&name) {
                let each = aliases.iter().map(|&a| self.function(a, a, seen));
                each.max().unwrap_or(Function::No)
            } else if self.named.contains(&name) || DATA.split_whitespace().any(|data| data == name)
            {
                Function::No
            } else {
                Function::Maybe
            };
            out = out.max(known);
        }
        out
    }

    /// The bounds of the type parameter `name` at `scope`, with where each one is
    /// written; None for a name that is no type parameter. The ones of a struct
    /// or an enum can be on its `impl` blocks only.
    fn bounds_of(&self, name: &str, scope: N<'a>) -> Option<Vec<(N<'a>, N<'a>)>> {
        let (item, bounds) = bounds_of(name, scope)?;
        let mut out: Vec<(N, N)> = bounds.into_iter().map(|b| (b, scope)).collect();
        if item.is(&["struct_item", "enum_item", "union_item"]) {
            let at = type_parameters(item).iter().position(|p| p == name)?;
            let key = (text(item.field("name")), at);
            out.extend(self.bounds.get(&key).into_iter().flatten());
        }
        Some(out)
    }

    /// Reads the bounds of `impl<F: Fn()> Job<F> { fn go() where F: Send {} }`.
    fn bounds_of_impl(&mut self, item: N<'a>) {
        let written = item.field("type").filter(|t| t.kind() == "generic_type");
        let Some(given) = written.and_then(|t| t.field("type_arguments")) else {
            return;
        };
        let given = given.named().into_iter().filter(|n| n.kind() != "lifetime");
        let own = type_parameters(item);
        let methods = item.field("body").map(N::named).unwrap_or_default();
        for (at, name) in given.enumerate() {
            let name = name.text();
            if !own.contains(&name) {
                continue;
            }
            let each = [item].into_iter().chain(methods.iter().copied());
            let bounds =
                each.flat_map(|node| bounds_in(node, &name).into_iter().map(move |b| (b, node)));
            let key = (type_name(written).unwrap_or_default(), at);
            self.bounds.entry(key).or_default().extend(bounds);
        }
    }

    /// The type is a function itself, through references, `Arc`, `Rc`, `Box`
    /// and `Option`: code gives it another function only by its place.
    fn is_function(&self, written: N<'a>, scope: N<'a>, depth: usize) -> bool {
        if depth == 0 {
            return false;
        }
        let inner =
            |node: Option<N<'a>>| node.is_some_and(|node| self.is_function(node, scope, depth - 1));
        match written.kind() {
            "function_type" => true,
            "reference_type" => inner(written.field("type")),
            "dynamic_type" | "abstract_type" => inner(written.field("trait")),
            "bounded_type" | "parenthesized_type" | "trait_bounds" | "tuple_type" => {
                (written.kind() != "tuple_type" || written.named().len() == 1)
                    && written.named().into_iter().any(|n| inner(Some(n)))
            }
            "generic_type" => {
                let name = type_name(Some(written)).unwrap_or_default();
                ["Arc", "Rc", "Box", "Option"].contains(&name.as_str())
                    && inner(
                        written
                            .field("type_arguments")
                            .and_then(|a| a.named().first().copied()),
                    )
            }
            "type_identifier" => {
                let name = written.text();
                if let Some(bounds) = self.bounds_of(&name, scope) {
                    let mut bounds = bounds.into_iter();
                    return bounds.any(|(b, at)| self.is_function(b, at, depth - 1));
                }
                self.aliases.get(&name).is_some_and(|all| {
                    all.iter()
                        .all(|&alias| self.is_function(alias, alias, depth - 1))
                })
            }
            _ => false,
        }
    }
}

/// The fields of a struct; a tuple struct is one field with no name.
fn fields_of(item: N) -> Vec<N> {
    match item.field("body") {
        Some(body) if body.kind() == "field_declaration_list" => body
            .named()
            .into_iter()
            .filter(|n| n.kind() == "field_declaration" && !of_tests(*n))
            .collect(),
        Some(body) if body.kind() == "ordered_field_declaration_list" => vec![body],
        _ => vec![],
    }
}

/// The type parameters of an item, without its lifetimes.
fn type_parameters(item: N) -> Vec<String> {
    let all = item.field("type_parameters").map(N::named);
    (all.into_iter().flatten())
        .filter(|p| p.is(&["type_parameter", "const_parameter"]))
        .map(|p| text(p.field("name")))
        .collect()
}

/// The bounds that `item` gives the type parameter `name`, also in its `where`.
fn bounds_in<'a>(item: N<'a>, name: &str) -> Vec<N<'a>> {
    let parameters = item.field("type_parameters").map(N::named);
    let mut out: Vec<N> = (parameters.into_iter().flatten())
        .filter(|p| p.kind() == "type_parameter" && text(p.field("name")) == name)
        .filter_map(|p| p.field("bounds"))
        .collect();
    for clause in item.named() {
        if clause.kind() == "where_clause" {
            out.extend(clause.named().into_iter().filter_map(|predicate| {
                (text(predicate.field("left")) == name)
                    .then(|| predicate.field("bounds"))
                    .flatten()
            }));
        }
    }
    out
}

/// The item around `scope` with the type parameter `name`, and the bounds that
/// it gives it; None for a name that is no type parameter.
fn bounds_of<'a>(name: &str, scope: N<'a>) -> Option<(N<'a>, Vec<N<'a>>)> {
    let mut item = Some(scope);
    while let Some(node) = item {
        if type_parameters(node).iter().any(|p| p == name) {
            return Some((node, bounds_in(node, name)));
        }
        item = node.parent();
    }
    None
}

/// What gives a local name its value.
pub(in crate::scan) enum Binding<'a> {
    /// A parameter of the function.
    Parameter(N<'a>),
    /// `let`, `if let`, `for`, `match`.
    Value(N<'a>),
    /// A part of a value: `let (name, b) = value`.
    Part(N<'a>),
    /// The scan does not know the value: a parameter of a closure, a field of a
    /// pattern. With the node that binds the name.
    Unknown(N<'a>),
}

impl<'a> Binding<'a> {
    fn at(&self) -> N<'a> {
        match *self {
            Binding::Parameter(at)
            | Binding::Value(at)
            | Binding::Part(at)
            | Binding::Unknown(at) => at,
        }
    }
}

fn is_name(node: N, name: &str) -> bool {
    node.is(&["identifier", "shorthand_field_identifier"]) && node.text() == name
}

/// The name at the start of `x`, `*x`, `x.f`, `x[0]`, `x.f().g()`, `(x)`.
fn first_name(node: N) -> Option<String> {
    first(node).map(N::text)
}

/// The node of [`first_name`].
fn first(node: N) -> Option<N> {
    let mut node = node;
    loop {
        node = match node.kind() {
            "identifier" => return Some(node),
            "field_expression" | "reference_expression" => node.field("value")?,
            "call_expression" => node.field("function")?,
            "generic_function" => node.field("function")?,
            "index_expression"
            | "unary_expression"
            | "parenthesized_expression"
            | "try_expression"
            | "await_expression" => *node.named().first()?,
            _ => return None,
        };
    }
}

/// The functions of a field, as the scan collects them.
struct Search<'s, 'a> {
    scanner: &'s Scanner<'a>,
    types: &'s Types<'a>,
    code: Vec<At<'a>>,
    /// The expressions that are functions, and the other ones with their answer.
    functions: HashSet<Span>,
    values: HashMap<Span, bool>,
    fields: HashSet<(String, String)>,
    /// A value is `None`.
    has_none: bool,
    /// The search is for this handler (see [`taken`]), with the values that it read.
    handler: Option<At<'a>>,
    taken: HashSet<(Span, bool)>,
    /// The places in `code` of the functions that the code around the handler calls to make it.
    makers: Vec<usize>,
}

impl<'a> Scanner<'a> {
    pub(super) fn types(&self) -> &Types<'a> {
        self.types.get_or_init(|| Types::new(self))
    }

    fn search(&self) -> Search<'_, 'a> {
        Search {
            scanner: self,
            types: self.types(),
            code: Vec::new(),
            functions: HashSet::new(),
            values: HashMap::new(),
            fields: HashSet::new(),
            has_none: false,
            handler: None,
            taken: HashSet::new(),
            makers: Vec::new(),
        }
    }

    /// The functions that the Rust handler `handler` takes from the function
    /// around it: `h` of `RegisterFunction::new(move |x| h(x))`. None when the
    /// scan is not sure that it has each of them.
    pub(super) fn captured(&self, file: usize, handler: N<'a>) -> Option<Vec<At<'a>>> {
        let (mut code, makers) = self.captured_and_makers(file, handler)?;
        code.extend(makers);
        Some(code)
    }

    /// [`Scanner::captured`]. The second list has the functions that the code around the handler only
    /// calls: `make` of `let h = make(save); RegisterFunction::new(h)`.
    pub(super) fn captured_and_makers(
        &self,
        file: usize,
        handler: N<'a>,
    ) -> Option<(Vec<At<'a>>, Vec<At<'a>>)> {
        let mut search = self.search();
        search.handler = Some((file, handler));
        search.taken(file, handler, true)?;
        let makers = search.makers.iter().map(|&at| search.code[at]).collect();
        let code = search.code.iter().enumerate();
        let code = code.filter(|(at, _)| !search.makers.contains(at));
        Some((code.map(|(_, &of)| of).collect(), makers))
    }

    /// The Rust name `name` is a parameter or a local variable where it is.
    pub(super) fn is_local(&self, name: N<'a>) -> bool {
        self.search().binding(name).is_some()
    }

    /// The closure of `let save = |note| ..`, when the name has no other value.
    pub(super) fn closure_of(&self, name: N<'a>) -> Option<N<'a>> {
        let search = self.search();
        match search.binding(name).filter(|_| search.is_known_name(name)) {
            Some(Binding::Value(value)) => Some(value),
            _ => None,
        }
    }

    /// See [`Search::names_of`].
    pub(super) fn names_of_type(&self, owner: &str) -> HashSet<String> {
        self.search().names_of(owner)
    }

    pub(super) fn rust_files(&self) -> impl Iterator<Item = At<'a>> + '_ {
        (0..self.roots.len())
            .filter(|&file| self.langs[file] == Lang::Rust)
            .map(|file| (file, self.roots[file]))
    }

    /// The functions that the field `name` of the type `owner` holds. None when
    /// the scan is not sure that it has each one (see the module text).
    fn field_code(&self, owner: &str, name: &str) -> Kept<'a> {
        let key = (owner.to_string(), name.to_string());
        if let Some(known) = self.held_fields.borrow().get(&key) {
            return known.clone();
        }
        let mut search = self.search();
        // With `None` in each value, the field has no function.
        let found = search
            .field(owner, name)
            .filter(|()| search.has_none || !search.code.is_empty())
            .map(|()| search.code);
        self.held_fields.borrow_mut().insert(key, found.clone());
        found
    }
}

impl<'a> Search<'_, 'a> {
    /// The functions of each value that the code gives the field `field` of `owner`.
    fn field(&mut self, owner: &str, field: &str) -> Option<()> {
        if !self.fields.insert((owner.to_string(), field.to_string())) {
            return Some(());
        }
        let types = self.types;
        let names = self.names_of(owner);
        let hidden = |name: &str| types.broken.contains(name) || self.hides(name);
        if types.includes || hidden(field) || names.iter().any(|name| hidden(name)) {
            return None;
        }
        let structs = types.structs.get(owner)?;
        for &(_, item) in structs {
            let declared = fields_of(item)
                .into_iter()
                .find(|f| text(f.field("name")) == field)?;
            if !makes_no_value(item)
                || !attributes(declared).into_iter().all(is_inert)
                || !types.is_function(declared.field("type")?, item, 8)
            {
                return None;
            }
        }
        let values = self.values_of(owner, field)?;
        // A type with no value: the scan missed it.
        if values.is_empty() {
            return None;
        }
        for (file, value) in values {
            self.function(file, value)?;
        }
        Some(())
    }

    /// Whether code that the scan does not read can have the name `name`.
    fn hides(&self, name: &str) -> bool {
        (self.scanner.places.as_ref()).is_none_or(|places| places.hides(name))
    }

    /// Each value that the code gives the field `field` of `owner`; None when
    /// the scan does not know one of them.
    fn values_of(&self, owner: &str, field: &str) -> Option<Vec<At<'a>>> {
        let values = self.each_value(owner, field).into_iter();
        values.map(|(file, value)| Some((file, value?))).collect()
    }

    /// The same, with None for a value that the scan does not know.
    fn each_value(&self, owner: &str, field: &str) -> Vec<(usize, Option<N<'a>>)> {
        let names = self.names_of(owner);
        let mut nodes: Vec<At> = (names.iter().map(String::as_str))
            .chain([field, "Self"])
            .filter_map(|name| self.types.setters.get(name))
            .flatten()
            .copied()
            .collect();
        nodes.sort_by_key(|&(file, node)| span_of(file, node));
        nodes.dedup_by_key(|&mut (file, node)| span_of(file, node));
        let mut values = Vec::new();
        for (file, node) in nodes {
            let given = field_values(node, &names, field, self.types);
            if !given.is_empty() && !in_test_code(node) {
                values.extend(given.into_iter().map(|value| (file, value)));
            }
        }
        values
    }

    /// The names of the type `owner`: its own, and the ones of a `use .. as ..`
    /// and of a `type Name = Owner;`.
    fn names_of(&self, owner: &str) -> HashSet<String> {
        let mut out = HashSet::from([owner.to_string()]);
        out.extend(self.scanner.shapes.renames.names_of(owner).cloned());
        let mut known = 0;
        while known < out.len() {
            known = out.len();
            for (name, types) in &self.types.aliases {
                if (types.iter()).any(|&t| type_name(Some(t)).is_some_and(|t| out.contains(&t))) {
                    out.insert(name.clone());
                }
            }
        }
        out
    }

    /// The functions that `value`, an expression that is a function, can be.
    /// None for a form that the scan does not follow.
    fn function(&mut self, file: usize, value: N<'a>) -> Option<()> {
        if !self.functions.insert(span_of(file, value)) {
            return Some(());
        }
        let first = || value.named_without(&["comment"]).first().copied();
        match value.kind() {
            "closure_expression" => {
                self.code.push((file, value));
                if self.handler.is_some() {
                    return self.taken(file, value, true);
                }
                self.names(file, value).map(|_| ())
            }
            "parenthesized_expression" | "unary_expression" => self.function(file, first()?),
            "reference_expression" | "type_cast_expression" => {
                self.function(file, value.field("value")?)
            }
            "generic_function" => self.function(file, value.field("function")?),
            "array_expression" => {
                let mut all = elements(value).into_iter();
                all.try_for_each(|element| self.function(file, element))
            }
            "if_expression" => {
                self.function(file, value.field("consequence")?)?;
                let other = *value.field("alternative")?.named().first()?;
                self.function(file, other)
            }
            "match_expression" => {
                let arms = built(value.field("body")?);
                let mut arms = arms.into_iter().filter(|n| n.kind() == "match_arm");
                arms.try_for_each(|arm| self.function(file, arm.field("value")?))
            }
            // `'x: { break 'x f; }` has other values.
            "block" if first()?.kind() != "label" => self.function(file, last_expression(value)?),
            "return_expression" | "break_expression" | "continue_expression" => Some(()),
            "identifier" if value.text() == "None" => {
                self.has_none = true;
                Some(())
            }
            "identifier" => match self.binding(value) {
                Some(binding) => self.variable(file, value, binding),
                None => self.item(file, value),
            },
            "scoped_identifier" => self.item(file, value),
            "field_expression" => {
                let (owner, name) = self.known_field(file, value)?;
                self.field(&owner, &name)
            }
            "call_expression" => self.returned(file, value),
            _ => None,
        }
    }

    /// The functions of a local variable: its value, and what the code gives it later.
    fn variable(&mut self, file: usize, name: N<'a>, binding: Binding<'a>) -> Option<()> {
        let at = binding.at();
        match binding {
            // `#[cfg(unix)] let f = a; #[cfg(windows)] let f = b;`
            Binding::Value(source) if let_of(source).is_some_and(sometimes) => return None,
            Binding::Value(source) => self.function(file, source)?,
            Binding::Parameter(parameter) => {
                for (from, argument) in self.arguments(file, parameter)? {
                    self.function(from, argument)?;
                }
            }
            Binding::Part(_) | Binding::Unknown(_) => return None,
        }
        for later in self.later_values(name, at)? {
            self.function(file, later)?;
        }
        Some(())
    }

    /// The values that the variable `name`, bound at `at`, gets after its first one.
    fn later_values(&self, name: N<'a>, at: N<'a>) -> Option<Vec<N<'a>>> {
        let same = |node: N<'a>| self.binding(node).is_none_or(|b| b.at().same(at));
        later_values(enclosing_item(name)?, &name.text(), &same)
    }

    /// The function or the constant with the name or the path `node`.
    fn item(&mut self, file: usize, node: N<'a>) -> Option<()> {
        let functions = self.definitions(file, node);
        let constants = self.constants(file, node);
        if functions.is_empty() && constants.is_empty() {
            return None;
        }
        for (to, definition) in functions {
            self.code.push((to, definition));
            self.called_variables(to, definition)?;
        }
        for (to, item) in constants {
            // A `static HOOK: OnceLock<..>` gets its function in another place.
            if !self.types.is_function(item.field("type")?, item, 8) {
                return None;
            }
            self.function(to, item.field("value")?)?;
        }
        Some(())
    }

    /// The functions that `definition` calls through its variables, as in
    /// `let hook = HOOK.get(); hook(x)`.
    fn called_variables(&mut self, file: usize, definition: N<'a>) -> Option<()> {
        if self
            .values
            .insert(span_of(file, definition), true)
            .is_some()
        {
            return Some(());
        }
        for node in definition.walk().filter(|n| n.kind() == "identifier") {
            if is_called(node)
                && let Some(binding) = self.binding(node)
                && !in_test_code(node)
            {
                self.variable(file, node, binding)?;
            }
        }
        Some(())
    }

    /// Whether the name or the path `node` of `file` is an item of the file
    /// `to`, by the `use` and the items around it: `sync` of `use other_crate::sync`
    /// is not the local `pub fn sync`. None when it can be the one or the other.
    fn is_of(&self, file: usize, node: N<'a>, to: usize) -> Option<bool> {
        let renames = &self.scanner.shapes.renames;
        let path = node.text();
        let first = path.split("::").next().unwrap_or_default().trim();
        if ["crate", "self", "super", "Self"].contains(&first) {
            return Some(true);
        }
        match renames.named(node, first) {
            Name::Import(path, _, sure) => match renames.is_local(&path) {
                false if !sure => None,
                local => Some(local),
            },
            Name::Item => Some(true),
            Name::Globs(globs) => {
                if to == file || self.scanner.modules.contains(first) && first != path {
                    return Some(true);
                }
                let local = globs.iter().filter(|glob| renames.is_local(glob)).count();
                match local {
                    0 => Some(false),
                    // `use other_crate::*; use crate::local::*;`
                    _ => (local == globs.len()).then_some(true),
                }
            }
        }
    }

    fn can_be(&self, file: usize, node: N<'a>, to: usize) -> bool {
        self.is_of(file, node, to) == Some(true)
    }

    /// The scan cannot say if the name or the path `node` is a function or a
    /// constant of the worker (see [`Self::is_of`]).
    fn unsure(&self, file: usize, node: N<'a>) -> bool {
        if node.kind() == "field_identifier" {
            return false;
        }
        let name = match node.kind() {
            "scoped_identifier" => text(node.field("name")),
            _ => node.text(),
        };
        let functions = self.scanner.definitions.get(&Key::Fn(name.clone()));
        let globals = self.types.globals.get(&name);
        (functions.into_iter().chain(globals).flatten())
            .any(|&(to, _)| self.is_of(file, node, to).is_none())
    }

    /// The type and the name of the field `x.f`, for a type of the worker.
    fn known_field(&self, file: usize, node: N<'a>) -> Option<(String, String)> {
        let (written, _) = field_of_type(node)?;
        match self.scanner.struct_of(file, written) {
            Named::Other => None,
            Named::One(_) | Named::Unsure => typed_field(node),
        }
    }

    fn constants(&self, file: usize, node: N<'a>) -> Vec<At<'a>> {
        let name = match node.kind() {
            "scoped_identifier" => text(node.field("name")),
            _ => node.text(),
        };
        let all = self.types.globals.get(&name).into_iter().flatten();
        all.filter(|(to, _)| self.can_be(file, node, *to))
            .copied()
            .collect()
    }

    /// The functions of the worker that the name or the path `node` can be.
    fn definitions(&self, file: usize, node: N<'a>) -> Vec<At<'a>> {
        let scanner = self.scanner;
        if Lang::Rust.foreign(node, file, &scanner.shapes) {
            return vec![];
        }
        let mut keys = Lang::Rust.reference_keys(node, file, &scanner.shapes);
        if keys.is_empty() && node.kind() == "identifier" {
            let name = node.text();
            if let Some(Renamed::To(names)) = scanner.shapes.renames.at(file, node, &name, false) {
                keys.extend(names.into_iter().map(|(name, _)| Key::Fn(name)));
            }
            keys.push(Key::Fn(name));
        }
        let given = arguments(node);
        let named = keys
            .iter()
            .filter_map(|key| scanner.definitions.get(key))
            .flatten();
        named
            .filter(|&&(to, definition)| {
                (node.kind() == "field_identifier" || self.can_be(file, node, to))
                    && scanner.can_name(file, to, definition)
                    && scanner.can_call(file, given, to, definition)
            })
            .copied()
            .collect()
    }

    /// The functions that a call gives: `Arc::new(f)`, `f.clone()`, or the
    /// values of a function of the worker.
    fn returned(&mut self, file: usize, call: N<'a>) -> Option<()> {
        let callee = call.field("function")?;
        let given = elements(call.field("arguments")?);
        if callee.kind() == "field_expression" {
            // The scan does not know the type of `x` in `x.get()`.
            let same =
                ["clone", "into", "to_owned"].contains(&text(callee.field("field")).as_str());
            return (same && given.is_empty())
                .then(|| self.function(file, callee.field("value")?))
                .flatten();
        }
        let path = callee.text();
        let mut parts = path.rsplit("::");
        let last = parts.next().unwrap_or_default();
        let owner = parts.next().unwrap_or_default();
        let holds = ["Arc", "Rc", "Box"].contains(&owner)
            && ["new", "from", "clone"].contains(&last)
            || ["Some", "Ok"].contains(&path.as_str());
        if holds && given.len() == 1 {
            return self.function(file, given[0]);
        }
        let functions = self.definitions(file, callee);
        if functions.is_empty() {
            return None;
        }
        // What it takes from its parameters is in the arguments of its callers.
        for (to, definition) in functions {
            self.results(to, definition)?;
        }
        Some(())
    }

    /// The functions that a function of the worker returns.
    fn results(&mut self, file: usize, definition: N<'a>) -> Option<()> {
        let body = definition.field("body")?;
        if tokens_of(body).any(|token| token.kind() == "return") {
            return None;
        }
        let returns: Vec<N> = body
            .walk()
            .filter(|n| n.kind() == "return_expression" && enclosing(*n).same(definition))
            .filter(|n| !in_test_code(*n))
            .collect();
        match last_expression(body) {
            Some(last) => self.function(file, last)?,
            None if returns.is_empty() || last_statement(body).is_some_and(sometimes) => {
                return None;
            }
            None => {}
        }
        for node in returns {
            self.function(file, *node.named().first()?)?;
        }
        Some(())
    }

    /// The functions that the expression `value` takes from the code around it,
    /// as a closure does: whether there is one, or None when the scan is not sure.
    fn names(&mut self, file: usize, value: N<'a>) -> Option<bool> {
        let span = span_of(file, value);
        if let Some(&known) = self.values.get(&span) {
            return Some(known);
        }
        self.values.insert(span, false);
        let mut found = false;
        let mut todo = vec![value];
        while let Some(node) = todo.pop() {
            // The handler of a function of the worker is the code of that function.
            if self.is_handler(file, node) && !node.same(value) {
                continue;
            }
            todo.extend(built(node));
            found |= match node.kind() {
                "closure_expression" => true,
                "identifier" if is_value_name(node) => self.name(file, node, value)?,
                "scoped_identifier" if is_value_name(node) => self.named_item(file, node)?,
                "field_expression" => self.named_field(file, node)?,
                "field_pattern"
                    if self.holds_function(&text(node.field("name"))) != Function::No =>
                {
                    return None;
                }
                // `run!(self.next)`
                "." if node.next_sibling().is_some_and(|n| {
                    n.kind() == "identifier"
                        && !is_called(n)
                        && self.holds_function(&n.text()) != Function::No
                }) =>
                {
                    return None;
                }
                _ => false,
            };
        }
        self.values.insert(span, found);
        Some(found)
    }

    fn is_handler(&self, file: usize, node: N<'a>) -> bool {
        self.scanner.handler_spans.contains(&span_of(file, node))
    }

    /// The name of a variable, a function or a constant in the expression `value`.
    fn name(&mut self, file: usize, node: N<'a>, value: N<'a>) -> Option<bool> {
        let called = is_called(node);
        let binding = match self.binding(node) {
            Some(binding) if called => {
                return self.variable(file, node, binding).map(|()| true);
            }
            // The walk reads its value.
            Some(binding) if within(binding.at(), value) => return Some(false),
            Some(binding) => binding,
            // A macro in `value` can bind it.
            None if in_tokens_of(node, value) && !self.unsure(file, node) => {
                let known = !self.definitions(file, node).is_empty();
                let function = called && !starts_upper(&node.text());
                return match known {
                    true => self.named_item(file, node),
                    false => (!function).then_some(false),
                };
            }
            None => return self.named_item(file, node),
        };
        let at = binding.at();
        let mut item = false;
        let mut sources = Vec::new();
        match binding {
            Binding::Value(source) | Binding::Part(source) => {
                sources.push((file, source));
                let (others, or_item) = self.other_values(node, source)?;
                sources.extend(others.into_iter().map(|other| (file, other)));
                if or_item {
                    item = self.named_item(file, node)?;
                    let found = self.definitions(file, node);
                    self.code.extend(found);
                }
            }
            Binding::Parameter(parameter) => {
                let function = enclosing_item(node)?;
                let written = parameter.field("type")?;
                match self.types.function(written, function, &mut HashSet::new()) {
                    Function::No => return Some(false),
                    Function::Yes => {
                        return self.variable(file, node, binding).map(|()| true);
                    }
                    Function::Maybe => sources = self.arguments(file, parameter)?,
                }
            }
            Binding::Unknown(_) => return None,
        }
        let later = self.later_values(node, at)?;
        let later = later.into_iter().map(|value| (file, value));
        sources.extend(later.filter(|&(from, value)| !self.is_handler(from, value)));
        self.sources(sources).map(|found| found || item)
    }

    /// Adds the ones of `sources` that have a function: whether there is one.
    fn sources(&mut self, sources: Vec<At<'a>>) -> Option<bool> {
        let mut found = false;
        for (file, source) in sources {
            if self.names(file, source)? {
                self.code.push((file, source));
                found = true;
            }
        }
        Some(found)
    }

    /// `save`, `SAVE` and `make(x)` in an expression: whether it is, or gives, a function.
    fn named_item(&mut self, file: usize, node: N<'a>) -> Option<bool> {
        if self.unsure(file, node) {
            return None;
        }
        let mut found = false;
        for (_, item) in self.constants(file, node) {
            let written = item.field("type")?;
            if self.types.function(written, item, &mut HashSet::new()) != Function::No {
                self.item(file, node)?;
                found = true;
            }
        }
        let called = is_called(node);
        for (to, definition) in self.definitions(file, node) {
            let Some(returned) = definition.field("return_type").filter(|_| called) else {
                found |= !called;
                continue;
            };
            match self
                .types
                .function(returned, definition, &mut HashSet::new())
            {
                Function::No => {}
                Function::Maybe => found = true,
                Function::Yes => {
                    self.results(to, definition)?;
                    found = true;
                }
            }
        }
        Some(found)
    }

    /// Whether a field with this name can hold a function.
    fn holds_function(&self, name: &str) -> Function {
        self.types.holds(name)
    }

    /// `x.g` and `x.g()` in an expression.
    fn named_field(&mut self, file: usize, node: N<'a>) -> Option<bool> {
        let field = node.field("field")?;
        if is_called(field) && !is_called_field(node) {
            return self.named_item(file, field);
        }
        let name = match field.kind() {
            "integer_literal" => "0".to_string(),
            _ => field.text(),
        };
        let holds = self.holds_function(&name);
        if holds == Function::No {
            return Some(false);
        }
        let (owner, name) = self.known_field(file, node)?;
        if holds == Function::Yes {
            return self.field(&owner, &name).map(|()| true);
        }
        let values = self.values_of(&owner, &name)?;
        self.sources(values)
    }

    /// What binds the name `node` where it is; None for a name that is no local one.
    fn binding(&self, node: N<'a>) -> Option<Binding<'a>> {
        self.binding_around(node, node)
    }

    /// The values that the name `node` has in other builds than the one of `source`:
    /// `a` of `#[cfg(unix)] let c = a; #[cfg(windows)] let c = b;`. With true when
    /// a build can have no such `let`: the name is then the one of an item. None
    /// when the scan does not know one of the values.
    fn other_values(&self, node: N<'a>, source: N<'a>) -> Option<(Vec<N<'a>>, bool)> {
        let mut out = Vec::new();
        let mut last = source;
        while let Some(own) = let_of(last).filter(|own| sometimes(*own)) {
            let name = node.text();
            let mut before = own.prev_sibling();
            let mut found = None;
            while let Some(one) = before.filter(|_| found.is_none()) {
                if one.kind() == "let_declaration" {
                    found = self.bound(one, &name).filter(|_| !of_tests(one));
                }
                before = one.prev_sibling();
            }
            last = match found.or_else(|| self.binding_around(node, own.parent()?)) {
                Some(Binding::Value(other) | Binding::Part(other)) => other,
                Some(_) => return None,
                None => return Some((out, true)),
            };
            // `let mut c = a; c = b;` before the other `let`
            if let_of(last).is_some_and(|before| can_change(before, own, &name)) {
                return None;
            }
            out.push(last);
        }
        Some((out, false))
    }

    /// What binds the name `node`, out of the node `below` around it.
    fn binding_around(&self, node: N<'a>, below: N<'a>) -> Option<Binding<'a>> {
        let name = node.text();
        let mut below = below;
        while let Some(scope) = below.parent() {
            let inside = |field: &str| scope.field(field).is_some_and(|part| within(node, part));
            let before = |one: N| one.end() <= node.start();
            let conditions = |part: Option<N<'a>>| {
                let all = part.map(|p| p.walk().collect::<Vec<_>>());
                all.into_iter()
                    .flatten()
                    .filter(|n| n.kind() == "let_condition" && before(*n))
                    .rev()
                    .find_map(|n| self.bound(n, &name))
            };
            let found = match scope.kind() {
                "function_item" => scope.field("parameters").and_then(|all| {
                    all.named().into_iter().find_map(|parameter| {
                        let bound = binds(parameter.field("pattern")?, &name)?;
                        Some(match bound {
                            _ if of_tests(parameter) => return None,
                            Bound::Whole => Binding::Parameter(parameter),
                            _ => Binding::Unknown(parameter),
                        })
                    })
                }),
                "closure_expression" => scope.field("parameters").and_then(|all| {
                    let bound = all.named().into_iter().any(|parameter| {
                        let pattern = parameter.field("pattern").unwrap_or(parameter);
                        binds(pattern, &name).is_some()
                    });
                    bound.then_some(Binding::Unknown(all))
                }),
                "for_expression" if inside("body") => self.bound(scope, &name),
                "if_expression" if !inside("alternative") => conditions(scope.field("condition")),
                "while_expression" => conditions(scope.field("condition")),
                "match_arm" => {
                    let pattern = scope.field("pattern");
                    conditions(pattern).or_else(|| {
                        let pattern = *pattern?.named().first()?;
                        let mut up = scope.parent();
                        while let Some(p) = up.filter(|p| p.kind() != "match_expression") {
                            up = p.parent();
                        }
                        self.pattern(pattern, up?.field("value"), &name)
                    })
                }
                // Also the statements that are not in a block, as in `ERROR`.
                _ => scope
                    .named()
                    .into_iter()
                    .filter(|n| n.kind() == "let_declaration" && before(*n))
                    .rev()
                    .filter_map(|n| Some((n, self.bound(n, &name)?)))
                    // The attributes are slow: only for a `let` with the name.
                    .find(|(n, _)| !of_tests(*n))
                    .map(|(_, bound)| bound),
            };
            if found.is_some() || scope.kind() == "function_item" {
                return found;
            }
            below = scope;
        }
        None
    }

    /// The value that a `let` or a `for` gives `name`.
    fn bound(&self, node: N<'a>, name: &str) -> Option<Binding<'a>> {
        self.pattern(node.field("pattern")?, node.field("value"), name)
    }

    fn pattern(&self, pattern: N<'a>, value: Option<N<'a>>, name: &str) -> Option<Binding<'a>> {
        // `let (a, b) = (x, y)`
        if let Some(value) = value.filter(|v| v.kind() == "tuple_expression")
            && pattern.kind() == "tuple_pattern"
        {
            let (names, values) = (pattern.named_without(&["comment"]), built_parts(value));
            if names.len() == values.len() {
                let mut each = names.into_iter().zip(values);
                return each.find_map(|(p, v)| self.pattern(p, Some(v), name));
            }
        }
        Some(match (binds(pattern, name)?, value) {
            (Bound::Whole, Some(value)) => Binding::Value(value),
            (Bound::Part, Some(value)) => Binding::Part(value),
            _ => Binding::Unknown(pattern),
        })
    }

    /// The arguments that the callers of a function give its `parameter`: None
    /// when the scan is not sure that it has each caller.
    fn arguments(&self, file: usize, parameter: N<'a>) -> Option<Vec<At<'a>>> {
        let list = parameter.parent()?;
        let function = list.parent().filter(|f| f.kind() == "function_item")?;
        let at = elements(list).iter().position(|p| p.same(parameter))?;
        let mut out = Vec::new();
        // With no caller, the function does not run.
        for (from, call) in self.callers(file, function)? {
            let mut callee = call.field("function")?;
            if callee.kind() == "generic_function" {
                callee = callee.field("function")?;
            }
            // The parameters count `self`: `x.f(a)` does not write it.
            let by_dot = usize::from(callee.kind() == "field_expression");
            let given = elements(call.field("arguments")?);
            let at = at.checked_sub(by_dot)?;
            let unsure = |n: &N| n.kind() == "ERROR" || sometimes(*n);
            if given.iter().take(at + 1).any(unsure) {
                // `f(#[cfg(unix)] a, #[cfg(windows)] b)`: each one can be the argument.
                out.extend(given.into_iter().map(|argument| (from, argument)));
            } else {
                out.push((from, *given.get(at)?));
            }
        }
        Some(out)
    }

    /// Each call of `function`; None when the code can call it in another way:
    /// a trait, an attribute macro, a value (`.map(hold)`), the tokens of a macro.
    fn callers(&self, file: usize, function: N<'a>) -> Option<Vec<At<'a>>> {
        let scanner = self.scanner;
        let name = text(function.field("name"));
        parameters(function)?;
        if of_trait(function) || !inert(function) || self.types.broken.contains(&name) {
            return None;
        }
        let keys = Lang::Rust.definition_keys(function, file, false, &scanner.held);
        let free = keys.iter().any(|key| matches!(key, Key::Fn(_)));
        let has_self = Lang::Rust.has_self(function);
        let mut names = HashSet::from([name.clone()]);
        names.extend(scanner.shapes.renames.names_of(&name).cloned());
        // `Reload::new(..)` has the two names.
        let hidden_owner = || {
            keys.iter().any(|key| match key {
                Key::Path(Some(of), _) => self.names_of(of).iter().any(|name| self.hides(name)),
                _ => false,
            })
        };
        if names.iter().any(|name| self.hides(name)) && (free || has_self || hidden_owner()) {
            return None;
        }
        let mut out = Vec::new();
        let places = names.iter().filter_map(|name| self.types.places.get(name));
        for &(from, node) in places.flatten() {
            let Some(parent) = node.parent() else {
                continue;
            };
            if in_test_code(node) || in_use(node) {
                continue;
            }
            let part = match parent.kind() {
                "function_item" => continue,
                // The name of a path; not `name::other`.
                "scoped_identifier" if parent.field("name").is_some_and(|n| n.same(node)) => parent,
                "scoped_identifier" => continue,
                "token_tree" => {
                    if self.in_tokens(node, &keys, free, has_self) {
                        return None;
                    }
                    continue;
                }
                _ => node,
            };
            // `tokio::sync::watch::channel`: `watch` is a module.
            let path_of_longer = part.parent().is_some_and(|p| {
                p.is(&["scoped_identifier", "scoped_type_identifier"])
                    && p.field("path").is_some_and(|path| path.same(part))
            });
            if path_of_longer {
                continue;
            }
            // `other::hold(..)`: a crate that the scan does not read, or this one by a
            // name that it does not know.
            if Lang::Rust.foreign(part, from, &scanner.shapes) {
                let path = text(part.field("path"));
                if free && !path.starts_with("std::") {
                    return None;
                }
                continue;
            }
            let of_type = part.kind() == "scoped_identifier"
                && self.names_type(&text(part.field("path")), &keys, node);
            if is_called(part) {
                let same = Lang::Rust
                    .reference_keys(part, from, &scanner.shapes)
                    .iter()
                    .any(|key| keys.contains(key));
                // `<Reload>::new(..)`, `module::hold(..)`
                let owner = text(part.field("path"));
                let of_module = free
                    && part.kind() == "scoped_identifier"
                    && !starts_upper(owner.rsplit("::").next().unwrap_or_default());
                if !same && (of_type || of_module) {
                    return None;
                }
                if same
                    && scanner.can_name(from, file, function)
                    && scanner.can_call(from, arguments(part), file, function)
                {
                    out.push((from, call_of(part)?));
                }
                continue;
            }
            let value = match part.kind() {
                "scoped_identifier" => free || of_type,
                "identifier" => free && is_value_name(node) && self.binding(node).is_none(),
                _ => false,
            };
            if value {
                return None;
            }
        }
        Some(out)
    }

    /// Whether the path `owner` at `node` can name the type of a method with `keys`.
    fn names_type(&self, owner: &str, keys: &[Key], node: N<'a>) -> bool {
        keys.iter().any(|key| {
            let Key::Path(Some(of), _) = key else {
                return false;
            };
            let names = self.names_of(of);
            owner
                .split(|c: char| !(c.is_alphanumeric() || c == '_'))
                .any(|word| match word {
                    "Self" => impl_of(node).is_none_or(|own| names.contains(&own)),
                    _ => names.contains(word),
                })
        })
    }

    /// Whether `node`, a token of a macro, can be the function with `keys`.
    fn in_tokens(&self, node: N<'a>, keys: &[Key], free: bool, has_self: bool) -> bool {
        let called = is_called(node);
        match node.prev_sibling() {
            Some(before) if before.kind() == "." => has_self && called,
            Some(before) if before.kind() == "::" => {
                // `Reload::<T>::new`: the type is not the token before.
                let owner = before.prev_sibling();
                free || owner.is_none_or(|o| !o.is(&["identifier", "self", "crate", "super"]))
                    || self.names_type(&text(owner), keys, node)
            }
            _ => free && (called || self.binding(node).is_none()),
        }
    }
}

/// The function item around a node: its parameters and its local names.
pub(super) fn enclosing_item(node: N) -> Option<N> {
    let mut function = enclosing_function(node, Lang::Rust);
    while let Some(f) = function.filter(|f| f.kind() != "function_item") {
        function = enclosing_function(f, Lang::Rust);
    }
    function
}

/// The call whose callee is `name`, a name or a path: `f(..)`, `x.f(..)`,
/// `T::f(..)`, `f::<T>(..)`, `(f)(..)`.
fn call_of(name: N) -> Option<N> {
    let mut callee = name;
    loop {
        let parent = callee.parent()?;
        if parent.kind() == "call_expression" {
            return parent.field("function")?.same(callee).then_some(parent);
        }
        let of_callee = match parent.kind() {
            "field_expression" => parent.field("field")?.same(callee),
            "generic_function" => parent.field("function")?.same(callee),
            "parenthesized_expression" | "unary_expression" => true,
            _ => false,
        };
        if !of_callee {
            return None;
        }
        callee = parent;
    }
}

/// `name` is called, also in the tokens of a macro.
fn is_called(name: N) -> bool {
    call_of(name).is_some()
        || name.parent().is_some_and(|p| p.kind() == "token_tree")
            && name
                .next_sibling()
                .is_some_and(|n| n.kind() == "token_tree" && n.text().starts_with('('))
}

/// `node` is in the tokens of a macro in `value`.
fn in_tokens_of(node: N, value: N) -> bool {
    node.parent()
        .is_some_and(|p| p.kind() == "token_tree" && within(p, value))
}

/// `x.f` is called as a field: `(x.f)(..)`.
fn is_called_field(field: N) -> bool {
    field
        .parent()
        .is_some_and(|p| p.is(&["parenthesized_expression", "unary_expression"]))
}

/// The code between the two `let` has the mutable variable `name` of the first one.
fn can_change(first: N, second: N, name: &str) -> bool {
    let mutable = |n: &N| n.kind() == "mutable_specifier";
    let used = |n: N| {
        n.kind() == "identifier"
            && n.text() == name
            && first.end() <= n.start()
            && n.end() <= second.start()
    };
    first.walk().any(|n| mutable(&n)) && first.parent().is_some_and(|all| all.walk().any(used))
}

/// The `let` that gives a name the value `source`, also as a part of a tuple.
fn let_of(source: N) -> Option<N> {
    let mut up = source.parent();
    while let Some(tuple) = up.filter(|p| p.kind() == "tuple_expression") {
        up = tuple.parent();
    }
    up.filter(|up| up.kind() == "let_declaration")
}

/// The last statement of a block in a normal build.
fn last_statement(block: N) -> Option<N> {
    elements(block).last().copied()
}

/// The value of a block: its last expression, or the value of `return x;`. None
/// also when another build has another one: `#[cfg(unix)] { a } #[cfg(windows)] { b }`.
fn last_expression(block: N) -> Option<N> {
    let last = last_statement(block).filter(|last| !sometimes(*last))?;
    if last.kind() != "expression_statement" {
        return (!last.kind().ends_with("_item") && !last.kind().ends_with("_declaration"))
            .then_some(last);
    }
    let inner = *last.named().first()?;
    let ended = last.children().iter().any(|c| c.kind() == ";");
    (!ended || inner.kind() == "return_expression").then_some(inner)
}

/// The function, the closure or the `async` block around a node.
fn enclosing(node: N) -> N {
    let mut up = node;
    while let Some(p) = up.parent() {
        if p.is(&["function_item", "closure_expression", "async_block"]) {
            return p;
        }
        up = p;
    }
    up
}

/// What a pattern gives a name that it binds.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Bound {
    /// The whole value, also in `Some(name)`.
    Whole,
    /// An element of a tuple.
    Part,
    /// A field of a type of the worker, or of an enum.
    Field,
}

/// What `pattern` gives `name`; None when it does not bind it.
fn binds(pattern: N, name: &str) -> Option<Bound> {
    let bound = pattern.walk().find(|n| {
        is_name(*n, name)
            && !n.parent().is_some_and(|p| {
                p.kind() == "scoped_identifier" || p.field("type").is_some_and(|t| t.same(*n))
            })
    })?;
    let mut node = bound;
    let mut out = Bound::Whole;
    while !node.same(pattern) {
        node = node.parent()?;
        match node.kind() {
            "mut_pattern" | "ref_pattern" | "reference_pattern" | "captured_pattern"
            | "match_pattern" => {}
            "tuple_struct_pattern"
                if ["Some", "Ok", "Err"].contains(&text(node.field("type")).as_str()) => {}
            "tuple_pattern" => out = Bound::Part,
            _ => return Some(Bound::Field),
        }
    }
    Some(out)
}

/// The values that the code gives the variable `name` after its `let`:
/// `name = value`, `name.push(value)`. None for `&mut name`, `(name, b) = value`
/// and what the tokens of a macro can do.
fn later_values<'a>(
    function: N<'a>,
    name: &str,
    same: &dyn Fn(N<'a>) -> bool,
) -> Option<Vec<N<'a>>> {
    let mut out = Vec::new();
    for node in function.walk() {
        match node.kind() {
            "assignment_expression"
                if node.field("left").and_then(first_name).as_deref() == Some(name) =>
            {
                if !in_test_code(node) {
                    out.push(node.field("right")?);
                }
            }
            "assignment_expression" if parts_of(node).any(|n| is_name(n, name)) => return None,
            "token_tree" => {
                let tokens = node.children();
                let sets = tokens.iter().enumerate().any(|(at, token)| {
                    let before = at.checked_sub(1).map(|at| tokens[at].kind());
                    let after = tokens.get(at + 1).map(|n| n.kind());
                    // `info!(name = 1)` names an argument.
                    // `pick!(h)`: the macro can set it.
                    let whole = matches!(before, Some("(" | "," | "[" | "{"))
                        && matches!(after, Some(")" | "," | "]" | "}"));
                    is_name(*token, name)
                        && (before == Some("mutable_specifier")
                            || after == Some("=") && !matches!(before, Some("(" | ","))
                            || whole && !read_by_macro(node))
                        && same(*token)
                });
                if sets {
                    return None;
                }
            }
            "call_expression" => {
                let callee = node.field("function")?;
                if callee.kind() == "field_expression"
                    && first_name(callee).as_deref() == Some(name)
                    && !in_test_code(node)
                {
                    out.extend(elements(node.field("arguments")?));
                }
            }
            "reference_expression"
                if first(node).is_some_and(|n| n.text() == name && same(n))
                    && (node.children().iter()).any(|c| c.kind() == "mutable_specifier") =>
            {
                return None;
            }
            _ => {}
        }
    }
    Some(out)
}

/// `item` and what is around it have no attribute macro, and its derives make
/// no value of a field.
fn makes_no_value(item: N) -> bool {
    let known = attributes(item).into_iter().all(|attribute| {
        let path = text(attribute.named().first().copied());
        if path != "derive" {
            return is_inert(attribute);
        }
        attribute.field("arguments").is_some_and(|all| {
            all.named()
                .iter()
                .all(|d| d.kind() == "identifier" && DERIVES.contains(&d.text().as_str()))
        })
    });
    known && item.parent().is_none_or(inert)
}

/// The methods that do not change the function that they are called on.
fn reads(method: &str) -> bool {
    [
        "as_deref", "as_ref", "borrow", "call", "clone", "deref", "into", "is_none", "is_some",
        "to_owned",
    ]
    .contains(&method)
}

/// The macros that change none of their arguments.
const READS: &str = "
    anyhow assert assert_eq assert_ne bail concat dbg debug debug_assert debug_assert_eq
    debug_assert_ne debug_span ensure eprint eprintln error error_span event format info
    info_span json matches panic print println span todo trace unreachable vec warn write
    writeln";

/// The macro that gets the tokens `tree` only reads them.
fn read_by_macro(tree: N) -> bool {
    let mut tree = tree;
    loop {
        let before = tree.prev_sibling();
        let name = match tree.parent() {
            Some(up) if up.kind() == "macro_invocation" => text(up.field("macro")),
            // `a!(b!(x))`
            Some(_) if before.is_some_and(|b| b.kind() == "!") => {
                text(before.and_then(N::prev_sibling))
            }
            Some(up) if up.kind() == "token_tree" => {
                tree = up;
                continue;
            }
            _ => return false,
        };
        let name = name.rsplit("::").next().unwrap_or_default().trim();
        return READS.split_whitespace().any(|read| read == name);
    }
}

/// The names and the fields that `(a, x.f) = value` sets.
fn parts_of(assignment: N) -> impl Iterator<Item = N> {
    let left = assignment.field("left").filter(|left| {
        left.is(&[
            "tuple_expression",
            "array_expression",
            "struct_expression",
            "call_expression",
        ])
    });
    left.into_iter().flat_map(N::walk)
}

/// The tokens of the macros in `node`.
fn tokens_of(node: N) -> impl Iterator<Item = N> {
    node.walk()
        .filter(|n| n.parent().is_some_and(|p| p.kind() == "token_tree"))
}

/// The fields that `node` can give a value (see [`field_values`]); for the
/// tokens of a macro, each name in them.
fn fields_named(node: N) -> HashSet<String> {
    match node.kind() {
        "field_expression" => HashSet::from([text(node.field("field"))]),
        "struct_expression" => {
            let items = node.field("body").map(N::named).unwrap_or_default();
            (items.into_iter())
                .filter_map(|item| match item.kind() {
                    "field_initializer" => Some(text(item.field("field"))),
                    _ => shorthand(item).map(N::text),
                })
                .collect()
        }
        "struct_pattern" => (node.named().into_iter())
            .filter(|p| p.kind() == "field_pattern")
            .map(|p| text(p.field("name")))
            .collect(),
        "token_tree" => (node.walk())
            .filter(|n| n.children().is_empty())
            .map(N::text)
            .filter(|t| t.starts_with(|c: char| c.is_alphanumeric() || c == '_'))
            .collect(),
        _ => HashSet::new(),
    }
}

/// The values that `node` gives the field `field` of a type with one of `names`:
/// None for one that the scan does not know. `S { #[cfg(unix)] f: a,
/// #[cfg(windows)] f: b }` gives two.
fn field_values<'a>(
    node: N<'a>,
    names: &HashSet<String>,
    field: &str,
    types: &Types<'a>,
) -> Vec<Option<N<'a>>> {
    let of_type = |written: Option<N>| {
        let name = type_name(written).unwrap_or_default();
        names.contains(&name)
            || name == "Self" && impl_of(node).is_some_and(|own| names.contains(&own))
    };
    // `self.f` in the `impl` of another type with this field.
    let of_other = || {
        impl_of(node).is_some_and(|own| {
            let mut structs = types.structs.get(&own).into_iter().flatten();
            !names.contains(&own)
                && structs.any(|(_, item)| {
                    fields_of(*item)
                        .iter()
                        .any(|f| text(f.field("name")) == field)
                })
        })
    };
    let of_field = |value: Option<N>| {
        value.is_some_and(|v| {
            v.kind() == "field_expression"
                && text(v.field("field")) == field
                && !(v.field("value").is_some_and(|v| v.kind() == "self") && of_other())
        })
    };
    if node.kind() == "struct_expression" && of_type(node.field("name")) {
        let items = node.field("body").map(elements).unwrap_or_default();
        let value = |item: N<'a>| match item.kind() {
            "field_initializer" if text(item.field("field")) == field => Some(item.field("value")),
            _ => shorthand(item)
                .filter(|name| name.text() == field)
                .map(Some),
        };
        return items.into_iter().filter_map(value).collect();
    }
    let other = match node.kind() {
        "struct_pattern" if of_type(node.field("type")) => node
            .named()
            .iter()
            .any(|p| p.kind() == "field_pattern" && text(p.field("name")) == field)
            .then_some(None),
        "field_expression" if of_field(Some(node)) => change(node, &reads),
        "token_tree" => {
            let tokens = node.children();
            let definition = in_macro_definition(node);
            let changes = tokens.iter().enumerate().any(|(at, token)| {
                let next = tokens.get(at + 1).map(|n| (n.kind(), n.text()));
                let name = token.text();
                let sets = name == field
                    && match next {
                        Some(("=", _)) => at > 0 && tokens[at - 1].kind() == ".",
                        Some((":", _)) => definition,
                        _ => false,
                    };
                let of_value = name == field && at > 0 && tokens[at - 1].kind() == ".";
                // `&mut x.f`: any `mut` before the field in the tokens.
                let borrows = of_value
                    && tokens[..at]
                        .iter()
                        .any(|t| t.is(&["mut", "mutable_specifier"]));
                // `(x.f)(..)`, `x.f.clone()`, `x.f(..)`, `info!(x.f)`; not `swap!(x.f, y)`.
                let called = next.as_ref().is_none_or(|(kind, _)| *kind == ")")
                    && node.text().starts_with('(')
                    && (node.next_sibling())
                        .is_some_and(|n| n.kind() == "token_tree" && n.text().starts_with('('));
                let only_read = called
                    || match &next {
                        Some((".", _)) => tokens.get(at + 2).is_some_and(|m| reads(&m.text())),
                        Some(("token_tree", _)) => true,
                        _ => false,
                    };
                sets || borrows || of_value && !only_read && !read_by_macro(node)
            });
            // `Reload { f }`, `make!(Reload, f, x)`: the tokens have the type and the field.
            let outer = node.parent().is_none_or(|p| p.kind() != "token_tree");
            let has = |found: &dyn Fn(&str) -> bool| node.walk().any(|n| found(&n.text()));
            let builds = outer
                && has(&|name| name == field)
                && has(&|name| {
                    names.contains(name)
                        || name == "Self" && impl_of(node).is_none_or(|own| names.contains(&own))
                });
            // `make!(Reload, new, x)`: the macro can build the type.
            let given = !read_by_macro(node)
                && tokens.iter().enumerate().any(|(at, token)| {
                    let next = tokens.get(at + 1).map(|n| n.kind());
                    let name = token.text();
                    (names.contains(&name)
                        || name == "Self" && impl_of(node).is_some_and(|own| names.contains(&own)))
                        && next != Some("::")
                });
            (changes || builds || given).then_some(None)
        }
        _ => None,
    };
    other.into_iter().collect()
}

fn in_macro_definition(node: N) -> bool {
    let mut up = node.parent();
    while let Some(p) = up {
        if p.kind() == "macro_definition" {
            return true;
        }
        up = p.parent();
    }
    false
}
