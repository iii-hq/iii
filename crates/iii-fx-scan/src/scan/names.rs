// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The names of JavaScript and Python code, and the functions that they reach.
//! In a built file each short name can hold many functions, and each function can
//! have many names. So the scan keeps one step for each name, and never the list of
//! all that a name holds in the end: a reach visits each step one time.

use std::cell::{OnceCell, RefCell};
use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::rc::Rc;

use super::given::{Captured, Passed, Place};
use super::makers::{Givers, Gives, Made};
use super::{At, Scanner, span_of};
use crate::lang::{Kept, Key, Lang, Span, Use};
use crate::tree::{N, called};

/// The names in the code of a function, without the functions in it.
struct Unit<'a> {
    /// The functions that the code names (see [`Lang::reference_keys`]).
    named: Vec<Key>,
    /// The functions that its names can hold (see [`Lang::held_keys`]).
    held: Vec<(Key, By)>,
    /// The classes that it can make an object of (see [`super::classes`]).
    classes: Vec<At<'a>>,
    /// The functions in it, which are units too.
    inner: Vec<N<'a>>,
    /// The parameters of other functions that it can run (see [`super::given`]).
    captured: Vec<Captured<'a>>,
}

/// How the code has the key of a function.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum By {
    /// Its name.
    Name,
    /// A name or a member that can hold it, also under another name.
    Held,
    /// The same, and the code can run what it holds: the functions that made it can run too
    /// (see [`Lang::can_run`]), and the ones that a caller gave (see [`super::given`]).
    Run,
    /// The same as [`By::Run`] without the ones of a caller: the code asks only for the kind of the
    /// value, `isinstance(x, self.kind)`.
    Checked,
}

/// What a reach visited.
#[derive(Default)]
pub(super) struct Visited<'a> {
    units: HashSet<(usize, usize)>,
    /// The keys, for the code of a crate and a language.
    keys: HashSet<(usize, Lang, Key, By)>,
    /// The reach has no code that only a new object runs.
    pub(super) no_objects: bool,
    /// The functions of the decorators, each one with the calls that give it.
    pub(super) given: HashSet<(Span, usize)>,
    /// The functions of a name, by [`Named::id`], and the ones of them that give a function.
    pub(super) named: HashSet<usize>,
    pub(super) givers: HashSet<(usize, usize)>,
    /// The parameters whose callers the reach read, by a group of calls.
    pub(super) places: HashSet<(usize, Place)>,
    /// The parameters whose default the reach read.
    pub(super) defaults: HashSet<Span>,
    /// The parameters and the functions of calls that the reach reads next.
    pub(super) passed: Vec<Passed<'a>>,
    makers: Vec<At<'a>>,
    /// The parameters that it reads at its end, when it does not have their function.
    captured: Vec<Captured<'a>>,
    is_open: bool,
}

/// The keys of a name, and the file with the name.
type Keys = (usize, Vec<(Key, By)>);

/// The functions that a name can be: many names of a built file have the same ones.
#[derive(Default)]
pub(super) struct Named<'a> {
    pub(super) id: usize,
    pub(super) functions: Vec<At<'a>>,
    pub(super) givers: OnceCell<Givers<'a>>,
}

/// A call by a key of the name that it calls.
pub(super) struct Caller<'a> {
    pub(super) at: At<'a>,
    /// The scan is sure that the call names the key.
    pub(super) sure: bool,
    /// The name that it calls can hold the function of the key.
    held: bool,
}

/// The names of the JavaScript and Python files of a worker.
#[derive(Default)]
pub(super) struct Names<'a> {
    units: RefCell<HashMap<(usize, usize), Rc<Unit<'a>>>>,
    /// The calls by the keys of the name they call (see [`Lang::callee_keys`]).
    calls: HashMap<Key, Vec<Caller<'a>>>,
    /// The members that hold the function of a key: `store.put` of `save` after
    /// `store.put = save`.
    holders: OnceCell<HashMap<Key, Vec<Key>>>,
    /// Where the code keeps a function as a value, by its keys (see [`Lang::kept_keys`]).
    kept: OnceCell<HashMap<Key, Vec<At<'a>>>>,
    pub(super) members: Kept<'a>,
    pub(super) named: RefCell<HashMap<Keys, Rc<Named<'a>>>>,
    /// The functions of the worker of each one of `makers`, by its code.
    pub(super) made_by: RefCell<HashMap<Span, Rc<Made<'a>>>>,
    /// The file and the line of each call with more makers than the scan reads.
    pub(super) cut: RefCell<BTreeSet<(usize, usize)>>,
    /// The interfaces and the types of TypeScript, by name.
    pub(super) types: OnceCell<HashMap<String, Vec<N<'a>>>>,
    /// What a function can give back (see [`super::makers`]).
    pub(super) gives: RefCell<HashMap<Span, Gives>>,
    /// The functions of each file.
    functions: RefCell<HashMap<usize, Rc<Functions<'a>>>>,
}

impl<'a> Scanner<'a> {
    /// The nearest function around `node`. To go up from a node is slow in a large file.
    pub(super) fn function_around(&self, file: usize, node: N<'_>) -> Option<N<'a>> {
        let mut functions = self.names.functions.borrow_mut();
        let functions = functions
            .entry(file)
            .or_insert_with(|| Rc::new(Functions::new(self.langs[file], self.roots[file])));
        functions.around(node)
    }

    /// The call `call` is one of each function that the name it calls can be.
    pub(super) fn add_caller(&mut self, file: usize, call: N<'a>) {
        let lang = self.langs[file];
        let at = (file, call);
        for (key, sure) in lang.callee_keys(call, file, &self.shapes) {
            let held = false;
            let callers = self.names.calls.entry(key).or_default();
            callers.push(Caller { at, sure, held });
        }
        let name = called(call);
        let held = name.map(|name| lang.held_keys(&self.scopes[file], name, Use::Call));
        for key in held.into_iter().flatten() {
            let (sure, held) = (false, true);
            let callers = self.names.calls.entry(key).or_default();
            callers.push(Caller { at, sure, held });
        }
    }

    /// The calls that can call the function of `key`.
    pub(super) fn callers(&self, key: &Key) -> Vec<&Caller<'a>> {
        let calls = |key: &Key| self.names.calls.get(key).into_iter().flatten();
        let mut out: Vec<&Caller> = calls(key).collect();
        for holder in self.holders(key) {
            out.extend(calls(&holder).filter(|caller| caller.held));
        }
        out
    }

    /// The members that hold the function of `key`, also through other members.
    fn holders(&self, key: &Key) -> Vec<Key> {
        let holders = self.names.holders.get_or_init(|| {
            let mut out: HashMap<Key, Vec<Key>> = HashMap::new();
            for ((lang, name), keys) in &self.shapes.others {
                for key in keys {
                    let holder = Key::Member(*lang, name.clone());
                    out.entry(key.clone()).or_default().push(holder);
                }
            }
            out
        });
        let mut seen = HashSet::from([key]);
        let mut out = Vec::new();
        let mut todo = vec![key];
        while let Some(key) = todo.pop() {
            for holder in holders.get(key).into_iter().flatten() {
                if seen.insert(holder) {
                    out.push(holder.clone());
                    todo.push(holder);
                }
            }
        }
        out
    }

    /// Where the code keeps the function of `key` as a value.
    pub(super) fn kept_values(&self, key: &Key) -> Vec<At<'a>> {
        let kept = self.names.kept.get_or_init(|| self.all_kept());
        let mut seen = HashSet::new();
        let keys = std::iter::once(key.clone()).chain(self.holders(key));
        keys.flat_map(|key| kept.get(&key).into_iter().flatten().copied())
            .filter(|&(file, node)| seen.insert(span_of(file, node)))
            .collect()
    }

    fn all_kept(&self) -> HashMap<Key, Vec<At<'a>>> {
        let mut out: HashMap<Key, Vec<At<'a>>> = HashMap::new();
        let mut classes: HashMap<String, Vec<usize>> = HashMap::new();
        for (file, root) in self.roots.iter().enumerate() {
            let kinds = ["class_declaration", "class_definition", "class"];
            for name in (root.walk().filter(|node| node.is(&kinds))).filter_map(|n| n.field("name"))
            {
                classes.entry(name.text()).or_default().push(file);
            }
        }
        for (file, &root) in self.roots.iter().enumerate() {
            let lang = self.langs[file];
            if !matches!(lang, Lang::JavaScript | Lang::Python) {
                continue;
            }
            let own = |name: &str, here: bool| {
                let keys = [
                    Key::Name(name.to_string()),
                    Key::Member(lang, name.to_string()),
                ];
                let found = keys.iter().filter_map(|key| self.definitions.get(key));
                let of_class = classes.get(name).into_iter().flatten().copied();
                let mut files = found.flatten().map(|(to, _)| *to).chain(of_class);
                files.any(|to| !here || to == file)
            };
            // A bare name of JavaScript can be a package, also with a file of that name.
            let module = |module: &str| {
                (lang == Lang::Python || module.starts_with('.'))
                    && !self.files_of(file, module).is_empty()
            };
            let mut callees = HashSet::new();
            for node in root.walk() {
                if node.is(lang.call_types()) {
                    callees.extend(called(node).map(|name| span_of(file, name)));
                }
                if callees.contains(&span_of(file, node)) {
                    continue;
                }
                for key in lang.kept_keys(&self.scopes[file], node, &own, &module) {
                    out.entry(key).or_default().push((file, node));
                }
            }
        }
        out
    }

    /// The functions directly in `node`.
    pub(super) fn inner(&self, file: usize, node: N<'a>) -> Vec<N<'a>> {
        self.unit(file, node).inner.clone()
    }

    /// The names in `node`, without the functions in it.
    fn unit(&self, file: usize, node: N<'a>) -> Rc<Unit<'a>> {
        let id = (file, node.node.id());
        if let Some(known) = self.names.units.borrow().get(&id) {
            return known.clone();
        }
        let lang = self.langs[file];
        let (mut named, mut held) = (Vec::new(), Vec::new());
        let (mut classes, mut inner, mut captured) = (Vec::new(), Vec::new(), Vec::new());
        let mut seen = HashSet::new();
        let mut walk = node.walk();
        while let Some(current) = walk.next() {
            if self.bound_names.contains(&span_of(file, current)) {
                walk.pass();
                continue;
            }
            if !current.same(node) {
                if current.is(lang.function_types()) {
                    inner.push(current);
                    walk.pass();
                    continue;
                }
                if self.is_handler(file, current) {
                    walk.pass();
                    continue;
                }
            }
            if self.is_of_class(file, current) {
                continue;
            }
            classes.extend(self.classes_of(file, current));
            named.extend(
                (self.implicit(file, current).into_iter())
                    .filter(|key| seen.insert((key.clone(), By::Name))),
            );
            let keys = self.held(file, current).into_iter();
            held.extend(keys.filter(|key| seen.insert(key.clone())));
            let scopes = &self.scopes[file];
            if current.is(&["identifier", "shorthand_property_identifier"])
                && lang.can_run(scopes, current)
                && !lang.is_checked(scopes, current)
            {
                captured.extend(self.captured_by(file, node, current));
            }
            let keys = lang.reference_keys(current, file, &self.shapes);
            named.extend(
                keys.into_iter()
                    .filter(|key| seen.insert((key.clone(), By::Name))),
            );
        }
        let unit = Rc::new(Unit {
            named,
            held,
            classes,
            inner,
            captured,
        });
        self.names.units.borrow_mut().insert(id, unit.clone());
        unit
    }

    /// The keys of the functions that the name or the member `node` can hold.
    pub(super) fn held(&self, file: usize, node: N<'a>) -> Vec<(Key, By)> {
        let (lang, scopes) = (self.langs[file], &self.scopes[file]);
        let keys = lang.held_keys(scopes, node, Use::Reach);
        if keys.is_empty() {
            return vec![];
        }
        let by = match lang.can_run(scopes, node) {
            true if lang.is_checked(scopes, node) => By::Checked,
            true => By::Run,
            false => By::Held,
        };
        keys.into_iter().map(|key| (key, by)).collect()
    }

    /// The definitions that the code at `node` names, into `todo`.
    pub(super) fn follow(
        &self,
        file: usize,
        node: N<'a>,
        stop: &dyn Fn(usize, N<'a>) -> bool,
        visited: &mut Visited<'a>,
        todo: &mut Vec<At<'a>>,
    ) {
        let mut parts = vec![node];
        while let Some(part) = parts.pop().filter(|_| !self.scopes[file].over()) {
            if !visited.units.insert((file, part.node.id())) {
                continue;
            }
            let unit = self.unit(file, part);
            self.scopes[file].step(1 + unit.named.len() + unit.held.len());
            let named = unit.named.iter().map(|key| (key, By::Name));
            for (key, by) in named.chain(unit.held.iter().map(|(key, by)| (key, *by))) {
                self.definitions_of(file, key, by, visited, todo);
            }
            let (now, later): (Vec<Captured>, Vec<Captured>) =
                unit.captured.iter().partition(|of| of.is_kept);
            visited.passed.extend(now.iter().map(|of| of.passed));
            visited.captured.extend(later);
            self.follow_values(visited, todo);
            todo.extend(&unit.classes);
            parts.extend(unit.inner.iter().filter(|inner| !stop(file, **inner)));
        }
    }

    /// The definitions of `key` for code in `file`, into `todo`. With [`By::Held`], also the
    /// functions that the member holds under another name, and with [`By::Run`] the ones that made
    /// its value.
    pub(super) fn definitions_of(
        &self,
        file: usize,
        key: &Key,
        by: By,
        visited: &mut Visited<'a>,
        todo: &mut Vec<At<'a>>,
    ) {
        let (from, lang) = (self.crate_of[file], self.langs[file]);
        let mut keys = vec![key];
        while let Some(key) = keys.pop() {
            self.scopes[file].step(1);
            if !visited.keys.insert((from, lang, key.clone(), by)) {
                continue;
            }
            let named = self.definitions.get(key).into_iter().flatten();
            todo.extend(named.filter(|&&(to, node)| self.can_name(file, to, node)));
            let Key::Member(lang, name) = key else {
                continue;
            };
            let member = (*lang, name.clone());
            if by != By::Name {
                keys.extend(self.shapes.others.get(&member).into_iter().flatten());
            }
            let kept = &self.names.members;
            if by == By::Run || by == By::Checked {
                let makers = kept.makers.get(&member).into_iter().flatten();
                visited.makers.extend(makers);
            }
            if by == By::Run {
                let passed = kept.passed.get(&member).into_iter().flatten();
                visited.passed.extend(passed.map(|&at| Passed::new(at)));
            }
        }
        self.follow_values(visited, todo);
    }

    /// The code of the values that the reach found, into `todo`: what the calls gave
    /// ([`super::makers`]), and what the callers gave ([`super::given`]). These find more values:
    /// the first call reads them all, so a long chain does not fill the stack.
    fn follow_values(&self, visited: &mut Visited<'a>, todo: &mut Vec<At<'a>>) {
        if std::mem::replace(&mut visited.is_open, true) {
            return;
        }
        loop {
            if let Some(maker) = visited.makers.pop() {
                self.result_of(maker, visited, todo);
            } else if let Some(passed) = visited.passed.pop() {
                self.given_to(passed, visited, todo);
            } else {
                break;
            }
        }
        visited.is_open = false;
    }

    /// The code that the callers give for the parameters of functions that the reach does not have,
    /// into `todo`: `put` of `return { run: (x) => put(x) }`. The code that calls a function of the
    /// reach names what it gives.
    pub(super) fn follow_captured(&self, visited: &mut Visited<'a>, todo: &mut Vec<At<'a>>) {
        for of in std::mem::take(&mut visited.captured) {
            let (file, owner) = of.owner;
            if !visited.units.contains(&(file, owner.node.id())) {
                visited.passed.push(of.passed);
            }
        }
        self.follow_values(visited, todo);
    }
}

/// Places in the code of a file, in its order. One is in another one or not, as the nodes
/// of a tree.
struct Nest {
    spans: Vec<(usize, usize)>,
    /// For each one, the nearest one around it.
    around: Vec<Option<usize>>,
}

impl Nest {
    fn new(mut spans: Vec<(usize, usize)>) -> Self {
        spans.sort_unstable_by_key(|&(start, end)| (start, Reverse(end)));
        spans.dedup();
        let mut open: Vec<usize> = Vec::new();
        let around = (0..spans.len())
            .map(|at| {
                while open.pop_if(|out| spans[*out].1 < spans[at].1).is_some() {}
                let around = open.last().copied();
                open.push(at);
                around
            })
            .collect();
        Self { spans, around }
    }

    fn at(&self, span: (usize, usize)) -> Option<usize> {
        let key = |&(start, end): &(usize, usize)| (start, Reverse(end));
        self.spans.binary_search_by_key(&key(&span), key).ok()
    }

    /// The places that hold `node`, the nearest first.
    fn holding(&self, node: N) -> impl Iterator<Item = usize> + '_ {
        let (start, end) = (node.start(), node.end());
        let before = |span: &(usize, usize)| (span.0, Reverse(span.1)) <= (start, Reverse(end));
        let last = self.spans.partition_point(before).checked_sub(1);
        std::iter::successors(last, |&at| self.around[at])
            .filter(move |&at| self.spans[at].0 <= start && end <= self.spans[at].1)
    }
}

/// The functions of a file, by their place.
struct Functions<'a> {
    nest: Nest,
    nodes: HashMap<(usize, usize), N<'a>>,
}

impl<'a> Functions<'a> {
    fn new(lang: Lang, root: N<'a>) -> Self {
        let functions = root.walk().filter(|node| node.is(lang.function_types()));
        let nodes: HashMap<_, _> = functions.map(|n| ((n.start(), n.end()), n)).collect();
        let nest = Nest::new(nodes.keys().copied().collect());
        Self { nest, nodes }
    }

    /// The nearest function around `node`, which is not `node`.
    fn around(&self, node: N) -> Option<N<'a>> {
        let mut holding = self.nest.holding(node).map(|at| self.nest.spans[at]);
        let span = holding.find(|span| *span != (node.start(), node.end()))?;
        self.nodes.get(&span).copied()
    }
}

/// The bodies of the functions of a worker, by their place.
#[derive(Default)]
pub(super) struct Bodies {
    files: HashMap<usize, (Nest, Vec<Body>)>,
}

#[derive(Default)]
struct Body {
    /// The functions whose reach has it, and whether the start has it.
    ids: Vec<String>,
    start: bool,
    /// It is the handler of a function.
    handler: bool,
    /// It is a hook that runs with no call of its function (see [`super::hooks`]).
    hook: bool,
}

/// What runs a line.
#[derive(Default)]
pub(super) struct Ran {
    pub(super) ids: BTreeSet<String>,
    pub(super) start: bool,
    pub(super) in_handler: bool,
    pub(super) in_hook: bool,
}

impl Bodies {
    pub(super) fn new<'a>(
        reach: &BTreeMap<String, Vec<At<'a>>>,
        start: &[At<'a>],
        handlers: &HashSet<Span>,
        hooks: &HashSet<Span>,
    ) -> Self {
        let bodies = reach.values().flatten().chain(start);
        let mut spans: HashMap<usize, Vec<(usize, usize)>> = HashMap::new();
        for (file, start, end) in
            (bodies.map(|&(file, node)| span_of(file, node))).chain(handlers.iter().copied())
        {
            spans.entry(file).or_default().push((start, end));
        }
        let new = |(file, spans)| {
            let nest = Nest::new(spans);
            let handler = |&(start, end): &(usize, usize)| Body {
                handler: handlers.contains(&(file, start, end)),
                hook: hooks.contains(&(file, start, end)),
                ..Body::default()
            };
            let bodies = nest.spans.iter().map(handler).collect();
            (file, (nest, bodies))
        };
        let mut files: HashMap<usize, (Nest, Vec<Body>)> = spans.into_iter().map(new).collect();
        let mut at = |(file, node): At<'a>, set: &mut dyn FnMut(&mut Body)| {
            if let Some((nest, bodies)) = files.get_mut(&file)
                && let Some(at) = nest.at((node.start(), node.end()))
            {
                set(&mut bodies[at]);
            }
        };
        for (id, bodies) in reach {
            for &body in bodies {
                at(body, &mut |body| body.ids.push(id.clone()));
            }
        }
        for &body in start {
            at(body, &mut |body| body.start = true);
        }
        Self { files }
    }

    /// The functions that run `node`. A line in a handler runs with that handler, and not
    /// with a function whose reach has only a body around the handler, as the function
    /// that registers it.
    pub(super) fn ran(&self, file: usize, node: N) -> Ran {
        let mut out = Ran::default();
        let Some((nest, bodies)) = self.files.get(&file) else {
            return out;
        };
        // A hook that only registers the handler does not run it.
        let mut only_registered = false;
        for at in nest.holding(node) {
            let body = &bodies[at];
            if !out.in_handler {
                out.ids.extend(body.ids.iter().cloned());
            }
            out.start |= body.start;
            out.in_handler |= body.handler;
            out.in_hook |= body.hook && !only_registered;
            only_registered |= body.handler && !body.start;
        }
        out
    }
}
