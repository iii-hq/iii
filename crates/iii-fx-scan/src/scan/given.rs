// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! A member of JavaScript or Python that keeps what a caller gives:
//!
//! ```text
//! store = Store(save)          the call gives `save` for the parameter `put`
//! self.put = put               in the constructor
//! self.put(x)                  runs `save`
//! ```

use std::cell::{OnceCell, RefCell};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use super::makers::PYTHON_DATA;
use super::names::{By, Visited};
use super::risks::gives_data;
use super::{At, Scanner, span_of};
use crate::lang::{Bound, Key, Lang, Span, ValueOf};
use crate::tree::{N, called, text};

/// How many classes the scan reads to find the constructor of one.
const MOST_CLASSES: usize = 64;

/// The place of a parameter among the arguments of a call.
#[derive(Clone, PartialEq, Eq, Hash)]
pub(super) struct Place {
    at: Option<usize>,
    /// It gets all the arguments from there: `...rest`.
    is_rest: bool,
    /// Python: a caller can give it by this name.
    name: Option<String>,
}

/// What a call gives for a parameter.
pub(super) struct Given<'a> {
    file: usize,
    value: ValueOf<'a>,
    /// The functions that the code writes there.
    functions: Vec<N<'a>>,
    classes: Vec<At<'a>>,
}

/// The calls of the worker, in groups: the calls of a group have the same functions.
#[derive(Default)]
struct Groups<'a> {
    /// The file, the call, and how many arguments come before the first parameter: 1 for
    /// `Base.__init__(self, put)`.
    calls: Vec<Vec<(usize, N<'a>, usize)>>,
    /// The groups of a function, or of a Python class with no constructor.
    of: HashMap<Span, Vec<usize>>,
}

type Values<'a> = HashMap<(usize, Place), Rc<Vec<Given<'a>>>>;

#[derive(Default)]
pub(super) struct Calls<'a> {
    groups: OnceCell<Groups<'a>>,
    values: RefCell<Values<'a>>,
    /// The handlers of one function only.
    of_one: OnceCell<HashSet<Span>>,
}

impl<'a> Scanner<'a> {
    /// The code that the callers give for the parameter that the code uses at `name`, into `todo`.
    pub(super) fn given_to(
        &self,
        file: usize,
        name: N<'a>,
        visited: &mut Visited<'a>,
        todo: &mut Vec<At<'a>>,
    ) {
        let Some((owner, place)) = self.place_of(file, name) else {
            return;
        };
        let groups = self.given.groups.get_or_init(|| self.groups());
        let of_owner = groups.of.get(&span_of(owner.0, owner.1));
        for &group in of_owner.into_iter().flatten() {
            if !visited.places.insert((group, place.clone())) {
                continue;
            }
            let values = self.values_at(&groups.calls[group], group, &place);
            self.scopes[file].step(1 + values.len());
            for given in values.iter() {
                let file = given.file;
                todo.extend(given.functions.iter().map(|of| (file, *of)));
                todo.extend(&given.classes);
                for key in &given.value.keys {
                    self.definitions_of(file, key, By::Run, visited, todo);
                }
                for maker in &given.value.makers {
                    self.result_of((file, *maker), visited, todo);
                }
                for passed in &given.value.passed {
                    visited.passed.push((file, *passed));
                }
            }
        }
    }

    /// The function of the parameter `name`, and its place. For the field of a class with no
    /// constructor, as `put: object` of a `@dataclass`, the class.
    fn place_of(&self, file: usize, name: N<'a>) -> Option<(At<'a>, Place)> {
        let lang = self.langs[file];
        let Some(owner) = lang.function_of(&self.scopes[file], name) else {
            let around = self.scopes[file].around(name).into_iter();
            let class = around.into_iter().find(|of| lang.is_class(*of))?;
            let fields = self.typed_fields((file, class));
            let at = fields.iter().position(|field| *field == name.text())?;
            let stated = name.parent().and_then(|field| field.field("type"));
            if stated.is_some_and(|stated| self.is_data(lang, stated)) {
                return None;
            }
            let place = Place {
                at: Some(at),
                is_rest: false,
                name: Some(name.text()),
            };
            return Some(((file, class), place));
        };
        let params = lang.params(owner);
        let is_it = |of: &str| of.trim_start_matches("...") == name.text();
        let stated = |of: &N<'a>| {
            let own = of.field("pattern").or(of.field("name"));
            let own = own.or_else(|| of.named().first().copied());
            own.is_some_and(|own| is_it(&own.text()))
                .then(|| of.field("type"))
        };
        let nodes = owner.field("parameters").map(N::named).unwrap_or_default();
        let stated = nodes.iter().find_map(stated).flatten();
        if stated.is_some_and(|stated| self.is_data(lang, stated)) {
            return None;
        }
        let place = match params.iter().find(|param| is_it(&param.name)) {
            Some(param) => Place {
                at: param.at,
                is_rest: param.name.starts_with("..."),
                name: param.by_name.then(|| param.name.clone()),
            },
            // `*calls` of Python
            None => {
                let of = owner.field("parameters").map(N::walk).into_iter().flatten();
                let mut rest = of.filter(|of| of.kind() == "list_splat_pattern");
                rest.find(|of| {
                    of.named()
                        .first()
                        .is_some_and(|of| of.text() == name.text())
                })?;
                Place {
                    at: Some(params.iter().filter(|param| param.at.is_some()).count()),
                    is_rest: true,
                    name: None,
                }
            }
        };
        Some(((file, owner), place))
    }

    /// The type of a parameter or a field says that it has no function: `name: string`.
    fn is_data(&self, lang: Lang, stated: N<'a>) -> bool {
        const HOLDERS: [&str; 7] = [
            "Optional", "Union", "dict", "list", "set", "tuple", "typing",
        ];
        if lang != Lang::Python {
            return self.is_data_type(stated, true);
        }
        let stated = stated.text();
        let words = stated.split(|c: char| !c.is_alphanumeric() && c != '_');
        let mut words = words.filter(|word| !word.is_empty());
        words.all(|word| PYTHON_DATA.contains(&word) || HOLDERS.contains(&word))
    }

    /// The fields with a type of a Python class, first the ones of the classes that it extends.
    fn typed_fields(&self, class: At<'a>) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        let mut classes = vec![class];
        let mut at = 0;
        while let Some(&(file, class)) = classes.get(at).filter(|_| at < MOST_CLASSES) {
            at += 1;
            for base in self.langs[file].made(class).bases {
                classes.extend(self.classes_named(file, base));
            }
        }
        classes.truncate(MOST_CLASSES);
        for (file, class) in classes.into_iter().rev() {
            for (name, _) in self.langs[file].typed_fields(class) {
                if !out.contains(&name) {
                    out.push(name);
                }
            }
        }
        out
    }

    /// It asks only for the functions and the classes that a name has, and never for what a value
    /// runs: that would come back to these groups.
    fn groups(&self) -> Groups<'a> {
        let mut out = Groups::default();
        let mut by_name: HashMap<usize, usize> = HashMap::new();
        let mut by_class: HashMap<Vec<Span>, usize> = HashMap::new();
        for (file, root) in self.roots.iter().enumerate() {
            let lang = self.langs[file];
            if !matches!(lang, Lang::JavaScript | Lang::Python) {
                continue;
            }
            for call in root.walk() {
                let is_new = call.kind() == "new_expression";
                if !is_new && !call.is(lang.call_types()) {
                    continue;
                }
                let given = call.field("arguments").map(N::named).unwrap_or_default();
                if given.iter().all(|given| given.is(&TEXTS)) {
                    continue;
                }
                self.scopes[file].step(1);
                for (callee, first) in callees(lang, call) {
                    let (classes, skip) = self.classes_made(file, callee);
                    if !classes.is_empty() {
                        let spans = classes.iter().map(|&(file, class)| span_of(file, class));
                        let group = *by_class.entry(spans.collect()).or_insert_with(|| {
                            let constructors = classes.iter().flat_map(|of| self.constructors(*of));
                            out.add(constructors.collect())
                        });
                        out.calls[group].push((file, call, first + skip));
                    }
                    if callee.is(lang.function_types()) {
                        let group = out.add(vec![(file, callee)]);
                        out.calls[group].push((file, call, first));
                    }
                    let named = self.functions_named(file, callee);
                    if !named.functions.is_empty() && skip == 0 {
                        let group = *(by_name.entry(named.id))
                            .or_insert_with(|| out.add(named.functions.clone()));
                        out.calls[group].push((file, call, first));
                    }
                }
            }
        }
        out
    }

    /// The classes that the call of `callee` makes an object of, and how many arguments come
    /// before the ones of the constructor.
    fn classes_made(&self, file: usize, callee: N<'a>) -> (Vec<At<'a>>, usize) {
        let lang = self.langs[file];
        let bases = || {
            let around = self.scopes[file].around(callee).into_iter();
            let class = around.into_iter().find(|of| lang.is_class(*of));
            let bases = class
                .map(|class| lang.made(class).bases)
                .unwrap_or_default();
            let bases = bases.into_iter();
            bases
                .flat_map(|base| self.classes_named(file, base))
                .collect()
        };
        if callee.kind() == "super" {
            return (bases(), 0);
        }
        if let (Lang::Python, Some((object, name))) = (lang, lang.member(callee))
            && name == "__init__"
        {
            let is_super = called(object).is_some_and(|of| of.text() == "super");
            return match is_super {
                true => (bases(), 0),
                false => (self.classes_named(file, object), 1),
            };
        }
        (self.classes_of(file, callee), 0)
    }

    /// The constructors that a new object of the class runs. The class itself, when it is of
    /// Python and has none: a `@dataclass`.
    fn constructors(&self, class: At<'a>) -> Vec<At<'a>> {
        let mut out = Vec::new();
        let mut classes = vec![class];
        let mut at = 0;
        while let Some(&(file, class)) = classes.get(at).filter(|_| at < MOST_CLASSES) {
            at += 1;
            let lang = self.langs[file];
            let made = lang.made(class);
            let is_it =
                |of: &N| ["__init__", "constructor"].contains(&text(of.field("name")).as_str());
            let own: Vec<N> = made.code.into_iter().filter(is_it).collect();
            if own.is_empty() {
                out.extend((lang == Lang::Python).then_some((file, class)));
                for base in made.bases {
                    classes.extend(self.classes_named(file, base));
                }
            }
            out.extend(own.into_iter().map(|of| (file, of)));
        }
        out
    }

    /// What the calls of a group give for the parameter at `place`.
    fn values_at(
        &self,
        calls: &[(usize, N<'a>, usize)],
        group: usize,
        place: &Place,
    ) -> Rc<Vec<Given<'a>>> {
        let of = (group, place.clone());
        if let Some(known) = self.given.values.borrow().get(&of) {
            return known.clone();
        }
        let mut out = Vec::new();
        for &(file, call, skip) in calls {
            let arguments = call.field("arguments");
            let arguments = arguments.map(|of| of.named_without(&["comment"]));
            let mut at = 0;
            let mut is_open = false;
            for argument in arguments.unwrap_or_default().into_iter().skip(skip) {
                match argument.kind() {
                    "keyword_argument" => {
                        let name = argument.field("name").map(N::text);
                        if name.is_some() && name == place.name {
                            out.extend(argument.field("value").map(|of| self.argument(file, of)));
                        }
                    }
                    "dictionary_splat" => {}
                    // `new Store(...deps)`: each argument after it can be at each place.
                    "list_splat" | "spread_element" => {
                        is_open = true;
                        if place.at.is_some_and(|of| place.is_rest || of >= at) {
                            out.push(self.given_any(file, argument));
                        }
                    }
                    _ => {
                        let is_it = |of| of == at || of < at && place.is_rest || of > at && is_open;
                        if place.at.is_some_and(is_it) {
                            out.push(self.argument(file, argument));
                        }
                        at += 1;
                    }
                }
            }
        }
        let out = Rc::new(out);
        self.given.values.borrow_mut().insert(of, out.clone());
        out
    }

    fn argument(&self, file: usize, value: N<'a>) -> Given<'a> {
        let lang = self.langs[file];
        let mut functions = Vec::new();
        let mut walk = value.walk();
        while let Some(node) = walk.next() {
            if node.is(lang.function_types()) {
                functions.push(node);
                walk.pass();
            } else if node.is(&["dictionary", "object"])
                || node.is(lang.call_types()) && called(node).is_some_and(|of| gives_data(of, lang))
            {
                walk.pass();
            }
        }
        let is_name = value.is(&["identifier", "attribute", "member_expression"]);
        Given {
            file,
            value: lang.value_of(&self.scopes[file], value),
            functions,
            classes: match is_name {
                true => self.classes_named(file, value),
                false => vec![],
            },
        }
    }

    /// What `...all` can give: each function that the code names in the value of `all`.
    fn given_any(&self, file: usize, value: N<'a>) -> Given<'a> {
        let (lang, scopes) = (self.langs[file], &self.scopes[file]);
        let mut out = self.argument(file, value);
        let mut values = vec![value];
        for name in value.walk().filter(|node| node.kind() == "identifier") {
            if let Some(Bound::Value(value, _)) = lang.bound(scopes, name) {
                values.push(value);
            }
        }
        for value in values {
            for part in value.walk() {
                if part.is(lang.function_types()) {
                    out.functions.push(part);
                } else if part.is(&["identifier", "attribute", "member_expression"]) {
                    // `super(...calls)` in a function with `...calls`
                    let place = self.place_of(file, part);
                    if place.is_some_and(|(_, place)| place.is_rest) {
                        out.value.passed.push(part);
                    }
                    let of = lang.value_of(scopes, part);
                    out.value.keys.extend(of.keys);
                    out.value.makers.extend(of.makers);
                    out.value.passed.extend(of.passed);
                }
            }
        }
        out
    }

    /// The parameters of a function around `unit` that the name `name` of its code has, when the
    /// code can run the value, and an object that the function gives has the code:
    /// `function makeStore(put) { return { run: () => put() } }`.
    pub(super) fn captured_places(&self, file: usize, unit: N<'a>, name: N<'a>) -> Vec<N<'a>> {
        let (lang, scopes) = (self.langs[file], &self.scopes[file]);
        let mut out = lang.passed_to_name(scopes, name);
        out.retain(|name| {
            let Some(owner) = lang.function_of(scopes, *name).filter(|of| !of.same(unit)) else {
                return false;
            };
            let mut around = scopes.around(*name);
            let end = around.iter().position(|part| part.same(owner));
            around.truncate(end.unwrap_or(0));
            if around.iter().any(|part| self.is_of_one(file, *part)) {
                return true;
            }
            for part in around.into_iter().rev() {
                if part.is(&["arguments", "argument_list"]) {
                    return false;
                }
                if part.is(lang.function_types()) && self.is_in_object(file, part) {
                    return true;
                }
            }
            false
        });
        out
    }

    /// The node is the handler of one function only: `(x) => put(x)` of
    /// `function add(put) { iii.registerFunction('a::b', (x) => put(x)) }`. With an id that the
    /// caller gives, each caller has its own function, and the scan knows which `put` it gives.
    fn is_of_one(&self, file: usize, node: N<'a>) -> bool {
        let of_one = self.given.of_one.get_or_init(|| {
            let mut ids: HashMap<Span, usize> = HashMap::new();
            for handlers in self.handlers.values() {
                let mut spans = HashSet::new();
                for &(file, node) in handlers {
                    spans.insert(span_of(file, node));
                    // `register_function("a::b", run)`, for a `def run(x)` next to it
                    if node.kind() == "identifier" {
                        let named = self.definitions.get(&Key::Name(node.text()));
                        let own = named.into_iter().flatten().filter(|of| of.0 == file);
                        spans.extend(own.map(|&(file, of)| span_of(file, of)));
                    }
                }
                for span in spans {
                    *ids.entry(span).or_default() += 1;
                }
            }
            ids.retain(|_, ids| *ids == 1);
            ids.into_keys().collect()
        });
        of_one.contains(&span_of(file, node))
    }

    /// An object has the function: it is a method, the value of a member, or a name of one.
    fn is_in_object(&self, file: usize, function: N<'a>) -> bool {
        let lang = self.langs[file];
        let mut value = function;
        while let Some(up) = value.parent().filter(|up| {
            up.is(&[
                "parenthesized_expression",
                "as_expression",
                "decorated_definition",
            ])
        }) {
            value = up;
        }
        let parent = value.parent();
        let is_kept = parent.is_some_and(|parent| match parent.kind() {
            "pair" | "class_body" | "object" | "public_field_definition" | "field_definition" => {
                true
            }
            "assignment" | "assignment_expression" => parent
                .field("left")
                .is_some_and(|left| lang.member(left).is_some()),
            // The body of a Python class.
            "block" => parent.parent().is_some_and(|of| lang.is_class(of)),
            _ => false,
        });
        is_kept
            || lang
                .function_name(function)
                .is_some_and(|name| self.names.members.names.contains(&(file, name)))
    }
}

impl<'a> Groups<'a> {
    fn add(&mut self, functions: Vec<At<'a>>) -> usize {
        let group = self.calls.len();
        self.calls.push(vec![]);
        for (file, function) in functions {
            let of = self.of.entry(span_of(file, function)).or_default();
            if of.last() != Some(&group) {
                of.push(group);
            }
        }
        group
    }
}

/// The functions that get the arguments of the call, each one with the number of arguments that it
/// does not get: `Store` and 1 for `partial(Store, put)` and for `Store.bind(null, put)`.
fn callees<'a>(lang: Lang, call: N<'a>) -> Vec<(N<'a>, usize)> {
    let Some(mut callee) = called(call).or(call.field("constructor")) else {
        return vec![];
    };
    // `new (Store as any)(put)`
    while callee.is(&["as_expression", "parenthesized_expression"]) {
        let Some(inner) = callee.named_without(&["comment"]).first().copied() else {
            break;
        };
        callee = inner;
    }
    let mut out = vec![(callee, 0)];
    let (object, name) = match lang.member(callee) {
        Some((object, name)) => (Some(object), name),
        None => (None, callee.text()),
    };
    match name.as_str() {
        "partial" if lang == Lang::Python => {
            out.extend(lang.call_args(call).first().map(|of| (*of, 1)));
        }
        "bind" | "call" if lang == Lang::JavaScript => out.extend(object.map(|of| (of, 1))),
        _ => {}
    }
    out
}

/// The arguments that are no function and name none.
const TEXTS: [&str; 10] = [
    "comment", "false", "float", "integer", "none", "null", "number", "regex", "string", "true",
];
