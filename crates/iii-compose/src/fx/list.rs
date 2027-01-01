// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The list of a worker (what each function does, and how the test knows it)
//! and its `interface.json` (what a caller needs).

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use iii_fx_coverage::FileTotal;
use iii_fx_scan::{Derived, START, Task};
use indexmap::{IndexMap, IndexSet};

use super::helpers::without_hooks;
use super::hide::Hidden;
use super::json::{Json, Obj, dumps_sorted};
use super::judge::{
    Found, OWN_KEYS, TRIED, Thing, calls_of, covers, does, flat, has_method, kind_of, named,
    not_seen, reads_of, visible,
};
use super::places::{no_place_key, resolved, unset_key};
use super::refusals::{Reasons, SHOWN, shown};
use super::run::{Coverage, Plan, RunResult, does_call, is_private, spans};
use super::runs::{Known, Runs, in_run, unique};
use super::shared::{Open, call_at};
use crate::fx_obj;

/// The note at the top of the list.
pub const NOTE: &str = "Written by the boundary test. Each effect comes from a type in the source, or from a call \
    to another worker (`by`: what that function does). name: the worker and the type. \
    evidence of an effect: seen (the test saw it), ran (its line ran), in code (its line did not run, \
    or its key has no value in the test). \
    grade of a function: confirmed (the cases ran each line of it, and the test knows the place of \
    each effect), declared (else). \
    laws: what the author states on the registration; `law_tests` says what calling the cases again \
    showed. throws: the errors that the function ends with: seen (a case ended with it), stated \
    (only its type says it). \
    not_reached: the lines of the function that no case ran.";

/// The text for a private function with no case: with a type on a table, or with no effect.
pub const NEEDS_CASE: &str =
    "a private function needs a case of its own too, which the engine refuses";
const NEEDS_ANSWER: &str =
    "each case of this function has an error answer: give it one case that works";
/// After [`NOTE`] in a list with a `not_seen`.
pub const NOT_SEEN_NOTE: &str = " not_seen: what the check did not see; the function is at most declared, \
    also when the cases ran each line of it.";

/// The evidence of an effect, the strongest first.
pub const EVIDENCE: [&str; 3] = ["seen", "ran", "in code"];

/// After the text of a connection that the check made fail.
const FAILED_CONNECTION: &str = ". The check made it fail, so nobody saw the statement or the \
     request that it was for: a type of a table or of an HTTP method does not explain it. On the \
     line that opens or uses the connection, write a `Connect` type for this address (in Rust, \
     `.fx::<Connect<..>>()`)";

/// For a file that the start command writes, and not the code of the worker.
const NOT_THROUGH_NPM: &str =
    "; a start through npm or tsx writes this file: start the worker with `node`";

/// The keys of the place of an effect: the detail of the proof.
const PLACE: [&str; 9] = [
    "table", "folder", "file", "memory", "env", "config", "default", "host", "port",
];

/// An ERROR of the check, and the functions that it makes `unknown`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Fault {
    pub text: String,
    /// None: each function of the worker (the start, the client of the worker).
    pub functions: Option<Vec<String>>,
}

impl Fault {
    /// An ERROR of each function.
    pub fn all(text: impl Into<String>) -> Self {
        Fault {
            text: text.into(),
            functions: None,
        }
    }

    /// An ERROR of the functions that own a type or a call: none, or the
    /// start, is each function.
    pub(super) fn of(text: String, owners: &[String]) -> Self {
        let functions =
            (!owners.is_empty() && !owners.iter().any(|f| f == START)).then(|| owners.to_vec());
        Fault { text, functions }
    }

    pub fn names(&self, function_id: &str) -> bool {
        self.functions
            .as_ref()
            .is_none_or(|functions| functions.iter().any(|f| f == function_id))
    }
}

/// The texts of the ERRORs that make `function_id` unknown.
pub fn errors_of<'a>(faults: &'a [Fault], function_id: &str) -> Vec<&'a str> {
    faults
        .iter()
        .filter(|fault| fault.names(function_id))
        .map(|fault| fault.text.as_str())
        .collect()
}

/// The result of a check.
#[derive(Clone, Debug, Default)]
pub struct Checked {
    pub run: RunResult,
    /// The list, as `effects.json` of the demo has it.
    pub list: Obj,
    pub errors: Vec<Fault>,
    pub warnings: Vec<String>,
    /// Why functions are at most `declared`, when their own lines and effects do not say it.
    pub reasons: Reasons,
    /// The interface. An ERROR does not stop it: its function is `unknown`.
    pub interface: Obj,
    /// Where the workers ran; none in a replay.
    pub boundary: Option<super::boundary::Chosen>,
}

impl Checked {
    /// The last step: no text of the result has a value of a case.
    pub fn hide(&mut self, hidden: &Hidden) {
        hidden.object(&mut self.list);
        hidden.object(&mut self.interface);
        let errors = self.errors.iter_mut().map(|fault| &mut fault.text);
        let reasons = self.reasons.values_mut().flatten();
        for text in errors.chain(&mut self.warnings).chain(reasons) {
            hidden.string(text);
        }
    }

    /// The text of each ERROR.
    pub fn error_texts(&self) -> Vec<String> {
        self.errors.iter().map(|fault| fault.text.clone()).collect()
    }

    /// The grade of a function in the result: `unknown` with an ERROR.
    pub fn grade_of(&self, function_id: &str, listed: String) -> String {
        if errors_of(&self.errors, function_id).is_empty() {
            listed
        } else {
            "unknown".into()
        }
    }

    /// Puts the grade of the result in the list, which has the grades without the ERRORs.
    pub fn give_grades(&mut self) {
        let Some(Json::Object(functions)) = self.list.get_mut("functions") else {
            return;
        };
        for (id, function) in functions.iter_mut().filter(|(id, _)| *id != START) {
            if let Json::Object(function) = function
                && !errors_of(&self.errors, id).is_empty()
            {
                function.insert("grade".into(), "unknown".into());
            }
        }
    }

    /// The bytes of `interface.json`.
    pub fn interface_text(&self) -> String {
        super::json::to_json(&Json::Object(self.interface.clone())) + "\n"
    }

    /// The bytes of the list, as the demo wrote `effects.json`.
    pub fn list_text(&self) -> String {
        super::json::to_json(&Json::Object(self.list.clone())) + "\n"
    }
}

/// The effect types of the function, without the ones of a call.
pub(super) fn own_types(types: &[Found], function_id: &str) -> Vec<usize> {
    let is_own = |found: &Found| {
        let effect = found.effect.as_ref();
        found.functions.iter().any(|id| id == function_id)
            && effect.is_some_and(|effect| kind_of(effect) != Some("call"))
    };
    (0..types.len()).filter(|&t| is_own(&types[t])).collect()
}

/// The lines of a function that no case ran: `{file: "83-85,89"}`. `handler` has
/// the lines of its handler and of the local functions that it names.
pub fn not_reached(
    handler: &[(String, usize, usize)],
    coverage: Option<&Coverage>,
) -> IndexMap<String, String> {
    let lines = lines_not_reached(handler, coverage).into_iter();
    lines
        .map(|(file, numbers)| (file, spans(&numbers)))
        .collect()
}

fn lines_not_reached(
    handler: &[(String, usize, usize)],
    coverage: Option<&Coverage>,
) -> IndexMap<String, BTreeSet<u32>> {
    let mut out: IndexMap<String, BTreeSet<u32>> = IndexMap::new();
    for (file, first, last) in handler {
        let numbers = coverage
            .and_then(|c| c.files.get(file))
            .map(|total| {
                total
                    .not_run
                    .iter()
                    .map(|(n, _)| *n)
                    .filter(|&n| (*first..=*last).contains(&(n as usize)))
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        out.entry(file.clone()).or_default().extend(numbers);
    }
    out.retain(|_, numbers| !numbers.is_empty());
    out
}

/// The most lines of a function with a call that did not run that its `not_seen` names: a function
/// of a bundle can have thousands. `not_reached` has the number of each one.
const MOST_LINES: usize = 20;

/// The calls of the lines `first..=last` of a file that did not run, each line once and with at
/// most five names: ``src/a.rs:7: `discard` did not run``.
fn not_called(total: &FileTotal, file: &str, first: usize, last: usize) -> Vec<(u32, String)> {
    let mut names: BTreeMap<u32, IndexSet<String>> = BTreeMap::new();
    let calls = total.not_called.iter();
    for call in calls.filter(|call| (first..=last).contains(&(call.line as usize))) {
        let name = call.name.trim_start_matches('.');
        names
            .entry(call.line)
            .or_default()
            .insert(format!("`{name}`"));
    }
    let text = |(line, names): (u32, IndexSet<String>)| {
        let names: Vec<String> = names.into_iter().collect();
        let names = match names.len() {
            ..=5 => names.join(" and "),
            _ => some_of(&names),
        };
        (line, format!("{file}:{line}: {names} did not run"))
    };
    names.into_iter().map(text).collect()
}

/// The calls of other code that a condition on their line can skip, on the lines that ran. The
/// coverage of Go and Python counts lines, so nobody knows if they did.
fn can_skip(plan: &Plan, lines: &[(String, usize, usize)], coverage: &Coverage) -> Vec<String> {
    let mut out: BTreeMap<(&str, u32), IndexSet<&str>> = BTreeMap::new();
    for (file, first, last) in lines {
        let calls = plan.outside.get(file).into_iter().flatten();
        let missing = |line: u32| {
            let total = coverage.files.get(file);
            total.is_some_and(|total| total.not_run.iter().any(|(not, _)| *not == line))
        };
        for call in calls.filter(|call| call.can_skip) {
            if (*first..=*last).contains(&(call.line as usize)) && !missing(call.line) {
                out.entry((file, call.line)).or_default().insert(&call.what);
            }
        }
    }
    out.into_iter()
        .map(|((file, line), names)| {
            let names: Vec<String> = names.iter().map(|name| format!("`{name}`")).collect();
            format!(
                "{file}:{line}: a condition on the line decides if {} runs, and the coverage counts only lines: give the call a line of its own",
                names.join(" and ")
            )
        })
        .collect()
}

/// Why no line of `file` is known to have run, or `None`.
fn not_measured(file: &str, coverage: &Coverage) -> Option<String> {
    match coverage.files.get(file) {
        None => Some(format!("{file} is not in the coverage")),
        Some(total) if total.unknown() => Some(format!("the coverage of {file} is not exact")),
        Some(_) => None,
    }
}

/// Text for the ERROR of a thing with no type: the function has a type for it in a
/// file that the coverage does not have. Empty when there is no such type.
fn outside_coverage(
    plan: &Plan,
    function_id: &str,
    coverage: Option<&Coverage>,
    thing: &Thing,
) -> String {
    let Some(coverage) = coverage else {
        return String::new();
    };
    let file = plan
        .types
        .iter()
        .filter(|t| t.functions.iter().any(|id| id == function_id))
        .filter(|t| !coverage.files.contains_key(&t.file))
        .filter(|t| covers(t.effect.as_ref(), thing))
        .map(|t| &t.file)
        .min();
    let Some(file) = file else {
        return String::new();
    };
    // With a file of the source of the same kind in the coverage, the start runs the
    // source: nothing loaded the file of the type. A built `.js` file that the scan
    // reads too does not say so for a `.ts` file.
    // `.ts`, `.mts`, `.cts` and `.tsx` are one kind.
    let kind = |file: &str| match file.rsplit('.').next() {
        Some("ts" | "mts" | "cts" | "tsx") => "ts".to_string(),
        other => other.unwrap_or_default().to_string(),
    };
    let mut source = plan.source.iter().flat_map(|files| files.keys());
    let built = [".js", ".mjs", ".cjs", ".ts", ".mts", ".cts", ".jsx", ".tsx"];
    let built = match built.iter().any(|end| file.ends_with(end))
        && !source.any(|one| coverage.files.contains_key(one) && kind(one) == kind(file))
    {
        true => {
            ". A start that runs built files, as `tsc` output or a bundle, gives no coverage \
                 of the source: start the worker from its source in the check"
        }
        false => "",
    };
    format!(". {file} has an effect type for it and is not in the coverage{built}")
}

/// What the check did not see of the work that the function gives to the tasks of the worker: an
/// effect of a task that the function does not have, on a line that no run ran. When a task has no
/// effect type, each of its lines counts: an author can forget the type. A task in doubt has one
/// text, whatever ran.
///
/// `has`: the function, or one that it calls, has this.
fn given_to_tasks(
    plan: &Plan,
    function_id: &str,
    has: impl Fn(&[String]) -> bool,
    coverage: &Coverage,
) -> Vec<String> {
    let mut out = Vec::new();
    let mine = |task: &&Task| task.functions.iter().any(|id| id == function_id);
    for task in plan.tasks.iter().filter(mine) {
        let in_task = |file: &str, line: usize| {
            let mut parts = task.lines.iter();
            parts.any(|(of, first, last)| of == file && (first..=last).contains(&&line))
        };
        let did_not_run = |file: &String, (first, last): (usize, usize)| {
            let part = [(file.clone(), first, last)];
            not_measured(file, coverage).is_some() || !not_reached(&part, Some(coverage)).is_empty()
        };
        let types = plan.types.iter().filter(|t| in_task(&t.file, t.line));
        let types: Vec<&Found> = types.collect();
        let of = format!(
            "the task of {}:{} does work of the function",
            task.file, task.line
        );
        if task.in_doubt {
            out.push(format!(
                "{of}. It is the start of the worker, which waits there in a function that it \
                 calls: the check cannot tell which lines do the work"
            ));
            continue;
        }
        if types.is_empty() {
            for (file, lines) in not_reached(&task.lines, Some(coverage)) {
                out.push(format!(
                    "{of}. It has no effect type, and its line {file}:{lines} did not run"
                ));
            }
            continue;
        }
        let same = |a: &Found, b: &Found| named(a, &plan.name) == named(b, &plan.name);
        for found in types {
            let mut own = plan.types.iter().filter(|t| has(&t.functions));
            if did_not_run(&found.file, found.lines) && !own.any(|own| same(own, found)) {
                out.push(format!(
                    "{of}. Its `{}` at {} did not run, and the function has no such type",
                    found.text,
                    found.place(),
                ));
            }
        }
        for call in plan.sites.iter().filter(|c| in_task(&c.file, c.line)) {
            let Some(target) = &call.target else {
                continue;
            };
            let mut own = plan.sites.iter().filter(|c| has(&c.functions));
            if did_not_run(&call.file, (call.line, call.line))
                && !own.any(|own| own.target.as_ref() == Some(target))
            {
                out.push(format!(
                    "{of}. Its call of `{target}` at {}:{} did not run, and the function does \
                     not call it",
                    call.file, call.line,
                ));
            }
        }
    }
    out
}

/// An effect as `interface.json` has it: its kind, its name for a caller, and its place as a detail.
pub fn filed(effect: &Obj) -> Obj {
    let mut out = Obj::new();
    out.insert(
        "kind".into(),
        effect.get("kind").cloned().unwrap_or_default(),
    );
    if let Some(name) = effect.get("name") {
        out.insert("name".into(), name.clone());
    }
    let place: Obj = PLACE
        .iter()
        .filter_map(|key| {
            effect
                .get(*key)
                .map(|value| (key.to_string(), value.clone()))
        })
        .collect();
    if !place.is_empty() {
        out.insert("place".into(), Json::Object(place));
    }
    for (key, value) in effect {
        let is_detail = ["kind", "name", "type", "at", "made"].contains(&key.as_str());
        if !PLACE.contains(&key.as_str()) && !is_detail {
            out.insert(key.clone(), value.clone());
        }
    }
    out
}

/// One entry for each effect (types on many lines can say the same one), with
/// the strongest evidence, in the place of the first.
pub fn merged(effects: impl IntoIterator<Item = Obj>) -> Vec<Obj> {
    let mut out: IndexMap<String, (usize, Obj)> = IndexMap::new();
    for effect in effects {
        let without: Obj = effect
            .iter()
            .filter(|(key, _)| *key != "evidence")
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect();
        let key = dumps_sorted(&Json::Object(without));
        let rank = effect
            .get("evidence")
            .and_then(Json::as_str)
            .and_then(|evidence| EVIDENCE.iter().position(|e| *e == evidence))
            .unwrap_or(EVIDENCE.len());
        match out.get_mut(&key) {
            Some(kept) if rank < kept.0 => *kept = (rank, effect),
            Some(_) => {}
            None => {
                out.insert(key, (rank, effect));
            }
        }
    }
    out.into_values().map(|(_, effect)| effect).collect()
}

fn effects_of(entry: &Obj) -> &[Json] {
    entry
        .get("effects")
        .and_then(Json::as_array)
        .unwrap_or_default()
}

fn entries_of(interface: &Obj) -> impl Iterator<Item = &Obj> {
    interface
        .get("functions")
        .and_then(Json::as_array)
        .unwrap_or_default()
        .iter()
        .filter_map(Json::as_obj)
}

/// Takes the entry of a function out of the file of its worker.
pub(super) fn remove(interface: &mut Obj, function_id: &str) {
    if let Some(Json::Array(entries)) = interface.get_mut("functions") {
        let id = |entry: &Json| entry.as_obj()?.get("id")?.as_str().map(str::to_string);
        entries.retain(|entry| id(entry).as_deref() != Some(function_id));
    }
}

/// Why `interface` is not valid when two entries have one `id`, as a bad git
/// merge can leave them.
pub(crate) fn repeated_id(interface: &Obj) -> Option<String> {
    let entries = interface.get("functions").and_then(Json::as_array)?;
    let mut ids = HashSet::new();
    entries.iter().enumerate().find_map(|(index, entry)| {
        let id = entry.as_obj()?.get("id")?.as_str()?;
        (!ids.insert(id)).then(|| format!("functions[{index}] repeats the id `{id}`"))
    })
}

/// The function that a `call` item names.
fn call_target(item: &Obj) -> Option<&str> {
    (kind_of(item) == Some("call"))
        .then(|| item.get("function").and_then(Json::as_str))
        .flatten()
}

/// The items of a function of the worker in its `interface.json`: what its
/// types and its calls say, and the functions that it observes. No item of another function (`by`),
/// and no thing with no type: an ERROR names that one.
fn own_items(data: &Obj) -> Vec<Obj> {
    let items = effects_of(data)
        .iter()
        .filter_map(Json::as_obj)
        .filter(|e| {
            !["observing", "by", "error"]
                .iter()
                .any(|key| e.contains_key(*key))
        })
        .map(|effect| {
            let mut item = filed(effect);
            if kind_of(effect) == Some("observe") {
                item.retain(|key, _| ["kind", "function", "evidence"].contains(&key.as_str()));
            }
            item
        });
    merged(items)
}

/// True when the list says what the code of a function does. An observer that it makes does not.
pub(super) fn says_something(data: &Obj) -> bool {
    let items = own_items(data);
    items.iter().any(|item| kind_of(item) != Some("observe"))
}

/// An item of a function in its own file: not one of another function
/// (`from`, or `by` in the format before `from`).
fn is_own(item: &Obj) -> bool {
    !item.contains_key("from") && !item.contains_key("by")
}

/// What the check cannot see of an entry of an `interface.json`: the texts of
/// [`not_seen`] for its own items, each one once.
pub(super) fn not_seen_of(entry: &Obj) -> IndexSet<String> {
    effects_of(entry)
        .iter()
        .filter_map(Json::as_obj)
        .filter(|item| is_own(item))
        .filter_map(|item| not_seen(&flat(item)))
        .collect()
}

/// The errors that a function ends with: the codes of its `Throws`, and the ones that its cases
/// plan and get.
fn throws_of(runs: &Runs, function_id: &str) -> Vec<Json> {
    let seen: BTreeSet<&String> = runs
        .all()
        .filter_map(|one| one.run.errors.get(function_id))
        .flatten()
        .collect();
    let stated = runs.plan.throws.get(function_id).into_iter().flatten();
    let all: BTreeSet<&String> = stated.chain(seen.iter().copied()).collect();
    all.into_iter()
        .map(|code| {
            let evidence = if seen.contains(code) {
                "seen"
            } else {
                "stated"
            };
            fx_obj! { "code" => code.as_str(), "evidence" => evidence }.into()
        })
        .collect()
}

/// The functions of the worker: each one of the catalog (it registered them),
/// with its grade and its items of this run. One with no data in the list is
/// `declared` and has no item. A function of another worker that a case ran
/// is not one of them: its file says what it does.
fn own_of(
    list: &Obj,
    catalog: &IndexMap<String, Json>,
    faults: &[Fault],
) -> IndexMap<String, (Json, Vec<Obj>)> {
    let listed = list.get("functions").and_then(Json::as_obj);
    catalog
        .keys()
        .map(|function_id| {
            let data = listed
                .and_then(|l| l.get(function_id))
                .and_then(Json::as_obj);
            let grade = if !errors_of(faults, function_id).is_empty() {
                "unknown".into()
            } else {
                data.and_then(|d| d.get("grade"))
                    .cloned()
                    .unwrap_or_else(|| "declared".into())
            };
            let items = data.map(own_items).unwrap_or_default();
            (function_id.clone(), (grade, items))
        })
        .collect()
}

/// What the check knows of each called function, for its `from` items.
struct Callees<'a> {
    /// The functions of the worker: their grade and their items of this run.
    own: &'a IndexMap<String, (Json, Vec<Obj>)>,
    /// The functions of the other workers: each worker whose file has the
    /// function, and the entry there.
    filed: HashMap<&'a str, Vec<(&'a str, &'a Obj)>>,
    /// The workers whose file has `by` items: the format before `from`.
    old: BTreeSet<&'a str>,
    /// The functions that the engine hosts.
    hosted: &'a BTreeSet<String>,
    /// The worker that registered each function in this run.
    owners: &'a IndexMap<String, String>,
    warnings: Vec<String>,
}

impl<'a> Callees<'a> {
    fn new(
        own: &'a IndexMap<String, (Json, Vec<Obj>)>,
        files: &'a IndexMap<String, Obj>,
        hosted: &'a BTreeSet<String>,
        owners: &'a IndexMap<String, String>,
    ) -> Self {
        let mut filed: HashMap<&str, Vec<(&str, &Obj)>> = HashMap::new();
        let mut old = BTreeSet::new();
        for (worker, interface) in files {
            for entry in entries_of(interface) {
                if let Some(id) = entry.get("id").and_then(Json::as_str) {
                    let listed = filed.entry(id).or_default();
                    if !listed.iter().any(|(by, _)| *by == worker.as_str()) {
                        listed.push((worker.as_str(), entry));
                    }
                }
                let by = effects_of(entry)
                    .iter()
                    .filter_map(Json::as_obj)
                    .any(|item| item.contains_key("by"));
                if by {
                    old.insert(worker.as_str());
                }
            }
        }
        Callees {
            own,
            filed,
            old,
            hosted,
            owners,
            warnings: Vec::new(),
        }
    }

    fn warn(&mut self, text: String) {
        if !self.warnings.contains(&text) {
            self.warnings.push(text);
        }
    }

    /// The worker and the entry of `called` in a file: the file of the worker
    /// that registered it in this run. When the run does not show that worker,
    /// the only file. Err: no file counts; the workers of the files.
    fn entry(&self, called: &str) -> Result<Option<(&'a str, &'a Obj)>, Vec<&'a str>> {
        let Some(listed) = self.filed.get(called) else {
            return Ok(None);
        };
        let found = match (self.owners.get(called), listed.as_slice()) {
            (Some(owner), _) => listed.iter().find(|(worker, _)| worker == owner),
            (None, [one]) => Some(one),
            (None, _) => None,
        };
        found
            .map(|found| Some(*found))
            .ok_or_else(|| listed.iter().map(|(worker, _)| *worker).collect())
    }

    /// The grade and the items of `called`, without the items of the
    /// functions it calls. None: an engine function, which has no item.
    fn of(&mut self, called: &str) -> Option<(Json, Vec<Obj>)> {
        if let Some((grade, items)) = self.own.get(called) {
            return Some((grade.clone(), items.clone()));
        }
        if self.hosted.contains(called) {
            return None;
        }
        let entry = self.entry(called).unwrap_or_else(|workers| {
            let workers: Vec<String> = workers.iter().map(|w| format!("`{w}`")).collect();
            let why = match self.owners.get(called) {
                Some(owner) => format!("and `{owner}` registered it"),
                None => "and the run does not show which of them registered it".to_string(),
            };
            self.warn(format!(
                "`{called}` is in the interface.json of {}, {why}: the check uses none of these \
                 files, and `{called}` is unknown.",
                workers.join(" and ")
            ));
            None
        });
        let Some((worker, entry)) = entry else {
            return Some(("unknown".into(), vec![unknown_item(called)]));
        };
        let Some(Json::Array(items)) = entry.get("effects") else {
            return Some(("unknown".into(), vec![unknown_item(called)]));
        };
        if self.old.contains(worker) {
            self.warn(format!(
                "the interface.json of `{worker}` has `by` items, the format before `from`: \
                 the check reads its other items. A new check of `{worker}` writes it again."
            ));
        }
        let grade = earned_of(entry);
        let items = items
            .iter()
            .filter_map(Json::as_obj)
            .filter(|item| is_own(item))
            .cloned()
            .collect();
        Some((grade, items))
    }

    /// Adds to `out` what `called` does: each of its own items, with `from`,
    /// its function and its grade; after each of its calls, what that function
    /// does. A function goes in once (`seen`): a cycle stops.
    fn inherit(&mut self, called: &str, seen: &mut HashSet<String>, out: &mut Vec<Obj>) {
        let Some((grade, items)) = self.of(called) else {
            return;
        };
        let from = Json::Object(fx_obj! { "function" => called, "grade" => grade });
        for item in items {
            let next = call_target(&item).map(str::to_string);
            let mut item: Obj = item
                .into_iter()
                .filter(|(key, _)| !OWN_KEYS.contains(&key.as_str()))
                .collect();
            item.insert("from".into(), from.clone());
            out.push(item);
            if let Some(next) = next
                && seen.insert(next.clone())
            {
                self.inherit(&next, seen, out);
            }
        }
    }

    /// Each function of another worker that the functions of the worker reach
    /// through `call` items: their calls, then the calls in the file of each
    /// called function. These are the ones [`Callees::of`] can ask about.
    fn reachable(&self) -> BTreeSet<String> {
        let own: &'a IndexMap<String, (Json, Vec<Obj>)> = self.own;
        let mut next: Vec<&str> = own
            .values()
            .flat_map(|(_, items)| items)
            .filter_map(call_target)
            .collect();
        let mut out = BTreeSet::new();
        while let Some(called) = next.pop() {
            if own.contains_key(called) || !out.insert(called.to_string()) {
                continue;
            }
            if let Ok(Some((_, entry))) = self.entry(called) {
                let items = effects_of(entry).iter().filter_map(Json::as_obj);
                next.extend(items.filter(|item| is_own(item)).filter_map(call_target));
            }
        }
        out
    }
}

/// The item of a called function that the check does not know: no file has
/// it, or its file has no effects. [`Callees::inherit`] gives it its `from`.
fn unknown_item(called: &str) -> Obj {
    fx_obj! { "kind" => "unknown", "function" => called }
}

/// Each function of another worker that the functions of the worker reach
/// through `call` items, in this run and in the files of the other workers.
/// The check asks the engine which of them it hosts. `owners`: the worker
/// that registered each function in this run.
pub fn called(
    list: &Obj,
    catalog: &IndexMap<String, Json>,
    files: &IndexMap<String, Obj>,
    owners: &IndexMap<String, String>,
) -> BTreeSet<String> {
    let own = own_of(list, catalog, &[]);
    let hosted = BTreeSet::new();
    Callees::new(&own, files, &hosted, owners).reachable()
}

/// The interface of the worker: for each function that it registered, what the
/// engine has for it (its description and its schemas) and what the list says.
/// Without source no effect and no law is known: `null` says "not known", `[]` "none".
/// A function that registered no request or response schema gets the one of
/// the TypeScript types of its handler (`plan.schemas`); a type that the scan
/// does not read is a warning.
///
/// After each `call` item come the items of the called function, each with
/// `from` (see [`Callees`]): from this run for a function of the worker, from
/// `plan.files` for another one, and none for a function that the engine
/// hosts (`hosted`). Of two files with one function, the one of the worker
/// that registered it (`owners`) counts. An ERROR makes its function
/// `unknown` and names it in `errors`. Returns the interface and its warnings.
pub fn interface_of(
    plan: &Plan,
    list: &Obj,
    catalog: &IndexMap<String, Json>,
    faults: &[Fault],
    hosted: &BTreeSet<String>,
    owners: &IndexMap<String, String>,
) -> (Obj, Vec<String>) {
    let has_source = plan.has_source();
    let listed = list.get("functions").and_then(Json::as_obj);
    let found = |function_id: &str| {
        listed
            .and_then(|l| l.get(function_id))
            .and_then(Json::as_obj)
    };
    let mut ids: Vec<&String> = catalog.keys().collect();
    ids.sort();
    let own = own_of(list, catalog, faults);

    let mut callees = Callees::new(&own, &plan.files, hosted, owners);
    let mut functions = Vec::new();
    let mut unread = Vec::new();
    for function_id in ids {
        let detail = &catalog[function_id];
        let mut entry = fx_obj! { "id" => function_id.as_str() };
        if plan.private.contains(function_id) || detail.get("private").is_some_and(Json::truthy) {
            entry.insert("private".into(), true.into()); // only its own worker calls it
        }
        entry.insert(
            "description".into(),
            detail.get("description").cloned().unwrap_or_default(),
        );
        let typed = plan.schemas.get(function_id.as_str());
        for (key, from) in [
            ("request", "request_schema"),
            ("response", "response_schema"),
        ] {
            let registered = detail.get(from).filter(|schema| !schema.is_null());
            let derived = typed.and_then(|typed| match key {
                "request" => typed.request.as_ref(),
                _ => typed.response.as_ref(),
            });
            let schema = match (registered, derived) {
                (Some(schema), _) => schema.clone(),
                (None, Some(Derived::Schema(schema))) => Json::from(schema),
                (None, Some(Derived::Unread(warning))) => {
                    unread.push(warning.clone());
                    Json::Null
                }
                (None, None) => Json::Null,
            };
            entry.insert(key.into(), schema);
        }
        let errors: Vec<Json> = errors_of(faults, function_id)
            .into_iter()
            .map(Json::from)
            .collect();
        let (grade, items) = own[function_id.as_str()].clone();
        if has_source {
            let told = found(function_id).and_then(|f| f.get("earned_by"));
            if let Some(by) = told.filter(|_| grade.as_str() != Some("unknown")) {
                entry.insert("earned_by".into(), by.clone());
            }
            entry.insert("grade".into(), grade);
        } else {
            entry.insert("grade".into(), "unknown".into());
        }
        if !errors.is_empty() {
            entry.insert("errors".into(), Json::Array(errors));
        }
        if has_source {
            let laws = found(function_id).and_then(|f| f.get("laws")).cloned();
            entry.insert("laws".into(), laws.unwrap_or_else(|| Json::Array(vec![])));
            if let Some(throws) = found(function_id).and_then(|f| f.get("throws")) {
                entry.insert("throws".into(), throws.clone());
            }
            let mut seen = HashSet::from([function_id.clone()]);
            let mut effects = Vec::new();
            for item in items {
                let called = call_target(&item).map(str::to_string);
                effects.push(item);
                if let Some(called) = called
                    && seen.insert(called.clone())
                {
                    callees.inherit(&called, &mut seen, &mut effects);
                }
            }
            let effects = merged(effects).into_iter().map(Json::Object).collect();
            entry.insert("effects".into(), Json::Array(effects));
        } else {
            entry.insert("laws".into(), Json::Null);
            entry.insert("effects".into(), Json::Null);
        }
        functions.push(Json::Object(entry));
    }
    let mut out = fx_obj! { "worker" => plan.name.as_str() };
    if let Some(source) = plan.source.as_ref().filter(|s| !s.is_empty()) {
        out.insert("source".into(), Json::Object(source.clone()));
    }
    if let Some(build) = plan.build.as_ref().filter(|_| has_source) {
        out.insert("build".into(), Json::Object(build.clone()));
    }
    out.insert("functions".into(), Json::Array(functions));
    let mut warnings = callees.warnings;
    warnings.extend(unread);
    (out, warnings)
}

/// The interface `committed` with each `from` item made again from `files`,
/// the `interface.json` of the other workers. The own items, the grades and
/// each other key stay as `committed` has them: no case runs. One grade goes
/// down: an old `confirmed` of a function with a `not_seen` is `declared`, as
/// in a run. With `fixtures` (the `source` has the `setup` of a fixture) no
/// older iii wrote the file, and its cases can show a table: each grade stays.
/// Returns the interface and its warnings.
///
/// The functions that the engine hosts are not known with no run: a call to
/// a function that no file has, and that has no `from` item in `committed`,
/// is to one of them, and gets no item. None when two files have a called
/// function, or when a file has one that `committed` does not know: only the
/// run says which worker registered it. None also for a `committed` with an id
/// twice, or with the old name of `evidence`: the run writes it again.
pub fn relink(
    committed: &Obj,
    files: &IndexMap<String, Obj>,
    fixtures: bool,
) -> Option<(Obj, Vec<String>)> {
    let mut items = entries_of(committed)
        .flat_map(effects_of)
        .filter_map(Json::as_obj);
    if repeated_id(committed).is_some() || items.any(|item| item.contains_key("grade")) {
        return None;
    }
    let own: IndexMap<String, (Json, Vec<Obj>)> = entries_of(committed)
        .filter_map(|entry| {
            let id = entry.get("id")?.as_str()?;
            let mut grade = entry
                .get("grade")
                .cloned()
                .unwrap_or_else(|| "unknown".into());
            if !fixtures && grade.as_str() == Some("confirmed") && !not_seen_of(entry).is_empty() {
                grade = "declared".into();
            }
            let items = effects_of(entry)
                .iter()
                .filter_map(Json::as_obj)
                .filter(|item| is_own(item))
                .cloned()
                .collect();
            Some((id.to_string(), (grade, items)))
        })
        .collect();
    let inherited: BTreeSet<&str> = entries_of(committed)
        .flat_map(effects_of)
        .filter_map(Json::as_obj)
        .filter_map(|item| item.get("from")?.get("function")?.as_str())
        .collect();
    let (none, owners) = (BTreeSet::new(), IndexMap::new());
    let hosted: BTreeSet<String> = {
        let probe = Callees::new(&own, files, &none, &owners);
        let reachable = probe.reachable();
        let not_known: BTreeSet<&str> = entries_of(committed)
            .flat_map(effects_of)
            .filter_map(Json::as_obj)
            .filter(|item| item.get("kind").and_then(Json::as_str) == Some("unknown"))
            .filter_map(|item| Some((item.get("function")?, item.get("from")?.get("function")?)))
            .filter(|(called, from)| called == from)
            .filter_map(|(called, _)| called.as_str())
            .collect();
        let has_effects =
            |(_, entry): &(&str, &Obj)| matches!(entry.get("effects"), Some(Json::Array(_)));
        let is_of_run = |called: &str| match probe.filed.get(called).map(Vec::as_slice) {
            None => false,
            Some([one]) => not_known.contains(called) && has_effects(one),
            Some(_) => true,
        };
        if reachable.iter().any(|called| is_of_run(called)) {
            return None;
        }
        reachable
            .into_iter()
            .filter(|called| {
                !probe.filed.contains_key(called.as_str()) && !inherited.contains(called.as_str())
            })
            .collect()
    };
    let mut callees = Callees::new(&own, files, &hosted, &owners);
    let functions = committed
        .get("functions")
        .and_then(Json::as_array)
        .unwrap_or_default()
        .iter()
        .map(|entry| {
            let Json::Object(entry) = entry else {
                return entry.clone();
            };
            let id = entry.get("id").and_then(Json::as_str);
            let (Some(id), Some(Json::Array(_))) = (id, entry.get("effects")) else {
                return Json::Object(entry.clone());
            };
            let mut seen = HashSet::from([id.to_string()]);
            let mut effects = Vec::new();
            for item in own[id].1.clone() {
                let called = call_target(&item).map(str::to_string);
                effects.push(item);
                if let Some(called) = called
                    && seen.insert(called.clone())
                {
                    callees.inherit(&called, &mut seen, &mut effects);
                }
            }
            let mut entry = entry.clone();
            if let Some(grade) = entry.get_mut("grade") {
                *grade = own[id].0.clone();
            }
            let effects = merged(effects).into_iter().map(Json::Object).collect();
            entry.insert("effects".into(), Json::Array(effects));
            Json::Object(entry)
        })
        .collect();
    let mut out = committed.clone();
    out.insert("functions".into(), Json::Array(functions));
    Some((out, callees.warnings))
}

/// The grade that the engine gives the function of this entry. A tool of another language can
/// write only `earned_by`; a file of an older iii has only `grade`.
fn earned_of(entry: &Obj) -> Json {
    let of = |key: &str| serde_json::to_value(entry.get(key)).unwrap_or_default();
    let Some(by) = entry.get("earned_by").filter(|by| by.as_obj().is_some()) else {
        return entry
            .get("grade")
            .cloned()
            .unwrap_or_else(|| "unknown".into());
    };
    let by = serde_json::to_value(by)
        .ok()
        .and_then(|by| serde_json::from_value(by).ok());
    let grade = iii_fx_policy::earned_grade(
        entry
            .get("effects")
            .is_some_and(|list| list.as_array().is_some()),
        serde_json::from_value(of("grade")).ok(),
        by.as_ref(),
    );
    match serde_json::to_value(grade) {
        Ok(serde_json::Value::String(grade)) => grade.as_str().into(),
        _ => "unknown".into(),
    }
}

fn coverage_json(coverage: Option<&Coverage>) -> Json {
    let Some(coverage) = coverage else {
        return Json::Null;
    };
    let lines = |rows: &[(u32, String)]| {
        Json::Array(
            rows.iter()
                .map(|(line, code)| {
                    Json::Object(fx_obj! { "line" => *line, "code" => code.as_str() })
                })
                .collect(),
        )
    };
    let files: Obj = coverage
        .files
        .iter()
        .map(|(file, total)| {
            let entry = fx_obj! {
                "lines" => total.lines,
                "ran" => total.ran,
                "partly" => lines(&total.partly),
                "not_run" => lines(&total.not_run),
            };
            (file.clone(), Json::Object(entry))
        })
        .collect();
    Json::Object(fx_obj! { "tool" => coverage.tool.as_str(), "files" => files })
}

/// The ERRORs of the functions of the worker whose code the check could not
/// read, so that none of them is `declared` or `confirmed` with items that miss
/// what it does. A function that an ERROR names already is unknown: it gets no
/// other one.
///
/// ```text
/// no code   the scan found no registration of the function, or its handler is no
///           function that the scan finds (`other_crate::handle`)
/// no type   a line of the function did not run, and the worker states no effect
///           type, or the function has no item: nothing says what that line does
/// ```
///
/// Here a line ran when a case of the function, or the start, ran it: a line
/// that only a case of another function ran did not run. A file of the function
/// that the coverage does not have did not run. A line that only a hook of the function
/// runs is no ERROR: see [`no_observer_ran`].
fn unread_faults(runs: &Runs, listed: &Obj, errors: &[Fault]) -> Vec<Fault> {
    let (plan, run) = (&runs.plan, &runs.run);
    let Some(handlers) = &plan.handlers else {
        return vec![]; // no source: each function is unknown
    };
    let unknown_ids: Vec<String> = plan
        .unread
        .iter()
        .filter(|unread| unread.id.is_none())
        .map(|unread| format!("{}:{}", unread.file, unread.line))
        .collect();
    // How many functions reach each span: a line of the function's own code names
    // the function better than a line of a helper that many functions share.
    let mut owners: HashMap<&(String, usize, usize), usize> = HashMap::new();
    for span in handlers.values().flatten() {
        *owners.entry(span).or_default() += 1;
    }
    let mut out = Vec::new();
    for function_id in run.catalog.keys() {
        if !errors_of(errors, function_id).is_empty() {
            continue;
        }
        let lines = handlers
            .get(function_id)
            .map(Vec::as_slice)
            .unwrap_or_default();
        let unread = plan
            .unread
            .iter()
            .find(|unread| unread.id.as_deref() == Some(function_id.as_str()));
        let text = if let Some(unread) = unread {
            format!(
                "{function_id}: {}:{}: the check cannot read its code: {}",
                unread.file, unread.line, unread.why
            )
        } else if lines.is_empty() {
            let renamed = plan.inferred.iter().find(|d| {
                !run.catalog.contains_key(&d.id)
                    && function_id.strip_prefix(d.id.as_str()).is_some_and(|rest| {
                        !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit())
                    })
            });
            let mut text = format!(
                "{function_id}: the check found no registration of it in the code that the scan reads"
            );
            if let Some(d) = renamed {
                text += &format!(
                    ": a build tool renamed the function of `fn` at {}:{}",
                    d.file, d.line
                );
            } else if !unknown_ids.is_empty() {
                text += &format!(
                    " (the scan cannot read the id at {})",
                    some_of(&unknown_ids)
                );
            }
            text
        } else {
            let untyped = plan.types.is_empty();
            // An item of its own: not an observer, nor an item of another function, nor a
            // call that the run gave to it only by the caller id: it says nothing of the
            // lines that did not run.
            let copied = run.functions.get(function_id).map(|f| &f.copied);
            let by_copy = |item: &Obj| {
                kind_of(item) == Some("call")
                    && item.get("at").is_none_or(|at| *at == Json::Null)
                    && item
                        .get("function")
                        .and_then(Json::as_str)
                        .is_some_and(|called| {
                            let called = Thing::Call(called.to_string());
                            copied.is_some_and(|c| c.contains(&called))
                        })
            };
            let no_item = listed
                .get(function_id)
                .and_then(Json::as_obj)
                .is_none_or(|entry| {
                    let proof: Vec<Json> = effects_of(entry)
                        .iter()
                        .filter(|item| !item.as_obj().is_some_and(by_copy))
                        .cloned()
                        .collect();
                    let mut entry = entry.clone();
                    entry.insert("effects".into(), Json::Array(proof));
                    !says_something(&entry)
                });
            if !untyped && !no_item {
                continue; // its types say what its code does (see Limits)
            }
            // The case of another function can show the lines of a private one.
            let shown = run.shown.get(function_id);
            // A function can be in the run only for the calls of its handler.
            let called = shown.is_some()
                || run
                    .functions
                    .get(function_id)
                    .is_some_and(|f| f.cases + f.left_out > 0);
            let known = runs.known(function_id, true);
            let lines = without_hooks(plan, function_id, lines);
            let first = first_unrun(&lines, known.coverage.as_deref(), &known.not_its, &owners);
            let why = match (called, run.coverage.is_some(), first) {
                (true, true, None) => continue, // its cases ran each line: the run saw it all
                (_, false, _) => "the run measured no coverage of it".to_string(),
                (true, true, Some(first)) => first,
                (false, true, Some(first)) => format!("no case calls it ({first})"),
                (false, true, None) => "no case calls it".to_string(),
            };
            let reason = if untyped {
                "the worker states no effect type"
            } else {
                "the check found no effect in its code"
            };
            format!("{function_id}: {why}, and {reason}: the check cannot read what its code does")
        };
        out.push(Fault::of(text, std::slice::from_ref(function_id)));
    }
    out
}

/// (file, first, last)
type Span = (String, usize, usize);

/// The first line of a hook of the function that did not run. A call of the function does not run
/// it, but for an observer.
fn no_observer_ran(
    plan: &Plan,
    function_id: &str,
    coverage: Option<&Coverage>,
    not_its: &Open,
) -> Option<String> {
    let hooks: Vec<Span> = plan.hooks.get(function_id)?.all().cloned().collect();
    let first = first_unrun(&hooks, coverage, not_its, &HashMap::new())?;
    Some(format!(
        "{first}: it is code of a hook, for an observer of the function. Add a run with `observe`"
    ))
}

/// Where the function did not run, as `src/a.rs:7 did not run` or `src/lazy.rs
/// is not in the coverage`: the first such line of the span that the fewest
/// functions reach (then by file and line). A line did not run when the
/// coverage says so, or when it ran only for others (see [`super::shared`]). A line that
/// ran in part ran, but for one with a call that did not run.
fn first_unrun(
    lines: &[(String, usize, usize)],
    coverage: Option<&Coverage>,
    not_its: &Open,
    owners: &HashMap<&(String, usize, usize), usize>,
) -> Option<String> {
    let coverage = coverage?;
    let mut spans: Vec<&(String, usize, usize)> = lines.iter().collect();
    spans.sort_by_key(|span| (owners.get(span).copied().unwrap_or_default(), *span));
    spans.into_iter().find_map(|(file, first, last)| {
        if let Some(why) = not_measured(file, coverage) {
            return Some(why);
        }
        let total = coverage.files.get(file)?;
        let in_span = |n: &u32| (*first..=*last).contains(&(*n as usize));
        let other_cases = not_its.get(file);
        let not_run = total.not_run.iter().map(|(n, _)| *n);
        let not_run = not_run.chain(other_cases.into_iter().flat_map(BTreeMap::keys).copied());
        not_run.filter(in_span).min().map(|n| {
            if let Some((_, text)) = not_called(total, file, n as usize, n as usize).pop() {
                return text;
            }
            let calls = other_cases.and_then(|lines| lines.get(&n)?.as_ref()?.first());
            let what = match calls {
                Some(column) => call_at(file, n, *column),
                None => format!("{file}:{n}"),
            };
            // The coverage says that it ran: in the case of another function, or with a fault.
            let of = match total.not_run.iter().any(|(line, _)| *line == n) {
                true => "",
                false => " in a case that counts for this function",
            };
            format!("{what} did not run{of}")
        })
    })
}

/// The numbers of `12-14,20`.
pub(super) fn numbers_of(spans: &str) -> BTreeSet<u32> {
    let mut out = BTreeSet::new();
    for part in spans.split(',').map(str::trim).filter(|p| !p.is_empty()) {
        let (first, last) = part.split_once('-').unwrap_or((part, part));
        if let (Ok(first), Ok(last)) = (first.parse::<u32>(), last.parse::<u32>()) {
            out.extend(first..=last);
        }
    }
    out
}

/// At most five texts, joined: `a, b, c, d, e and 2 more`.
pub(super) fn some_of(texts: &[String]) -> String {
    let shown = texts.iter().take(5).cloned().collect::<Vec<_>>().join(", ");
    match texts.len().saturating_sub(5) {
        0 => shown,
        more => format!("{shown} and {more} more"),
    }
}

/// The list of the worker: what each function does, from its types and from what
/// the test saw in the runs of its cases. Returns the list, the errors (each with the functions that it
/// makes `unknown` in the interface) and the warnings.
///
/// An effect is `seen` (the test saw it), `ran` (its line ran, and the test
/// cannot see it or did not) or `in code` (its line did not run: it counts).
/// An effect whose key has no value has no place to compare with (see
/// [`resolved`]): it is `in code`, also when its line ran, with a warning.
/// A connection or a write that the test saw with no type is an error. A call
/// needs no type: the function gets what the called function does (`by`). An
/// observer reads the event of its source (see [`reads_of`]). A function is
/// `confirmed` when the cases ran each line of it, each of its own effects has a
/// place, and the check can see what each of its own types says (see
/// [`not_seen`]): on a test database, a case showed each table effect, and the
/// database told of each step (see [`super::databases`]). Else it is `declared`;
/// `laws` are stated by the author; see [`super::laws`] for their tests. A function whose
/// code the check could not read has an error (see [`unread_faults`]).
pub fn build_list(runs: &Runs) -> (Obj, Vec<Fault>, Vec<String>) {
    let (plan, run) = (&runs.plan, &runs.run);
    let types = &plan.types;
    let mut errors = Vec::new();
    let mut warnings = run.refused_warnings.clone();
    let mut out = Obj::new();
    let mut note = NOTE.to_string();

    let in_source: BTreeSet<&String> = types
        .iter()
        .flat_map(|t| &t.functions)
        .chain(plan.sites.iter().flat_map(|s| &s.functions))
        .chain(plan.observing.iter().flat_map(|o| &o.functions))
        .collect();
    let mut names: Vec<String> = vec![START.to_string()];
    names.extend(run.functions.keys().cloned());
    names.extend(
        in_source
            .into_iter()
            .filter(|f| !run.functions.contains_key(*f) && f.as_str() != START)
            .cloned(),
    );
    for (functions, text) in &run.faults.errors {
        errors.push(Fault::of(text.clone(), functions));
    }
    let empty = super::run::Function::default();
    for function_id in &names {
        let is_start = function_id == START;
        let function = run.functions.get(function_id);
        let (seen, ran, more) = if is_start {
            (&run.start.seen, &run.start.ran, &run.start.unexplained)
        } else {
            let data = function.unwrap_or(&empty);
            (&data.seen, &data.ran, &data.unexplained)
        };
        let own = own_types(types, function_id);
        let private = is_private(&run.catalog, function_id);
        let Known {
            not_clear,
            coverage,
            added,
            not_its,
        } = runs.known(function_id, false);
        let as_written = runs.written.as_ref();
        let as_written = as_written.map(|written| written.things_of(function_id));
        let as_written = as_written.unwrap_or_default();
        let sights: HashMap<usize, _> = own
            .iter()
            .map(|&t| (t, runs.sight(function_id, t, private, &added)))
            .collect();
        let mut effects: Vec<Json> = Vec::new();
        let has_place = |t: usize| types[t].effect.as_ref().is_some_and(resolved);
        for item in own.iter().flat_map(|t| &sights[t].items) {
            let (found, evidence) = (item.found, item.evidence);
            let mut effect = named(found, &plan.name);
            effect.insert("type".into(), found.text.as_str().into());
            effect.insert("at".into(), found.place().into());
            effect.insert("evidence".into(), evidence.into());
            let made = item.made.iter().map(|thing| runs.hidden.thing(thing));
            let made = made.filter_map(|thing| match thing {
                Thing::Folder { path } => Some(Json::from(path)),
                _ => None,
            });
            let made: Vec<Json> = made.collect();
            if !made.is_empty() {
                effect.insert("made".into(), Json::Array(made));
            }
            effects.push(Json::Object(effect));
            let is_seen = || {
                let mut things = as_written.iter();
                things.any(|thing| covers(found.effect.as_ref(), thing))
            };
            if evidence == "ran" && found.effect.as_ref().is_some_and(visible) && !is_seen() {
                let text = format!(
                    "{function_id}: {}, {}: its line ran, the test did not see it",
                    found.text,
                    found.place()
                );
                warnings.push(in_run(text, item.run));
            }
        }

        let databases = function.map_or(&run.start.databases, |data| &data.databases);
        for (thing, by) in seen {
            let Thing::External { host, port, .. } = thing else {
                continue;
            };
            let has_method = |t: &usize| types[*t].effect.as_ref().is_some_and(has_method);
            if !databases.has_service(host, *port) || !by.iter().all(has_method) {
                continue;
            }
            warnings.extend(by.iter().map(|t| {
                format!(
                    "{function_id}: {}, {}: the check saw the connection to {host}:{port}, not \
                     the method",
                    types[*t].text,
                    types[*t].place()
                )
            }));
        }

        let mut known = calls_of(function_id, types, &plan.sites);
        let seen_calls: Vec<&String> = seen
            .keys()
            .chain(as_written.iter().copied())
            .filter_map(|thing| match thing {
                Thing::Call(called) => Some(called),
                _ => None,
            })
            .collect();
        // A worker can use a text of a payload as a name. The list has no large one, and none with
        // a value of a case.
        let has_value = |called: &str| runs.hidden.id(called) != called;
        let is_name = |called: &str| called.len() <= SHOWN && !has_value(called);
        let mut other_name = None;
        for called in &seen_calls {
            // The engine saw it, the scan did not.
            let id = is_name(called).then(|| (*called).clone());
            other_name = other_name.or(id.is_none().then_some(*called));
            known.entry(id).or_insert((None, None));
        }
        // Nobody had these: the scan says of the others where the call is.
        let written = runs.written.iter().flat_map(|written| &written.run.absent);
        let absent: BTreeSet<&String> = run
            .absent
            .iter()
            .chain(written)
            .filter(|absent| absent.function == *function_id)
            .map(|absent| &absent.call.function_id)
            .filter(|called| !known.contains_key(&Some((*called).clone())))
            .collect();
        for called in &absent {
            let id = is_name(called).then(|| (*called).clone());
            other_name = other_name.or(id.is_none().then_some(*called));
            known.entry(id).or_insert((None, None));
        }
        for (called, (at, typed)) in &known {
            let Some(called) = called else {
                effects.push(Json::Object(fx_obj! {
                    "kind" => "unknown", "function" => "an id not known", "type" => Json::Null,
                    "at" => at.clone(), "evidence" => "in code",
                }));
                let left_out = |file: &String| at.as_deref() == Some(format!("{file}:1").as_str());
                if plan.left_out.iter().any(left_out) {
                    continue; // the warning of the plan names the file
                }
                if let (None, Some(name)) = (at, other_name) {
                    let why = match has_value(name) {
                        true => "a name with a value of a case".to_string(),
                        false => format!("a name of more than {SHOWN} bytes"),
                    };
                    let name = runs.hidden.id(name);
                    let name = shown(&name);
                    warnings.push(format!(
                        "{function_id} calls `{name}`: {why} is an id not known."
                    ));
                    continue;
                }
                let more = match typed {
                    Some(typed) => format!(
                        "{} says one id, and a part of the request can give another one: write `function_id` after it.",
                        types[*typed].text
                    ),
                    None => "A Call type can say it.".to_string(),
                };
                warnings.push(format!(
                    "{}: a call with an id not known: the test cannot tell what it does. {more}",
                    at.as_deref().unwrap_or("None")
                ));
                continue;
            };
            let typed_ran = typed.is_some_and(|t| ran.contains(&t));
            // The engine records no call to its own functions. A worker reads its configuration
            // with one of them when it starts: the line ran, and nothing shows the call.
            let at_start = is_start && {
                let (file, line) = at
                    .as_deref()
                    .unwrap_or("")
                    .rsplit_once(':')
                    .unwrap_or(("", ""));
                let line: u32 = line.parse().unwrap_or(0);
                run.start
                    .lines
                    .as_ref()
                    .and_then(|lines| lines.get(file))
                    .is_some_and(|lines| lines.contains(&line))
            };
            let evidence = if seen_calls.contains(&called) || absent.contains(called) {
                "seen"
            } else if typed_ran || at_start {
                "ran"
            } else {
                "in code"
            };
            let typed: Option<&Found> = typed.map(|t| &types[t]);
            if evidence == "ran"
                && typed_ran
                && let Some(typed) = typed
            {
                warnings.push(format!(
                    "{function_id}: {}, {}: its line ran, the test did not see it",
                    typed.text,
                    at.as_deref().unwrap_or("None")
                ));
            }
            effects.push(Json::Object(fx_obj! {
                "kind" => "call", "function" => called.as_str(),
                "type" => typed.map(|t| t.text.as_str()), "at" => at.clone(), "evidence" => evidence,
            }));
            for mut effect in does(called, &plan.project) {
                effect.insert("by".into(), called.as_str().into());
                effects.push(Json::Object(effect));
            }
        }

        let unexplained = seen.iter().filter(|(_, by)| by.is_empty());
        let unexplained = unexplained.map(|(thing, _)| thing).chain(more);
        let unexplained = unexplained.filter(|thing| !matches!(thing, Thing::Call(_)));
        // The order is the one of the names that the reader sees.
        let unexplained = unexplained.map(|thing| (runs.hidden.thing(thing), thing));
        let mut unexplained: Vec<(Thing, &Thing)> = unexplained.collect();
        unexplained.sort_by_cached_key(|(shown, _)| shown.repr());
        unexplained.dedup_by(|(one, _), (other, _)| one == other);
        for (thing, seen) in &unexplained {
            let mut item = match thing {
                Thing::External {
                    protocol,
                    host,
                    port,
                } => fx_obj! {
                    "kind" => "connection", "protocol" => protocol.as_str(), "host" => host.as_str(), "port" => *port,
                },
                Thing::Http { host, port, method } => fx_obj! {
                    "kind" => "connection", "protocol" => "http", "host" => host.as_str(), "port" => *port,
                    "method" => method.as_str(),
                },
                Thing::Table {
                    access,
                    table,
                    host,
                    port,
                } => fx_obj! {
                    "kind" => access.as_str(), "table" => table.as_str(), "host" => host.as_str(),
                    "port" => *port,
                },
                Thing::File { access, path } => {
                    fx_obj! { "kind" => access.as_str(), "file" => path.as_str() }
                }
                Thing::Folder { path } => fx_obj! { "kind" => "write", "file" => path.as_str() },
                Thing::Call(_) => continue,
            };
            item.insert("type".into(), Json::Null);
            item.insert("evidence".into(), "seen".into());
            item.insert("error".into(), "no type on a line that ran".into());
            effects.push(Json::Object(item));
            let of_command = is_start
                && matches!(thing, Thing::File { path, .. } | Thing::Folder { path }
                    if path.contains("/.npm/_logs/") || path.starts_with("/tmp/tsx-"));
            let of_fault = matches!(thing, Thing::External { protocol, .. } if protocol == TRIED);
            let left = match thing {
                Thing::File { access, path } if access == "delete" => {
                    run.faults.left.get(path).map(|case| (case, path))
                }
                _ => None,
            };
            let hint = match left {
                Some((case, path)) => format!(
                    ". The case {case} left this file after an operation that the check made fail. \
                     To delete it, write in the next case: \
                     \"before\": [{{ \"delete\": {{ \"path\": \"{path}\" }} }}]"
                ),
                None if of_command => NOT_THROUGH_NPM.into(),
                None if of_fault => FAILED_CONNECTION.into(),
                None => String::new(),
            };
            let outside = outside_coverage(plan, function_id, coverage.as_deref(), seen);
            let text = format!(
                "{function_id}: {}: seen, no type on a line that ran{hint}{outside}",
                thing.text()
            );
            let text = in_run(text, runs.untyped_in(function_id, seen));
            errors.push(Fault::of(text, std::slice::from_ref(function_id)));
        }

        // The observers that this function makes: what each one reads.
        for o in &plan.observing {
            let owners_has = if o.functions.is_empty() {
                is_start
            } else {
                o.functions.contains(function_id)
            };
            if !owners_has {
                continue;
            }
            let evidence = match (is_start, run.start.lines.as_ref()) {
                (true, Some(lines)) => {
                    let line = u32::try_from(o.line).unwrap_or(u32::MAX);
                    if lines.get(&o.file).is_some_and(|l| l.contains(&line)) {
                        "ran"
                    } else {
                        "in code"
                    }
                }
                _ => "ran",
            };
            let mut effect = fx_obj! {
                "kind" => "observe", "function" => o.source.as_str(),
                "private" => plan.private.contains(&o.source), "target" => o.target.as_str(),
            };
            if !o.args.is_empty() {
                effect.insert("args".into(), o.args.as_str().into());
            }
            effect.insert("type".into(), Json::Null);
            effect.insert("at".into(), format!("{}:{}", o.file, o.line).into());
            effect.insert("evidence".into(), evidence.into());
            effects.push(Json::Object(effect));
            for mut read in reads_of(&o.source, &plan.project) {
                read.insert("observing".into(), o.source.as_str().into());
                effects.push(Json::Object(read));
            }
        }

        // A function can be in the run only for the calls of its handler.
        let tried = function.filter(|f| f.cases > 0);
        let mut entry = Obj::new();
        if is_start {
            entry.insert("effects".into(), Json::Array(effects));
        } else if let Some(handlers) = &plan.handlers {
            // `confirmed` needs a case of the function, also of a private one.
            let needs_case =
                tried.is_none() && private && sights.values().any(|sight| sight.on_database);
            let needs_answer = tried.is_none() && function.is_some_and(|f| f.left_out > 0);
            let lines = handlers
                .get(function_id)
                .map(Vec::as_slice)
                .unwrap_or_default();
            let coverage = coverage.as_deref();
            let files: BTreeSet<&str> = lines.iter().map(|(file, ..)| file.as_str()).collect();
            let not_measured = coverage
                .filter(|_| tried.is_some())
                .into_iter()
                .flat_map(|coverage| files.iter().filter_map(|file| not_measured(file, coverage)))
                .map(|why| format!("{why}: the check does not know which of its lines ran"));
            let shared = tried.map(|_| runs.why_not_its(function_id, &not_its));
            let shared = shared.unwrap_or_default();
            // A line that looks as if it ran: the name of what did not.
            let not_called: BTreeSet<(&String, u32, String)> = coverage
                .filter(|_| tried.is_some())
                .into_iter()
                .flat_map(|coverage| {
                    lines.iter().flat_map(|(file, first, last)| {
                        let total = coverage.files.get(file);
                        let calls = total.map(|total| not_called(total, file, *first, *last));
                        let calls = calls.into_iter().flatten();
                        calls.map(move |(line, text)| (file, line, text))
                    })
                })
                .collect();
            let more = not_called.len().saturating_sub(MOST_LINES);
            let more =
                (more > 0).then(|| format!("more lines with a call that did not run: {more}"));
            // What a function calls is in its chain.
            let called = does_call(std::slice::from_ref(function_id), &plan.project);
            let is_its = |f: &String| f == function_id || called.contains(f);
            let has = |functions: &[String]| functions.iter().any(is_its);
            let of_tasks = coverage
                .filter(|_| tried.is_some())
                .map(|coverage| given_to_tasks(plan, function_id, has, coverage));
            // What the types of the function say, and the check did not see: each text once.
            let blind: IndexSet<String> = own
                .iter()
                .flat_map(|t| sights[t].blind.iter().cloned())
                .chain(needs_case.then(|| NEEDS_CASE.to_string()))
                .chain(needs_answer.then(|| NEEDS_ANSWER.to_string()))
                .chain(plan.limits.iter().cloned())
                .chain(
                    plan.limits_of
                        .get(function_id)
                        .into_iter()
                        .flatten()
                        .cloned(),
                )
                .chain(runs.not_told(function_id))
                .chain(not_clear)
                .chain(runs.not_shown(function_id))
                .chain(runs.not_of_loop(function_id))
                .chain(not_measured)
                .chain(no_observer_ran(plan, function_id, coverage, &not_its))
                .chain(runs.helpers.not_read(function_id))
                .chain(
                    not_called
                        .into_iter()
                        .map(|(.., text)| text)
                        .take(MOST_LINES),
                )
                .chain(more)
                .chain(
                    coverage
                        .filter(|_| tried.is_some())
                        .into_iter()
                        .flat_map(|coverage| can_skip(plan, lines, coverage)),
                )
                .chain(added.why_not.iter().cloned())
                .chain(of_tasks.into_iter().flatten())
                .chain(shared)
                .collect();
            // Confirmed: the test called the function, it knows its lines, each one ran, and
            // it saw what the function does. An effect with no place is not one that the run can
            // confirm. What a called function does not show lowers the chain in the engine, not
            // the grade here.
            let whole = own.iter().all(|&t| has_place(t))
                && tried.is_some()
                && coverage.is_some()
                && !lines.is_empty()
                && not_reached(lines, coverage).is_empty()
                && blind.is_empty();
            entry.insert(
                "grade".into(),
                if whole { "confirmed" } else { "declared" }.into(),
            );
            if !blind.is_empty() {
                note = [NOTE, NOT_SEEN_NOTE].concat();
                let blind = blind.into_iter().map(Json::from).collect();
                entry.insert("not_seen".into(), Json::Array(blind));
            }
            let laws = plan.laws.get(function_id).cloned().unwrap_or_default();
            entry.insert(
                "laws".into(),
                Json::Array(laws.into_iter().map(Json::from).collect()),
            );
            let throws = throws_of(runs, function_id);
            if !throws.is_empty() {
                entry.insert("throws".into(), Json::Array(throws));
            }
            entry.insert("effects".into(), Json::Array(effects));
        } else {
            // No source: the test reads no type and no law.
            entry.insert("grade".into(), "unknown".into());
            entry.insert("laws".into(), Json::Null);
            entry.insert("effects".into(), Json::Array(effects));
        }
        if let Some(data) = function.filter(|f| f.cases + f.left_out > 0) {
            entry.insert("cases".into(), (data.cases + data.left_out).into());
            entry.insert("stopped".into(), data.stopped.into());
            if !data.lines.is_empty() {
                let lines: Obj = data
                    .lines
                    .iter()
                    .map(|(file, spans)| (file.clone(), spans.as_str().into()))
                    .collect();
                entry.insert("lines".into(), lines.into());
            }
            if let Some(mocks) = runs.mocks_of(function_id) {
                let new_lines: Obj = mocks
                    .new_lines
                    .iter()
                    .map(|(file, numbers)| (file.clone(), spans(numbers).into()))
                    .collect();
                entry.insert(
                    "mocks".into(),
                    fx_obj! { "given" => mocks.given, "used" => mocks.used, "new_lines" => new_lines }.into(),
                );
            }
            if !added.lines.is_empty() {
                let only_with = added.lines.iter().map(|((case, file), lines)| {
                    fx_obj! { "case" => case.as_str(), "file" => file.as_str(), "lines" => spans(lines) }
                        .into()
                });
                entry.insert("with_faults".into(), Json::Array(only_with.collect()));
            }
            warnings.extend(data.warnings.iter().cloned());
        }
        // Also of a function that no case calls: the case of another one can run a part of it.
        let handlers = plan.handlers.as_ref().filter(|_| !is_start);
        let handler = handlers.and_then(|h| h.get(function_id));
        let handler = handler.map(Vec::as_slice).unwrap_or_default();
        let missing = lines_not_reached(handler, coverage.as_deref());
        // The ones that a case ran: the reasons say why they do not count.
        let not_counted = missing.iter().filter_map(|(file, numbers)| {
            let ran: BTreeSet<u32> = numbers & runs.in_cases.get(file)?;
            (!ran.is_empty()).then(|| (file.clone(), spans(&ran).into()))
        });
        let not_counted: Obj = not_counted.collect();
        if !missing.is_empty() {
            let missing = missing.iter();
            let missing: Obj = missing
                .map(|(file, numbers)| (file.clone(), spans(numbers).into()))
                .collect();
            entry.insert("not_reached".into(), missing.into());
        }
        if !not_counted.is_empty() {
            entry.insert("not_counted".into(), not_counted.into());
        }
        out.insert(function_id.clone(), Json::Object(entry));
    }

    for (t, found) in types.iter().enumerate() {
        let effect = found.effect.as_ref();
        let unset = effect.and_then(unset_key).map(|key| {
            let why = "no value in the compose file or in the test, and the type has no default";
            (key, why)
        });
        let no_place = unset.or_else(|| {
            let is_path =
                effect.is_some_and(|e| e.contains_key("file") || e.contains_key("folder"));
            let why = if is_path {
                "no path, only the URL of a server or of a database in memory"
            } else {
                "no network address, only the URL of a file"
            };
            effect.and_then(no_place_key).map(|key| (key, why))
        });
        if let Some(((what, key), why)) = no_place {
            let what = if what == "env" {
                "env"
            } else {
                "configuration key"
            };
            let text = format!(
                "{}: {}: the {what} {key} has {why}: the test does not know its place",
                found.place(),
                found.text,
            );
            warnings.push(runs.no_place(t, text));
        }
    }
    // Also for a function that the list does not have.
    for (function_id, tables) in &run.untyped_tables {
        if tables.is_empty() {
            continue;
        }
        let tables: Vec<&str> = tables.iter().map(String::as_str).collect();
        warnings.push(format!(
            "{function_id}: it ran in a case with the {}, and has no type for it. The check does not know which function of the case used the table. When it was {function_id}, add the type: without it, interface.json does not show the table on this function.",
            tables.join(", the ")
        ));
    }
    for (t, found) in types.iter().enumerate() {
        if found.effect.is_some() {
            continue;
        }
        let text = format!(
            "{}: {}: the test cannot read it: {}",
            found.place(),
            found.text,
            found.why
        );
        errors.push(Fault::of(in_run(text, runs.run_of(t)), &found.functions));
    }
    // A Call type on a call to the engine must say the same function.
    for site in &plan.sites {
        let typed: Vec<&Found> = types
            .iter()
            .filter(|t| {
                t.file == site.file
                    && t.lines.0 <= site.line
                    && site.line <= t.lines.1
                    && t.effect
                        .as_ref()
                        .is_some_and(|e| kind_of(e) == Some("call"))
            })
            .collect();
        let function_of = |t: &Found| t.effect.as_ref().and_then(|e| e.get("function")).cloned();
        if let (Some(first), Some(target)) = (typed.first(), &site.target)
            && typed
                .iter()
                .all(|t| function_of(t).as_ref().and_then(Json::as_str) != Some(target.as_str()))
        {
            let text = format!(
                "{}:{}: the type says {}, the call is to {target}",
                site.file,
                site.line,
                function_of(first).map_or_else(|| "None".into(), |f| super::json::py_str(&f))
            );
            errors.push(Fault::of(text, &site.functions));
        }
    }

    if let Some(written) = &runs.written {
        // What its cases showed. That a line did not run there says nothing.
        let (_, more, _) = build_list(written);
        let more = more.into_iter().filter(|fault| !errors.contains(fault));
        let more: Vec<Fault> = more.collect();
        errors.extend(more);
        let functions = written.run.functions.values();
        let more = functions.flat_map(|function| &function.warnings);
        warnings.extend(more.cloned());
        unique(&mut warnings);
    }
    if !runs.is_written() {
        let unread = unread_faults(runs, &out, &errors);
        errors.extend(unread);
    }

    let list = fx_obj! {
        "worker" => plan.name.as_str(),
        "note" => note,
        "functions" => out,
        "coverage" => coverage_json(run.coverage.as_ref()),
    };
    (list, errors, warnings)
}

#[cfg(test)]
mod tests {
    use super::super::shared::{Shown, Use};
    use super::super::testing::obj;
    use super::*;

    /// The list of a check with one run.
    fn build_list(plan: &Plan, run: &RunResult) -> (Obj, Vec<Fault>, Vec<String>) {
        super::build_list(&Runs::of_one(plan.clone(), run.clone()))
    }

    #[test]
    fn a_file_with_an_id_twice_is_not_relinked() {
        let file = obj(r#"{"worker": "a", "functions": [
            {"id": "a::f", "effects": []}, {"id": "a::f", "effects": []}]}"#);
        assert!(relink(&file, &IndexMap::new(), false).is_none());
    }

    fn text(effects: &[Obj]) -> Vec<String> {
        effects
            .iter()
            .map(|e| super::super::json::dumps(&Json::Object(e.clone())))
            .collect()
    }

    #[test]
    fn merged_keeps_the_strongest_evidence_in_the_first_place() {
        let effects = vec![
            obj(r#"{"kind": "write", "name": "s:E", "evidence": "in code"}"#),
            obj(r#"{"kind": "read", "name": "s:E", "evidence": "ran"}"#),
            obj(r#"{"kind": "write", "name": "s:E", "evidence": "seen"}"#),
            obj(r#"{"kind": "write", "name": "s:E", "evidence": "ran"}"#),
            obj(r#"{"kind": "call", "function": "a::b", "by": "x::y"}"#),
            obj(r#"{"function": "a::b", "kind": "call", "by": "x::y"}"#),
        ];
        assert_eq!(
            text(&merged(effects)),
            vec![
                r#"{"kind": "write", "name": "s:E", "evidence": "seen"}"#,
                r#"{"kind": "read", "name": "s:E", "evidence": "ran"}"#,
                r#"{"kind": "call", "function": "a::b", "by": "x::y"}"#,
            ]
        );
    }

    #[test]
    fn merged_compares_the_place_in_any_order() {
        let effects = vec![
            obj(r#"{"kind": "write", "place": {"folder": "a", "config": "k"}, "evidence": "ran"}"#),
            obj(
                r#"{"kind": "write", "place": {"config": "k", "folder": "a"}, "evidence": "seen"}"#,
            ),
            obj(
                r#"{"kind": "write", "place": {"folder": "b", "config": "k"}, "evidence": "seen"}"#,
            ),
        ];
        let out = merged(effects);
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].get("evidence"), Some(&Json::from("seen")));
    }

    #[test]
    fn filed_puts_the_place_apart() {
        let effect = obj(
            r#"{"kind": "write", "folder": "data/state", "config": "adapter.config.file_path",
                "default": "data/state", "name": "state:Entry", "type": "Write<Entry>", "at": "src/a.rs:1", "evidence": "seen"}"#,
        );
        assert_eq!(
            super::super::json::dumps(&Json::Object(filed(&effect))),
            r#"{"kind": "write", "name": "state:Entry", "place": {"folder": "data/state", "config": "adapter.config.file_path", "default": "data/state"}, "evidence": "seen"}"#
        );
        let by = obj(r#"{"function": "a::b", "kind": "unknown", "by": "a::b"}"#);
        assert_eq!(
            super::super::json::dumps(&Json::Object(filed(&by))),
            r#"{"kind": "unknown", "function": "a::b", "by": "a::b"}"#
        );
    }

    #[test]
    fn not_reached_has_the_lines_of_the_handler_that_did_not_run() {
        use iii_fx_coverage::{FileTotal, Tool};
        let total = FileTotal {
            lines: 10,
            ran: 6,
            partly: vec![],
            not_run: vec![
                (3, "a".into()),
                (4, "b".into()),
                (9, "c".into()),
                (20, "d".into()),
            ],
            ..FileTotal::default()
        };
        let coverage = Coverage {
            tool: Tool::V8,
            files: [("w.ts".to_string(), total)].into(),
        };
        let handler = vec![("w.ts".to_string(), 1, 10), ("x.ts".to_string(), 1, 5)];
        let missing = not_reached(&handler, Some(&coverage));
        assert_eq!(
            missing.into_iter().collect::<Vec<_>>(),
            vec![("w.ts".to_string(), "3-4,9".to_string())]
        );
        assert!(not_reached(&handler, None).is_empty());
    }

    // ---- interface.json in its written format

    /// Worker `a`: `a::f` writes and calls `b::g`; `a::h` calls `a::f`, an
    /// engine function, a function with no file, one with no effects, and one
    /// of a file in the old format (`by` items, `grade` for `evidence`).
    fn plan_and_list() -> (Plan, Obj, IndexMap<String, Json>) {
        let mut plan = Plan {
            name: "a".into(),
            handlers: Some(Default::default()),
            source: Some(obj(r#"{"src/a.rs": "sha256:1"}"#)),
            build: Some(Obj::new()),
            ..Plan::default()
        };
        plan.files.insert(
            "b".into(),
            obj(r#"{"worker": "b", "functions": [
                {"id": "b::g", "grade": "declared", "effects": [
                    {"kind": "read", "name": "b:R", "evidence": "in code"},
                    {"kind": "call", "function": "b::k", "evidence": "seen"},
                    {"kind": "write", "name": "b:K", "from": {"function": "b::k", "grade": "confirmed"}}]},
                {"id": "b::k", "grade": "confirmed", "effects": [
                    {"kind": "write", "name": "b:K", "evidence": "seen"},
                    {"kind": "call", "function": "b::g", "evidence": "seen"},
                    {"kind": "call", "function": "a::f", "evidence": "ran"}]}]}"#),
        );
        plan.files.insert(
            "d".into(),
            obj(r#"{"worker": "d", "functions": [{"id": "d::null", "grade": "unknown", "effects": null}]}"#),
        );
        plan.files.insert(
            "o".into(),
            obj(
                r#"{"worker": "o", "functions": [{"id": "o::p", "grade": "declared", "effects": [
                {"kind": "write", "name": "o:P", "grade": "seen"},
                {"kind": "call", "function": "q::r", "grade": "seen"},
                {"kind": "write", "name": "q:R", "by": "q::r"}]}]}"#,
            ),
        );
        let list = obj(r#"{"worker": "a", "functions": {
            "a::f": {"grade": "confirmed", "laws": [], "effects": [
                {"kind": "write", "name": "a:E", "file": "/work/e", "type": "Write<E>", "at": "a.rs:1", "evidence": "seen"},
                {"kind": "call", "function": "b::g", "type": null, "at": "a.rs:2", "evidence": "seen"},
                {"kind": "read", "name": "b:R", "by": "b::g"},
                {"kind": "write", "file": "/work/x.log", "type": null, "evidence": "seen", "error": "no type on a line that ran"}]},
            "a::h": {"grade": "declared", "laws": ["idempotent"], "effects": [
                {"kind": "call", "function": "a::f", "evidence": "seen"},
                {"kind": "call", "function": "engine::x", "evidence": "in code"},
                {"kind": "call", "function": "c::none", "evidence": "in code"},
                {"kind": "call", "function": "d::null", "evidence": "in code"},
                {"kind": "call", "function": "o::p", "evidence": "ran"}]}}}"#);
        let catalog = ["a::h", "a::f"]
            .into_iter()
            .map(|id| (id.to_string(), Json::Object(obj(r#"{"description": "d"}"#))))
            .collect();
        (plan, list, catalog)
    }

    fn effects_of_entry(interface: &Obj, id: &str) -> Vec<String> {
        let entry = entries_of(interface)
            .find(|e| e.get("id").and_then(Json::as_str) == Some(id))
            .expect("an entry");
        let items: Vec<Obj> = effects_of(entry)
            .iter()
            .filter_map(Json::as_obj)
            .cloned()
            .collect();
        text(&items)
    }

    #[test]
    fn interface_marks_a_private_function_and_keeps_its_effects() {
        let (plan, list, mut catalog) = plan_and_list();
        let hosted = BTreeSet::from(["engine::x".to_string()]);
        let entry = |interface: &Obj, id| {
            entries_of(interface)
                .find(|e| e.get("id").and_then(Json::as_str) == Some(id))
                .unwrap()
                .clone()
        };
        let (public, _) = interface_of(&plan, &list, &catalog, &[], &hosted, &IndexMap::new());
        let public = entry(&public, "a::f");
        assert!(!public.contains_key("private"));
        catalog.insert("a::f".into(), Json::Object(obj(r#"{"private":true}"#)));
        let (private, _) = interface_of(&plan, &list, &catalog, &[], &hosted, &IndexMap::new());
        let private = entry(&private, "a::f");
        assert_eq!(private.get("private"), Some(&Json::Bool(true)));
        assert_eq!(private.get("effects"), public.get("effects"));
    }

    #[test]
    fn after_each_call_come_the_items_of_the_called_function_with_from() {
        let (plan, list, catalog) = plan_and_list();
        let hosted = BTreeSet::from(["engine::x".to_string()]);
        let (interface, warnings) =
            interface_of(&plan, &list, &catalog, &[], &hosted, &IndexMap::new());
        assert_eq!(
            interface.keys().collect::<Vec<_>>(),
            ["worker", "source", "build", "functions"]
        );
        let b_g = r#"{"kind": "call", "function": "b::g", "from": {"function": "a::f", "grade": "confirmed"}}"#;
        let chain = [
            r#"{"kind": "read", "name": "b:R", "from": {"function": "b::g", "grade": "declared"}}"#,
            r#"{"kind": "call", "function": "b::k", "from": {"function": "b::g", "grade": "declared"}}"#,
            r#"{"kind": "write", "name": "b:K", "from": {"function": "b::k", "grade": "confirmed"}}"#,
            // A cycle stops: b::g and a::f are in the chain already.
            r#"{"kind": "call", "function": "b::g", "from": {"function": "b::k", "grade": "confirmed"}}"#,
            r#"{"kind": "call", "function": "a::f", "from": {"function": "b::k", "grade": "confirmed"}}"#,
        ];
        let mut f = vec![
            r#"{"kind": "write", "name": "a:E", "place": {"file": "/work/e"}, "evidence": "seen"}"#,
            r#"{"kind": "call", "function": "b::g", "evidence": "seen"}"#,
        ];
        f.extend(chain);
        // The `by` item of the list and the untyped thing are not in the file.
        assert_eq!(effects_of_entry(&interface, "a::f"), f);

        let mut h = vec![
            r#"{"kind": "call", "function": "a::f", "evidence": "seen"}"#,
            // A function of the same worker: its items of this run.
            r#"{"kind": "write", "name": "a:E", "place": {"file": "/work/e"}, "from": {"function": "a::f", "grade": "confirmed"}}"#,
            b_g,
        ];
        h.extend(&chain[..4]);
        h.extend([
            // a::f is in the chain: it stops.
            r#"{"kind": "call", "function": "a::f", "from": {"function": "b::k", "grade": "confirmed"}}"#,
            // An engine function: no item of it.
            r#"{"kind": "call", "function": "engine::x", "evidence": "in code"}"#,
            // No file, and a file with no effects: unknown.
            r#"{"kind": "call", "function": "c::none", "evidence": "in code"}"#,
            r#"{"kind": "unknown", "function": "c::none", "from": {"function": "c::none", "grade": "unknown"}}"#,
            r#"{"kind": "call", "function": "d::null", "evidence": "in code"}"#,
            r#"{"kind": "unknown", "function": "d::null", "from": {"function": "d::null", "grade": "unknown"}}"#,
            // A file in the old format: its `by` items are skipped.
            r#"{"kind": "call", "function": "o::p", "evidence": "ran"}"#,
            r#"{"kind": "write", "name": "o:P", "from": {"function": "o::p", "grade": "declared"}}"#,
            r#"{"kind": "call", "function": "q::r", "from": {"function": "o::p", "grade": "declared"}}"#,
            r#"{"kind": "unknown", "function": "q::r", "from": {"function": "q::r", "grade": "unknown"}}"#,
        ]);
        assert_eq!(effects_of_entry(&interface, "a::h"), h);
        assert_eq!(
            warnings,
            [
                "the interface.json of `o` has `by` items, the format before `from`: the check reads \
              its other items. A new check of `o` writes it again."
            ]
        );
        // Each function of another worker that the entries reach: the engine is asked for these.
        assert_eq!(
            called(&list, &catalog, &plan.files, &IndexMap::new())
                .into_iter()
                .collect::<Vec<_>>(),
            [
                "b::g",
                "b::k",
                "c::none",
                "d::null",
                "engine::x",
                "o::p",
                "q::r"
            ]
        );
    }

    #[test]
    fn a_call_in_a_file_that_no_entry_reaches_is_not_asked_of_the_engine() {
        let (mut plan, list, catalog) = plan_and_list();
        plan.files.insert(
            "z".into(),
            obj(
                r#"{"worker": "z", "functions": [{"id": "z::y", "grade": "declared", "effects": [
                {"kind": "call", "function": "z::other", "evidence": "seen"}]}]}"#,
            ),
        );
        let asked = called(&list, &catalog, &plan.files, &IndexMap::new());
        assert!(
            !asked.contains("z::other") && !asked.contains("z::y"),
            "{asked:?}"
        );
        // The chain of a reached file is followed: b::g calls b::k.
        assert!(asked.contains("b::k"), "{asked:?}");
    }

    #[test]
    fn a_case_of_a_function_of_another_worker_does_not_hide_its_file() {
        let (plan, mut list, catalog) = plan_and_list();
        // A case ran b::g directly: the list has it, the catalog does not.
        let functions = list
            .get_mut("functions")
            .and_then(|f| match f {
                Json::Object(functions) => Some(functions),
                _ => None,
            })
            .expect("functions");
        functions.insert(
            "b::g".into(),
            Json::Object(obj(
                r#"{"grade": "declared", "laws": [], "effects": [], "cases": 1}"#,
            )),
        );
        let (interface, _) = interface_of(
            &plan,
            &list,
            &catalog,
            &[],
            &BTreeSet::new(),
            &IndexMap::new(),
        );
        let f = effects_of_entry(&interface, "a::f");
        assert_eq!(
            f[2],
            r#"{"kind": "read", "name": "b:R", "from": {"function": "b::g", "grade": "declared"}}"#
        );
        assert_eq!(f.len(), 7);
        assert_eq!(
            entries_of(&interface)
                .filter_map(|e| e.get("id").and_then(Json::as_str))
                .collect::<Vec<_>>(),
            ["a::f", "a::h"]
        );
    }

    /// Another worker has `a::f` now. The ERROR of the run says it; the file is the same after a
    /// check with no run, which does not know the owners.
    #[test]
    fn an_own_function_that_another_worker_has_now_reads_the_same_with_no_run() {
        let (plan, list, catalog) = plan_and_list();
        let owners = IndexMap::from([("a::f".to_string(), "b".to_string())]);
        let hosted = BTreeSet::from(["engine::x".to_string()]);
        let (interface, _) = interface_of(&plan, &list, &catalog, &[], &hosted, &owners);
        let (relinked, _) = relink(&interface, &plan.files, false).expect("relinked");
        assert_eq!(relinked, interface);
    }

    #[test]
    fn of_two_files_with_one_function_the_file_of_its_worker_counts() {
        let (mut plan, list, catalog) = plan_and_list();
        // `b2` is first: the order of the files does not choose.
        let b = plan.files.shift_remove("b").expect("b");
        plan.files.insert(
            "b2".into(),
            obj(
                r#"{"worker": "b2", "functions": [{"id": "b::g", "grade": "confirmed", "effects": [
                {"kind": "delete", "name": "b2:D", "evidence": "seen"}]}]}"#,
            ),
        );
        plan.files.insert("b".into(), b);
        let interface = |owners: &IndexMap<String, String>| {
            interface_of(&plan, &list, &catalog, &[], &BTreeSet::new(), owners)
        };

        let owners = IndexMap::from([("b::g".to_string(), "b2".to_string())]);
        let of_b_g = |warnings: Vec<String>| -> Vec<String> {
            warnings
                .into_iter()
                .filter(|w| w.contains("`b::g`"))
                .collect()
        };
        let (two, warnings) = interface(&owners);
        assert_eq!(
            effects_of_entry(&two, "a::f")[2..],
            [
                r#"{"kind": "delete", "name": "b2:D", "from": {"function": "b::g", "grade": "confirmed"}}"#
            ]
        );
        assert!(of_b_g(warnings).is_empty());
        assert!(!called(&list, &catalog, &plan.files, &owners).contains("b::k"));

        let owners = IndexMap::from([("b::g".to_string(), "b".to_string())]);
        let (one, _) = interface(&owners);
        assert_eq!(effects_of_entry(&one, "a::f").len(), 7);

        // The run does not tell: a warning, and b::g is unknown.
        let (none, warnings) = interface(&IndexMap::new());
        assert_eq!(
            effects_of_entry(&none, "a::f")[2..],
            [
                r#"{"kind": "unknown", "function": "b::g", "from": {"function": "b::g", "grade": "unknown"}}"#
            ]
        );
        assert_eq!(
            of_b_g(warnings),
            [
                "`b::g` is in the interface.json of `b2` and `b`, and the run does not show which of them \
                 registered it: the check uses none of these files, and `b::g` is unknown."
            ]
        );
        assert!(!called(&list, &catalog, &plan.files, &IndexMap::new()).contains("b::k"));
    }

    #[test]
    fn an_error_makes_its_function_unknown_with_its_known_items() {
        let (plan, list, catalog) = plan_and_list();
        let faults = [
            Fault::of(
                "a::f: write of the file /work/x.log: seen".into(),
                &["a::f".into()],
            ),
            Fault::of("a type of nobody".into(), &[]),
        ];
        let (interface, _) = interface_of(
            &plan,
            &list,
            &catalog,
            &faults[..1],
            &BTreeSet::new(),
            &IndexMap::new(),
        );
        let entry = |id: &str| {
            entries_of(&interface)
                .find(|e| e.get("id").and_then(Json::as_str) == Some(id))
                .cloned()
                .expect("an entry")
        };
        let f = entry("a::f");
        assert_eq!(
            f.keys().collect::<Vec<_>>(),
            [
                "id",
                "description",
                "request",
                "response",
                "grade",
                "errors",
                "laws",
                "effects"
            ]
        );
        assert_eq!(f["grade"], Json::from("unknown"));
        assert_eq!(
            f["errors"],
            Json::Array(vec!["a::f: write of the file /work/x.log: seen".into()])
        );
        assert_eq!(
            effects_of_entry(&interface, "a::f")[0],
            r#"{"kind": "write", "name": "a:E", "place": {"file": "/work/e"}, "evidence": "seen"}"#
        );
        assert_eq!(effects_of_entry(&interface, "a::f").len(), 7);
        // A caller sees the grade of the file.
        let h = entry("a::h");
        assert_eq!(h["grade"], Json::from("declared"));
        assert!(!h.contains_key("errors"));
        assert_eq!(
            effects_of_entry(&interface, "a::h")[1],
            r#"{"kind": "write", "name": "a:E", "place": {"file": "/work/e"}, "from": {"function": "a::f", "grade": "unknown"}}"#
        );
        // The list of the result has the same grade.
        let mut checked = Checked {
            list: list.clone(),
            errors: vec![faults[0].clone()],
            ..Checked::default()
        };
        checked.give_grades();
        let grade = |id: &str| {
            let functions = checked.list["functions"].as_obj().expect("the functions");
            functions[id].as_obj().expect("a function")["grade"].clone()
        };
        assert_eq!(grade("a::f"), Json::from("unknown"));
        assert_eq!(grade("a::h"), Json::from("declared"));
        // An ERROR with no function, or of the start: each function.
        assert!(faults[1].names("a::h") && faults[1].names("a::f"));
        assert!(Fault::of("s".into(), &[START.to_string(), "a::f".into()]).names("a::h"));
        let (interface, _) = interface_of(
            &plan,
            &list,
            &catalog,
            &faults[1..],
            &BTreeSet::new(),
            &IndexMap::new(),
        );
        for entry in entries_of(&interface) {
            assert_eq!(entry["grade"], Json::from("unknown"));
            assert_eq!(
                entry["errors"],
                Json::Array(vec!["a type of nobody".into()])
            );
        }
    }

    /// A schema that the run registered wins; with none (or `null`), the one
    /// of the TypeScript types. A type that is not read is a warning only
    /// where its schema is used.
    #[test]
    fn the_schemas_of_the_types_fill_what_the_run_did_not_register() {
        use iii_fx_scan::Schemas;
        let (mut plan, list, mut catalog) = plan_and_list();
        let unread = |text: &str| Some(Derived::Unread(text.to_string()));
        let typed = |schema: serde_json::Value| Some(Derived::Schema(schema));
        plan.schemas.insert(
            "a::f".into(),
            Schemas {
                request: typed(serde_json::json!({ "type": "string" })),
                response: unread("w.ts:1: a::f has no response schema"),
            },
        );
        plan.schemas.insert(
            "a::h".into(),
            Schemas {
                request: unread("w.ts:2: a::h has no request schema"),
                response: typed(serde_json::json!({ "type": "number" })),
            },
        );
        catalog.insert(
            "a::h".into(),
            Json::Object(obj(
                r#"{"description": "d", "request_schema": {"type": "integer"}, "response_schema": null}"#,
            )),
        );
        let hosted = BTreeSet::from(["engine::x".to_string()]);
        let (interface, warnings) =
            interface_of(&plan, &list, &catalog, &[], &hosted, &IndexMap::new());
        let parts = |id: &str| {
            let entry = entries_of(&interface)
                .find(|e| e.get("id").and_then(Json::as_str) == Some(id))
                .expect("an entry");
            (entry["request"].clone(), entry["response"].clone())
        };
        let kind = |name: &str| Json::Object(fx_obj! { "type" => name });
        assert_eq!(parts("a::f"), (kind("string"), Json::Null));
        assert_eq!(parts("a::h"), (kind("integer"), kind("number")));
        assert_eq!(
            warnings.last().map(String::as_str),
            Some("w.ts:1: a::f has no response schema")
        );
        assert!(
            !warnings
                .iter()
                .any(|w| w.contains("a::h has no request schema"))
        );
    }

    /// A call that the function has only by the caller id is no proof that the check
    /// read its lines.
    #[test]
    fn a_copied_call_does_not_stop_the_error_of_a_line_that_did_not_run() {
        use iii_fx_coverage::{FileTotal, Tool};
        let total = FileTotal {
            lines: 3,
            ran: 2,
            partly: vec![],
            not_run: vec![(2, String::new())],
            ..FileTotal::default()
        };
        let effect = obj(r#"{"kind": "write", "memory": "m"}"#);
        let plan = Plan {
            name: "w".into(),
            handlers: Some(
                [("w::c".to_string(), vec![("src/a.rs".to_string(), 1, 3)])]
                    .into_iter()
                    .collect(),
            ),
            types: vec![Found {
                file: "src/b.rs".into(),
                line: 1,
                lines: (1, 1),
                text: "Write<M>".into(),
                effect: Some(effect),
                why: String::new(),
                functions: vec!["w::a".into()],
            }],
            ..Plan::default()
        };
        let claim = Thing::Call("state::claim".into());
        let function = super::super::run::Function {
            cases: 1,
            seen: [(claim.clone(), vec![])].into_iter().collect(),
            copied: [claim].into_iter().collect(),
            ..Default::default()
        };
        let mut run = RunResult {
            functions: [("w::c".to_string(), function)].into_iter().collect(),
            coverage: Some(Coverage {
                tool: Tool::Llvm,
                files: [("src/a.rs".to_string(), total)].into(),
            }),
            catalog: [("w::c".to_string(), Json::Object(Obj::new()))]
                .into_iter()
                .collect(),
            ..RunResult::default()
        };
        let did_not_run = |run: &RunResult| {
            let (_, errors, _) = build_list(&plan, run);
            errors
                .iter()
                .any(|e| format!("{e:?}").contains("src/a.rs:2 did not run"))
        };
        assert!(did_not_run(&run));
        // A call of its own step is an item of its own.
        run.functions["w::c"].copied.clear();
        assert!(!did_not_run(&run));
    }

    /// A type in a file that the coverage does not have proves nothing, and the ERROR
    /// says why: the grade stays `unknown`.
    #[test]
    fn the_error_names_a_type_in_a_file_out_of_the_coverage() {
        use iii_fx_coverage::{FileTotal, Tool};
        let written = Thing::File {
            access: "write".into(),
            path: "/work/x".into(),
        };
        let typed = |file: &str| Found {
            file: file.into(),
            line: 1,
            lines: (1, 1),
            text: "Write<Log>".into(),
            effect: Some(obj(r#"{"kind": "write", "file": "/work/x"}"#)),
            why: String::new(),
            functions: vec!["w::a".into()],
        };
        let judged = |source: &str, covered: &str| {
            let hashes = [source, "src/index.ts", covered].map(|file| (file.into(), "sha".into()));
            let plan = Plan {
                name: "w".into(),
                source: Some(hashes.into_iter().collect()),
                types: vec![typed(source)],
                ..Plan::default()
            };
            let function = super::super::run::Function {
                cases: 1,
                seen: [(written.clone(), vec![])].into_iter().collect(),
                ..Default::default()
            };
            let total = FileTotal {
                lines: 1,
                ran: 1,
                ..FileTotal::default()
            };
            let run = RunResult {
                functions: [("w::a".to_string(), function)].into_iter().collect(),
                coverage: Some(Coverage {
                    tool: Tool::V8,
                    files: [(covered.to_string(), total)].into(),
                }),
                catalog: [("w::a".to_string(), Json::Object(Obj::new()))]
                    .into_iter()
                    .collect(),
                ..RunResult::default()
            };
            let (list, errors, _) = build_list(&plan, &run);
            let grade = list
                .get("functions")
                .and_then(Json::as_obj)
                .and_then(|all| all.get("w::a"))
                .and_then(Json::as_obj)
                .and_then(|entry| entry.get("grade"))
                .cloned()
                .expect("a grade");
            let error = errors.iter().find(|e| e.text.contains("no type on a line"));
            (grade, error.expect("an ERROR").text.clone())
        };
        let first = "w::a: write of the file /work/x: seen, no type on a line that ran";
        let (grade, text) = judged("src/a.ts", "dist/a.js");
        assert_eq!(
            text,
            format!(
                "{first}. src/a.ts has an effect type for it and is not in the coverage. A \
                 start that runs built files, as `tsc` output or a bundle, gives no coverage of \
                 the source: start the worker from its source in the check"
            )
        );
        // Built files in a folder that the scan reads are no start from the source.
        let (_, other) = judged("src/a.ts", "build/index.js");
        assert_eq!(other, text);
        let (plain_grade, plain) = judged("src/a.ts", "src/a.ts");
        assert_eq!(plain, first);
        assert_eq!(grade, plain_grade);
        // The start runs the source, and nothing loaded the file of the type.
        let (_, text) = judged("src/lazy.ts", "src/index.ts");
        assert_eq!(
            text,
            format!("{first}. src/lazy.ts has an effect type for it and is not in the coverage")
        );
        let (_, text) = judged("src/lazy.ts", "src/index.mts");
        assert!(text.ends_with("is not in the coverage"), "{text}");
        let (_, text) = judged("src/a.py", "src/b.py");
        assert_eq!(
            text,
            format!("{first}. src/a.py has an effect type for it and is not in the coverage")
        );
    }

    /// The ERROR of a file that npm or tsx writes at the start says what to do. The code of a
    /// function, or another file, gets no such text.
    #[test]
    fn the_error_of_a_file_of_the_start_command_says_what_to_do() {
        let file = |path: &str| Thing::File {
            access: "write".into(),
            path: path.into(),
        };
        let paths = ["/.npm/_logs/x-debug-0.log", "/tmp/tsx-0", "/tmp/x"];
        let plan = Plan {
            name: "w".into(),
            ..Plan::default()
        };
        let mut run = RunResult::default();
        run.start.unexplained = paths.map(file).to_vec();
        let seen = paths.iter().map(|path| (file(path), vec![])).collect();
        let function = super::super::run::Function {
            cases: 1,
            seen,
            ..Default::default()
        };
        run.functions = [("w::a".to_string(), function)].into_iter().collect();
        run.catalog = [("w::a".to_string(), Json::Object(Obj::new()))]
            .into_iter()
            .collect();
        let (_, errors, _) = build_list(&plan, &run);
        let hint = |text: &str| text.ends_with("start the worker with `node`");
        let with: Vec<&str> = errors
            .iter()
            .map(|e| e.text.as_str())
            .filter(|t| hint(t))
            .collect();
        assert_eq!(with.len(), 2, "{errors:?}");
        assert!(
            with.iter().all(|text| text.starts_with("start: ")),
            "{with:?}"
        );
        assert_eq!(
            errors
                .iter()
                .filter(|e| e.text.contains("no type on a line"))
                .count(),
            6
        );
    }

    /// A function with a file that the coverage does not have, or whose text is not the one that
    /// ran, is not `confirmed`, and the list says why: no line of it is known to have run.
    #[test]
    fn a_function_with_a_file_out_of_the_coverage_is_not_confirmed() {
        use iii_fx_coverage::{FileTotal, Tool};
        let ran = |name: &str| {
            let total = FileTotal {
                lines: 3,
                ran: 3,
                ..Default::default()
            };
            (name.to_string(), total)
        };
        let entry = |files: Vec<(String, FileTotal)>| {
            let spans = vec![
                ("src/a.ts".to_string(), 1, 3),
                ("src/b.ts".to_string(), 1, 3),
            ];
            let plan = Plan {
                name: "w".into(),
                handlers: Some([("w::b".to_string(), spans)].into_iter().collect()),
                ..Plan::default()
            };
            let function = super::super::run::Function {
                cases: 1,
                ..Default::default()
            };
            let run = RunResult {
                functions: [("w::b".to_string(), function)].into_iter().collect(),
                coverage: Some(Coverage {
                    tool: Tool::V8,
                    files: files.into_iter().collect(),
                }),
                catalog: [("w::b".to_string(), Json::Object(Obj::new()))]
                    .into_iter()
                    .collect(),
                ..RunResult::default()
            };
            let (list, _, _) = build_list(&plan, &run);
            list["functions"].as_obj().unwrap()["w::b"].clone()
        };
        let whole = entry(vec![ran("src/a.ts"), ran("src/b.ts")]);
        let whole = whole.as_obj().unwrap();
        assert_eq!(whole["grade"].as_str(), Some("confirmed"));
        assert!(!whole.contains_key("not_seen"));
        let mut other = ran("src/b.ts");
        other.1.ran = 0;
        for (files, why) in [
            (vec![ran("src/a.ts")], "src/b.ts is not in the coverage"),
            (
                vec![ran("src/a.ts"), other],
                "the coverage of src/b.ts is not exact",
            ),
        ] {
            let part = entry(files);
            let part = part.as_obj().unwrap();
            assert_eq!(part["grade"].as_str(), Some("declared"));
            let seen = format!("{:?}", part["not_seen"]);
            assert!(seen.contains(why), "{seen}");
        }
    }

    /// The scan does not know which function has some code of the worker: no function is `confirmed`,
    /// and the list of each one says why.
    #[test]
    fn code_of_no_known_function_holds_each_function() {
        use iii_fx_coverage::{FileTotal, Tool};
        let why = "src/a.ts:9: the scan does not know which code this option runs";
        let entry = |limits: &[&str], limits_of: &[&str]| {
            let spans = vec![("src/a.ts".to_string(), 1, 3)];
            let plan = Plan {
                name: "w".into(),
                handlers: Some([("w::b".to_string(), spans)].into()),
                limits: limits.iter().map(|why| why.to_string()).collect(),
                limits_of: (limits_of.iter())
                    .map(|id| (id.to_string(), vec![why.to_string()]))
                    .collect(),
                ..Plan::default()
            };
            let function = super::super::run::Function {
                cases: 1,
                ..Default::default()
            };
            let total = FileTotal {
                lines: 3,
                ran: 3,
                ..Default::default()
            };
            let run = RunResult {
                functions: [("w::b".to_string(), function)].into_iter().collect(),
                coverage: Some(Coverage {
                    tool: Tool::V8,
                    files: [("src/a.ts".to_string(), total)].into(),
                }),
                ..RunResult::default()
            };
            let (list, _, _) = build_list(&plan, &run);
            let entry = list["functions"].as_obj().expect("functions")["w::b"].clone();
            let entry = entry.as_obj().expect("an entry").clone();
            let not_seen = entry.get("not_seen").map(|texts| format!("{texts:?}"));
            (entry["grade"].as_str().map(str::to_string), not_seen)
        };
        let confirmed = (Some("confirmed".to_string()), None);
        assert_eq!(entry(&[], &[]), confirmed);
        // The limit of another function.
        assert_eq!(entry(&[], &["w::c"]), confirmed);
        for (grade, not_seen) in [entry(&[why], &[]), entry(&[], &["w::b"])] {
            assert_eq!(grade.as_deref(), Some("declared"));
            assert!(not_seen.expect("a reason").contains(why));
        }
    }

    /// A function with no case is not `confirmed`, also when the run holds calls of
    /// its handler and each of its lines ran.
    #[test]
    fn a_function_with_no_case_is_not_confirmed() {
        use iii_fx_coverage::{FileTotal, Tool};
        let total = FileTotal {
            lines: 3,
            ran: 3,
            partly: vec![],
            not_run: vec![],
            ..FileTotal::default()
        };
        let plan = Plan {
            name: "w".into(),
            handlers: Some(
                [("w::b".to_string(), vec![("src/a.rs".to_string(), 1, 3)])]
                    .into_iter()
                    .collect(),
            ),
            ..Plan::default()
        };
        let run = RunResult {
            functions: [("w::b".to_string(), Default::default())]
                .into_iter()
                .collect(),
            coverage: Some(Coverage {
                tool: Tool::Llvm,
                files: [("src/a.rs".to_string(), total)].into(),
            }),
            ..RunResult::default()
        };
        let (list, _, _) = build_list(&plan, &run);
        let entry = list["functions"].as_obj().expect("functions")["w::b"]
            .as_obj()
            .expect("an entry");
        assert_eq!(entry.get("grade").and_then(Json::as_str), Some("declared"));
        assert!(entry.get("cases").is_none());
    }

    /// The step of a case that ran the lines, with one use that these functions list.
    fn step_of(id: &str, file: &str, lines: &[u32], listed_by: &[&str]) -> Shown {
        Shown {
            functions: vec![id.into()],
            case: Some(format!("`a` of {id}")),
            lines: [(file.to_string(), lines.iter().copied().collect())].into(),
            uses: Some(vec![Use {
                what: "write of the file /work/x".into(),
                listed_by: listed_by.iter().map(|id| id.to_string()).collect(),
            }]),
            ..Shown::default()
        }
    }

    /// The check grades only code that it read. A function that the scan did
    /// not find, one whose handler is no function that the scan finds, and one
    /// with a line that did not run in a worker that states no effect type, or
    /// with no item, are unknown, each with an ERROR that says where. A function
    /// with an item in a worker with a type keeps `declared` for a line that did
    /// not run: its types state its effects.
    #[test]
    fn a_function_whose_code_the_check_did_not_read_is_unknown() {
        use iii_fx_coverage::{FileTotal, Tool};
        use iii_fx_scan::Unread;
        let lines = |file: &str, first, last| vec![(file.to_string(), first, last)];
        let mut plan = Plan {
            name: "w".into(),
            handlers: Some(
                [
                    ("w::ran", lines("src/a.rs", 1, 3)),
                    ("w::part", lines("src/a.rs", 5, 9)),
                    ("w::idle", lines("src/a.rs", 11, 12)),
                    ("w::foreign", lines("src/main.rs", 20, 20)),
                    ("w::failed", lines("src/a.rs", 14, 15)),
                    ("w::shared", lines("src/a.rs", 1, 3)),
                ]
                .into_iter()
                .map(|(id, lines)| (id.to_string(), lines))
                .collect(),
            ),
            unread: vec![
                Unread {
                    file: "src/main.rs".into(),
                    line: 20,
                    id: Some("w::foreign".into()),
                    why: "its handler `x::h` is no function of the worker".into(),
                },
                Unread {
                    file: "src/main.rs".into(),
                    line: 30,
                    id: None,
                    why: "the scan cannot read its id".into(),
                },
            ],
            ..Plan::default()
        };
        let not_run = [7, 11, 12, 15].map(|n| (n, String::new())).to_vec();
        let total = FileTotal {
            lines: 15,
            ran: 11,
            partly: vec![],
            not_run,
            ..FileTotal::default()
        };
        let case = || super::super::run::Function {
            cases: 1,
            ..Default::default()
        };
        let mut run = RunResult {
            functions: ["w::ran", "w::part", "w::foreign", "w::failed", "w::shared"]
                .into_iter()
                .map(|id| (id.to_string(), case()))
                .collect(),
            coverage: Some(Coverage {
                tool: Tool::Llvm,
                files: [("src/a.rs".to_string(), total)].into(),
            }),
            catalog: [
                "w::ran",
                "w::part",
                "w::idle",
                "w::foreign",
                "w::lost",
                "w::failed",
                "w::shared",
            ]
            .into_iter()
            .map(|id| (id.to_string(), Json::Object(Obj::new())))
            .collect(),
            ..RunResult::default()
        };
        // Lines 1 to 3 ran in the case of `w::ran`, with a write that `w::shared` does not list.
        run.steps = vec![step_of("w::ran", "src/a.rs", &[1, 2, 3], &["w::ran"])];
        let mut seen = run.clone();
        seen.functions["w::failed"].seen.insert(
            Thing::File {
                access: "write".into(),
                path: "/work/x".into(),
            },
            vec![],
        );
        let (_, errors, _) = build_list(&plan, &seen);
        let texts: Vec<&str> = errors.iter().map(|f| f.text.as_str()).collect();
        assert_eq!(
            texts,
            [
                "w::failed: write of the file /work/x: seen, no type on a line that ran",
                "w::part: src/a.rs:7 did not run, and the worker states no effect type: the check cannot read what its code does",
                "w::idle: no case calls it (src/a.rs:11 did not run), and the worker states no effect type: the check cannot read what its code does",
                "w::foreign: src/main.rs:20: the check cannot read its code: its handler `x::h` is no function of the worker",
                "w::lost: the check found no registration of it in the code that the scan reads (the scan cannot read the id at src/main.rs:30)",
                "w::shared: src/a.rs:1 did not run in a case that counts for this function, and the worker states no effect type: the check cannot read what its code does",
            ]
        );
        for fault in &errors[1..] {
            assert_eq!(fault.functions.as_ref().map(Vec::len), Some(1), "{fault:?}");
        }
        assert!(errors_of(&errors, "w::ran").is_empty());

        plan.types = vec![Found {
            file: "src/a.rs".into(),
            line: 2,
            lines: (2, 2),
            text: "Write<E>".into(),
            effect: None,
            why: "no such thing".into(),
            functions: vec!["w::ran".into()],
        }];
        plan.unread.pop();
        // A typed worker: `w::part` has an item, and keeps `declared` (see Limits);
        // `w::idle` has none.
        plan.sites = vec![iii_fx_scan::Call {
            file: "src/a.rs".into(),
            line: 6,
            target: Some("x::y".into()),
            how: "fixed text".into(),
            text: "\"x::y\"".into(),
            functions: vec!["w::part".into()],
        }];
        // A line that ran in part ran; a file that the coverage does not have did not.
        let mut partly = run.clone();
        let files = &mut partly.coverage.as_mut().expect("coverage").files;
        files.get_mut("src/a.rs").expect("a.rs").partly = vec![(1, String::new())];
        plan.handlers.as_mut().expect("handlers").insert(
            "w::later".into(),
            vec![("src/a.rs".into(), 1, 3), ("src/lazy.rs".into(), 4, 6)],
        );
        partly
            .catalog
            .insert("w::later".into(), Json::Object(Obj::new()));
        partly.functions.insert("w::later".into(), case());
        let (list, errors, _) = build_list(&plan, &partly);
        let texts: Vec<&str> = errors.iter().map(|f| f.text.as_str()).collect();
        assert_eq!(
            texts,
            [
                "src/a.rs:2: Write<E>: the test cannot read it: no such thing",
                "w::idle: no case calls it (src/a.rs:11 did not run), and the check found no effect in its code: the check cannot read what its code does",
                "w::foreign: src/main.rs:20: the check cannot read its code: its handler `x::h` is no function of the worker",
                "w::lost: the check found no registration of it in the code that the scan reads",
                "w::failed: src/a.rs:15 did not run, and the check found no effect in its code: the check cannot read what its code does",
                "w::shared: src/a.rs:1 did not run in a case that counts for this function, and the check found no effect in its code: the check cannot read what its code does",
                "w::later: src/lazy.rs is not in the coverage, and the check found no effect in its code: the check cannot read what its code does",
            ]
        );
        let grade = list
            .get("functions")
            .and_then(Json::as_obj)
            .and_then(|f| f.get("w::part"))
            .and_then(Json::as_obj)
            .and_then(|e| e.get("grade"))
            .cloned();
        assert_eq!(grade, Some(Json::from("declared")));

        // An observer that the function makes is an item of it, and does not say what its code does.
        plan.observing = vec![iii_fx_scan::Observer {
            file: "src/a.rs".into(),
            line: 12,
            source: "x::on-event".into(),
            target: "w::idle".into(),
            args: "{}".into(),
            functions: vec!["w::idle".into()],
        }];
        let (_, errors, _) = build_list(&plan, &partly);
        assert!(
            errors
                .iter()
                .any(|f| f.text.starts_with("w::idle: no case calls it")),
            "{errors:?}"
        );

        // A function that a build tool renamed (`fn` infers `w::lost`, the worker registered `w::lost2`).
        plan.inferred = vec![iii_fx_scan::Inferred {
            file: "worker.js".into(),
            line: 4,
            id: "w::lost".into(),
        }];
        let mut renamed = run.clone();
        renamed.catalog = [("w::lost2".to_string(), Json::Object(Obj::new()))].into();
        let (_, errors, _) = build_list(&plan, &renamed);
        let texts: Vec<&str> = errors.iter().map(|f| f.text.as_str()).collect();
        assert_eq!(
            texts,
            [
                "src/a.rs:2: Write<E>: the test cannot read it: no such thing",
                "w::lost2: the check found no registration of it in the code that the scan reads: a build tool renamed the function of `fn` at worker.js:4",
            ]
        );
    }

    /// The case of `w::f` runs a part of the private `w::p`, which no case can call.
    #[test]
    fn a_function_with_no_case_names_its_lines_that_did_not_run() {
        use iii_fx_coverage::{FileTotal, Tool};
        let handler = |first, last| vec![("src/a.rs".to_string(), first, last)];
        let plan = Plan {
            name: "w".into(),
            handlers: Some(
                [("w::f", handler(1, 5)), ("w::p", handler(6, 10))]
                    .map(|(id, lines)| (id.to_string(), lines))
                    .into(),
            ),
            private: ["w::p".to_string()].into(),
            types: vec![Found {
                file: "src/a.rs".into(),
                line: 6,
                lines: (6, 6),
                text: "Write<M>".into(),
                effect: Some(obj(r#"{"kind": "write", "memory": "m"}"#)),
                why: String::new(),
                functions: vec!["w::p".into()],
            }],
            ..Plan::default()
        };
        let total = FileTotal {
            lines: 10,
            ran: 9,
            not_run: vec![(8, "save(note)".into())],
            ..FileTotal::default()
        };
        let case = super::super::run::Function {
            cases: 1,
            ..Default::default()
        };
        let run = RunResult {
            functions: [("w::f".to_string(), case)].into(),
            coverage: Some(Coverage {
                tool: Tool::Llvm,
                files: [("src/a.rs".to_string(), total)].into(),
            }),
            catalog: ["w::f", "w::p"]
                .map(|id| (id.to_string(), Json::Object(Obj::new())))
                .into(),
            ..RunResult::default()
        };
        let (list, ..) = build_list(&plan, &run);
        let functions = list.get("functions").and_then(Json::as_obj).expect("them");
        let entry = |id: &str| functions.get(id).and_then(Json::as_obj).expect(id);
        assert!(!entry("w::f").contains_key("not_reached"));
        let lines: Obj = [("src/a.rs".to_string(), Json::from("8"))]
            .into_iter()
            .collect();
        assert_eq!(entry("w::p").get("not_reached"), Some(&lines.into()));
        assert_eq!(entry("w::p")["grade"], Json::from("declared"));
        let rows = super::super::report::grade_lines(&list, &[], &Default::default());
        let row = rows.iter().find(|row| row.contains("w::p"));
        assert!(
            row.is_some_and(|row| row.contains("no case ran src/a.rs:8")),
            "{rows:?}"
        );
    }

    /// The author reads the call that did not run, not only its line.
    #[test]
    fn a_line_with_a_call_that_did_not_run_names_the_call() {
        use iii_fx_coverage::{FileTotal, NotCalled, Tool};
        let handler = |last| vec![("src/a.rs".to_string(), 1, last)];
        let plan = Plan {
            name: "w".into(),
            handlers: Some(
                [("w::f", handler(30)), ("w::g", handler(50))]
                    .map(|(id, lines)| (id.to_string(), lines))
                    .into(),
            ),
            types: vec![Found {
                file: "src/a.rs".into(),
                line: 1,
                lines: (1, 1),
                text: "Write<M>".into(),
                effect: Some(obj(r#"{"kind": "write", "memory": "m"}"#)),
                why: String::new(),
                functions: vec!["w::f".into()],
            }],
            ..Plan::default()
        };
        let call = |line, column, name: &str| NotCalled {
            line,
            column,
            name: name.into(),
            code: "open(p)?.with(|t| discard(t))".into(),
        };
        let of = |not_called: Vec<NotCalled>| {
            let total = FileTotal {
                lines: 50,
                ran: 48,
                partly: vec![(2, "open(p)?.with(|t| discard(t))".into())],
                not_run: vec![(47, "}".into())],
                not_called,
                ..FileTotal::default()
            };
            let case = || super::super::run::Function {
                cases: 1,
                ..Default::default()
            };
            let run = RunResult {
                functions: ["w::f", "w::g"].map(|id| (id.to_string(), case())).into(),
                coverage: Some(Coverage {
                    tool: Tool::Llvm,
                    files: [("src/a.rs".to_string(), total)].into(),
                }),
                catalog: ["w::f", "w::g"]
                    .map(|id| (id.to_string(), Json::Object(Obj::new())))
                    .into(),
                ..RunResult::default()
            };
            let (list, errors, _) = build_list(&plan, &run);
            let entry = list
                .get("functions")
                .and_then(Json::as_obj)
                .and_then(|f| f.get("w::f"));
            let entry = entry.and_then(Json::as_obj).expect("w::f").clone();
            let errors: Vec<String> = errors.into_iter().map(|error| error.text).collect();
            (entry, errors)
        };
        let text = |value: &Json| serde_json::to_string(value).expect("json");
        let (entry, errors) = of(vec![call(2, 11, ".with"), call(2, 21, "discard")]);
        assert_eq!(entry["grade"], Json::from("declared"));
        assert_eq!(
            text(&entry["not_seen"]),
            r#"["src/a.rs:2: `with` and `discard` did not run"]"#
        );
        assert_eq!(text(&entry["not_reached"]), r#"{"src/a.rs":"2"}"#);
        assert_eq!(
            errors,
            [
                "w::g: src/a.rs:2: `with` and `discard` did not run, and the check found no effect in its code: the check cannot read what its code does"
            ]
        );
        // A bundle has thousands of calls on a line, or on the lines of a function.
        let (entry, _) = of((1..=25).map(|line| call(line, 1, "save")).collect());
        let not_seen = entry["not_seen"].as_array().expect("a list");
        assert_eq!(not_seen.len(), MOST_LINES + 1);
        assert_eq!(not_seen[0], Json::from("src/a.rs:1: `save` did not run"));
        let more = "more lines with a call that did not run: 5";
        assert_eq!(not_seen[MOST_LINES], Json::from(more));
        assert_eq!(text(&entry["not_reached"]), r#"{"src/a.rs":"1-25"}"#);
        let calls = (1..=100_000).map(|n| call(2, n, &format!("c{n}")));
        let (entry, errors) = of(calls.collect());
        let names = "src/a.rs:2: `c1`, `c2`, `c3`, `c4`, `c5` and 99995 more did not run";
        assert_eq!(text(&entry["not_seen"]), format!("[\"{names}\"]"));
        assert!(
            errors[0].starts_with(&format!("w::g: {names}, and")),
            "{errors:?}"
        );
        // Each one ran: the line ran in part, as before.
        let (entry, errors) = of(vec![]);
        assert_eq!(entry["grade"], Json::from("confirmed"));
        assert!(!entry.contains_key("not_seen") && !entry.contains_key("not_reached"));
        assert!(
            errors[0].starts_with("w::g: src/a.rs:47 did not run"),
            "{errors:?}"
        );
    }

    /// A Rust helper whose last `?` returns early in the case of `w::err`: its
    /// closing lines `})` and `}` (4 and 5) ran only in the case of `w::ok`. They
    /// are no code, so no line that did not run. Line 3 of `t.rs` has code and
    /// ran only in the case of `w::all`: it did not run for `w::tail`.
    #[test]
    fn a_line_with_no_code_that_another_case_ran_is_no_line_that_did_not_run() {
        use iii_fx_coverage::{FileTotal, Tool};
        let span = |file: &str, last| vec![(file.to_string(), 1, last)];
        let plan = Plan {
            name: "w".into(),
            handlers: Some(
                [
                    ("w::err", span("src/h.rs", 5)),
                    ("w::ok", span("src/h.rs", 5)),
                    ("w::tail", span("src/t.rs", 3)),
                    ("w::all", span("src/t.rs", 3)),
                ]
                .into_iter()
                .map(|(id, lines)| (id.to_string(), lines))
                .collect(),
            ),
            no_code: [("src/h.rs".to_string(), [4, 5].into())].into(),
            ..Plan::default()
        };
        let ran = super::super::run::Function {
            cases: 1,
            ..Default::default()
        };
        let total = |lines| FileTotal {
            lines,
            ran: lines,
            partly: vec![],
            not_run: vec![],
            ..FileTotal::default()
        };
        let run = RunResult {
            functions: ["w::err", "w::ok", "w::tail", "w::all"]
                .into_iter()
                .map(|id| (id.to_string(), ran.clone()))
                .collect(),
            steps: vec![
                step_of("w::err", "src/h.rs", &[1, 2, 3], &[]),
                step_of("w::ok", "src/h.rs", &[1, 2, 3, 4, 5], &[]),
                step_of("w::tail", "src/t.rs", &[1, 2], &[]),
                step_of("w::all", "src/t.rs", &[1, 2, 3], &[]),
            ],
            coverage: Some(Coverage {
                tool: Tool::Llvm,
                files: [
                    ("src/h.rs".to_string(), total(3)),
                    ("src/t.rs".to_string(), total(3)),
                ]
                .into(),
            }),
            catalog: ["w::err", "w::ok", "w::tail", "w::all"]
                .into_iter()
                .map(|id| (id.to_string(), Json::Object(Obj::new())))
                .collect(),
            ..RunResult::default()
        };
        let (_, errors, _) = build_list(&plan, &run);
        let texts: Vec<&str> = errors.iter().map(|f| f.text.as_str()).collect();
        assert_eq!(
            texts,
            [
                "w::tail: src/t.rs:3 did not run in a case that counts for this function, and the worker states no effect type: the check cannot read what its code does"
            ]
        );
    }

    /// Functions that each run their one line, which has the effect: `(function, effect)`. The
    /// compose file has `config`.
    fn each_line_ran(effects: &[(&str, &str)], config: &str) -> (Plan, RunResult) {
        use iii_fx_coverage::{FileTotal, Tool};
        let file = || "src/a.rs".to_string();
        let lines = u32::try_from(effects.len()).expect("few lines");
        let mut plan = Plan {
            name: "w".into(),
            handlers: Some(
                effects
                    .iter()
                    .enumerate()
                    .map(|(n, (id, _))| (id.to_string(), vec![(file(), n + 1, n + 1)]))
                    .collect(),
            ),
            types: effects
                .iter()
                .enumerate()
                .map(|(n, (id, effect))| Found {
                    file: file(),
                    line: n + 1,
                    lines: (n + 1, n + 1),
                    text: "Post<Api>".into(),
                    effect: Some(obj(effect)),
                    why: String::new(),
                    functions: vec![id.to_string()],
                })
                .collect(),
            ..Plan::default()
        };
        let real = super::super::places::Given {
            config: Json::Object(obj(config)),
            ..Default::default()
        };
        super::super::places::resolve_addresses(&mut plan.types, &real, &Default::default());
        super::super::places::resolve_paths(&mut plan.types, &real, &Default::default());
        let run = RunResult {
            functions: effects
                .iter()
                .enumerate()
                .map(|(n, (id, _))| {
                    let function = super::super::run::Function {
                        cases: 1,
                        ran: [n].into_iter().collect(),
                        lines: [(file(), (n + 1).to_string())].into(),
                        ..Default::default()
                    };
                    (id.to_string(), function)
                })
                .collect(),
            coverage: Some(Coverage {
                tool: Tool::Llvm,
                files: [(
                    file(),
                    FileTotal {
                        lines,
                        ran: lines,
                        partly: vec![],
                        not_run: vec![],
                        ..FileTotal::default()
                    },
                )]
                .into(),
            }),
            catalog: effects
                .iter()
                .map(|(id, _)| (id.to_string(), Json::Object(Obj::new())))
                .collect(),
            ..RunResult::default()
        };
        (plan, run)
    }

    /// The grade of a function and the evidence of its first effect.
    fn grades(list: &Obj, id: &str) -> [String; 2] {
        let entry = list["functions"].as_obj().expect("functions")[id]
            .as_obj()
            .expect("an entry");
        let effect = effects_of(entry)[0].as_obj().expect("an effect");
        [&entry["grade"], &effect["evidence"]].map(super::super::json::py_str)
    }

    /// The host and the port of the first effect of a function, as JSON.
    fn address_of(list: &Obj, id: &str) -> String {
        let entry = list["functions"].as_obj().expect("functions")[id]
            .as_obj()
            .expect("an entry");
        let effect = effects_of(entry)[0].as_obj().expect("an effect");
        let address = [&effect["host"], &effect["port"]].map(Json::clone);
        super::super::json::dumps(&Json::Array(address.into()))
    }

    /// The warnings of a list for the places that the test does not know.
    fn places_not_known(warnings: &[String]) -> Vec<&str> {
        let not_known = |warning: &&str| warning.contains("does not know its place");
        warnings
            .iter()
            .map(String::as_str)
            .filter(not_known)
            .collect()
    }

    /// A key with `*`: an entry with no value and no default has the same grade and the same
    /// warning as a key with none, also beside an entry that has a value.
    #[test]
    fn an_entry_with_no_place_is_never_confirmed() {
        let url = r#"{"kind": "post", "config": "dbs.*.url"}"#;
        let ca = r#"{"kind": "read", "file": null, "config": "dbs.*.ca"}"#;
        let plain = r#"{"kind": "post", "config": "api.url"}"#;
        let effects = [("w::url", url), ("w::ca", ca), ("w::plain", plain)];
        let one = r#"{"dbs": {"a": {"url": "https://a.example", "ca": "/a"}, "b": {}}}"#;
        let (plan, run) = each_line_ran(&effects, one);
        let (list, errors, warnings) = build_list(&plan, &run);
        assert_eq!(errors, []);
        for (id, _) in effects {
            assert_eq!(grades(&list, id), ["declared", "in code"], "{id}");
        }
        let text = |line: usize, key: &str| {
            format!(
                "src/a.rs:{line}: Post<Api>: the configuration key {key} has no value in the compose \
                 file or in the test, and the type has no default: the test does not know its place"
            )
        };
        assert_eq!(
            places_not_known(&warnings),
            [
                text(1, "dbs.b.url"),
                text(2, "dbs.b.ca"),
                text(3, "api.url")
            ]
        );
        // Each entry has a value: the test knows each place.
        let all = r#"{"dbs": {"a": {"url": "https://a.example", "ca": "/a"}}, "api": {"url": "http://b"}}"#;
        let (plan, run) = each_line_ran(&effects, all);
        let (list, errors, warnings) = build_list(&plan, &run);
        assert_eq!((errors, places_not_known(&warnings)), (vec![], vec![]));
        for (id, _) in effects {
            assert_eq!(grades(&list, id), ["confirmed", "ran"], "{id}");
        }
    }

    /// An effect whose key has no value is no ERROR, and no run confirms it: its line ran, and
    /// it is `in code`, in a `declared` function. What the test sees there has no type.
    /// The entries of a worker for SQL databases: the URL of a file has no address, so it is no
    /// error, it is not in the list, and it proves nothing. A host alone has the default port.
    #[test]
    fn a_file_url_gives_no_address_and_no_better_grade() {
        let pg =
            r#"{"kind": "connect", "config": "dbs.*.url", "default": "postgres://localhost:5432"}"#;
        let ssh = r#"{"kind": "connect", "config": "dbs.*.ssh.host", "default": "localhost:22"}"#;
        let one =
            r#"{"kind": "connect", "config": "db.url", "default": "postgres://localhost:5432"}"#;
        let effects = [("w::pg", pg), ("w::ssh", ssh), ("w::one", one)];
        let lite = r#""lite": {"url": "sqlite:/tmp/x.db"}"#;
        let on = |entries: &str, url: &str| {
            let config = format!(r#"{{"dbs": {{{lite}{entries}}}, "db": {{"url": "{url}"}}}}"#);
            let (plan, run) = each_line_ran(&effects, &config);
            build_list(&plan, &run)
        };

        let entries =
            r#", "pg": {"url": "postgres://pg.example:5432", "ssh": {"host": "ssh.example"}}"#;
        let (list, errors, warnings) = on(entries, "postgres://pg.example:5432/x");
        assert_eq!((errors, places_not_known(&warnings)), (vec![], vec![]));
        for (id, _) in effects {
            assert_eq!(grades(&list, id), ["confirmed", "ran"], "{id}");
        }
        // The list has the default of a key with `*`, never the place of an entry.
        assert_eq!(address_of(&list, "w::pg"), r#"["localhost", 5432]"#);
        assert_eq!(address_of(&list, "w::ssh"), r#"["localhost", 22]"#);

        // Files only: the run knows no address of these two types.
        let (list, errors, warnings) = on("", "sqlite:/tmp/x.db");
        assert_eq!(errors, []);
        for id in ["w::pg", "w::one"] {
            assert_eq!(grades(&list, id), ["declared", "in code"], "{id}");
        }
        assert_eq!(address_of(&list, "w::one"), "[null, null]");
        let text = |line: usize, key: &str| {
            format!(
                "src/a.rs:{line}: Post<Api>: the configuration key {key} has no network address, \
                 only the URL of a file: the test does not know its place"
            )
        };
        assert_eq!(
            places_not_known(&warnings),
            [text(1, "dbs.*.url"), text(3, "db.url")]
        );
    }

    /// The entries of a worker for SQL databases, and the type of their file: the URL of a server
    /// and a database in memory have no file, so they are no error, and they prove nothing.
    #[test]
    fn a_url_with_no_file_gives_no_path_and_no_better_grade() {
        let effects = [
            (
                "w::write",
                r#"{"kind": "write", "file": null, "config": "dbs.*.url", "default": "sqlite:./data/iii.db"}"#,
            ),
            (
                "w::read",
                r#"{"kind": "read", "file": null, "config": "dbs.*.url"}"#,
            ),
            (
                "w::one",
                r#"{"kind": "write", "folder": null, "config": "db.url", "default": "sqlite::memory:"}"#,
            ),
        ];
        let no_file =
            r#""pg": {"url": "postgres://pg.example/x"}, "m": {"url": "sqlite::memory:"}"#;
        let on = |entries: &str, db: &str| {
            let config = format!(r#"{{"dbs": {{{no_file}{entries}}}, "db": {{{db}}}}}"#);
            let (plan, run) = each_line_ran(&effects, &config);
            (build_list(&plan, &run), plan)
        };

        let ((list, errors, warnings), plan) = on(
            r#", "lite": {"url": "sqlite:/tmp/x%20y.db?mode=rwc"}"#,
            r#""url": "file:///tmp/one""#,
        );
        assert_eq!((errors, places_not_known(&warnings)), (vec![], vec![]));
        for (id, _) in effects {
            assert_eq!(grades(&list, id), ["confirmed", "ran"], "{id}");
        }
        for (path, by) in [("/tmp/x y.db", 0), ("/tmp/one/a", 2)] {
            let seen = Thing::File {
                access: "write".into(),
                path: path.into(),
            };
            for (n, found) in plan.types.iter().enumerate() {
                let covers = super::super::judge::covers(found.effect.as_ref(), &seen);
                assert_eq!(covers, n == by, "{path} {n}");
            }
        }

        // No file at all: the run knows no place of the types.
        let ((list, errors, warnings), _) = on("", "");
        assert_eq!(errors, []);
        for (id, _) in effects {
            assert_eq!(grades(&list, id), ["declared", "in code"], "{id}");
        }
        let text = |line: usize, key: &str| {
            format!(
                "src/a.rs:{line}: Post<Api>: the configuration key {key} has no path, only the URL \
                 of a server or of a database in memory: the test does not know its place"
            )
        };
        assert_eq!(
            places_not_known(&warnings),
            [
                text(1, "dbs.*.url"),
                text(2, "dbs.*.url"),
                text(3, "db.url")
            ]
        );
    }

    /// A URL with no port has the port of its scheme, in the list and in the check.
    #[test]
    fn a_url_with_no_port_has_the_one_of_its_scheme() {
        let effects = [
            (
                "w::pg",
                r#"{"kind": "connect", "config": "pg.url", "default": "mysql://localhost:3306"}"#,
            ),
            ("w::my", r#"{"kind": "connect", "config": "my.url"}"#),
            ("w::each", r#"{"kind": "connect", "config": "dbs.*.url"}"#),
        ];
        let config = r#"{"pg": {"url": "postgres://u@pg.example/x"}, "my": {"url": "mysql://my.example"},
            "dbs": {"a": {"url": "postgres://pg.example/x"}, "b": {"url": "mysql://my.example"}}}"#;
        let (plan, run) = each_line_ran(&effects, config);
        let (list, errors, warnings) = build_list(&plan, &run);
        assert_eq!((errors, places_not_known(&warnings)), (vec![], vec![]));
        for (id, address) in [
            ("w::pg", r#"["pg.example", 5432]"#),
            ("w::my", r#"["my.example", 3306]"#),
            ("w::each", "[null, null]"),
        ] {
            assert_eq!(grades(&list, id), ["confirmed", "ran"], "{id}");
            assert_eq!(address_of(&list, id), address, "{id}");
        }
        for (host, port, by) in [("pg.example", 5432, [0, 2]), ("my.example", 3306, [1, 2])] {
            let seen = Thing::External {
                protocol: "tcp".into(),
                host: host.into(),
                port,
            };
            for (n, found) in plan.types.iter().enumerate() {
                let effect = found.effect.as_ref();
                assert_eq!(
                    super::super::judge::covers(effect, &seen),
                    by.contains(&n),
                    "{host} {n}"
                );
            }
        }
    }

    #[test]
    fn an_effect_with_no_place_is_never_confirmed() {
        let (plan, mut run) = each_line_ran(
            &[
                ("w::unset", r#"{"kind": "post", "env": "API_URL"}"#),
                (
                    "w::set",
                    r#"{"kind": "post", "env": "B_URL", "default": "https://b.example"}"#,
                ),
                (
                    "w::file",
                    r#"{"kind": "read", "file": null, "config": "dbs.*.tls.ca"}"#,
                ),
            ],
            r#"{"dbs": {"a": {}}}"#,
        );
        let (list, errors, warnings) = build_list(&plan, &run);
        assert_eq!(errors, []);
        assert_eq!(grades(&list, "w::unset"), ["declared", "in code"]);
        assert_eq!(grades(&list, "w::file"), ["declared", "in code"]);
        assert_eq!(grades(&list, "w::set"), ["confirmed", "ran"]);
        assert_eq!(
            places_not_known(&warnings),
            [
                "src/a.rs:1: Post<Api>: the env API_URL has no value in the compose file or in the test, and \
                 the type has no default: the test does not know its place",
                "src/a.rs:3: Post<Api>: the configuration key dbs.a.tls.ca has no value in the compose file or \
                 in the test, and the type has no default: the test does not know its place",
            ]
        );
        // The interface keeps the key, and says that there is a place with no value.
        let (interface, _) = interface_of(
            &plan,
            &list,
            &run.catalog,
            &errors,
            &BTreeSet::new(),
            &IndexMap::new(),
        );
        assert_eq!(
            effects_of_entry(&interface, "w::unset"),
            [
                r#"{"kind": "post", "name": "w:API_URL", "place": {"env": "API_URL", "host": null, "port": null}, "evidence": "in code"}"#
            ]
        );
        assert_eq!(
            effects_of_entry(&interface, "w::file"),
            [
                r#"{"kind": "read", "name": "w:Api", "place": {"file": null, "config": "dbs.*.tls.ca"}, "evidence": "in code"}"#
            ]
        );

        // A connection on that line: no type explains it, so the function is unknown.
        let seen = Thing::External {
            protocol: "tcp".into(),
            host: "api.example".into(),
            port: 443,
        };
        let (judged, _) = super::super::judge::judge(&plan.types, &[0], &[seen], None);
        assert_eq!(judged.values().collect::<Vec<_>>(), [&Vec::<usize>::new()]);
        run.functions["w::unset"].seen = judged;
        let (_, errors, _) = build_list(&plan, &run);
        assert_eq!(errors.len(), 1);
        assert!(errors[0].names("w::unset") && !errors[0].names("w::set"));
        assert!(
            errors[0].text.ends_with("seen, no type on a line that ran"),
            "{errors:?}"
        );
    }

    /// The lines with no code of the spans of the functions, from the files.
    #[test]
    fn no_code_lines_are_blank_comments_and_closing_brackets() {
        let folder = tempfile::tempdir().expect("a folder");
        std::fs::create_dir(folder.path().join("src")).expect("src");
        std::fs::write(
            folder.path().join("src/h.rs"),
            "fn h() -> R {\n    // a note\n    Ok(Out {\n\n        a: x()?,\n    })\n}\nfn other() {}\n",
        )
        .expect("h.rs");
        let functions = [
            ("w::h".to_string(), vec![("src/h.rs".to_string(), 1, 7)]),
            (
                "w::gone".to_string(),
                vec![("src/gone.rs".to_string(), 1, 3)],
            ),
        ]
        .into();
        let no_code = super::super::run::no_code_lines(folder.path(), &functions);
        assert_eq!(
            no_code,
            [("src/h.rs".to_string(), [2, 4, 6, 7].into())].into()
        );
    }

    #[test]
    fn a_worker_with_no_source_has_no_build_and_no_items() {
        let (mut plan, list, catalog) = plan_and_list();
        plan.handlers = None;
        plan.source = None;
        let (interface, warnings) = interface_of(
            &plan,
            &list,
            &catalog,
            &[],
            &BTreeSet::new(),
            &IndexMap::new(),
        );
        assert_eq!(
            interface.keys().collect::<Vec<_>>(),
            ["worker", "functions"]
        );
        for entry in entries_of(&interface) {
            assert_eq!(entry["grade"], Json::from("unknown"));
            assert_eq!(entry["effects"], Json::Null);
        }
        assert!(warnings.is_empty());
    }
}
