// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! Reads the source of a worker, without running it, for two things.
//!
//! The effect types: each operation that touches the world has a type that says
//! what it does, in the form of its language:
//!
//! ```text
//! TypeScript  await pg() satisfies Fx<Write<Orders>>
//! Python      fx[Write[AuditLog]](open("audit.log", "a"))
//! Go          fx.Do[fx.Write[Stock]](value)
//! Rust        store.insert(key, text).fx::<Write<Notes>>()
//! ```
//!
//! The type names a thing (`Orders`) that the worker defines once, with fixed
//! values: a table of a store, a folder, a file, a host, a function. A host says
//! where its address comes from: it is fixed, or it is the value of an env or of
//! a key of the configuration. The type has the key, and not the value.
//!
//! The engine calls: the call of the iii SDK, in each language.
//!
//! The observers: `iii.observe(source, target)`. An observer says that the
//! function `source` calls the function `target`, for example
//! `iii.observe({ function_id: 'http::on-request', args: {...} }, 'orders::create')`.
//!
//! ```text
//! JavaScript  iii.call({ function_id: 'notes::save', ... })
//! Python      iii.call({"function_id": "notes::get", ...})
//! Go          client.Call(ctx, iii.CallRequest{FunctionID: "audit::log"})
//! Rust        iii.call(CallRequest { function_id: "state::get".into(), ... })
//!             CallRequest::new("state::get", ...)
//! ```
//!
//! The function id is known when it is a fixed text, a constant, or a parameter
//! of a helper whose callers pass a fixed text or a constant. A caller can pass
//! its own parameter on to the helper, up to [`HELPER_STEPS`] helpers
//! (`register(ctx, "a::b", f)` calls `register_with(ctx, id, f)`). Each
//! call gets the registered function that reaches it: the handler, and the
//! local functions that the handler calls.
//!
//! In JavaScript and Python, the request can also be a name with one value that
//! no code changes, or a parameter of a helper whose callers pass a request. A
//! call whose request the scan does not know is a call with no target. An
//! imported name is the constant at the top of the file that the import names.
//!
//! A local function is found by how the code calls it. In JavaScript, Python
//! and Go, a bare name (`save(x)`) finds a free function; a member call
//! (`x.save()`) finds a method, or a free function that an object can hold:
//! one whose name the code uses as a value, a Python function with a
//! decorator, or one that another module can import (Python: a module that
//! an import names, Go: an exported function of a package that is not
//! `main`, JavaScript: an `export`). The handler of a registration, and of
//! the `fn` decorator, is not such a value: the SDK gets it, and `os.environ`
//! is not the handler `environ`. So
//! `Path(p).read_text()` does not reach a local `def read_text`, and
//! `events.register("a", f)` is not a call of a local helper `register`.
//! Rust finds a function as rustc does: a name of `use a as b` is `a`, and a
//! call does not reach a function that is private to another module, or that
//! has another number of parameters. A call `(self.f)(x)` reaches the functions
//! that the code gives the field `f`, when the scan can follow each of them.
//!
//! The calls through generated code (see [`Bindings`]): the library
//! `worker-clients` of `fx::generate`, and the demo module `workers`.
//!
//! ```text
//! JavaScript  import { state } from 'worker-clients'     state.set(x), withClient(c).state.set(x)
//! Python      from worker_clients import state           state.set(x), state.set_async(x)
//! Go          import "worker-clients/state"              state.Set(ctx, x), state.With(c).Set(ctx, x)
//! Rust        use worker_clients::state;                 state::set(x), with_client(&c).state().set(x)
//! ```
//!
//! The code of a Rust worker is the code of its folder and of its local path
//! dependencies (`iii-console-ui = { path = "../crates/console-ui" }`), with
//! the bounds of [`MOST_DEPENDENCIES`]: a file of a dependency is named from
//! the worker folder, `../crates/console-ui/src/lib.rs`.
//!
//! The registered functions: a registration call with its id, or an `fn`
//! definition, whose id is its `function_id`, else `<worker>::<handler name>`.
//! A Rust id can also be a `format!` of fixed texts, constants and one
//! parameter (`format!("{worker}::configuration-id")`), or a field of `self`
//! that the code sets to such a value (`ConsoleUi::new("state")` sets
//! `content_function_id` to `format!("{worker}::ui-content")`).
//!
//! ```text
//! JavaScript  iii.registerFunction('orders::create', handler)
//!             fn(async function create(p) { ... }), with `fn` of `iii-sdk`
//! Python      iii.register_function("audit::log", log)
//!             @fn def log(event): ..., with `fn` of `iii`
//! Go          client.RegisterFunction("stock::reserve", handler)
//!             iii.Fn(reserve, iii.RegisterFunctionOptions{FunctionID: "stock::reserve"})
//! Rust        iii.register_function("notes::get", RegisterFunction::new_async(get))
//!             #[iii_sdk::function] async fn get(input: GetInput) -> ...
//! ```
//!
//! The laws: a law type (`Idempotent`, `Commutative`, `Deterministic`) on the
//! statement that registers a function. The author states it, and the check
//! tests it. The errors of the function (`Throws`) go on the same statement.
//!
//! ```text
//! TypeScript  iii.registerFunction('orders::price', handler) satisfies Fx<Deterministic>
//! Python      iii.register_function("audit::review", fx[Idempotent](review))
//! Go          client.RegisterFunction("stock::reserve", fx.Do[fx.Commutative](handler))
//! Rust        RegisterFunction::new_async(handler).fx::<Idempotent>()
//! ```
//!
//! The schemas: the JSON Schema of the request and of the response of a
//! TypeScript handler, from its plain types (see [`Schemas`]).
//!
//! ```text
//! TypeScript  iii.registerFunction('orders::get', async (p: GetOrder): Promise<Order | null> => ..)
//! TypeScript  fn(async function get(p: GetOrder): Promise<Order | null> {..})
//! ```
//!
//! This crate is a port of the reference scanner `scan.py` of the effects
//! study, with the same grammars: for one folder, the two give the same result.
//! `scan.py` does not read `fn` definitions, and the schemas are not in the
//! reference. `scan.py` finds a local function by its bare name, also from a
//! member call; this crate does not (see above).

mod access;
mod calls;
mod counts;
mod deps;
mod entry;
mod gomod;
mod lang;
mod local;
mod pages;
mod roots;
mod scan;
mod schema;
mod source;
mod tree;
mod value;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

pub use calls::{CallPlace, Calls, Open, Own, Question, calls, own_names};
pub use counts::{Place, branching_macros, no_count};
pub use deps::{MOST_DEPENDENCIES, path_dependency_folders};
pub use gomod::{GoFolder, go_folders};
pub use lang::is_setting;
pub use schema::{Derived, Schemas};
pub use source::{
    LANGUAGES, LocalFiles, Source, generated, generated_files, language_of, local_dependency_files,
    path_modules, path_modules_declared, setting_files, source_files, sources, syntax_error,
    third_party,
};
pub use value::{EFFECT, Effect, Value};

/// The owner of the code that runs when the worker starts, not in a handler.
pub const START: &str = "start";

/// The helpers that an id can pass through, from the fixed text of a caller to
/// the registration or the engine call that uses it.
pub const HELPER_STEPS: usize = 8;

/// The [`Call::how`] of an id that is not known, of a request that can also have another
/// id: `rest` of `{ function_id: 'a::b', ...rest }` can change `a::b`.
pub const OTHER_ID: &str = "another id";

/// The most work of the scan on the JavaScript and Python files of a worker, in steps: the
/// nodes of the files, and each node that it visits again to find what a name can be. It is a
/// count and not a time, so a worker has the same result on each computer. When it is not
/// enough, the scan leaves out the files with the most work, and starts again.
///
/// The largest worker of iii needs 7 million. Most built files of 3 MB to 13 MB need 8 to 40
/// million, and one of 8 MB needed 99 million: the form of the code counts more than its size.
/// The limit does not bound the memory, or the time to parse a file.
pub const MOST_STEPS: usize = 100_000_000;

/// The steps of a node that the scan visits the first time, in each of its stages.
const NODE_STEPS: usize = 8;

/// A name as Python reads it: in NFKC. `ｓｔａｔｅ` is `state`.
pub fn python_name(name: &str) -> String {
    lang::python_name(name)
}

/// The generated code that a worker calls other functions through, with the
/// function id of each name. A call such as `notes.save(...)` is then a call
/// to `notes::save`.
///
/// ```text
/// names     the demo module `workers`, and the library `worker-clients` of
///           JavaScript, Rust and Python: {(name, ...): id}
///           ["state", "set"] is state.set(x), state::set(x), with_client(c).state().set(x)
/// packages  the library `worker-clients` of Go, one package per worker:
///           {worker: {name: id}}; {"state": {"Set": "state::set"}} is state.Set(ctx, x)
/// ```
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Bindings {
    pub names: BTreeMap<Vec<String>, String>,
    pub packages: BTreeMap<String, BTreeMap<String, String>>,
}

impl FromIterator<(Vec<String>, String)> for Bindings {
    fn from_iter<I: IntoIterator<Item = (Vec<String>, String)>>(names: I) -> Self {
        Bindings {
            names: names.into_iter().collect(),
            packages: BTreeMap::new(),
        }
    }
}

impl<const N: usize> From<[(Vec<String>, String); N]> for Bindings {
    fn from(names: [(Vec<String>, String); N]) -> Self {
        names.into_iter().collect()
    }
}

/// An engine call, or a call through a binding.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Call {
    pub file: String,
    pub line: usize,
    /// The function id, or None when it is not known.
    pub target: Option<String>,
    /// "fixed text", "constant", "helper", "binding", "not known" or [`OTHER_ID`].
    pub how: String,
    /// The id expression, as written.
    pub text: String,
    /// The registered functions that reach it.
    pub functions: Vec<String>,
}

/// An observer: `iii.observe(source, target)`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Observer {
    pub file: String,
    pub line: usize,
    /// The function that calls through the observer: `http::on-request`.
    pub source: String,
    /// The function it calls: `orders::create`.
    pub target: String,
    /// The args of the observer, as written: `{ method: 'POST', path: '/orders' }`.
    pub args: String,
    pub functions: Vec<String>,
}

/// An effect type.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Type {
    pub file: String,
    pub line: usize,
    /// (first, last): the statement that the type marks.
    pub lines: (usize, usize),
    /// The type, as written: `Write<Orders>`.
    pub text: String,
    /// What it means, or None when the scan cannot read it.
    pub effect: Option<Effect>,
    /// Why `effect` is None.
    pub why: String,
    pub functions: Vec<String>,
}

/// An `fn` definition of JavaScript or TypeScript whose id is the name of its
/// handler. A build tool that renames the function changes the id at run time.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Inferred {
    pub file: String,
    /// The line of the `fn` call.
    pub line: usize,
    /// The id that the scan infers: `orders::create`.
    pub id: String,
}

/// A registration whose code the scan cannot read: an id that it cannot read, a
/// handler that is no function that the scan finds (`other_crate::handle`), or a
/// Rust call through a field that holds a function (`(ctx.save)(x)`). The check
/// cannot grade such a function from its code.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Unread {
    pub file: String,
    pub line: usize,
    /// The function id, or None when the scan cannot read it.
    pub id: Option<String>,
    /// Why, as one sentence: "the scan cannot read its id".
    pub why: String,
}

/// Code of the worker whose function the scan does not know: each function has it.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Doubt {
    pub file: String,
    pub line: usize,
    /// Why, as one sentence.
    pub why: String,
    /// No function has the code: each one is at most `declared`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub limits: bool,
}

/// Code that some functions can run, and that the scan does not follow: each of them is at most
/// `declared`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Limit {
    pub file: String,
    pub line: usize,
    /// Why, as one sentence.
    pub why: String,
    pub functions: Vec<String>,
}

/// Code that waits for a message of a function: a task of the worker, or the start.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Task {
    pub file: String,
    /// The line that starts it.
    pub line: usize,
    /// Its lines, as the ones of a function in [`Scan::functions`].
    pub lines: Vec<(String, usize, usize)>,
    /// The registered functions that can send it a message, without the ones that have all of its
    /// code. A task in doubt has those too.
    pub functions: Vec<String>,
    /// `run(rx, late).await` in `main`: the start waits in a function that it calls, so the scan
    /// does not know which of the lines run after a message.
    #[serde(default)]
    pub in_doubt: bool,
}

/// What the scan of a worker folder finds.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Scan {
    /// The engine calls, in the order of the source.
    pub calls: Vec<Call>,
    /// The effect types.
    pub types: Vec<Type>,
    /// The registered functions: {id: the lines of its handler and of the
    /// local functions it names, as [(file, first, last)]}.
    pub functions: BTreeMap<String, Vec<(String, usize, usize)>>,
    /// {id: the lines of the functions of `functions` that can run first when somebody calls it, as
    /// [(file, first, last)]}. The first line of each one only opens it. In doubt an id is not here.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub entries: BTreeMap<String, Vec<(String, usize, usize)>>,
    /// {id: the lines of `functions` that a call of it can run, as [(file, first, last)]}: not the ones
    /// that only its registration runs, as the lines of `fn text` for `.description(text())`. In doubt
    /// a call can run them. An id that is not here has all its lines.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub called: BTreeMap<String, Vec<(String, usize, usize)>>,
    /// {id: the lines of the worker that can run around its handler}, for a function of Rust whose
    /// handler only gives back what it gets. With a form that can run other code (see
    /// `scan::held::echo`), an id is not here.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub echoes: BTreeMap<String, Echo>,
    /// {id: the lines of which only a part is its code, as [(file, line, first column, column after
    /// it)]}, from 1: the call that registers a closure, on the first line of the closure. Only of
    /// Rust and JavaScript. A line that is not here is all its code.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub parts: Parts,
    /// {id: the lines of `functions` that only its hooks run}: what the worker does for its observers,
    /// and no handler.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub hooks: BTreeMap<String, HookLines>,
    /// {file: the first and the last line of each function, closure and loop in it, and of each `async`
    /// block of Rust}. In Python a function starts after the `def`, which runs before a call, and a loop
    /// is here only after a call that its function always runs: a loop alone can be all that a call ran.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub bodies: BTreeMap<String, BTreeSet<(usize, usize)>>,
    pub observers: Vec<Observer>,
    /// The targets of the observers whose source the scan cannot read, as `iii.observe(source(), "w::f")`,
    /// and of a Rust `x.observe("paid", "received")` when it does not know that `x` is the client.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub unread_sources: BTreeSet<String>,
    /// The ids of the private functions.
    pub private: BTreeSet<String>,
    /// {id: the laws that the statement of its registration states}.
    pub laws: BTreeMap<String, Vec<String>>,
    /// {id: the codes of the errors that the statement of its registration states}, for each function
    /// with a `Throws`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub throws: BTreeMap<String, Vec<String>>,
    /// The `fn` definitions of JavaScript and TypeScript with an inferred id.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub inferred: Vec<Inferred>,
    /// {id: the schemas that the TypeScript types of its handler give}. A
    /// function whose handler states no type is not here.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub schemas: BTreeMap<String, Schemas>,
    /// The registrations whose code the scan cannot read, in the order of the source.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unread: Vec<Unread>,
    /// The files that need too much work (see [`MOST_STEPS`]): the scan does not read their
    /// code. Each function with a handler in the language of one is in `unread`, and the start
    /// has a call with no target.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub left_out: Vec<String>,
    /// The hooks that the scan gives to each function, in the order of the source.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub doubts: Vec<Doubt>,
    /// The functions that a caller gives and that the code keeps where the scan does not follow
    /// them, in the order of the source.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub limits: Vec<Limit>,
    /// The Rust tasks that do work for a function, in the order of the source.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tasks: Vec<Task>,
    /// What the code of the functions can do that a fault can hide.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub risks: Risks,
    /// The calls of other code that can act, in each file whose calls the scan read.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub outside: Outsides,
    /// The lines that give a value to the code after them.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub values: Values,
    /// Where the values of the calls go, of each Rust and JavaScript file.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub flows: ValueFlows,
    /// The code of the worker that runs with no call that somebody can see, as the `Display` of a type
    /// (see `scan::risks::implicit`). `own`: its lines. None: the scan cannot read it.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub implicit: Risks,
}

/// See [`Scan::hooks`]: the lines as [(file, first, last)].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HookLines {
    /// The ones that a call of the function can run.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub of_calls: Vec<(String, usize, usize)>,
    /// The ones that only an observer that is added or removed runs.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub of_observers: Vec<(String, usize, usize)>,
}

impl HookLines {
    pub fn all(&self) -> impl Iterator<Item = &(String, usize, usize)> {
        self.of_calls.iter().chain(&self.of_observers)
    }
}

/// See [`Scan::parts`].
pub type Parts = BTreeMap<String, Vec<(String, usize, usize, usize)>>;

/// {file: its lines that give a value}. A file that is not here is not known.
pub type Values = BTreeMap<String, BTreeSet<u32>>;

pub type ValueFlows = BTreeMap<String, ValueFlow>;

/// What the calls of a file do with values (see `scan::flows`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ValueFlow {
    /// The value of a call in one of these goes only to an error that leaves, or to a log.
    pub errors: Vec<std::ops::Range<Place>>,
    /// The lines that change something that other code can have.
    pub changes: std::collections::BTreeSet<u32>,
}

/// The lines of the worker that can run around a handler, as [(file, first, last)].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Echo {
    /// Only at the registration: the functions that it calls for a text or a JSON value, and the
    /// `JsonSchema` of what the handler gets.
    pub registered: Vec<(String, usize, usize)>,
    /// Also at a call: what `serde` runs for the type of what the handler gets, the hooks, and the code
    /// that takes the logs, because the SDK writes a log line for each call.
    pub called: Vec<(String, usize, usize)>,
}

/// {file: its risks, in the order of the source}. A file that is not here is not known.
pub type Risks = BTreeMap<String, Vec<Risk>>;

/// {file: its calls of code that is not of the worker, in the order of the source}. The calls of a file
/// that is not here are not known.
pub type Outsides = BTreeMap<String, Vec<Outside>>;

/// A call of code that is not of the worker, and that can act outside of it (see `scan::outside`).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Outside {
    pub line: u32,
    pub column: u32,
    /// For the author: `stripe.charge`.
    pub what: String,
    /// A condition on its line can skip it, and the coverage of the language does not say that.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub can_skip: bool,
    /// An effect type on it says what it does.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub typed: bool,
}

/// A part of a line that can have an effect that the check does not see when a fault is on (see
/// `scan::risks`).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Risk {
    pub line: u32,
    /// In bytes, from 1: the place of the call in [`calls`], when it is one.
    pub column: u32,
    /// For the author: `.del`, or the start of the code.
    pub what: String,
    pub is_call: bool,
    /// The functions of the worker of which the call is one, as [(file, first, last)]: no risk where
    /// each line of them counts. The risks of their lines are in the list too.
    pub own: Vec<(String, usize, usize)>,
    /// One operation of the system, with its effect type: no fault hides it. With another argument, it
    /// can do another thing.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub is_operation: bool,
    /// The effect type ([`Type::text`]) on the call, or on a call after it in its chain: `T` for `.get`
    /// and `.send` of `client.get(url).send().await.fx::<T>()`. A call in their arguments has none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub typed: Option<String>,
}

/// The engine calls and the effect types in the source of a worker folder.
/// `bindings` are the generated bindings of the worker.
///
/// An error is a file or a folder that the scan cannot read, or an effect
/// definition that it cannot read: a number that is not a decimal integer in
/// the range of i64 and u64 (`0x10`), or a fixed address without exactly a host
/// and a port. The values of another definition are not read.
pub fn scan(folder: &Path, bindings: Option<&Bindings>) -> anyhow::Result<Scan> {
    scan_worker(folder, bindings, None)
}

/// [`scan`] of a worker named `worker`: the `name` of its `iii.worker.yaml`.
/// An `fn` definition with no `function_id` has the id `<worker>::<handler>`.
/// With no name, or a name with a `.`, it has no id, as a registration with
/// an id that the scan cannot know.
pub fn scan_worker(
    folder: &Path,
    bindings: Option<&Bindings>,
    worker: Option<&str>,
) -> anyhow::Result<Scan> {
    scan_with_modules(folder, bindings, worker, &BTreeSet::new())
}

/// [`scan_worker`], with the files that the `source` of the worker has, by their
/// real paths: the scan opens no other file that a `#[path]` names. A module
/// with a file that is not there is one that the scan does not find.
pub fn scan_with_modules(
    folder: &Path,
    bindings: Option<&Bindings>,
    worker: Option<&str>,
    modules: &BTreeSet<PathBuf>,
) -> anyhow::Result<Scan> {
    scan::scan(folder, bindings, worker, modules, MOST_STEPS)
}

/// [`scan_worker`] with another limit than [`MOST_STEPS`]: for a test with a small file.
#[doc(hidden)]
pub fn scan_with_limit(folder: &Path, worker: &str, most_steps: usize) -> anyhow::Result<Scan> {
    scan::scan(folder, None, Some(worker), &BTreeSet::new(), most_steps)
}
