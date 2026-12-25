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
    /// Its type says that it has no function: `name: str`.
    is_typed: bool,
}

/// A parameter whose callers a reach reads.
#[derive(Clone, Copy)]
pub(super) struct Passed<'a> {
    at: At<'a>,
    /// Only the values that surely are functions: its type says that it is none.
    is_typed: bool,
}

impl<'a> Passed<'a> {
    pub(super) fn new(at: At<'a>) -> Self {
        let is_typed = false;
        Self { at, is_typed }
    }
}

/// A parameter of another function that the code of a function can run.
#[derive(Clone, Copy)]
pub(super) struct Captured<'a> {
    pub(super) owner: At<'a>,
    pub(super) passed: Passed<'a>,
    /// An object, or the handler of one function only, has the code: each caller of the owner counts.
    pub(super) is_kept: bool,
}

/// What a call gives for a parameter.
pub(super) struct Given<'a> {
    file: usize,
    value: ValueOf<'a>,
    /// The functions that the code writes there.
    functions: Vec<N<'a>>,
    classes: Vec<At<'a>>,
    /// It is a new object of a class: `Store(name)`.
    is_object: bool,
}

/// The calls of the worker, in groups: the calls of a group have the same functions.
#[derive(Default)]
struct Groups<'a> {
    /// The file, the call, and how many arguments come before the first parameter: 1 for
    /// `Base.__init__(self, put)`.
    calls: Vec<Vec<(usize, N<'a>, usize)>>,
    /// The groups of a function, or of a Python class with no constructor.
    of: HashMap<Span, Vec<usize>>,
    /// The functions of the groups, in the order of the source.
    functions: Vec<At<'a>>,
}

type Values<'a> = HashMap<(usize, Place), Rc<Vec<Given<'a>>>>;

#[derive(Default)]
pub(super) struct Calls<'a> {
    groups: OnceCell<Groups<'a>>,
    values: RefCell<Values<'a>>,
    /// The handlers of one function only.
    of_one: OnceCell<HashSet<Span>>,
    /// The functions that make an object with a function (see [`Scanner::makes_object`]).
    makes_object: RefCell<HashMap<Span, bool>>,
}

impl<'a> Scanner<'a> {
    /// The code that the callers give for the parameter, into `todo`.
    pub(super) fn given_to(
        &self,
        passed: Passed<'a>,
        visited: &mut Visited<'a>,
        todo: &mut Vec<At<'a>>,
    ) {
        let (file, name) = passed.at;
        let Some((owner, mut place)) = self.place_of(file, name) else {
            return;
        };
        place.is_typed |= passed.is_typed;
        // The compiler of TypeScript checks a type. Python does not.
        let has_makers = !place.is_typed || self.langs[file] == Lang::Python;
        let groups = self.given.groups.get_or_init(|| self.groups());
        let of_owner = groups.of.get(&span_of(owner.0, owner.1));
        let mut all = Vec::new();
        if visited.defaults.insert(span_of(file, name)) {
            all.extend(self.default_of(owner, name).map(|of| Rc::new(vec![of])));
        }
        for &group in of_owner.into_iter().flatten() {
            if visited.places.insert((group, place.clone())) {
                all.push(self.values_at(&groups.calls[group], group, &place));
            }
        }
        for values in all {
            self.scopes[file].step(1 + values.len());
            for given in values.iter() {
                let file = given.file;
                todo.extend(given.functions.iter().map(|of| (file, *of)));
                todo.extend(&given.classes);
                for key in &given.value.keys {
                    let is_sure = !place.is_typed || matches!(key, Key::Name(_));
                    if is_sure && !self.is_data_property(key) {
                        self.definitions_of(file, key, By::Run, visited, todo);
                    }
                }
                for maker in given.value.makers.iter().filter(|_| has_makers) {
                    self.result_of((file, *maker), visited, todo);
                }
                visited
                    .passed
                    .extend(given.value.passed.iter().map(|name| Passed {
                        at: (file, *name),
                        is_typed: place.is_typed,
                    }));
            }
        }
    }

    /// The functions and the classes that the callers surely give for the parameter: not the code of
    /// a call when the scan cannot tell what it gives.
    pub(super) fn functions_for(&self, at: At<'a>) -> Vec<At<'a>> {
        let mut out = Vec::new();
        let mut seen = HashSet::new();
        let mut visited = Visited::default();
        let mut todo = vec![Passed::new(at)];
        while let Some(passed) = todo.pop() {
            let (file, name) = passed.at;
            let Some((owner, mut place)) = self.place_of(file, name) else {
                continue;
            };
            place.is_typed |= passed.is_typed;
            let groups = self.given.groups.get_or_init(|| self.groups());
            let of_owner = groups.of.get(&span_of(owner.0, owner.1));
            for &group in of_owner.into_iter().flatten() {
                if !seen.insert((group, place.clone())) {
                    continue;
                }
                let values = self.values_at(&groups.calls[group], group, &place);
                self.scopes[file].step(1 + values.len());
                for given in values.iter().filter(|given| !given.is_object) {
                    let file = given.file;
                    out.extend(given.functions.iter().map(|of| (file, *of)));
                    out.extend(&given.classes);
                    for key in &given.value.keys {
                        let is_sure = !place.is_typed || matches!(key, Key::Name(_));
                        if is_sure && !self.is_data_property(key) {
                            self.definitions_of(file, key, By::Held, &mut visited, &mut out);
                        }
                    }
                    for &maker in &given.value.makers {
                        let named = self.functions_named(file, maker);
                        let made = named.functions.iter().flat_map(|of| self.made_in(*of));
                        out.extend(made);
                    }
                    todo.extend(given.value.passed.iter().map(|name| Passed {
                        at: (file, *name),
                        is_typed: place.is_typed,
                    }));
                }
            }
        }
        out
    }

    /// The functions in `function` that it gives back: `inner` of `def logged(call)`.
    pub(super) fn made_in(&self, (file, function): At<'a>) -> Vec<At<'a>> {
        let lang = self.langs[file];
        let inner = self.inner(file, function);
        let mut out = Vec::new();
        for value in lang.returned(function) {
            let name = value.text();
            out.extend(value.is(lang.function_types()).then_some((file, value)));
            let named = |of: &&N<'a>| lang.function_name(**of).is_some_and(|of| of == name);
            out.extend(inner.iter().filter(named).map(|of| (file, *of)));
        }
        out
    }

    /// `store.url` of a Python `@property` that gives data: the property ran where the code read it,
    /// and the value has no function.
    fn is_data_property(&self, key: &Key) -> bool {
        const PROPERTIES: [&str; 3] = [
            "@property",
            "@cached_property",
            "@functools.cached_property",
        ];
        let is_it = |&(file, function): &At<'a>| {
            self.langs[file] == Lang::Python
                && (self.langs[file].decorators(function).iter())
                    .any(|of| PROPERTIES.contains(&of.text().as_str()))
                && self.gives_only_data((file, function))
        };
        let named = self.definitions.get(key);
        named.is_some_and(|named| !named.is_empty() && named.iter().all(is_it))
    }

    /// The functions that the code calls with arguments, and the constructors.
    pub(super) fn called_functions(&self) -> Vec<At<'a>> {
        let groups = self.given.groups.get_or_init(|| self.groups());
        let functions = groups.functions.iter().copied();
        functions
            .filter(|&(file, of)| !self.langs[file].is_class(of))
            .collect()
    }

    /// The parameters of the function, each one with: it gets all the arguments from there.
    pub(super) fn given_names(&self, file: usize, function: N<'a>) -> Vec<(String, bool)> {
        let params = self.langs[file].params(function).into_iter();
        let names = params.map(|param| match param.name.strip_prefix("...") {
            Some(name) => (name.to_string(), true),
            None => (param.name, false),
        });
        // `*calls` of Python
        let parameters = function.field("parameters").map(N::walk);
        let rest = parameters.into_iter().flatten();
        let rest = rest.filter(|of| of.kind() == "list_splat_pattern");
        let rest = rest.filter_map(|of| Some((of.named().first()?.text(), true)));
        names.chain(rest).collect()
    }

    /// The function of the parameter `name`, and its place. For the field of a class with no
    /// constructor, as `put: object` of a `@dataclass`, the class.
    fn place_of(&self, file: usize, name: N<'a>) -> Option<(At<'a>, Place)> {
        let lang = self.langs[file];
        let Some(owner) = lang.function_of(&self.scopes[file], name) else {
            let around = self.scopes[file].around(name).into_iter();
            let class = around.into_iter().find(|of| lang.is_class(*of))?;
            let (fields, is_sure) = self.typed_fields((file, class));
            let at = fields.iter().position(|field| *field == name.text());
            let stated = name.parent().and_then(|field| field.field("type"));
            let place = Place {
                at: at.filter(|_| is_sure).or((!is_sure).then_some(0)),
                is_rest: !is_sure,
                name: Some(name.text()),
                is_typed: stated.is_some_and(|stated| self.is_data(lang, stated)),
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
        self.scopes[file].step(params.len() + nodes.len());
        let stated = nodes.iter().find_map(stated).flatten();
        let is_typed = stated.is_some_and(|stated| self.is_data(lang, stated));
        let place = match params.iter().find(|param| is_it(&param.name)) {
            Some(param) => Place {
                at: param.at,
                is_rest: param.name.starts_with("..."),
                name: param.by_name.then(|| param.name.clone()),
                is_typed,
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
                    is_typed,
                }
            }
        };
        Some(((file, owner), place))
    }

    /// The default of the parameter `name`: `put = lambda x: ..`.
    fn default_of(&self, (file, function): At<'a>, name: N<'a>) -> Option<Given<'a>> {
        let is_it = |of: &N<'a>| {
            let own = of
                .field("pattern")
                .or(of.field("name"))
                .or(of.field("left"));
            own.is_some_and(|own| own.text() == name.text())
        };
        let params = function.field("parameters").map(N::named)?;
        let param = params.into_iter().find(is_it)?;
        let default = param.field("value").or(param.field("right"))?;
        Some(self.argument(file, default))
    }

    /// The type of a parameter or a field says that it has no function: `name: string`.
    fn is_data(&self, lang: Lang, stated: N<'a>) -> bool {
        const HOLDERS: [&str; 7] = [
            "Optional", "Union", "dict", "list", "set", "tuple", "typing",
        ];
        const LISTS: [&str; 4] = ["dict[", "list[", "set[", "tuple["];
        if lang != Lang::Python {
            return self.is_data_type(stated, true);
        }
        let stated = stated.text();
        // `dict[str, Any]`
        let whole = stated.strip_suffix(" | None").unwrap_or(&stated);
        let is_list = whole.ends_with(']') && LISTS.iter().any(|list| whole.starts_with(list));
        let words = stated.split(|c: char| !c.is_alphanumeric() && c != '_');
        let mut words = words.filter(|word| !word.is_empty());
        words.all(|word| {
            let is_open = is_list && ["Any", "object"].contains(&word);
            is_open || PYTHON_DATA.contains(&word) || HOLDERS.contains(&word)
        })
    }

    /// The fields with a type of a Python class, first the ones of the classes that it extends. And
    /// if the scan is sure of their order: a class of them with no decorator can have other rules,
    /// and a field of `kw_only` has no place.
    fn typed_fields(&self, class: At<'a>) -> (Vec<String>, bool) {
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
        let mut decorated = HashSet::new();
        let mut is_by_name = false;
        for (file, class) in classes.into_iter().rev() {
            let fields = self.langs[file].typed_fields(class);
            if !fields.is_empty() {
                let around = class.parent();
                let around = around.filter(|up| up.kind() == "decorated_definition");
                decorated.insert(around.is_some());
                let text = around.unwrap_or(class).text();
                is_by_name |= text.contains("kw_only") || text.contains("KW_ONLY");
            }
            for (name, _) in fields {
                if !out.contains(&name) {
                    out.push(name);
                }
            }
        }
        (out, decorated.len() < 2 && !is_by_name)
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
    pub(super) fn classes_made(&self, file: usize, callee: N<'a>) -> (Vec<At<'a>>, usize) {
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
            let arguments = arguments.unwrap_or_default();
            self.scopes[file].step(arguments.len());
            let mut at = 0;
            let mut is_open = false;
            for argument in arguments.into_iter().skip(skip) {
                match argument.kind() {
                    "keyword_argument" => {
                        let name = argument.field("name").map(N::text);
                        if name.is_some() && name == place.name {
                            out.extend(argument.field("value").map(|of| self.argument(file, of)));
                        }
                    }
                    // `Store(**deps)`: the code gives the value to `put` of `deps`.
                    "dictionary_splat" => out.extend(place.name.iter().map(|name| Given {
                        file,
                        value: ValueOf {
                            keys: vec![Key::Member(Lang::Python, name.clone())],
                            ..ValueOf::default()
                        },
                        functions: vec![],
                        classes: vec![],
                        is_object: false,
                    })),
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
        let bound = match lang.bound(&self.scopes[file], value) {
            Some(Bound::Value(of, _)) => of,
            _ => value,
        };
        let makes = |of: N<'a>| !self.classes_made(file, of).0.is_empty();
        Given {
            is_object: bound.kind() == "new_expression" || called(bound).is_some_and(makes),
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
            let mut walk = value.walk();
            while let Some(part) = walk.next() {
                if part.is(lang.call_types()) && self.gives_list_of_data(file, part) {
                    walk.pass();
                } else if part.is(lang.function_types()) {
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

    /// Each function of the worker that the call can call gives a list that it writes with data:
    /// `return float(x), 1.0`.
    fn gives_list_of_data(&self, file: usize, call: N<'a>) -> bool {
        let Some(function) = called(call) else {
            return false;
        };
        let is_data = |file: usize, value: N<'a>| {
            let given = self.argument(file, value);
            let of = given.value;
            called(value).is_some_and(|of| gives_data(of, self.langs[file]))
                || given.functions.is_empty()
                    && given.classes.is_empty()
                    && of.keys.is_empty()
                    && of.makers.is_empty()
                    && of.passed.is_empty()
        };
        let gives_data = |&(file, function): &At<'a>| {
            let values = self.langs[file].returned(function);
            let is_list = |value: &N| value.is(&["array", "expression_list", "list", "tuple"]);
            !values.is_empty()
                && values.iter().all(is_list)
                && (values
                    .iter()
                    .flat_map(|value| value.named_without(&["comment"])))
                .all(|value| is_data(file, value))
        };
        let named = self.functions_named(file, function);
        !named.functions.is_empty() && named.functions.iter().all(gives_data)
    }

    /// The parameters of other functions than `unit` that the name `name` of its code has, when the
    /// code can run the value: `function makeStore(put) { return { run: () => put() } }`.
    pub(super) fn captured_by(&self, file: usize, unit: N<'a>, name: N<'a>) -> Vec<Captured<'a>> {
        let (lang, scopes) = (self.langs[file], &self.scopes[file]);
        let passed = lang.passed_to_name(scopes, name);
        if passed.is_empty() {
            return vec![];
        }
        let around = scopes.around(name);
        let captured = |param: N<'a>| {
            let owner = lang.function_of(scopes, param)?;
            if owner.same(unit) {
                return None;
            }
            // `current = put` in another function: the owner is not around the code.
            let end = around.iter().position(|part| part.same(owner));
            let mut inner = around.iter().take(end.unwrap_or(0));
            Some(Captured {
                owner: (file, owner),
                passed: Passed::new((file, param)),
                is_kept: inner.any(|part| self.is_of_one(file, *part))
                    || end.is_some() && self.makes_object(file, owner),
            })
        };
        passed.into_iter().filter_map(captured).collect()
    }

    /// The function makes an object with a function in it: `return { run: (x) => put(x) }`. An
    /// object that it writes as an argument is the one of the call: `add(id, { run: (x) => put(x) })`.
    fn makes_object(&self, file: usize, function: N<'a>) -> bool {
        let span = span_of(file, function);
        if let Some(known) = self.given.makes_object.borrow().get(&span) {
            return *known;
        }
        let types = self.langs[file].function_types();
        let mut found = false;
        let mut walk = function.walk();
        while let Some(node) = walk.next().filter(|_| !found) {
            if node.is(&["arguments", "argument_list"]) {
                walk.pass();
            }
            found = node.is(types) && !node.same(function) && self.is_in_object(file, node);
        }
        self.given.makes_object.borrow_mut().insert(span, found);
        found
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
            if of.is_empty() {
                self.functions.push((file, function));
            }
            if of.last() != Some(&group) {
                of.push(group);
            }
        }
        group
    }
}

/// The functions that get the arguments of the call, each one with the number of arguments that it
/// does not get: `Store` and 1 for `partial(Store, put)` and for `Store.bind(null, put)`.
pub(super) fn callees<'a>(lang: Lang, call: N<'a>) -> Vec<(N<'a>, usize)> {
    let Some(mut callee) = called(call).or(call.field("constructor")) else {
        return vec![];
    };
    // `new (Store as any)(put)`, `(0, store.make)(put)`
    while callee.is(&[
        "as_expression",
        "parenthesized_expression",
        "sequence_expression",
    ]) {
        let parts = callee.named_without(&["comment"]);
        let inner = match callee.kind() {
            "sequence_expression" => parts.last(),
            _ => parts.first(),
        };
        let Some(inner) = inner else {
            break;
        };
        callee = *inner;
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
