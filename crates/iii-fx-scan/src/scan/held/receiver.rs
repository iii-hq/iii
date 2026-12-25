// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The methods that a Rust call `x.f(..)` can run, by the type of `x`.
//!
//! ```text
//! x: Store, with a method `f`       the `f` of `Store`
//! x: dyn Tr, impl Tr, T: Tr,        the `f` of each `impl Tr`
//!    and `Tr` has a method `f`
//! x: Vec<String>, RwLock<Store>     no `f` of a type of the worker
//! each other `x`                    each `f`, by its name only
//! ```
//!
//! rustc looks for `f` in the types that `x` gives by its `*`, one after the
//! other: a method of an `impl V` runs only when `V` is one of them. So an `impl`
//! of another type of the worker is left out, when the scan is sure of the type of
//! `x`. The scan is sure of it for the forms of this list only:
//!
//! ```text
//! self             the type of the `impl`
//! x                a parameter `x: T` or a `let x: T`; each place that gives a value to the
//!                  name in the function writes the same type
//! v.name           the type of the field, in a struct of the worker
//! &v, *v, (v)      the type of `v`
//! ```
//!
//! Each other form gives no type, and the call then reaches each `f`: the value of a `let`
//! with no type, what a function or a method returns, `v?`, a pattern, a token of a macro.
//! A new form needs its own argument why no other type can be there: `v.as_ref()` can be
//! the one of `Arc`, `v.clone()` the one of a trait of the worker, and `T::new()` too.
//!
//! These stay in the reach for each `x`: the body of a method in a `trait`; an `impl`
//! that is not for one type of the worker (`impl<T> Tr for T`, `for &Store`); and an
//! `impl` of a trait of another crate, as `Clone`. The code of that crate can call a
//! method of its own trait: `Vec<V>::clone` calls `V::clone`.
//!
//! A type gives no answer when the code can have another one by its name, or a
//! macro can add a method or a `Deref` to it: see [`Search::item_of`].

use std::collections::BTreeSet;

use super::kept::in_tokens;
use super::*;

/// The most steps from an expression to its written type.
pub(super) const MOST_STEPS: usize = 12;

/// The derives that add no `Deref`, and no method but the ones of a trait.
const DERIVED: [&str; 24] = [
    "Args",
    "Clone",
    "Copy",
    "Debug",
    "Default",
    "Deserialize",
    "Eq",
    "Error",
    "Hash",
    "JsonSchema",
    "Ord",
    "Parser",
    "PartialEq",
    "PartialOrd",
    "Serialize",
    "Subcommand",
    "ValueEnum",
    "clap::Parser",
    "clap::Subcommand",
    "clap::ValueEnum",
    "schemars::JsonSchema",
    "serde::Deserialize",
    "serde::Serialize",
    "thiserror::Error",
];

/// The attributes that these derives read.
const READ_BY_DERIVES: [&str; 9] = [
    "arg",
    "clap",
    "command",
    "derive",
    "error",
    "non_exhaustive",
    "repr",
    "schemars",
    "serde",
];

/// The types of `std` with no `*` to a type of the worker, and the pointers `Arc`, `Box`
/// and `Rc`, which the scan follows.
const OF_STD: &str = "
    Arc AtomicBool AtomicI32 AtomicI64 AtomicU16 AtomicU32 AtomicU64 AtomicUsize BTreeMap
    BTreeSet BinaryHeap Box Duration HashMap HashSet Instant Mutex Option OsStr OsString Path
    PathBuf Rc RefCell Result RwLock String SystemTime Vec VecDeque";

/// The names of these types that need no `use`.
const PRELUDE: [&str; 5] = ["Box", "Option", "Result", "String", "Vec"];

/// The names of the prelude that a type of the worker can have too.
const OF_PRELUDE: &str = "
    AsMut AsRef Box Clone Copy Debug Default DoubleEndedIterator Drop Eq Err ExactSizeIterator
    Extend Fn FnMut FnOnce From FromIterator Hash Into IntoIterator Iterator None Ok Option Ord
    PartialEq PartialOrd Result Send Sized Some String Sync ToOwned ToString TryFrom TryInto
    Unpin Vec";

/// The traits of `std` with no method, or with one that a trait of the worker cannot have
/// too: rustc gives an error for a call with two.
const MARKERS: [&str; 7] = ["Clone", "Copy", "Debug", "Send", "Sized", "Sync", "Unpin"];

/// What the scan knows of a call, besides the name.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Known {
    /// Of `x.f(..)`: what `x` is.
    Receiver(Rc<Receiver>),
    /// Of `f(..)`: `f` is no variable with a function that the scan does not know.
    Name,
}

/// The types whose methods a call can run.
#[derive(Debug, Default, PartialEq, Eq, Hash)]
pub(crate) struct Receiver {
    /// The names of the types that the receiver is, through its `*`.
    types: BTreeSet<String>,
    /// The traits of a receiver of any type: `dyn Tr`, `T: Tr`.
    traits: BTreeSet<String>,
}

impl Receiver {
    /// The scan knows each type that the receiver is.
    pub(in crate::scan) fn is_of_types_only(&self) -> bool {
        self.traits.is_empty() && !self.types.is_empty()
    }
}

/// The types of the worker by their names, and what can give a name another type.
#[derive(Default)]
pub(super) struct Items<'a> {
    /// Each struct, enum, union, trait and `type`.
    pub(super) by_name: HashMap<String, Vec<At<'a>>>,
    /// Each `impl` of a trait, by the name of its type.
    pub(super) of_traits: HashMap<String, Vec<At<'a>>>,
    /// The types with a `Deref` of the worker, or with an `impl` that a macro can change.
    derefs: HashSet<String>,
    /// The names that a `use` of a module takes from a crate that the scan does not read,
    /// `*` for all of them: with its file, and whether it has a `pub`.
    of_other_crates: HashMap<String, Vec<(usize, bool)>>,
    /// The modules, and the files with a `mod x { .. }`.
    pub(super) modules: HashSet<String>,
    with_modules: HashSet<usize>,
    /// The macros of the worker.
    pub(super) macros: HashSet<String>,
    /// The names in the macros of the worker, in the tokens of each macro that can make an
    /// item, and in the attributes that can change one; and the trait and the type of an `impl`
    /// that has one of these.
    in_macros: HashSet<String>,
    /// The macros that make items of a module.
    of_modules: HashSet<String>,
    /// The type of each local name (see [`Search::type_of_name`]).
    of_names: RefCell<HashMap<(usize, usize, String), Option<At<'a>>>>,
}

impl<'a> Items<'a> {
    pub(super) fn read(&mut self, scanner: &Scanner<'a>, file: usize, node: N<'a>) {
        // Their tokens are a type and a value.
        const STATICS: [&str; 3] = ["lazy_static", "task_local", "thread_local"];
        let name = || text(node.field("name"));
        let in_list_of = |kinds: &[&str]| {
            let body = node.parent().filter(|p| p.kind() == "declaration_list");
            body.and_then(N::parent).is_some_and(|item| item.is(kinds))
        };
        match node.kind() {
            "struct_item" | "enum_item" | "union_item" | "trait_item" | "type_item"
                if !in_list_of(&["impl_item", "trait_item"]) && !in_test_code(node) =>
            {
                let parts = node.field("body").map(N::named).unwrap_or_default();
                let is_plain = parts.into_iter().all(is_plain_part)
                    && attributes(node).into_iter().all(is_inert);
                if node.kind() == "trait_item" && !is_plain {
                    self.in_macros.insert(name());
                }
                self.by_name.entry(name()).or_default().push((file, node));
            }
            "impl_item" => {
                let of = [node.field("type"), node.field("trait")].map(type_name);
                if let [Some(name), Some(_)] = &of
                    && !in_test_code(node)
                {
                    let all = self.of_traits.entry(name.clone()).or_default();
                    all.push((file, node));
                }
                let parts = node.field("body").map(N::named).unwrap_or_default();
                // Also the one of a `use std::ops::Deref as Points`.
                let is_deref = |part: &N| text(part.field("name")) == "deref";
                if of[1].as_ref().is_some_and(|name| name.contains("Deref"))
                    || parts.iter().any(is_deref)
                {
                    self.derefs.extend(of[0].clone());
                }
                if !parts.into_iter().all(is_plain_part)
                    || !attributes(node).into_iter().all(is_inert)
                {
                    self.in_macros.extend(of.into_iter().flatten());
                }
            }
            "attribute" if !in_test_code(node) => {
                if !adds_no_method(node) {
                    self.in_macros.extend(node.walk().map(N::text));
                }
            }
            "mod_item" if !in_test_code(node) => {
                self.modules.insert(name());
                if node.field("body").is_some() {
                    self.with_modules.insert(file);
                }
            }
            // The names of one in a block are only in the block.
            "use_declaration" | "extern_crate_declaration"
                if !node.parent().is_some_and(|p| p.kind() == "block") && !in_test_code(node) =>
            {
                let (names, globs) = used(node);
                let globs = globs.into_iter().map(|glob| ("*".to_string(), glob));
                let public =
                    (node.named().first()).is_some_and(|n| n.kind() == "visibility_modifier");
                for (name, path) in names.into_iter().chain(globs) {
                    if !scanner.shapes.renames.is_local(&path) {
                        self.of_other_crates
                            .entry(name)
                            .or_default()
                            .push((file, public));
                    }
                }
            }
            "macro_definition" => {
                self.macros.insert(name());
                self.in_macros.extend(node.walk().map(N::text));
            }
            "macro_invocation" => {
                let mut around = node.parent();
                if around.is_some_and(|p| p.kind() == "expression_statement") {
                    around = around.and_then(N::parent);
                }
                let called = text(node.field("macro"));
                let called = last_part(&called, "::").trim();
                if around.is_some_and(|p| p.is(&["source_file", "declaration_list", "block"]))
                    && !STATICS.contains(&called)
                    && !is_one_of(READS, called)
                    && !in_test_code(node)
                {
                    self.in_macros.extend(node.walk().map(N::text));
                    // One in the body of an `impl` makes methods of its type.
                    let is_part = around
                        .and_then(N::parent)
                        .is_some_and(|item| item.is(&["impl_item", "trait_item"]));
                    if around.is_some_and(|p| p.kind() != "block") && !is_part {
                        self.of_modules.insert(called.to_string());
                    }
                }
            }
            _ => {}
        }
    }
}

impl Items<'_> {
    /// A macro makes items of a module, and no token has to name them: one of another crate, or
    /// one that makes a name of two others.
    fn has_items_with_no_name(&self) -> bool {
        ["concat_idents", "paste"]
            .iter()
            .any(|name| self.in_macros.contains(*name))
            || !self.of_modules.is_subset(&self.macros)
    }
}

/// What a type is, without its `&`, `Arc`, `Rc` and `Box`.
enum Is<'a> {
    /// This struct, enum or union of the worker.
    Own(At<'a>),
    /// A type with these traits of the worker; there can be other traits.
    Any(Vec<At<'a>>),
    Std(Std<'a>),
}

/// A type of `std`, `tokio`, `parking_lot` or `serde_json`, and its type arguments.
pub(super) struct Std<'a> {
    name: String,
    given: Vec<N<'a>>,
}

impl<'a> Scanner<'a> {
    /// What the scan knows of the call of the function or the method `name`.
    pub(in crate::scan) fn known(&self, file: usize, name: N<'a>) -> Option<Known> {
        let span = span_of(file, name);
        if let Some(known) = self.known.borrow().get(&span) {
            return known.clone();
        }
        let search = self.search();
        let found = match name.kind() {
            "field_identifier" => {
                (search.receiver(file, name)).map(|of| Known::Receiver(Rc::new(of)))
            }
            _ => search.is_known_name(name).then_some(Known::Name),
        };
        self.known.borrow_mut().insert(span, found.clone());
        found
    }

    /// Whether a call in the code `from` of which the scan knows `known` can run
    /// `definition`.
    pub(in crate::scan) fn can_run(&self, from: At<'a>, known: &Known, to: At<'a>) -> bool {
        match known {
            Known::Receiver(receiver) => self.has_method(receiver, to),
            Known::Name => {
                let mut up = to.1.parent();
                while let Some(node) = up.filter(|n| !n.is(&["block", "source_file"])) {
                    // A method of an `impl` in a block has its path by the type.
                    if node.is(&["impl_item", "trait_item"]) {
                        return true;
                    }
                    up = node.parent();
                }
                // The closure and the function of a block have their name only in it.
                up.is_none_or(|block| {
                    block.kind() != "block"
                        || self.types().includes
                        || from.0 == to.0 && (within(from.1, block) || within(block, from.1))
                })
            }
        }
    }

    /// Whether a call with this receiver can run the method `definition`.
    fn has_method(&self, receiver: &Receiver, (file, definition): At<'a>) -> bool {
        let item = definition.parent().and_then(N::parent);
        let Some(item) = item.filter(|item| item.kind() == "impl_item") else {
            return true;
        };
        let search = self.search();
        let Some(of) = search.own_type(file, item) else {
            return true;
        };
        // Code of another crate can call a method of its own traits: `Vec<V>::clone`.
        let of_trait = |written| match search.item_of(file, written) {
            Some((_, item)) if item.kind() == "trait_item" => {
                receiver.traits.contains(&text(item.field("name")))
            }
            _ => true,
        };
        receiver.types.contains(&of) || item.field("trait").is_some_and(of_trait)
    }
}

/// The path of the type of an end of a channel, or of the function that made it, and the type of its
/// messages. Both empty when the scan does not know.
pub(super) type Channel = (Vec<String>, Option<String>);

impl<'a> Search<'_, 'a> {
    /// The channel of which the receiver of the method `name` can be an end. None when it surely is
    /// no end: the scan knows the method that the call runs, or it is a signal of the system.
    pub(super) fn end_at(&self, file: usize, name: N<'a>) -> Option<Channel> {
        let up = name.parent();
        // `mpsc::Sender::try_send(&tx, job)`
        if let Some(path) = up.filter(|p| p.kind() == "scoped_identifier") {
            let is_own = !self.definitions(file, path).is_empty();
            return (!is_own).then(Channel::default);
        }
        let access = up.filter(|p| p.kind() == "field_expression");
        let Some(value) = access.and_then(|access| access.field("value")) else {
            // `tokio::select! { _ = term.recv() => {} }`
            let of = name.prev_sibling().and_then(N::prev_sibling);
            let of = of.filter(|of| in_tokens(name) && is_only_used(*of));
            let is_signal = of.is_some_and(|of| self.is_signal(of));
            return (!is_signal).then(Channel::default);
        };
        if let Some((from, written)) = self.type_of(file, value, MOST_STEPS) {
            let written = named_type(written);
            let path = written.and_then(|written| self.path_of_crate(written));
            if self.receiver(file, name).is_some() || path.is_some_and(|p| in_signals(&p).is_some())
            {
                return None;
            }
            let channel = written.and_then(|w| self.channel(from, w, first_type(w)));
            return Some(channel.unwrap_or_default());
        }
        if self.is_signal(value) {
            return None;
        }
        // `let (tx, rx) = mpsc::channel::<Job>(8)`
        let name = Some(value).filter(|v| v.kind() == "identifier");
        let channel = match name.and_then(|name| self.binding(name)) {
            Some(Binding::Value(value) | Binding::Part(value)) => super::tasks::made(value)
                .and_then(|(function, message)| self.channel(file, function, message)),
            _ => None,
        };
        Some(channel.unwrap_or_default())
    }

    /// The channel of the type or of the function `written`, with its type argument `message`:
    /// `mpsc::Receiver<Job>`, `mpsc::channel::<Job>`. None when it is not of a crate of the list:
    /// the names of another one, or of a module of the worker, can say another thing.
    pub(super) fn channel(
        &self,
        file: usize,
        written: N<'a>,
        message: Option<N<'a>>,
    ) -> Option<Channel> {
        const CRATES: [&str; 11] = [
            "async_channel",
            "crossbeam",
            "crossbeam_channel",
            "flume",
            "futures",
            "futures_channel",
            "futures_util",
            "std",
            "tokio",
            "tokio_stream",
            "tokio_util",
        ];
        let path = self.path_of_crate(written)?;
        CRATES.contains(&path[0].as_str()).then_some(())?;
        Some((path, message.and_then(|m| self.message(file, m))))
    }

    /// The variable `name` surely is a signal of the system: `let mut term = signal(kind)?`, with
    /// the function of `tokio`. In doubt it is not: it can be the end of a channel.
    fn is_signal(&self, name: N<'a>) -> bool {
        // The methods of a `Result` that give the same signal.
        const KEEP: [&str; 5] = ["expect", "map_err", "ok", "unwrap", "unwrap_or_else"];
        let binding = Some(name).filter(|n| n.kind() == "identifier");
        let binding = binding.and_then(|name| self.binding(name));
        let Some(Binding::Value(mut value) | Binding::Part(mut value)) = binding else {
            return false;
        };
        loop {
            let callee = value.field("function");
            let inner = match value.kind() {
                "try_expression" | "parenthesized_expression" => {
                    value.named_without(&["comment"]).first().copied()
                }
                "call_expression" => match callee {
                    Some(access) if access.kind() == "field_expression" => {
                        let method = text(access.field("field"));
                        let value = access.field("value");
                        value.filter(|_| KEEP.contains(&method.as_str()))
                    }
                    Some(callee) => return self.makes_signal(callee),
                    None => None,
                },
                _ => None,
            };
            let Some(inner) = inner else {
                return false;
            };
            value = inner;
        }
    }

    fn makes_signal(&self, function: N<'a>) -> bool {
        if function.kind() == "identifier" && self.binding(function).is_some() {
            return false;
        }
        let path = self.path_of_crate(function).unwrap_or_default();
        match in_signals(&path) {
            Some([of, name]) => of == "windows" || of == "unix" && name == "signal",
            _ => false,
        }
    }

    /// The path of the type or the function `written`, with the one of its `use`, when it surely
    /// is of a crate that the scan does not read: `["tokio", "sync", "Notify"]`.
    fn path_of_crate(&self, written: N<'a>) -> Option<Vec<String>> {
        let path = self.path(written)?;
        let first = path.first().filter(|_| path.len() > 1)?;
        let is_own =
            self.scanner.modules.contains(first) || self.scanner.shapes.renames.gives(first);
        (!is_own).then_some(path)
    }

    /// The type `written` of a message, when it surely is no other one.
    fn message(&self, file: usize, written: N<'a>) -> Option<String> {
        if written.kind() == "unit_type" {
            return Some("()".to_string());
        }
        match self.is((file, written))? {
            Is::Own((_, item)) => Some(text(item.field("name"))),
            Is::Std(of) if of.given.is_empty() => Some(format!("std {}", of.name)),
            _ => None,
        }
    }

    fn receiver(&self, file: usize, name: N<'a>) -> Option<Receiver> {
        let method = name.text();
        let access = name.parent().filter(|p| p.kind() == "field_expression")?;
        let of = self.type_of(file, access.field("value")?, MOST_STEPS)?;
        self.sees_all(&method).then_some(())?;
        let mut out = Receiver::default();
        match self.is(of)? {
            Is::Own(item) => {
                let own = text(item.1.field("name"));
                let all = self.methods(&own, &method);
                if !all.into_iter().any(|(_, found)| inert(found)) {
                    return None;
                }
                out.types.insert(own);
            }
            Is::Any(traits) => {
                let all = self.with_supers(traits)?;
                all.iter()
                    .find_map(|(_, item)| method_of_trait(*item, &method))?;
                out.traits
                    .extend(all.iter().map(|(_, item)| text(item.field("name"))));
            }
            Is::Std(_) => {}
        }
        Some(out)
    }

    /// The type of the worker that `value` surely has.
    pub(super) fn own_type_of(&self, file: usize, value: N<'a>) -> Option<String> {
        match self.is(self.type_of(file, value, MOST_STEPS)?)? {
            Is::Own((_, item)) => Some(text(item.field("name"))),
            _ => None,
        }
    }

    /// `value` names a type of the worker of which the scan is not sure (see
    /// [`Self::item_of`]), has such a type, or calls a function that writes one.
    pub(super) fn has_unsure_type(&self, file: usize, value: N<'a>) -> bool {
        let of = self.type_of(file, value, MOST_STEPS);
        let mut todo = vec![of.unwrap_or((file, value))];
        while let Some((file, written)) = todo.pop() {
            let mut walk = written.walk();
            while let Some(node) = walk.next() {
                if node.kind() == "closure_expression" {
                    walk.pass();
                } else if node.is(&["identifier", "type_identifier"]) {
                    let node = Some(node).filter(|n| n.text() != "Self");
                    let Some(named) = node.or_else(|| impl_type(written)) else {
                        return true;
                    };
                    let is_own = type_name(Some(named))
                        .is_some_and(|name| self.types.items.by_name.contains_key(&name));
                    if is_own && self.item_of(file, named).is_none() {
                        return true;
                    }
                } else if node.kind() == "call_expression" {
                    let callee = node.field("function");
                    let callee = callee.map(|callee| callee.field("field").unwrap_or(callee));
                    let made = callee.map(|callee| self.definitions(file, callee));
                    let types = made.into_iter().flatten();
                    todo.extend(types.filter_map(|(to, f)| Some((to, f.field("return_type")?))));
                }
            }
        }
        false
    }

    /// The type of the worker that the `impl` is for, None when it is for more
    /// than one type, or the scan is not sure of it.
    pub(super) fn own_type(&self, file: usize, item: N<'a>) -> Option<String> {
        let written = item.field("type")?;
        if !written.is(&["type_identifier", "scoped_type_identifier", "generic_type"]) {
            return None;
        }
        let name = type_name(Some(written))?;
        // `impl Save for Path` of `std`, and another `Path` in the worker
        self.is_local(file, written, &self.path(written)?)
            .then_some(())?;
        let items = self.types.items.by_name.get(&name)?;
        let own = |&(_, item): &At| item.is(&["struct_item", "enum_item", "union_item"]);
        (items.iter().all(own) && !type_parameters(item).contains(&name) && self.is_clear(&name))
            .then_some(name)
    }

    /// No code that the scan does not read well can have an item with the name `name`: a
    /// `use .. as`, a macro, generated code, code that the grammar does not know, a module
    /// that is not there.
    pub(super) fn is_clear(&self, name: &str) -> bool {
        let types = self.types;
        !self.scanner.shapes.renames.gives(name)
            && !types.includes
            && !types.broken.contains(name)
            && !types.items.in_macros.contains(name)
            && !self.hides(name)
    }

    /// The scan sees each method `method` that a trait of the worker has or gives: none is in
    /// the tokens of a macro.
    fn sees_all(&self, method: &str) -> bool {
        let key = Key::Method(method.to_string());
        let mut all = self.scanner.definitions.get(&key).into_iter().flatten();
        self.is_clear(method)
            && all.all(|&(_, found)| {
                let item = found.parent().and_then(N::parent);
                item.is_none_or(|item| {
                    let name = type_name(item.field(match item.kind() {
                        "trait_item" => "name",
                        _ => "trait",
                    }));
                    name.is_none_or(|name| !self.types.items.in_macros.contains(&name))
                })
            })
    }

    /// The methods `method` in an `impl` of the type `own`.
    pub(super) fn methods(&self, own: &str, method: &str) -> Vec<At<'a>> {
        let key = Key::Method(method.to_string());
        let all = self.scanner.definitions.get(&key).into_iter().flatten();
        all.filter(|&&(file, found)| {
            let item = found.parent().and_then(N::parent);
            item.is_some_and(|item| {
                item.kind() == "impl_item" && self.own_type(file, item).as_deref() == Some(own)
            })
        })
        .copied()
        .collect()
    }

    /// The traits, and the ones that they need: `trait Tr: Super`. None when one can be of
    /// a crate that the scan does not read.
    fn with_supers(&self, traits: Vec<At<'a>>) -> Option<Vec<At<'a>>> {
        let mut out: Vec<At> = Vec::new();
        let mut todo = traits;
        while let Some((file, item)) = todo.pop() {
            if out.iter().any(|(_, known)| known.same(item)) {
                continue;
            }
            out.push((file, item));
            if item
                .named()
                .iter()
                .any(|part| part.kind() == "where_clause")
            {
                return None;
            }
            if let Some(bounds) = item.field("bounds") {
                todo.extend(self.traits_in(file, bounds)?);
            }
        }
        Some(out)
    }

    /// The traits of the worker in the bounds `written`: `Store + Send`. None when one can
    /// be a trait with methods of a crate that the scan does not read.
    fn traits_in(&self, file: usize, written: N<'a>) -> Option<Vec<At<'a>>> {
        let parts = match written.kind() {
            "trait_bounds" | "bounded_type" => written.named_without(&["comment"]),
            _ => vec![written],
        };
        let mut out = Vec::new();
        for part in parts {
            match part.kind() {
                "lifetime" => {}
                "bounded_type" => out.extend(self.traits_in(file, part)?),
                "type_identifier" | "scoped_type_identifier" | "generic_type" => {
                    match self.item_of(file, part) {
                        Some((to, item)) if item.kind() == "trait_item" => out.push((to, item)),
                        None if self.is_std_type(file, part, &MARKERS) => {}
                        _ => return None,
                    }
                }
                _ => return None,
            }
        }
        Some(out)
    }

    fn is(&self, (file, written): At<'a>) -> Option<Is<'a>> {
        let (mut file, mut written) = (file, written);
        for _ in 0..MOST_STEPS {
            match written.kind() {
                "reference_type" => {
                    written = written.field("type")?;
                    continue;
                }
                "dynamic_type" | "abstract_type" => {
                    return Some(Is::Any(self.traits_in(file, written.field("trait")?)?));
                }
                // `dyn Store + Send`, `&(dyn Store + Send)`
                "bounded_type" | "parenthesized_type" | "tuple_type"
                    if written.kind() != "tuple_type" || written.named().len() == 1 =>
                {
                    let parts = written.named_without(&["comment"]);
                    let (first, more) = parts.split_first()?;
                    if first.is(&["dynamic_type", "abstract_type"]) {
                        let mut all = self.traits_in(file, first.field("trait")?)?;
                        for part in more {
                            all.extend(self.traits_in(file, *part)?);
                        }
                        return Some(Is::Any(all));
                    }
                    if !more.is_empty() {
                        return None;
                    }
                    written = *first;
                    continue;
                }
                "primitive_type" => {
                    return Some(Is::Std(Std {
                        name: written.text(),
                        given: vec![],
                    }));
                }
                "array_type" => {
                    return Some(Is::Std(Std {
                        name: "Vec".to_string(),
                        given: written.fields("element"),
                    }));
                }
                "type_identifier" | "scoped_type_identifier" | "generic_type" => {}
                _ => return None,
            }
            let name = written.text();
            if name == "Self" {
                let item = impl_type(written)?;
                if item.parent()?.kind() == "trait_item" {
                    let more = has_where(written, item.parent()?, &name);
                    return (!more).then(|| Some(Is::Any(vec![(file, item.parent()?)])))?;
                }
                written = item;
                continue;
            }
            if let Some((item, bounds)) = bounds_of(&name, written) {
                // The `impl` blocks of a struct can give it more.
                if item.is(&["struct_item", "enum_item", "union_item"])
                    || has_where(written, item, &name)
                {
                    return None;
                }
                let mut traits = Vec::new();
                for bound in bounds {
                    traits.extend(self.traits_in(file, bound)?);
                }
                return Some(Is::Any(traits));
            }
            if let Some(of) = self.of_std(file, written) {
                if ["Arc", "Box", "Rc"].contains(&of.name.as_str()) {
                    written = *of.given.first()?;
                    continue;
                }
                return Some(Is::Std(of));
            }
            let (to, item) = self.item_of(file, written)?;
            match item.kind() {
                "trait_item" => return Some(Is::Any(vec![(to, item)])),
                "type_item" if item.field("type_parameters").is_none() => {
                    (file, written) = (to, item.field("type")?);
                }
                "struct_item" | "enum_item" | "union_item" => return Some(Is::Own((to, item))),
                _ => return None,
            }
        }
        None
    }

    /// The type `written` is a pointer of `std` with a `*` to its type argument.
    pub(super) fn is_pointer(&self, file: usize, written: N<'a>) -> bool {
        let of = self.of_std(file, written);
        of.is_some_and(|of| ["Arc", "Box", "Rc"].contains(&of.name.as_str()))
    }

    /// The type `written` of `std`, or of a crate with the same ones.
    pub(super) fn of_std(&self, file: usize, written: N<'a>) -> Option<Std<'a>> {
        let path = self.path(written)?;
        let name = path.last()?.clone();
        let is_known = match &path[..] {
            // With a `use other::*`, it can be a type of that crate.
            [name] => PRELUDE.contains(&name.as_str()) && self.is_of_prelude(file, written, name),
            [from, _, ..] if !self.scanner.modules.contains(from) => match from.as_str() {
                "std" | "core" | "alloc" => is_one_of(OF_STD, &name),
                "tokio" | "parking_lot" => ["Instant", "Mutex", "RwLock"].contains(&name.as_str()),
                "serde_json" => ["Map", "Number", "Value"].contains(&name.as_str()),
                _ => false,
            },
            _ => false,
        };
        let given = written.field("type_arguments").map(N::named);
        let mut given = given.unwrap_or_default();
        given.retain(|t| t.kind() != "lifetime");
        is_known.then_some(Std { name, given })
    }

    /// The name `name` at `node`, which no `use` there gives, is the one of the prelude
    /// of Rust.
    pub(super) fn is_of_prelude(&self, file: usize, node: N<'a>, name: &str) -> bool {
        let items = &self.types.items;
        // `use gone::*`, of a module that the scan does not read
        let hidden = || {
            let named = self.scanner.shapes.renames.named(node, name);
            !matches!(named, Name::Globs(globs) if globs.is_empty()) && self.hides(name)
        };
        !items.by_name.contains_key(name)
            && !items.macros.contains(name)
            && !self.is_of_other_crate(file, name)
            && !self.scanner.shapes.renames.gives(name)
            && !self.types.includes
            && !hidden()
    }

    /// The path or the name `written` is one of `names`, of `std`.
    fn is_std_type(&self, file: usize, written: N<'a>, names: &[&str]) -> bool {
        self.path(written).is_some_and(|path| match &path[..] {
            [name] => names.contains(&name.as_str()) && self.is_of_prelude(file, written, name),
            [from, .., name] => {
                ["std", "core", "alloc"].contains(&from.as_str())
                    && !self.scanner.modules.contains(from)
                    && names.contains(&name.as_str())
            }
            [] => false,
        })
    }

    /// The path of the type `written`, with the one of the `use` of its first
    /// name. None when a build can have another one, or a glob can give it.
    pub(super) fn path(&self, written: N<'a>) -> Option<Vec<String>> {
        let bare = match written.kind() {
            "generic_type" => written.field("type")?,
            _ => written,
        };
        let text: String = bare.text().split_whitespace().collect();
        let mut path: Vec<String> = text
            .trim_start_matches("::")
            .split("::")
            .map(str::to_string)
            .collect();
        let (_, before) = path.split_last()?;
        // `<T as Tr>::Out`, `T::Out`, `Cmd::Run { .. }`
        if before
            .iter()
            .any(|part| !part.starts_with(|c: char| c.is_lowercase()))
        {
            return None;
        }
        let renames = &self.scanner.shapes.renames;
        for _ in 0..MOST_STEPS {
            match renames.named(written, &path[0]) {
                Name::Import(_, _, false) => return None,
                Name::Import(import, ..) if import != path[..1] => {
                    let ends = import[0] == path[0];
                    path.splice(..1, import);
                    if ends {
                        return Some(path);
                    }
                }
                Name::Import(..) | Name::Item => return Some(path),
                Name::Globs(globs) => {
                    let local = globs.iter().all(|glob| renames.is_local(glob));
                    return (local || path.len() > 1).then_some(path);
                }
            }
        }
        None
    }

    /// The one item of the worker that the type `written` names: a struct, an
    /// enum, a union, a trait or a `type`. None when the worker has two with the
    /// name, when a `use` of any file gives the name to another one or takes it
    /// from another crate, when the scan does not read a module with the name, and
    /// when a macro gets it or an attribute can change it.
    pub(super) fn item_of(&self, file: usize, written: N<'a>) -> Option<At<'a>> {
        let found = self.item_with_deref(file, written)?;
        let all = &self.types.items;
        let has_deref =
            all.in_macros.contains("Deref") || all.derefs.contains(&text(found.1.field("name")));
        (!has_deref).then_some(found)
    }

    /// The same, also for a type with a `Deref`: a method that the type does not have can be the one
    /// of what it points to.
    pub(super) fn item_with_deref(&self, file: usize, written: N<'a>) -> Option<At<'a>> {
        let path = self.path(written)?;
        let name = path.last()?;
        let items = self.types.items.by_name.get(name)?;
        let &[(to, item)] = &items[..] else {
            return None;
        };
        let renames = &self.scanner.shapes.renames;
        if !self.is_local(file, written, &path)
            || matches!(renames.named(written, &path[0]), Name::Item)
                && path.len() == 1
                && to != file
            || !self.is_clear(name)
        {
            return None;
        }
        let plain = attributes(item).into_iter().all(adds_no_method);
        (plain && item.parent().is_none_or(inert)).then_some((to, item))
    }

    /// Whether `file` can get the name from a module of the worker that takes it from
    /// another crate. Not by a `use` of `file` itself: [`Self::path`] reads those.
    pub(super) fn is_of_other_crate(&self, file: usize, name: &str) -> bool {
        let items = &self.types.items;
        let all = [name, "*"].into_iter();
        let mut all = all
            .filter_map(|name| items.of_other_crates.get(name))
            .flatten();
        // A `use` with no `pub` is for its module and the ones in it.
        all.any(|&(from, public)| match from == file {
            true => items.with_modules.contains(&file),
            false => {
                let places = self.scanner.places.as_ref();
                public || places.is_none_or(|places| places.holds(from, file))
            }
        })
    }

    /// A `use` of a module in `file` can take `name` from a crate that the scan does not read.
    fn has_use(&self, file: usize, name: &str) -> bool {
        let all = &self.types.items.of_other_crates;
        let mut of_file = [name, "*"].into_iter().filter_map(|name| all.get(name));
        of_file.any(|all| all.iter().any(|&(from, _)| from == file))
    }

    /// The name or the path `name` surely is no variable with a function that the scan
    /// does not know: it is an item, or `let name = |x| ..;`.
    pub(super) fn is_known_name(&self, name: N<'a>) -> bool {
        if name.kind() == "scoped_identifier" {
            return true;
        }
        if name.kind() != "identifier"
            || in_tokens(name)
            || enclosing_item(name)
                .is_none_or(|function| self.changed_by_macro(function, &name.text()))
        {
            return false;
        }
        match self.binding(name) {
            None => true,
            Some(Binding::Value(value)) => {
                let is_mut = |n: &N| n.kind() == "mutable_specifier";
                value.kind() == "closure_expression"
                    && value.parent().is_some_and(|own| {
                        attributes(own).is_empty() && !own.children().iter().any(is_mut)
                    })
            }
            Some(_) => false,
        }
    }

    /// The type `written` with the path `path` surely is of the code that the scan reads.
    fn is_local(&self, file: usize, written: N<'a>, path: &[String]) -> bool {
        let renames = &self.scanner.shapes.renames;
        let Some(name) = path.last() else {
            return false;
        };
        // `crate::models::Page`, with `pub use other::models;` in this file or in another one
        let of_other = |path: &[String]| {
            path.iter().any(|part| {
                self.is_of_other_crate(file, part) || path.len() > 1 && self.has_use(file, part)
            })
        };
        // `cache::Entry` is of a crate, when the module `cache` is in another module.
        let is_there = |first: &String| {
            !self.types.items.modules.contains(first)
                || matches!(renames.named(written, first), Name::Item)
        };
        match renames.named(written, &path[0]) {
            Name::Item if path.len() == 1 => true,
            _ if of_other(path) || self.types.items.has_items_with_no_name() => false,
            // Its own name can be one of the prelude there.
            Name::Globs(globs) if path.len() == 1 => {
                !globs.is_empty()
                    && !is_one_of(OF_PRELUDE, name)
                    && !globs.iter().any(|glob| of_other(glob))
            }
            _ => renames.is_local(path) && is_there(&path[0]),
        }
    }

    /// The type of the expression `value`, where the code writes it: one of the forms of the
    /// list at the top of this file. None for each other form.
    pub(super) fn type_of(&self, file: usize, value: N<'a>, steps: usize) -> Option<At<'a>> {
        let steps = steps.checked_sub(1)?;
        match value.kind() {
            "self" => {
                let function = enclosing_item(value)?;
                let written = impl_type(function)?;
                (Lang::Rust.has_self(function) && inert(function)).then_some(())?;
                let own = written.parent()?;
                // In a trait, its name: `Self` is any type with it.
                (own.kind() != "trait_item" || !has_where(value, own, "Self"))
                    .then_some((file, written))
            }
            "identifier" => self.type_of_name(file, value),
            "field_expression" => {
                let of = self.type_of(file, value.field("value")?, steps)?;
                self.type_of_field(of, &text(value.field("field")))
            }
            "reference_expression" => self.type_of(file, value.field("value")?, steps),
            "parenthesized_expression" | "unary_expression"
                if value.text().starts_with(['(', '*']) =>
            {
                let inner = *value.named_without(&["comment"]).first()?;
                self.type_of(file, inner, steps)
            }
            _ => None,
        }
    }

    /// The type of the field `name` of a type of the worker.
    fn type_of_field(&self, of: At<'a>, name: &str) -> Option<At<'a>> {
        let Is::Own((file, item)) = self.is(of)? else {
            return None;
        };
        let fields = item
            .field("body")
            .filter(|b| b.kind() == "field_declaration_list")?;
        let named = fields.named().into_iter();
        let named = named.filter(|f| text(f.field("name")) == name);
        let &[field] = &named.collect::<Vec<_>>()[..] else {
            return None;
        };
        Some((file, field.field("type")?))
    }

    /// The type of the local name `name`. Each place of the function that gives the name a
    /// value writes the same type, so it does not matter which one is in use there.
    fn type_of_name(&self, file: usize, name: N<'a>) -> Option<At<'a>> {
        let function = enclosing_item(name)?;
        let of_names = &self.types.items.of_names;
        let key = (file, function.start(), name.text());
        if let Some(known) = of_names.borrow().get(&key) {
            return *known;
        }
        let found = self.type_of_each(file, function, name);
        of_names.borrow_mut().insert(key, found);
        found
    }

    fn type_of_each(&self, file: usize, function: N<'a>, name: N<'a>) -> Option<At<'a>> {
        let written = name.text();
        if function.has_error()
            || !inert(function)
            || self.changed_by_macro(function, &written)
            || self.types.globals.contains_key(&written)
            || !matches!(
                self.scanner.shapes.renames.named(name, &written),
                Name::Globs(_)
            )
            || self.binding(name).is_none()
        {
            return None;
        }
        let all = types_given_to(function, &written)?;
        let (&first, more) = all.split_first()?;
        if !more.is_empty() {
            let is = self.is((file, first))?;
            let same = |of: &N<'a>| (self.is((file, *of))).is_some_and(|of| self.same(&is, &of));
            more.iter().all(same).then_some(())?;
        }
        Some((file, first))
    }

    /// The two types have the same methods.
    fn same(&self, one: &Is<'a>, other: &Is<'a>) -> bool {
        match (one, other) {
            (Is::Own((_, one)), Is::Own((_, other))) => one.same(*other),
            (Is::Any(one), Is::Any(other)) => {
                one.len() == other.len()
                    && one
                        .iter()
                        .zip(other)
                        .all(|((_, one), (_, other))| one.same(*other))
            }
            (Is::Std(_), Is::Std(_)) => true,
            _ => false,
        }
    }

    /// A macro gets the name, and can be a `let` of it: `open!(name)`.
    pub(super) fn changed_by_macro(&self, function: N<'a>, name: &str) -> bool {
        function.walk().any(|n| {
            n.kind() == "macro_invocation" && {
                let called = text(n.field("macro"));
                let called = last_part(&called, "::").trim();
                (!is_one_of(READS, called) || self.types.items.macros.contains(called))
                    && n.walk()
                        .any(|t| t.kind() == "identifier" && t.text() == name)
            }
        })
    }
}

/// The type at each place in `function` that can give the name `name` a value. None when one
/// is no `name: Type` of a parameter and no `let name: Type`.
fn types_given_to<'a>(function: N<'a>, name: &str) -> Option<Vec<N<'a>>> {
    let has = |pattern: N<'a>| pattern.walk().any(|n| is_name(n, name));
    let mut out = Vec::new();
    for node in function.walk() {
        let pattern = node.field("pattern");
        match node.kind() {
            "closure_parameters" => {
                let mut untyped = node.named().into_iter().filter(|p| p.kind() != "parameter");
                (!untyped.any(has)).then_some(())?;
            }
            kind if kind.ends_with("_item") => {
                (text(node.field("name")) != name).then_some(())?;
            }
            _ if !pattern.is_some_and(has) => {}
            "parameter" | "let_declaration"
                if pattern.is_some_and(|p| p.kind() == "identifier") =>
            {
                out.push(node.field("type")?);
            }
            _ => return None,
        }
    }
    Some(out)
}

/// The first type argument of the type `written`.
pub(super) fn first_type(written: N) -> Option<N> {
    let given = written.field("type_arguments")?.named();
    given.into_iter().find(|t| t.kind() != "lifetime")
}

/// The path in the module `tokio::signal`, the signals of the system.
fn in_signals(path: &[String]) -> Option<&[String]> {
    match path {
        [tokio, signal, rest @ ..] if tokio == "tokio" && signal == "signal" => Some(rest),
        _ => None,
    }
}

/// `name`, in the tokens of a macro, is the start of `name.f(..)`, and the macro gives the name no
/// other value: `let name = ..`, `Some(name) = ..`, `|name| ..`.
fn is_only_used(name: N) -> bool {
    let mut whole = name;
    while let Some(up) = whole.parent().filter(|up| up.kind() == "token_tree") {
        whole = up;
    }
    let written = name.text();
    let is_start = |n: N| {
        let is = |near: Option<N>, kinds: &[&str]| near.is_some_and(|near| near.is(kinds));
        is(n.next_sibling(), &["."]) && !is(n.prev_sibling(), &[".", "::"])
    };
    let of_name = |n: &N| n.kind() == "identifier" && n.text() == written;
    is_start(name) && whole.walk().filter(of_name).all(is_start)
}

/// A function around `written`, in `item`, has a `where` with the type `name`.
fn has_where(written: N, item: N, name: &str) -> bool {
    let mut up = written.parent();
    while let Some(node) = up.filter(|node| !node.same(item)) {
        let clauses = node
            .named()
            .into_iter()
            .filter(|n| n.kind() == "where_clause");
        if clauses.flat_map(N::walk).any(|n| n.text() == name) {
            return true;
        }
        up = node.parent();
    }
    false
}

/// The method `name` in the body of a trait.
fn method_of_trait<'a>(item: N<'a>, name: &str) -> Option<N<'a>> {
    if !attributes(item).into_iter().all(is_inert) {
        return None;
    }
    let parts = item.field("body")?.named().into_iter();
    let mut own = parts.filter(|part| {
        part.is(&["function_item", "function_signature_item"])
            && text(part.field("name")) == name
            && Lang::Rust.has_self(*part)
    });
    own.next()
}

/// The attribute adds no `Deref` and no method, but the ones of a trait of [`DERIVED`].
fn adds_no_method(attribute: N) -> bool {
    let path = text(attribute.named().first().copied()).replace(' ', "");
    if path != "derive" {
        return is_inert(attribute) || READ_BY_DERIVES.contains(&path.as_str());
    }
    let all = text(attribute.field("arguments"));
    let all: String = all.split_whitespace().collect();
    let mut all = all.trim_matches(['(', ')']).split(',');
    all.all(|name| name.is_empty() || DERIVED.contains(&name))
}

/// A part of an `impl` or of a trait that is no macro.
fn is_plain_part(part: N) -> bool {
    part.is(&[
        "associated_type",
        "attribute_item",
        "block_comment",
        "const_item",
        "function_item",
        "function_signature_item",
        "line_comment",
        "type_item",
    ])
}

pub(super) fn is_one_of(all: &str, name: &str) -> bool {
    all.split_whitespace().any(|one| one == name)
}
