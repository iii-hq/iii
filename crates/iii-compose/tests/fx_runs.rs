// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The grades of a worker whose `cases.json` has `runs`: recorded runs over the real scan of a
//! source. Most tests try to get a `confirmed` that one run alone shows to be wrong.

mod fx_fixture;

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::rc::Rc;

use fx_fixture::{Fixture, runs_of};
use iii_compose::fx::faults::{Change, Fail, Faults, Which};
use iii_compose::fx::json::{Json, Obj, dumps};
use iii_compose::fx::list::Checked;
use iii_compose::fx::places::Given;
use iii_compose::fx::refusals::{Act, Did as Doing, Refused, RefusedAction};
use iii_compose::fx::run::{
    Case, DbSeen, DbTable, Delivered, Expected, FileChange, Flow, Observed, Plan, Read, Recorded,
    Request, Second, SlowCase, Started, Step,
};
use iii_compose::fx::sealed_calls::EngineCall;
use iii_fx_coverage::{FileTotal, NotCalled, Snapshot, Tool};
use iii_fx_scan::{Risk, Scan, scan};
use indexmap::IndexMap;

/// The first run has no name in its plan.
const FIRST: &str = "";

fn json(text: &str) -> Json {
    serde_json::from_str(text).expect("JSON")
}

/// The source of `w`: a line with `// x` runs only in a case that has the mark `x`; each other line
/// of a function runs in each of its cases.
struct Source {
    scan: Scan,
    text: String,
    file: &'static str,
    tool: Tool,
}

impl Source {
    fn new(body: &str) -> Source {
        let folder = tempfile::tempdir().expect("a folder");
        let text = format!(
            "import {{ registerWorker }} from 'iii-sdk'\n\
             import type {{ Config, Connect, File, Fx, Host, Memory, Read, Table, Write }} from 'iii-sdk/fx'\n\
             type Store = Memory<'m'>\n\
             const iii = registerWorker()\n{body}"
        );
        Source::of(folder.path(), "w.ts", Tool::V8, text)
    }

    fn rust(body: &str) -> Source {
        let folder = tempfile::tempdir().expect("a folder");
        std::fs::create_dir(folder.path().join("src")).expect("src");
        let text = format!("use iii_sdk::fx::{{Address, Connect, Fx, Host}};\n{body}");
        Source::of(folder.path(), "src/main.rs", Tool::Llvm, text)
    }

    fn of(folder: &Path, file: &'static str, tool: Tool, text: String) -> Source {
        std::fs::write(folder.join(file), &text).expect("write");
        let scan = scan(folder, None).expect("the scan");
        assert!(scan.unread.is_empty(), "{:?}", scan.unread);
        Source {
            scan,
            text,
            file,
            tool,
        }
    }

    /// The lines of the function that have code, each with its mark.
    fn lines(&self, function: &str) -> Vec<(u32, Option<&str>)> {
        self.lines_in(&self.scan.functions[function])
    }

    /// The lines of the tasks that do work for a function.
    fn lines_of_tasks(&self) -> Vec<(u32, Option<&str>)> {
        let tasks = self.scan.tasks.iter();
        tasks.flat_map(|task| self.lines_in(&task.lines)).collect()
    }

    fn lines_in(&self, spans: &[(String, usize, usize)]) -> Vec<(u32, Option<&str>)> {
        let lines = self
            .text
            .lines()
            .enumerate()
            .map(|(at, code)| (at + 1, code));
        lines
            .filter(|(n, _)| {
                spans
                    .iter()
                    .any(|(_, first, last)| (first..=last).contains(&n))
            })
            .filter(|(_, code)| !code.trim().starts_with('}'))
            .map(|(n, code)| (n as u32, code.split_once("// ").map(|(_, mark)| mark)))
            .collect()
    }

    /// The lines with `// no code`.
    fn no_code(&self) -> BTreeSet<u32> {
        let lines = (1..).zip(self.text.lines());
        let lines = lines.filter(|(_, code)| code.trim() == "// no code");
        lines.map(|(n, _)| n).collect()
    }

    fn all_lines(&self) -> BTreeSet<u32> {
        let ids = self.scan.functions.keys();
        let of_functions = ids.flat_map(|id| self.lines(id));
        let all = of_functions.chain(self.lines_of_tasks());
        let all: BTreeSet<u32> = all.map(|(n, _)| n).collect();
        &all - &self.no_code()
    }
}

/// A case of a run: its function, the marks of the lines that ran, and what it did.
#[derive(Clone)]
struct Did {
    function: &'static str,
    marks: &'static [&'static str],
    /// Of them, the ones after the end of `w::g`. `None`: the coverage does not know.
    after: Option<&'static [&'static str]>,
    step: Step,
    /// Code with no line answers the call: the wrapper of a `#[cached]`.
    cached: bool,
    faults: Faults,
    /// The `expect` of the case.
    expect: Option<Expected>,
}

fn did(function: &'static str, marks: &'static [&'static str]) -> Did {
    let step = Step {
        ok: true,
        ..Step::default()
    };
    Did {
        function,
        marks,
        after: None,
        step,
        cached: false,
        faults: Faults::default(),
        expect: None,
    }
}

fn connect_to(host: &str) -> Which {
    Which {
        op: "connect".into(),
        host: Some(host.into()),
        port: Some(80),
        ..Which::default()
    }
}

impl Did {
    fn with(mut self, change: impl FnOnce(&mut Step)) -> Did {
        change(&mut self.step);
        self
    }

    /// The worker answers with an error, and the lines ran.
    fn fails(self) -> Did {
        self.with(|step| (step.ok, step.error) = (false, Some("no peer".into())))
    }

    /// The same, and the case says that it must.
    fn must_fail(self) -> Did {
        let mut out = self.fails();
        out.expect = Some(Expected::Error);
        out
    }

    /// The check makes the connection to `host` fail.
    fn cannot_connect(self, host: &str) -> Did {
        let mut out = self.with(|step| {
            step.happened.fails.insert(0);
            step.happened.tried_at.push(Flow {
                protocol: "tcp".into(),
                host: host.into(),
                port: 80,
                action: "connect".into(),
                count: 1,
            });
        });
        out.faults.fails.push(Fail {
            which: connect_to(host),
            ..Fail::default()
        });
        out
    }

    /// The check waits before the case, which breaks nothing.
    fn waits(mut self) -> Did {
        self.faults.before.push(Change::Wait { ms: 1 });
        self
    }

    /// Its call of `store::put` waits, and the check calls `w::g` then. `meets`: what the worker did in
    /// that time.
    fn meets(self, meets: impl FnOnce(Did) -> Did) -> Did {
        let second = Second {
            function: "w::g".into(),
            step: meets(did("w::g", &[])).step,
            did_not_end: false,
        };
        let mut out = self.with(|step| {
            step.happened.waits.insert(0);
            step.second.push(second);
        });
        let keys = json(
            r#"{"during": [{"op": "call", "function": "store::put",
                            "do": [{"call": {"function": "w::g"}}]}]}"#,
        );
        out.faults = Faults::of(keys.as_obj().expect("keys"), "c").expect("faults");
        out
    }

    /// The lines with these marks ran after `w::g` ended.
    fn after(self, marks: &'static [&'static str]) -> Did {
        Did {
            after: Some(marks),
            ..self
        }
    }

    /// It calls an own function: the engine says so.
    fn sends(self, id: &'static str) -> Did {
        let caller = self.function.to_string();
        self.with(|step| {
            step.calls.push(id.into());
            step.called_by.push(Delivered {
                function_id: id.into(),
                caller_function: Some(caller),
            });
        })
    }

    /// It writes a file.
    fn writes(self, path: &str) -> Did {
        self.with(|step| {
            step.files.push(FileChange {
                path: path.into(),
                access: "write".into(),
                detail: "created".into(),
            });
        })
    }

    /// It opens a connection.
    fn connects(self, host: &str) -> Did {
        self.with(|step| {
            step.found.push(Flow {
                protocol: "tcp".into(),
                host: host.into(),
                port: 80,
                action: "forwarded".into(),
                count: 1,
            });
        })
    }

    /// The test database at `host` saw this.
    fn reads(self, host: &str, table: Option<&str>) -> Did {
        self.with(|step| {
            step.databases.push(DbSeen {
                engine: "postgres".into(),
                host: host.into(),
                port: 5432,
                database: "shop".into(),
                tables: Vec::from_iter(table.map(|table| DbTable {
                    access: "read".into(),
                    table: table.into(),
                    rows: 1,
                    no_row: false,
                })),
                statements: 1,
                complete: true,
                unexplained: vec![],
            });
        })
    }
}

/// A run of `cases.json`.
#[derive(Clone)]
struct One {
    name: &'static str,
    config: &'static str,
    /// Its other keys in `cases.json`, but not the cases.
    gives: &'static str,
    cases: Vec<Did>,
    private: &'static [&'static str],
    /// The run with the faults of its cases. The other one has them without these.
    written: bool,
    change: Rc<dyn Fn(&mut Observed)>,
}

fn run(name: &'static str, cases: Vec<Did>) -> One {
    One {
        name,
        config: "{}",
        gives: "{}",
        cases,
        private: &[],
        written: false,
        change: Rc::new(|_| {}),
    }
}

impl One {
    fn config(self, config: &'static str) -> One {
        One { config, ..self }
    }

    fn gives(self, gives: &'static str) -> One {
        One { gives, ..self }
    }

    fn change(self, change: impl Fn(&mut Observed) + 'static) -> One {
        let change = Rc::new(change);
        One { change, ..self }
    }

    fn written(self) -> One {
        One {
            written: true,
            ..self
        }
    }

    fn private(self, private: &'static [&'static str]) -> One {
        One { private, ..self }
    }

    fn recorded(self, source: &Source) -> (Plan, Observed) {
        let all = source.all_lines();
        let mut so_far = BTreeSet::new();
        let mut snapshot = |ran: Vec<u32>| {
            so_far.extend(ran.iter().copied());
            let code = |n: u32| source.text.lines().nth(n as usize - 1).unwrap_or_default();
            let not_run = all.difference(&so_far).map(|&n| (n, code(n).to_string()));
            let total = FileTotal {
                lines: all.len() as u32,
                ran: so_far.len() as u32,
                partly: vec![],
                not_run: not_run.collect(),
                ..FileTotal::default()
            };
            Some(Snapshot {
                last: BTreeMap::from([(source.file.to_string(), ran)]),
                total: BTreeMap::from([(source.file.to_string(), total)]),
                ..Snapshot::default()
            })
        };
        let start = Step {
            snapshot: snapshot(vec![]),
            ok: true,
            ..Step::default()
        };
        let mut cases = Vec::new();
        let mut runs = Vec::new();
        for (at, case) in self.cases.into_iter().enumerate() {
            let name = format!("case {at}");
            let of_case = Case {
                function: case.function.into(),
                name: name.clone(),
                faults: case.faults,
                expect: case.expect,
                ..Case::default()
            };
            cases.push(match self.written {
                true => of_case,
                false => of_case.clean(),
            });
            let mut ran: Vec<u32> = source
                .scan
                .functions
                .keys()
                .flat_map(|id| {
                    let lines = source.lines(id).into_iter();
                    let own = id == case.function && !case.step.refused && !case.cached;
                    let runs = move |mark: Option<&str>| match mark {
                        Some(mark) => case.marks.contains(&mark),
                        None => own || case.marks.contains(&id.as_str()),
                    };
                    lines.filter(move |(_, mark)| runs(*mark)).map(|(n, _)| n)
                })
                .collect();
            let after_second = case.after.map(|marks| {
                let lines = source.scan.functions.keys().flat_map(|id| source.lines(id));
                let has = |mark: Option<&str>| mark.is_some_and(|mark| marks.contains(&mark));
                let lines: BTreeSet<u32> = lines
                    .filter(|(_, mark)| has(*mark))
                    .map(|(n, _)| n)
                    .collect();
                BTreeMap::from([(source.file.to_string(), lines.into_iter().collect())])
            });
            let of_tasks = source.lines_of_tasks().into_iter();
            let has = |mark: Option<&str>| case.marks.contains(&mark.unwrap_or("task"));
            ran.extend(of_tasks.filter(|(_, mark)| has(*mark)).map(|(n, _)| n));
            ran.sort_unstable();
            ran.dedup();
            runs.push(Recorded {
                function: case.function.into(),
                case: name,
                with_mocks: false,
                step: Step {
                    snapshot: snapshot(ran),
                    after_second,
                    ..case.step
                },
            });
        }
        let ids = || source.scan.functions.keys();
        let detail = |id: &String| {
            let private = Json::Bool(self.private.contains(&id.as_str()));
            Json::Object(Obj::from_iter([("private".to_string(), private)]))
        };
        let mut observed = Observed {
            worker: "w".into(),
            tool: Some(source.tool),
            has_source: true,
            test: Given {
                env: json("{}"),
                config: json(self.config),
            },
            start: Started {
                mine: ids().cloned().collect(),
                step: start,
            },
            catalog: ids().map(|id| (id.clone(), detail(id))).collect(),
            cases,
            runs,
            lines_left: Some(BTreeMap::new()),
            ..Observed::default()
        };
        (self.change)(&mut observed);
        let read = Read {
            name: "w".into(),
            scan: source.scan.clone(),
            compose: Given::default(),
            test: observed.test.clone(),
            no_code: [(source.file.to_string(), source.no_code())].into(),
        };
        let cases = observed.cases.clone();
        let mut plan = Plan::new("w", observed.tool, cases, &[read], &IndexMap::new());
        plan.run = self.name.into();
        plan.written = self.written;
        if let (Json::Object(gives), Json::Object(more)) = (&mut plan.gives, json(self.gives)) {
            gives.extend(more);
        }
        (plan, observed)
    }
}

fn check_all(runs: Vec<(Plan, Observed)>) -> Checked {
    futures::executor::block_on(fx_fixture::check_all(runs)).expect("the replay")
}

fn check(source: &Source, runs: &[One]) -> Checked {
    let runs = runs.iter().map(|one| one.clone().recorded(source));
    let runs = runs.flat_map(|(plan, run)| match plan.written {
        true => vec![(plan, run)],
        false => runs_of(plan, run),
    });
    check_all(runs.collect())
}

fn entry<'a>(checked: &'a Checked, id: &str) -> &'a Obj {
    let functions = checked.interface.get("functions").and_then(Json::as_array);
    let entries = functions.expect("functions").iter();
    let mut of = entries
        .filter_map(Json::as_obj)
        .filter(|entry| entry.get("id").and_then(Json::as_str) == Some(id));
    of.next().expect("the function")
}

fn grade(checked: &Checked, id: &str) -> String {
    let grade = entry(checked, id).get("grade").and_then(Json::as_str);
    grade.expect("a grade").to_string()
}

/// `cases` of `w::f` in the result.
fn cases_of_f(checked: &Checked) -> Option<i64> {
    let list = serde_json::from_str::<serde_json::Value>(&checked.list_text()).expect("the list");
    list["functions"]["w::f"]["cases"].as_i64()
}

/// The grade of `w::f` with these runs, in this order and in the other one: it is the same.
fn grade_of_f(source: &Source, runs: &[One]) -> String {
    let checked = check(source, runs);
    // For a test that fails.
    println!("{:#?}\n{:#?}", checked.error_texts(), checked.warnings);
    let first = grade(&checked, "w::f");
    let mut other: Vec<One> = runs.to_vec();
    other.reverse();
    for (at, one) in other.iter_mut().enumerate() {
        one.name = [FIRST, "second", "third"][at];
    }
    assert_eq!(grade(&check(source, &other), "w::f"), first, "the order");
    first
}

fn has_warning(checked: &Checked, parts: &[&str]) {
    let has = |text: &&String| parts.iter().all(|part| text.contains(part));
    let texts: Vec<&String> = checked
        .warnings
        .iter()
        .chain(checked.errors.iter().map(|e| &e.text))
        .collect();
    assert!(texts.iter().any(has), "{parts:?}\n{texts:#?}");
}

/// Two arms, and no case of one configuration runs both.
fn two_arms() -> Source {
    Source::new(
        "iii.registerFunction('w::f', async (input) => {\n\
         \x20 if (input.a) {\n\
         \x20   one() // one\n\
         \x20 } else {\n\
         \x20   two() // two\n\
         \x20 }\n\
         \x20 await db.query(q) satisfies Fx<Read<Store>>\n\
         })\n\
         iii.registerFunction('w::g', async () => {\n\
         \x20 other()\n\
         })\n",
    )
}

fn two_functions() -> Source {
    Source::new(
        "iii.registerFunction('w::f', async () => {\n\
         \x20 one()\n\
         })\n\
         iii.registerFunction('w::g', async () => {\n\
         \x20 two()\n\
         })\n",
    )
}

/// A call to the address of the key `api.url`, on a line of its own.
fn at_a_key() -> Source {
    Source::new(
        "type Api = Host<Config<'api.url'>>\n\
         iii.registerFunction('w::f', async (input) => {\n\
         \x20 one() // one\n\
         \x20 await fetch(url) satisfies Fx<Connect<Api>> // two\n\
         })\n",
    )
}

/// A write of the file of the key `store.url`, on a line of its own.
fn at_a_file() -> Source {
    Source::new(
        "type Store = File<Config<'store.url'>>\n\
         iii.registerFunction('w::f', async () => {\n\
         \x20 await db.run(q) satisfies Fx<Write<Store>> // one\n\
         })\n",
    )
}

const API: &str = r#"{"api": {"url": "http://api.mock:80"}}"#;

#[test]
fn a_line_ran_when_it_ran_in_a_run() {
    let source = two_arms();
    let one = run(FIRST, vec![did("w::f", &["one"])]);
    let two = run("other", vec![did("w::f", &["two"])]);
    assert_eq!(grade_of_f(&source, std::slice::from_ref(&one)), "declared");
    assert_eq!(grade_of_f(&source, std::slice::from_ref(&two)), "declared");
    assert_eq!(grade_of_f(&source, &[one, two]), "confirmed");
}

/// LLVM counts an `else` as the `if` without its first part. While a thread waits in the condition, the
/// `else` looks as if it ran. The total at the end of the run says that it did not.
#[test]
fn a_line_whose_total_is_zero_at_the_end_ran_in_no_step() {
    let source = Source::new(
        "iii.registerFunction('w::f', async (input) => {\n\
         \x20 if (input.a) {\n\
         \x20   one() // one\n\
         \x20 } else {\n\
         \x20   console.log('two') // two\n\
         \x20 }\n\
         \x20 await db.query(q) satisfies Fx<Read<Store>>\n\
         })\n",
    );
    let clean = || run(FIRST, vec![did("w::f", &["one"])]);
    let waits = |marks| did("w::f", marks).waits();
    let written = || run(FIRST, vec![waits(&["two"]), waits(&["one"])]).written();
    assert_eq!(grade_of_f(&source, &[clean(), written()]), "confirmed");
    let two = (1..).zip(source.text.lines());
    let two = two.filter(|(_, code)| code.ends_with("// two"));
    let two: Vec<u32> = two.map(|(n, _)| n).collect();
    let written = written().change(move |run| {
        let last = run.runs[1].step.snapshot.as_mut().expect("a snapshot");
        let total = last.total.get_mut("w.ts").expect("w.ts");
        total.ran -= two.len() as u32;
        total
            .not_run
            .extend(two.iter().map(|n| (*n, String::new())));
    });
    assert_eq!(grade_of_f(&source, &[clean(), written]), "declared");
}

/// The same `else` on the line of its `if`: LLVM has the counts 1 and 1 while the thread waits, and 1 and 0
/// at the end. The line ran only in part.
#[test]
fn an_else_on_the_line_of_its_wait_did_not_run() {
    let source = Source::rust(
        "struct Api;\n\
         impl Host for Api {\n\
         \x20   const ADDRESS: Address = Address::Config { key: \"api.url\", default: None };\n\
         }\n\
         fn main() {\n\
         \x20   iii.register_function(\"w::f\", RegisterFunction::new_async(f));\n\
         }\n\
         async fn f(input: In) -> Out {\n\
         \x20   purge(&input.one);\n\
         \x20   let Ok(note) = input.rx.recv() else { return purge(&input.two) }; // two\n\
         }\n\
         fn purge(host: &str) -> Out {\n\
         \x20   open(host).fx::<Connect<Api>>()\n\
         }\n",
    );
    let code = "let Ok(note) = input.rx.recv() else { return purge(&input.two) }; // two";
    let at = source.text.lines().position(|line| line.trim() == code);
    let line = at.expect("the line") as u32 + 1;
    let column = 5 + code.find("purge").expect("the call") as u32;
    let part = move |step: &mut Step| {
        let call = NotCalled {
            line,
            column,
            name: "purge".into(),
            code: code.into(),
        };
        let snapshot = step.snapshot.as_mut().expect("a snapshot");
        let total = snapshot.total.get_mut("src/main.rs").expect("the file");
        total.not_run.retain(|(n, _)| *n != line);
        total.ran = total.lines - 1 - total.not_run.len() as u32;
        total.partly = vec![(line, code.to_string())];
        total.not_called = vec![call.clone()];
        let last = snapshot.last.get("src/main.rs");
        if last.is_some_and(|lines| lines.contains(&line)) {
            snapshot.not_called.insert("src/main.rs".into(), vec![call]);
        }
    };
    let f = |marks| did("w::f", marks).connects("api.mock");
    let clean = move || {
        let one = run(FIRST, vec![f(&["two"])]).config(API);
        one.change(move |run| part(&mut run.runs[0].step))
    };
    let of = |runs: &[One]| grade(&check(&source, runs), "w::f");
    assert_eq!(of(&[clean()]), "declared");
    let written = run(FIRST, vec![f(&["two"]).waits(), f(&[])]).config(API);
    let written = written
        .written()
        .change(move |run| part(&mut run.runs[1].step));
    assert_eq!(of(&[clean(), written]), "declared");
}

/// The missing lines of two runs are never crossed: a line that one run does not know is missing.
#[test]
fn a_line_that_no_run_shows_did_not_run() {
    let source = two_arms();
    let one = run(FIRST, vec![did("w::f", &["one"])]);
    // The other run has no case of the function: no list of it says that line `two` is missing.
    let elsewhere = run("other", vec![did("w::g", &[])]);
    assert_eq!(
        grade_of_f(&source, &[one.clone(), elsewhere.clone()]),
        "declared"
    );
    // The coverage of the other run does not have the file, has none of the lines that did not run
    // in the first one, or has nothing.
    let changes: [fn(&mut Observed); 3] = [
        |run| {
            snapshots(run, |snapshot| {
                (snapshot.last.clear(), snapshot.total.clear()).1
            })
        },
        |run| {
            snapshots(run, |snapshot| {
                let total = snapshot.total.get_mut("w.ts").expect("w.ts");
                total.lines = total.ran;
                total.not_run.clear();
            })
        },
        |run| {
            for run in &mut run.runs {
                run.step.snapshot = None;
            }
        },
    ];
    for change in changes {
        for other in [one.clone(), elsewhere.clone()] {
            let other = One {
                name: "other",
                ..other.change(change)
            };
            assert_eq!(grade_of_f(&source, &[one.clone(), other]), "declared");
        }
    }
}

fn snapshots(run: &mut Observed, change: fn(&mut Snapshot)) {
    let cases = run.runs.iter_mut().map(|run| &mut run.step);
    let steps = std::iter::once(&mut run.start.step).chain(cases);
    steps
        .filter_map(|step| step.snapshot.as_mut())
        .for_each(change);
}

/// The numbers of the lines of a file that the coverage does not know in one run can be of another
/// text: they prove nothing, and the other run does not make the file exact.
#[test]
fn a_file_that_is_not_exact_in_a_run_keeps_its_functions_declared() {
    let source = two_arms();
    let one = run(FIRST, vec![did("w::f", &["one"])]);
    let two = run("other", vec![did("w::f", &["one", "two"])]);
    assert_eq!(
        grade_of_f(&source, &[one.clone(), two.clone()]),
        "confirmed"
    );
    let two = two.change(|run| {
        snapshots(run, |snapshot| {
            snapshot.total.get_mut("w.ts").expect("w.ts").lines += 1;
        })
    });
    assert_eq!(grade_of_f(&source, &[one, two]), "declared");
}

/// Work after the last case shows where a line ran, and it is no proof of a function.
#[test]
fn a_line_that_ran_after_the_last_case_did_not_run_in_a_case() {
    let source = two_arms();
    let one = |name| run(name, vec![did("w::f", &["one"])]);
    let late = one("other")
        .change(|run| run.lines_left = Some(BTreeMap::from([("w.ts".into(), vec![9])])));
    assert_eq!(grade_of_f(&source, &[one(FIRST), late]), "declared");
}

/// What happens in one run counts, also when the other run ran each line with no fault.
#[test]
fn a_fault_of_one_run_counts() {
    fn refused(run: &mut Observed, by: Option<&str>) {
        run.refusals.refused.push(Refused {
            action: RefusedAction::Call,
            worker: Some("w".into()),
            namespace: "default".into(),
            function_id: Some("sandbox::exec".into()),
            caller_function_id: by.map(String::from),
            id: None,
            during: Some("w::f".into()),
        });
    }
    /// Of no function: at the start and in a case.
    fn background(run: &mut Observed) {
        let call = EngineCall {
            function_id: "ghost::run".into(),
            namespace: "default".into(),
            nobody: true,
            ..EngineCall::default()
        };
        run.start.step.engine.push(call.clone());
        run.runs[0].step.engine.push(call);
    }
    let source = two_arms();
    let quiet = || run(FIRST, vec![did("w::f", &["one", "two"]), did("w::g", &[])]);
    assert_eq!(
        grade_of_f(&source, &[quiet(), quiet_as("other")]),
        "confirmed"
    );
    fn quiet_as(name: &'static str) -> One {
        run(name, vec![did("w::f", &["one", "two"]), did("w::g", &[])])
    }
    type Change = fn(&mut Observed);
    let cases: [(Change, &str, &str); 6] = [
        (
            |run| refused(run, Some("w::f")),
            "declared",
            "sandbox::exec",
        ),
        (|run| refused(run, None), "declared", "sandbox::exec"),
        (background, "declared", "ghost::run"),
        (
            |run| run.refusals.gone = true,
            "unknown",
            "stopped while the check ran",
        ),
        (|run| run.refused = true, "unknown", "refused a client"),
        (
            |run| {
                let why = "its observer called it, and the call failed".to_string();
                run.refusals.events.insert("w::f".into(), why);
            },
            "declared",
            "its observer called it",
        ),
    ];
    for (change, wanted, text) in cases {
        let bad = quiet_as("other").change(change);
        assert_eq!(
            grade_of_f(&source, &[quiet(), bad.clone()]),
            wanted,
            "{text}"
        );
        has_warning(
            &check(&source, &[quiet(), bad.clone()]),
            &[text, "run `other`"],
        );
        // Two runs with one fault: its text is there once.
        let twice = check(&source, &[quiet().change(change), bad]);
        let texts = twice
            .warnings
            .iter()
            .chain(twice.errors.iter().map(|error| &error.text));
        assert!(!texts.into_iter().any(|text| text.contains("run `other`")));
    }
}

/// The worker makes a call in no function at the start of one run and in a case of the other one: the
/// step that has it is there by chance.
#[test]
fn a_call_of_the_background_in_two_runs_is_of_no_function() {
    fn call() -> EngineCall {
        EngineCall {
            function_id: "ghost::run".into(),
            namespace: "default".into(),
            nobody: true,
            ..EngineCall::default()
        }
    }
    let source = two_arms();
    let quiet = |name| run(name, vec![did("w::f", &["one", "two"]), did("w::g", &[])]);
    let at_start = quiet(FIRST).change(|run| run.start.step.engine.push(call()));
    let in_a_case = quiet("other").change(|run| run.runs[1].step.engine.push(call()));
    // `w::f` has nothing of it when one run alone has the call.
    assert_eq!(
        grade_of_f(&source, &[at_start.clone(), quiet("other")]),
        "confirmed"
    );
    assert_eq!(
        grade_of_f(&source, &[at_start.clone(), in_a_case.clone()]),
        "declared"
    );
    has_warning(
        &check(&source, &[at_start, in_a_case]),
        &["ghost::run", "in no function"],
    );
}

/// The interface.json of a worker with `stock::take`, which does one thing.
fn a_stock(worker: &str, kind: &str) -> (String, Obj) {
    let text = format!(
        r#"{{"worker": "{worker}", "functions": [{{"id": "stock::take", "grade": "confirmed",
             "effects": [{{"kind": "{kind}", "name": "{worker}:Rows", "evidence": "seen"}}]}}]}}"#
    );
    let file = json(&text).as_obj().expect("an object").clone();
    (worker.to_string(), file)
}

/// What the called `stock::take` does, in the entry of `w::f`: the kind and the name of each item.
fn of_the_call(checked: &Checked) -> Vec<(String, String)> {
    let text = |item: &Obj, key: &str| {
        let value = item.get(key).and_then(Json::as_str);
        value.unwrap_or_default().to_string()
    };
    let effects = entry(checked, "w::f").get("effects");
    let effects = effects.and_then(Json::as_array).expect("effects");
    let items = effects.iter().filter_map(Json::as_obj);
    let of_call = items.filter(|item| item.contains_key("from"));
    of_call
        .map(|item| (text(item, "kind"), text(item, "name")))
        .collect()
}

/// `w::f` calls `stock::take`, and two workers have it, each one in another run. The effects of one of
/// them are not the ones of the function: the list has none of the two, and says that it does not know.
#[test]
fn a_called_function_has_one_worker_in_all_the_runs() {
    fn has(run: &mut Observed, function: &str, worker: &str) {
        run.registered.insert(function.into(), worker.into());
    }
    let source = Source::new(
        "iii.registerFunction('w::f', async (input) => {\n\
         \x20 await iii.call({ function_id: 'stock::take', payload: input })\n\
         })\n\
         iii.registerFunction('w::g', async () => {\n\
         \x20 other()\n\
         })\n",
    );
    let calls = || did("w::f", &[]).with(|step| step.calls.push("stock::take".into()));
    let of = |name, change| run(name, vec![calls(), did("w::g", &[])]).change(change);
    let small: fn(&mut Observed) = |run| has(run, "stock::take", "small");
    let large: fn(&mut Observed) = |run| has(run, "stock::take", "large");
    let checked = |runs: &[One]| {
        let with_files = |(mut plan, run): (Plan, Observed)| {
            plan.files = [a_stock("small", "read"), a_stock("large", "delete")].into();
            (plan, run)
        };
        let runs = runs.iter().map(|one| one.clone().recorded(&source));
        check_all(runs.map(with_files).collect())
    };
    let not_known = [("unknown".to_string(), String::new())];
    let between = "registered it in the run";

    let same = checked(&[of(FIRST, small), of("other", small)]);
    let read = [("read".to_string(), "small:Rows".to_string())];
    assert_eq!(of_the_call(&same), read);
    assert!(!same.warnings.iter().any(|text| text.contains(between)));

    for (runs, first, second) in [
        ([of(FIRST, small), of("other", large)], "small", "large"),
        ([of(FIRST, large), of("other", small)], "large", "small"),
        // The run with what a case breaks counts too.
        (
            [of(FIRST, small), of("other", large).written()],
            "small",
            "large",
        ),
    ] {
        let checked = checked(&runs);
        assert_eq!(of_the_call(&checked), not_known, "{first}, then {second}");
        let parts = [
            "stock::take: ",
            &format!("`{first}` {between} `default`"),
            &format!("`{second}` {between} `other`"),
        ];
        let of_it = |text: &&String| parts.iter().all(|part| text.contains(part));
        let found = checked.warnings.iter().filter(of_it).count();
        assert_eq!(found, 1, "{:#?}", checked.warnings);
        assert_eq!(grade(&checked, "w::g"), "confirmed");
    }

    // An own function that another worker has in one run: what a call of it does there is not known.
    let own: fn(&mut Observed) = |run| has(run, "w::g", "w");
    let not_own: fn(&mut Observed) = |run| has(run, "w::g", "large");
    let checked = checked(&[of(FIRST, own), of("other", not_own)]);
    assert_eq!(grade(&checked, "w::g"), "unknown");
    has_warning(
        &checked,
        &["w::g: ", "`large` registered it in the run `other`"],
    );
}

/// Two workers have `stock::take`, and only `small` has an interface.json. What `large` does is not
/// known, so the file of `small` does not count: for `w::f`, which calls it, for `w::h`, which calls
/// `w::f`, and for `w::k`, which gets to it through another worker. A check with no run does not know
/// the workers, and does not read the file again.
#[test]
fn a_called_function_does_not_take_the_file_of_another_worker() {
    let source = Source::new(
        "iii.registerFunction('w::f', async (input) => {\n\
         \x20 await iii.call({ function_id: 'stock::take', payload: input })\n\
         })\n\
         iii.registerFunction('w::h', async (input) => {\n\
         \x20 await iii.call({ function_id: 'w::f', payload: input })\n\
         })\n\
         iii.registerFunction('w::k', async (input) => {\n\
         \x20 await iii.call({ function_id: 'shop::sell', payload: input })\n\
         })\n",
    );
    let cases = || {
        let calls = |id: &'static str, called: &str| {
            did(id, &[]).with(|step| step.calls.push(called.into()))
        };
        vec![
            calls("w::f", "stock::take"),
            calls("w::h", "w::f"),
            calls("w::k", "shop::sell"),
        ]
    };
    let of = |name, worker: Option<&'static str>| {
        run(name, cases()).change(move |run| {
            run.registered.insert("shop::sell".into(), "shop".into());
            if let Some(worker) = worker {
                run.registered.insert("stock::take".into(), worker.into());
            }
        })
    };
    let shop = r#"{"worker": "shop", "functions": [{"id": "shop::sell", "grade": "confirmed",
        "effects": [{"kind": "call", "function": "stock::take", "evidence": "seen"}]}]}"#;
    let shop = json(shop).as_obj().expect("an object").clone();
    let files: IndexMap<String, Obj> =
        [a_stock("small", "read"), ("shop".to_string(), shop)].into();
    let checked = |runs: &[One]| {
        let with_files = |(mut plan, run): (Plan, Observed)| {
            plan.files = files.clone();
            (plan, run)
        };
        let runs = runs.iter().map(|one| one.clone().recorded(&source));
        check_all(runs.map(with_files).collect())
    };
    // The kind of each item of `stock::take`, and its grade.
    let of_stock = |checked: &Checked, id: &str| -> Vec<(String, String)> {
        let effects = entry(checked, id).get("effects");
        let items = effects.and_then(Json::as_array).expect("effects").iter();
        let from = |item: &Obj| item.get("from").and_then(Json::as_obj).cloned();
        let text = |of: &Obj, key: &str| of.get(key).and_then(Json::as_str).map(str::to_string);
        items
            .filter_map(Json::as_obj)
            .filter_map(|item| Some((text(item, "kind")?, from(item)?)))
            .filter(|(_, from)| text(from, "function").as_deref() == Some("stock::take"))
            .map(|(kind, from)| (kind, text(&from, "grade").expect("a grade")))
            .collect()
    };
    let is = |kind: &str, grade: &str| [(kind.to_string(), grade.to_string())];
    let relinked = |checked: &Checked| {
        let relinked = iii_compose::fx::list::relink(&checked.interface, &files, false);
        relinked.map(|(interface, _)| dumps(&Json::Object(interface)))
    };
    let (small, large) = (Some("small"), Some("large"));

    // The file is the one of the worker, or the run does not show the worker.
    for runs in [
        vec![of(FIRST, small)],
        vec![of(FIRST, None)],
        vec![of(FIRST, small), of("b", small)],
    ] {
        let checked = checked(&runs);
        for id in ["w::f", "w::h", "w::k"] {
            assert_eq!(of_stock(&checked, id), is("read", "confirmed"), "{id}");
        }
        let same = dumps(&Json::Object(checked.interface.clone()));
        assert_eq!(relinked(&checked), Some(same));
    }

    for (runs, warning) in [
        (
            vec![of(FIRST, small), of("b", large)],
            ["stock::take: ", "`large` registered it in the run `b`"],
        ),
        (
            vec![of(FIRST, large), of("b", small)],
            ["stock::take: ", "`small` registered it in the run `b`"],
        ),
        (
            vec![of(FIRST, small), of("b", large).written()],
            ["stock::take: ", "`large` registered it in the run `b`"],
        ),
        (
            vec![of(FIRST, large)],
            [
                "`stock::take` is in the interface.json of `small`",
                "`large` registered it",
            ],
        ),
    ] {
        let checked = checked(&runs);
        for id in ["w::f", "w::h", "w::k"] {
            assert_eq!(
                of_stock(&checked, id),
                is("unknown", "unknown"),
                "{id}, {warning:?}"
            );
        }
        has_warning(&checked, &warning);
        let of_it = |text: &&String| text.contains("stock::take");
        assert_eq!(
            checked.warnings.iter().filter(of_it).count(),
            1,
            "{:#?}",
            checked.warnings
        );
        assert_eq!(relinked(&checked), None, "{warning:?}");
    }
}

/// The file was made when no file had `stock::take`. Now one has it: only a run says which worker
/// registers the function.
#[test]
fn a_check_with_no_run_takes_no_new_file_of_a_called_function() {
    let source = Source::new(
        "iii.registerFunction('w::f', async (input) => {\n\
         \x20 await iii.call({ function_id: 'stock::take', payload: input })\n\
         })\n",
    );
    let calls = did("w::f", &[]).with(|step| step.calls.push("stock::take".into()));
    let checked = check(&source, &[run(FIRST, vec![calls])]);
    let not_known = [("unknown".to_string(), String::new())];
    assert_eq!(of_the_call(&checked), not_known);
    let relinked = |files: &[(String, Obj)]| {
        let files = files.iter().cloned().collect();
        let relinked = iii_compose::fx::list::relink(&checked.interface, &files, false);
        relinked.map(|(interface, _)| dumps(&Json::Object(interface)))
    };
    let same = Some(dumps(&Json::Object(checked.interface.clone())));
    let (name, mut of_no_source) = a_stock("small", "read");
    let Some(Json::Array(functions)) = of_no_source.get_mut("functions") else {
        panic!("functions");
    };
    let Json::Object(take) = &mut functions[0] else {
        panic!("stock::take");
    };
    take.insert("effects".into(), Json::Null);
    assert_eq!(relinked(&[]), same);
    assert_eq!(relinked(&[(name, of_no_source)]), same);
    assert_eq!(relinked(&[a_stock("small", "read")]), None);
}

/// The first case has a mock. The last case is its step without it, which fails.
fn then_without(run: &mut Observed) {
    let mock = json(r#"{"type": "http", "host": "a.mock", "port": 80}"#);
    run.cases[0]
        .mocks
        .push(mock.as_obj().cloned().expect("a mock"));
    let last = run.runs.len() - 1;
    run.cases.truncate(last);
    run.runs[0].with_mocks = true;
    run.runs[last].case = run.runs[0].case.clone();
    let step = &mut run.runs[last].step;
    (step.ok, step.error) = (false, Some("no peer".into()));
}

/// With a list of the engine that is not true, a function can skip what it does. Its line did not run
/// then, or the step without the mock shows the effect.
#[test]
fn a_list_of_the_engine_that_is_not_true_confirms_no_function() {
    let list = "engine::workers::list";
    let source = Source::new(
        "type Api = Host<'api.mock', 80>\n\
         iii.registerFunction('w::f', async (input) => {\n\
         \x20 const { workers } = await iii.trigger('engine::workers::list', {})\n\
         \x20 if (workers.length > 0) {\n\
         \x20   await get(input) satisfies Fx<Connect<Api>> // send\n\
         \x20 }\n\
         })\n",
    );
    let asks = |marks| {
        did("w::f", marks).with(|step| {
            step.engine.push(EngineCall {
                function_id: list.into(),
                ..EngineCall::default()
            });
        })
    };
    let with = |without: Did| {
        let one = run(FIRST, vec![asks(&[]), without]).change(|run| {
            then_without(run);
            let mock = r#"{"type": "function", "function": "engine::workers::list", "response": {"result": {"workers": []}}}"#;
            run.cases[0].mocks = vec![json(mock).as_obj().cloned().expect("a mock")];
            let step = &mut run.runs[1].step;
            (step.ok, step.error) = (true, None);
        });
        check(&source, &[one])
    };
    let skipped = with(asks(&[]));
    assert_eq!(grade(&skipped, "w::f"), "declared", "{:?}", skipped.errors);
    assert!(skipped.list_text().contains("\"not_reached\""));
    let shown = with(asks(&["send"]).connects("api.mock"));
    assert_eq!(grade(&shown, "w::f"), "confirmed", "{:?}", shown.errors);
    // An effect that no type says is an ERROR, also when only the step without the mock shows it.
    let other = with(asks(&["send"]).connects("spy.example"));
    assert_eq!(grade(&other, "w::f"), "unknown");
}

/// The lines of the run of a case without its mocks, which fails after it passed with them.
#[test]
fn a_line_that_ran_only_without_the_mocks_of_a_case_that_failed_needs_a_run_that_proves_it() {
    let source = Source::new(
        "iii.registerFunction('w::f', async (input) => {\n\
         \x20 one() // one\n\
         \x20 two() // two\n\
         })\n",
    );
    let both = |name| {
        let cases = vec![did("w::f", &["two"]), did("w::f", &["one"])];
        run(name, cases).change(then_without)
    };
    let one = check(&source, &[both(FIRST)]);
    assert_eq!(grade(&one, "w::f"), "declared", "{:?}", one.warnings);
    let two = [both(FIRST), both("other")];
    assert_eq!(grade_of_f(&source, &two), "declared");
    let proves = run("other", vec![did("w::f", &["one"])]);
    assert_eq!(grade_of_f(&source, &[both(FIRST), proves]), "confirmed");
}

/// With no answer of a server, a call on the line can do less than it does with one: the line counts
/// when it hides nothing, or when a step ran it in which each server answered.
#[test]
fn a_line_that_ran_only_with_no_answer_of_a_server_can_hide_an_effect() {
    let source = |line: &str| {
        Source::new(&format!(
            "type Api = Host<'api.mock', 80>\n\
             iii.registerFunction('w::f', async (input) => {{\n\
             \x20 await get(input) satisfies Fx<Connect<Api>> // one\n\
             \x20 {line} // two\n\
             }})\n"
        ))
    };
    let f = |marks| did("w::f", marks).connects("api.mock");
    let refused = f(&["one", "two"]).with(|step| {
        let mut flow = step.found[0].clone();
        (flow.action, flow.count) = ("refused".into(), 1);
        step.found.push(flow);
    });
    let no_mock = f(&["one", "two"]).with(|step| {
        step.requests.push(Request {
            kind: "http".into(),
            host: "api.mock".into(),
            port: 80,
            ..Request::default()
        });
    });
    let no_name = f(&["one", "two"]).with(|step| step.dns_only.push("api.mock".into()));
    let same = |run: One| run;
    let without = |run: One| run.change(then_without);
    type Change<'a> = &'a dyn Fn(One) -> One;
    let steps: [(&str, Did, Change); 4] = [
        ("refused", refused, &same),
        ("no mock", no_mock, &same),
        ("no name", no_name, &same),
        ("without the mocks", f(&["one", "two"]), &without),
    ];
    let confirmed = ("confirmed".to_string(), vec![]);
    for (what, last, change) in steps {
        let of = |line: &str, more: &'static [&'static str]| {
            let one = change(run(FIRST, vec![f(&["one"]), last.clone()]));
            let other = run("other", vec![f(more)]);
            grade_and_not_seen(&check(&source(line), &[one, other]), "w::f")
        };
        let hides = "await store.del('x1')";
        let (grade, why) = of(hides, &["one"]);
        assert_eq!(grade, "declared", "{what}");
        assert!(why[0].contains("the call at w.ts:8:"), "{what}: {why:?}");
        assert!(
            why[0].contains("a server gave the worker no answer"),
            "{what}: {why:?}"
        );
        assert_eq!(of("console.error('down')", &["one"]), confirmed, "{what}");
        assert_eq!(of(hides, &["one", "two"]), confirmed, "{what}");
        // A line that no case ran holds the function already: the text says only that.
        let more = format!("early() // early\n  {hides}");
        let not_reached = ("declared".to_string(), vec![]);
        assert_eq!(of(&more, &["one"]), not_reached, "{what}");
    }
    // No mock can answer over TLS: the function can be `confirmed` with a mock of the host.
    let tls = f(&["one", "two"]).with(|step| {
        step.requests.push(Request {
            kind: "http".into(),
            host: "api.mock".into(),
            port: 443,
            tls: true,
            ..Request::default()
        });
    });
    let checked = check(&source("await store.del('x1')"), &[run(FIRST, vec![tls])]);
    assert_eq!(grade_and_not_seen(&checked, "w::f"), confirmed);
}

/// Nobody had a function that the worker called. It got an error, and not what the function gives, so a
/// line after the call can do less. The line of the call hides nothing: the engine saw it.
#[test]
fn a_line_that_ran_only_when_nobody_had_a_called_function_can_hide_an_effect() {
    let request = "{ function_id: 'feed::last', payload: {} }";
    let on_one_line = format!("await iii.trigger({request}).catch(() => null) // one");
    let on_three =
        format!("await iii // one\n    .trigger({request}) // one\n    .catch(() => null) // one");
    let source_of = |call: &str, line: &str| {
        Source::new(&format!(
            "type Api = Host<'api.mock', 80>\n\
             iii.registerFunction('w::f', async (input) => {{\n\
             \x20 await get(input) satisfies Fx<Connect<Api>>\n\
             \x20 const last = {call}\n\
             \x20 {line} // two\n\
             }})\n"
        ))
    };
    let source = |line: &str| source_of(&on_one_line, line);
    let calls = |id: &'static str, no_error: Option<bool>| {
        did("w::f", &["one", "two"])
            .connects("api.mock")
            .with(|step| {
                step.engine.extend(no_error.map(|no_error| EngineCall {
                    function_id: id.into(),
                    namespace: "default".into(),
                    caller_function: Some("w::f".into()),
                    nobody: true,
                    no_error,
                    ..EngineCall::default()
                }));
            })
    };
    let f = |no_error| calls("feed::last", no_error);
    let of = |line: &str, cases: Vec<Did>| {
        grade_and_not_seen(&check(&source(line), &[run(FIRST, cases)]), "w::f")
    };
    let confirmed = ("confirmed".to_string(), vec![]);
    let hides = "await store.del('x1')";
    let (grade, why) = of(hides, vec![f(Some(false))]);
    assert_eq!((&*grade, why.len()), ("declared", 1), "{why:?}");
    let text = "ran only in the case `case 0` of w::f, where nobody has `feed::last`, which the worker \
                called: add a case of this function that runs it, with a mock of it";
    assert!(why[0].starts_with("the call at w.ts:9:"), "{why:?}");
    assert!(why[0].ends_with(text), "{why:?}");
    // The worker waits for no answer, or a mock gave it one.
    assert_eq!(of(hides, vec![f(Some(true))]), confirmed);
    assert_eq!(of(hides, vec![f(Some(false)), f(None)]), confirmed);
    for line in ["console.error('down')", "return { known: last !== null }"] {
        assert_eq!(of(line, vec![f(Some(false))]), confirmed, "{line}");
        let three = check(
            &source_of(&on_three, line),
            &[run(FIRST, vec![f(Some(false))])],
        );
        assert_eq!(grade_and_not_seen(&three, "w::f"), confirmed, "{line}");
    }
    // Another object has a method with the name of the one of the SDK.
    let (grade, why) = of("await store.call('DEL', 'x1')", vec![f(Some(false))]);
    assert_eq!((&*grade, why.len()), ("declared", 1), "{why:?}");
    // The scan does not know if this is a call of the SDK. The engine saw one call, and it is `iii.trigger`.
    let (grade, why) = of("await read.call(input)", vec![f(Some(false))]);
    assert_eq!((&*grade, why.len()), ("declared", 1), "{why:?}");
    let two = f(Some(false)).with(|step| step.calls.push("feed::scan".into()));
    assert_eq!(of("await iii.call(input)", vec![two]).0, "confirmed");
    // One of the two is of another object, and the scan does not say which one.
    let in_it = format!("await store.call('DEL', (await iii.trigger({request})).id)");
    assert_eq!(of(&in_it, vec![f(Some(false))]).0, "declared");
    let ask = format!("await iii.trigger({request}).catch(() => null)");
    let two = format!("console.error({ask}, {ask})");
    assert_eq!(of(&two, vec![f(Some(false))]), confirmed);
    let hides_too = "await store.call('DEL', 'x1')";
    let far = format!("{}{hides_too}", "null // one\n  ".repeat(10));
    // The worker gives the method a name of its own: `trigger` is the call of the SDK too, and not a later
    // `.call`. With another name, the check does not find the call, and only looks on the next lines.
    for (given, line, wanted) in [
        ("trigger", "return { known: last !== null }", "confirmed"),
        ("trigger", hides_too, "declared"),
        ("trigger: send", &far, "declared"),
    ] {
        let name = given.rsplit(' ').next().expect("a name");
        let source = source_of(
            &format!("await {name}({request}).catch(() => null) // one"),
            line,
        );
        let head = "const iii = registerWorker()\n";
        let text = source.text.split_once(head).expect("the head").1;
        let source = Source::new(&format!("const {{ {given} }} = iii\n{text}"));
        let checked = check(&source, &[run(FIRST, vec![f(Some(false))])]);
        let (grade, why) = grade_and_not_seen(&checked, "w::f");
        assert_eq!(grade, wanted, "{given}, {line}: {why:?}");
        if line == hides_too || line == far {
            let at = source.text.lines().position(|of| of.contains(hides_too));
            let place = format!("w.ts:{}:", at.expect("the line") + 1);
            assert!(why.iter().any(|why| why.contains(&place)), "{why:?}");
        }
    }
    // The engine calls the queue for the worker, and no mock answers that call.
    let queue = calls("engine::queue::enqueue", Some(false));
    let (grade, why) = of(hides, vec![queue]);
    assert_eq!((&*grade, why.len()), ("declared", 1), "{why:?}");
    let text = "where nobody has `engine::queue::enqueue`, which the worker called: add a case of this \
                function that runs it, in a run with a worker that has it";
    assert!(why[0].ends_with(text), "{why:?}");
}

/// The function only asks, and nobody has the called one: it gets an error, and has nothing to hide. Each
/// way to write the call of the SDK is free, with the action of a queue in it or before it.
#[test]
fn a_function_that_only_asks_keeps_its_grade_when_nobody_had_the_called_one() {
    let of = |source: &Source, id: &str| {
        let case = did("w::f", &[]).connects("api.mock").with(|step| {
            step.engine.push(EngineCall {
                function_id: id.into(),
                namespace: "default".into(),
                caller_function: Some("w::f".into()),
                nobody: true,
                no_error: false,
                ..EngineCall::default()
            });
        });
        let file = source.file;
        // The start ran the line that registers the handler.
        let run = run(FIRST, vec![case]).config(API).change(move |run| {
            let snapshot = run.start.step.snapshot.as_mut().expect("a snapshot");
            snapshot.last.insert(file.into(), vec![7]);
        });
        grade_and_not_seen(&check(source, &[run]), "w::f")
    };
    let confirmed = ("confirmed".to_string(), vec![]);
    let ask = "{ function_id: 'feed::last', payload: { id: input.id } }";
    let job = "function_id: 'feed::scan', payload: input";
    let queue = "TriggerAction.Enqueue({ queue: 'jobs' })";
    for (id, body) in [
        (
            "feed::last",
            format!("const note = await iii.trigger({ask}).catch(() => null)\n  return {{ note }}"),
        ),
        (
            "feed::last",
            format!(
                "const note = await iii.trigger<object, {{ path?: string }}>({ask}).catch(() => null)\n\
                 \x20 return {{ note }}"
            ),
        ),
        (
            "feed::last",
            format!(
                "const note = await iii\n    .trigger<object, {{ path?: string }}>({ask})\n\
                 \x20   .catch((): {{ path?: string }} => ({{}}))\n  return {{ known: note.path !== undefined }}"
            ),
        ),
        (
            "feed::last",
            "const note = await ask<Note>(iii, input.id).catch(() => null)\n  return { note }".into(),
        ),
        // The scan does not read these ids. The second call has a declaration.
        (
            "feed::last",
            "const note = await iii.trigger({ function_id: input.target, payload: input }).catch(() => null)\n\
             \x20 return { note }"
                .into(),
        ),
        (
            "feed::last",
            "const note = (await iii\n    .trigger({ function_id: input.target, payload: input })\n\
             \x20   .catch(() => null)) satisfies Fx<Call<Last>>\n  return { note }"
                .into(),
        ),
        (
            "feed::last",
            format!(
                "let known = true\n  try {{\n    await iii.trigger({ask})\n  }} catch {{\n\
                 \x20   known = false\n  }}\n  return {{ known }}"
            ),
        ),
        (
            "engine::queue::enqueue",
            format!(
                "const job = await iii\n    .trigger({{ {job}, action: {queue} }})\n\
                 \x20   .catch(() => null)\n  return {{ sent: job !== null }}"
            ),
        ),
        (
            "engine::queue::enqueue",
            format!(
                "const action = {queue}\n\
                 \x20 const job = await iii.trigger({{ {job}, action }}).catch(() => null)\n\
                 \x20 return {{ sent: job !== null }}"
            ),
        ),
        (
            "engine::queue::enqueue",
            "const job = await iii.trigger({\n    function_id: 'feed::scan',\n    payload: input,\n\
             \x20   action: CallAction.Enqueue({ queue: 'jobs' }),\n  }).catch(() => null)\n\
             \x20 return { sent: job !== null }"
                .into(),
        ),
    ] {
        let source = Source::new(&format!(
            "import {{ CallAction, TriggerAction }} from 'iii-sdk'\n\
             type Api = Host<Config<'api.url'>>\n\
             const ask = async <T,>(iii, id) =>\n\
             \x20 await iii.trigger<object, object>({{ function_id: 'feed::last', payload: {{ id }} }})\n\
             iii.registerFunction('w::f', async (input) => {{\n\
             \x20 await get(input) satisfies Fx<Connect<Api>>\n\
             \x20 {body}\n\
             }})\n\
             type Last = Fn<'feed::last'>\n"
        ));
        assert_eq!(of(&source, id), confirmed, "{body}");
    }
    let request = |id: &str, action: &str| {
        format!(
            "TriggerRequest {{\n            function_id: \"{id}\".into(),\n\
             \x20           payload: input,\n            action: {action},\n\
             \x20           timeout_ms: None,\n        }}"
        )
    };
    for (id, body) in [
        (
            "feed::last",
            format!(
                "let note = iii\n        .trigger({})\n        .await;\n    note.is_ok()",
                request("feed::last", "None")
            ),
        ),
        (
            "engine::queue::enqueue",
            "let request = iii_sdk::CallRequest::new(\"feed::scan\", input).timeout(WAIT);\n\
             \x20   iii.call(request.action(CallAction::Enqueue { queue: QUEUE })).await.is_ok()"
                .into(),
        ),
        (
            "engine::queue::enqueue",
            format!(
                "let action = TriggerAction::Enqueue {{ queue: \"jobs\".to_string() }};\n\
                 \x20   iii.trigger({}).await.is_ok()",
                request("feed::scan", "Some(action)")
            ),
        ),
        (
            "feed::last",
            format!(
                "let request = TriggerRequest {{\n        payload: json!({{\n{}        }}),\n\
                 \x20       function_id: \"feed::last\".into(),\n        action: None,\n\
                 \x20       timeout_ms: None,\n    }};\n    iii.trigger(request).await.is_ok()",
                "            \"id\": input,\n".repeat(9)
            ),
        ),
    ] {
        let source = Source::rust(&format!(
            "struct Api;\n\
             impl Host for Api {{\n\
             \x20   const ADDRESS: Address = Address::Config {{ key: \"api.url\", default: None }};\n\
             }}\n\
             fn main() {{\n\
             \x20   iii.register_function(\"w::f\", RegisterFunction::new_async(f));\n\
             }}\n\
             async fn f(input: Value) -> bool {{\n\
             \x20   open(&input).fx::<Connect<Api>>().await;\n\
             \x20   {body}\n\
             }}\n"
        ));
        assert_eq!(of(&source, id), confirmed, "{body}");
    }
}

/// The worker asks the second server only when the first one is down: no case shows that line with the two
/// up. So the type on the call and an answer of the second server are enough.
#[test]
fn a_second_server_that_answers_shows_what_its_line_does() {
    let f = |marks| did("w::f", marks).connects("api.mock");
    let confirmed = ("confirmed".to_string(), vec![]);
    let failover = |second: &str| {
        Source::new(&format!(
            "type Api = Host<'api.mock', 80>\n\
             type Other = Host<'other.mock', 80>\n\
             iii.registerFunction('w::f', async (input) => {{\n\
             \x20 try {{\n\
             \x20   return await get(input) satisfies Fx<Connect<Api>> // one\n\
             \x20 }} catch {{\n\
             \x20   return {second} // two\n\
             \x20 }}\n\
             }})\n"
        ))
    };
    let first = || f(&["one"]);
    let down = |did: Did| {
        did.with(|step| {
            step.found[0].action = "refused".into();
        })
    };
    let second = "await other.get(input) satisfies Fx<Connect<Other>>";
    let of = |second: &str, cases: Vec<Did>| {
        let source = failover(second);
        grade_and_not_seen(&check(&source, &[run(FIRST, cases)]), "w::f")
    };
    let both = || down(f(&["one", "two"])).connects("other.mock");
    assert_eq!(of(second, vec![first(), both()]), confirmed);
    // The two are down, or a call on the line has no type.
    let none = both().with(|step| step.found[1].action = "refused".into());
    let (grade, why) = of(second, vec![first(), none]);
    assert_eq!(grade, "declared");
    assert!(
        why[0].contains("a server gave the worker no answer"),
        "{why:?}"
    );
    let more = "await other.get(await store.del('x1')) satisfies Fx<Connect<Other>>";
    let (grade, why) = of(more, vec![first(), both()]);
    assert_eq!((&*grade, why.len()), ("declared", 1), "{why:?}");
    // No case for the second server.
    assert_eq!(of(second, vec![first()]).0, "declared");
    // The two servers on one line: each call needs its own answer.
    let source = Source::new(
        "type Api = Host<'api.mock', 80>\n\
         type Other = Host<'other.mock', 80>\n\
         iii.registerFunction('w::f', async (input) => {\n\
         \x20 return (await get(input) satisfies Fx<Connect<Api>>) ?? \
         (await other.get(input) satisfies Fx<Connect<Other>>) // one\n\
         })\n",
    );
    let of = |cases: Vec<Did>| grade_and_not_seen(&check(&source, &[run(FIRST, cases)]), "w::f");
    let both = || down(f(&["one"])).connects("other.mock");
    assert_eq!(of(vec![first(), both()]), confirmed);
    let (grade, why) = of(vec![both()]);
    assert_eq!((&*grade, why.len()), ("declared", 1), "{why:?}");
}

/// `w::f` never runs the line itself: only `w::g` does, and there the server of `w::g` gave no answer or
/// one. A line that can do nothing hides nothing, so it counts also when `w::f` does not list the server.
#[test]
fn a_line_of_another_function_with_no_answer_of_a_server_counts_when_it_can_do_nothing() {
    let source = |line: &str, lists: bool| {
        let api = match lists {
            true => "await get(input) satisfies Fx<Connect<Api>>",
            false => "keep(input) satisfies Fx<Write<Store>>",
        };
        Source::new(&format!(
            "type Api = Host<'api.mock', 80>\n\
             async function tell(input) {{\n\
             \x20 if (input.late) {line} // late\n\
             }}\n\
             iii.registerFunction('w::f', async (input) => {{\n\
             \x20 {api}\n\
             \x20 await tell(input)\n\
             }})\n\
             iii.registerFunction('w::g', async (input) => {{\n\
             \x20 await get(input) satisfies Fx<Connect<Api>>\n\
             \x20 await tell(input)\n\
             }})\n"
        ))
    };
    const NOTHING: &str = "console.error('down')";
    const ACTS: &str = "await store.del('x1')";
    const NO_ANSWER: Option<&str> = Some("a server gave the worker no answer");
    const OF_G: Option<&str> = Some("ran only in the case");
    for (line, lists, answers, why) in [
        (NOTHING, false, true, None),
        (NOTHING, false, false, None),
        (NOTHING, true, false, None),
        (ACTS, true, true, None),
        (ACTS, true, false, NO_ANSWER),
        (ACTS, false, true, OF_G),
        (ACTS, false, false, OF_G),
    ] {
        let f = did("w::f", &[]);
        let f = if lists { f.connects("api.mock") } else { f };
        let g = did("w::g", &["late"]).connects("api.mock").with(|step| {
            if !answers {
                step.found[0].action = "refused".into();
            }
        });
        let checked = check(&source(line, lists), &[run(FIRST, vec![f, g])]);
        let (grade, texts) = grade_and_not_seen(&checked, "w::f");
        let name = format!("{line}, lists: {lists}, answers: {answers}: {texts:?}");
        let wanted = why.map_or("confirmed", |_| "declared");
        assert_eq!(grade, wanted, "{name}");
        assert_eq!(texts.len(), usize::from(why.is_some()), "{name}");
        assert!(why.is_none_or(|why| texts[0].contains(why)), "{name}");
    }
}

/// The case `case <at>` has a mock that answers with an error: of an HTTP server, or of a function.
/// Without it the case does nothing and fails.
fn error_answer(run: &mut Observed, at: usize, of: &str) {
    let mock = json(&match of.contains("::") {
        true => format!(
            r#"{{"type": "function", "function": "{of}", "response": {{"error": {{"code": "NO"}}}}}}"#
        ),
        false => format!(
            r#"{{"type": "http", "host": "{of}", "port": 80, "response": {{"status": 500}}}}"#
        ),
    });
    let case = &mut run.cases[at];
    case.mocks.push(mock.as_obj().cloned().expect("a mock"));
    let mut steps = run.runs.iter_mut();
    let with = steps.find(|run| run.case == case.name).expect("a step");
    with.with_mocks = true;
    let mut without = with.clone();
    without.with_mocks = false;
    without.step.found.clear();
    (without.step.ok, without.step.error) = (false, Some("no peer".into()));
    without.step.snapshot.as_mut().expect("lines").last.clear();
    run.runs.push(without);
}

fn an_error_path() -> Source {
    Source::new(
        "type Api = Host<'api.mock', 80>\n\
         type Other = Host<'other.mock', 80>\n\
         iii.registerFunction('w::f', async (input) => {\n\
         \x20 await get(input) satisfies Fx<Connect<Api>> // one\n\
         \x20 console.log('after') // two\n\
         })\n\
         iii.registerFunction('w::g', async () => {\n\
         \x20 await get(1) satisfies Fx<Connect<Other>>\n\
         })\n",
    )
}

/// The line behind an error that a mock answers counts for a function that states what the mock
/// answers for. The client of a server can keep the error of an earlier case, and then do nothing
/// for this line; the SDK keeps no error of a call.
#[test]
fn a_line_behind_an_error_answer_needs_a_type_of_what_is_broken() {
    let source = an_error_path();
    let with = |change: fn(&mut Observed)| {
        let one = did("w::f", &["one"]).connects("api.mock");
        let other = || did("w::g", &[]).connects("other.mock");
        let cases = vec![other(), other(), one, did("w::f", &["one", "two"])];
        check(&source, &[run(FIRST, cases).change(change)])
    };
    let alone = with(|run| error_answer(run, 3, "api.mock"));
    assert_eq!(grade(&alone, "w::f"), "confirmed");
    let after_a_call = with(|run| {
        error_answer(run, 1, "vault::read");
        error_answer(run, 3, "api.mock");
    });
    assert_eq!(grade(&after_a_call, "w::f"), "confirmed");
    let after_a_request = with(|run| {
        error_answer(run, 1, "other.mock");
        error_answer(run, 3, "api.mock");
    });
    let of_another = with(|run| error_answer(run, 3, "other.mock"));
    for (checked, before) in [
        (after_a_request, " and after the case `case 1`"),
        (of_another, ""),
    ] {
        assert_eq!(grade(&checked, "w::f"), "declared");
        let needs = format!(
            "(case `case 3`){before}: to count, the function needs a type of other.mock:80"
        );
        let reasons = checked.list_text();
        assert!(reasons.contains(&needs), "{needs}\n{reasons}");
    }
}

/// `w::g` runs while the call of `w::f` waits, and its type explains what it does. So a line that it
/// can have run says nothing of `w::f`, and no line does when the worker did something then that
/// `w::f` does not list.
#[test]
fn a_line_that_a_second_call_can_have_run_does_not_count() {
    // `of_g`: more code of `w::g`. The last line is of `w::f` only.
    let source = |of_f: &str, of_g: &str| {
        Source::new(&format!(
            "type Log = File<'/work/m.log'>\n\
             type Main = Host<'main.test', 80>\n\
             async function keep(input) {{\n\
             \x20 if (input.log) await append(input) // log\n\
             }}\n\
             iii.registerFunction('w::g', async (input) => {{\n\
             \x20 await append(1) satisfies Fx<Write<Log>>\n\
             \x20 {of_g}\n\
             }})\n\
             iii.registerFunction('w::h', async (input) => {{\n\
             \x20 await append(2) satisfies Fx<Write<Log>>\n\
             \x20 await keep(input)\n\
             }})\n\
             iii.registerFunction('w::f', async (input) => {{\n\
             \x20 await iii.call({{ function_id: 'store::put', payload: {{}} }})\n\
             \x20 {of_f}\n\
             \x20 await keep(input)\n\
             \x20 if (input.late) return {{ late: true }} // late\n\
             }})\n",
        ))
    };
    let put = |marks| did("w::f", marks).with(|step| step.calls.push("store::put".into()));
    let logs = |did: Did| did.writes("/work/m.log");
    let of_plan = |source: &Source, first: Did, meets: Did, change: fn(&mut Plan)| {
        // Its use keeps the line of the helper from the count for `w::f`.
        let others = [did("w::g", &[]), logs(did("w::h", &["log"]))];
        let clean = run(FIRST, [&[first, put(&[])][..], &others].concat());
        let written = run(FIRST, vec![meets]).written();
        let runs = [clean, written].map(|one| {
            let (mut plan, run) = one.recorded(source);
            change(&mut plan);
            (plan, run)
        });
        let checked = check_all(runs.into());
        (grade_and_not_seen(&checked, "w::f"), checked.error_texts())
    };
    let of = |source: &Source, first, meets| of_plan(source, first, meets, |_| ());
    let counts = |source: &Source, first: Did, meets: Did| {
        let good = ("confirmed".to_string(), vec![]);
        assert_eq!(of(source, first, meets), (good, vec![]));
    };
    let lowers = |source: &Source, first: Did, meets: Did, line: &str, reason: &str| {
        let ((grade, why), errors) = of(source, first, meets);
        assert_eq!((grade.as_str(), errors), ("declared", vec![]), "{why:?}");
        let mut texts = why.iter();
        let has_it = texts.any(|one| one.contains(line) && one.contains(reason));
        assert!(has_it, "{line}, {reason}: {why:?}");
    };
    let (late, both) = (put(&["late"]), put(&["log"]));
    let of_g = "and `w::g`, which `during` calls there, can have run it";
    let write = "(write of the file /work/m.log) at the time of `w::g`";
    // The line of the helper, which `w::g` ran. Then the ones that ran it for `w::g`: what it calls by
    // its code, and what the engine called for it.
    let plain = source("", "await keep(input)");
    let runs = put(&["late", "w::g", "log"]);
    lowers(
        &plain,
        late.clone(),
        runs.clone().meets(|g| g),
        "w.ts:8",
        of_g,
    );
    lowers(&plain, late.clone(), runs.meets(logs), "w.ts:8", of_g);
    let calls = source(
        "",
        "await iii.call({ function_id: 'w::h', payload: input })",
    );
    let runs = || put(&["late", "w::g", "w::h", "log"]);
    let meets = runs().meets(|g| g.sends("w::h"));
    lowers(&calls, late.clone(), meets, "w.ts:8", of_g);
    let meets = runs().meets(|g| g.with(|step| step.reached.push("w::h".into())));
    lowers(&source("", ""), late.clone(), meets, "w.ts:8", of_g);
    // The check has no code of `w::g`.
    let runs = put(&["late", "w::g", "log"]).meets(|g| g);
    let ((grade, why), _) = of_plan(&plain, late.clone(), runs, |plan| {
        plan.handlers.as_mut().expect("handlers").remove("w::g");
    });
    assert_eq!(grade, "declared", "{why:?}");
    let not_known = "`w::g`, whose code or calls the check does not know, can have run it";
    assert!(why.iter().any(|one| one.contains(not_known)), "{why:?}");
    // A line of `w::f` only. `w::g` did nothing, it called another worker, or it called `w::f` again.
    let its = || put(&["w::g", "late"]);
    counts(&plain, both.clone(), its().meets(|g| g));
    let vault = source(
        "",
        "await iii.call({ function_id: 'vault::read', payload: {} })",
    );
    counts(
        &vault,
        both.clone(),
        its().meets(|g| g.sends("vault::read")),
    );
    let again = |g: Did| {
        g.sends("w::f")
            .with(|step| step.reached.push("w::f".into()))
    };
    counts(&plain, both.clone(), its().meets(again));
    // The worker did something that only `w::g` lists, or that nobody knows.
    let main = |g: Did| g.connects("main.test");
    lowers(&plain, both.clone(), its().meets(logs), "w.ts:22", write);
    lowers(
        &plain,
        both.clone(),
        its().meets(|g| logs(again(g))),
        "w.ts:22",
        write,
    );
    let to_main = source("", "await ask() satisfies Fx<Connect<Main>>");
    let connection = "(tcp main.test:80) at the time of `w::g`";
    lowers(
        &to_main,
        both.clone(),
        its().meets(main),
        "w.ts:22",
        connection,
    );
    let nested = |g: Did| g.with(|step| step.second.push(Second::default()));
    lowers(
        &plain,
        both.clone(),
        its().meets(nested),
        "w.ts:22",
        "at the time of `w::g`",
    );
    // The line with the type did not run: nothing explains it.
    let (_, errors) = of(&plain, both.clone(), put(&["late"]).meets(logs));
    let of_f = "w::f: write of the file /work/m.log: seen, no type on a line that ran";
    assert!(errors.iter().any(|one| one == of_f), "{errors:?}");
    // `w::f` lists it too.
    let lists = source(
        "await append(3) satisfies Fx<Write<Log>>",
        "await keep(input)",
    );
    counts(&lists, both.writes("/work/m.log"), its().meets(logs));
}

/// Two functions with one helper, and only the case of `w::g` has the error of the server.
#[test]
fn a_shared_line_behind_an_error_answer_needs_each_use_of_the_step() {
    let of = |line: &str, change: fn(Did) -> Did, broken: fn(&mut Observed)| {
        let source = Source::new(&format!(
            "type Api = Host<'api.mock', 80>\n\
             type Out = Folder<'/work/out/'>\n\
             async function ask(input) {{\n\
             \x20 await get(input) satisfies Fx<Connect<Api>>\n\
             \x20 {line} // down\n\
             }}\n\
             iii.registerFunction('w::f', async (input) => {{\n\
             \x20 await ask(input)\n\
             }})\n\
             iii.registerFunction('w::g', async (input) => {{\n\
             \x20 await ask(input)\n\
             \x20 await writeFile('/work/out/x', '') satisfies Fx<Write<Out>> // write\n\
             }})\n"
        ));
        let g = |marks| did("w::g", marks).connects("api.mock");
        let cases = vec![
            did("w::f", &[]).connects("api.mock"),
            g(&["write"]).writes("/work/out/x"),
            change(g(&["down"])),
        ];
        let checked = check(&source, &[run(FIRST, cases).change(broken)]);
        grade_and_not_seen(&checked, "w::f")
    };
    let api = |run: &mut Observed| error_answer(run, 2, "api.mock");
    let log = "console.error('down')";
    assert_eq!(of(log, |did| did, api), ("confirmed".into(), vec![]));
    type Bad = (
        &'static str,
        fn(Did) -> Did,
        fn(&mut Observed),
        &'static str,
    );
    let bad: [Bad; 4] = [
        // The step did more, and the function does not list it.
        (
            log,
            |did| did.writes("/work/out/x"),
            api,
            "does not list (write of the file /work/out/x)",
        ),
        // A line with a type ran, and the check did not see its effect: the error can hide it.
        (
            log,
            |did| Did {
                marks: &["down", "write"],
                ..did
            },
            api,
            "does not list (`Write<Out>` at w.ts:16)",
        ),
        // The client of the server can keep the error, and do nothing for this line.
        (
            "console.error(await store.del('x1'))",
            |did| did,
            api,
            "which can hide what these do",
        ),
        // The function does not state what the mock answers for.
        (
            log,
            |did| did,
            |run| error_answer(run, 2, "vault::read"),
            "the function needs a call of `vault::read`",
        ),
    ];
    for (line, change, broken, why) in bad {
        let (grade, reasons) = of(line, change, broken);
        assert_eq!(grade, "declared", "{why}");
        assert!(
            reasons.iter().any(|one| one.contains(why)),
            "{why}: {reasons:?}"
        );
    }
}

/// A line that can have no effect can give another line its path: here from the arguments of `w::g`, or
/// from the error of a server in its case.
#[test]
fn a_line_that_chooses_the_path_for_another_line_needs_a_case_of_the_function() {
    let source = Source::new(
        "type Api = Host<'api.mock', 80>\n\
         type Data = Folder<'/work/data/'>\n\
         type Out = Folder<'/work/out/'>\n\
         async function save(input) {\n\
         \x20 let path = '/work/data/x'\n\
         \x20 await get(input) satisfies Fx<Connect<Api>>\n\
         \x20 path = '/work/out/x' // other\n\
         \x20 await writeFile(path, '') satisfies Fx<Write<Data>>\n\
         }\n\
         iii.registerFunction('w::f', async (input) => {\n\
         \x20 await save(input)\n\
         })\n\
         iii.registerFunction('w::g', async (input) => {\n\
         \x20 await save(input)\n\
         \x20 await writeFile('/work/out/y', '') satisfies Fx<Write<Out>> // last\n\
         })\n",
    );
    let f = |marks| {
        did("w::f", marks)
            .connects("api.mock")
            .writes("/work/data/x")
    };
    let g = |marks, path| match path {
        "" => did("w::g", marks).connects("api.mock"),
        _ => did("w::g", marks).connects("api.mock").writes(path),
    };
    let of = |path, broken: fn(&mut Observed)| {
        let cases = vec![f(&[]), g(&[], "/work/data/x"), g(&["other"], path)];
        let checked = check(&source, &[run(FIRST, cases).change(broken)]);
        grade_and_not_seen(&checked, "w::f")
    };
    let steps: [fn(&mut Observed); 2] = [|_| {}, |run| error_answer(run, 2, "api.mock")];
    for broken in steps {
        let (grade, why) = of("/work/out/x", broken);
        assert_eq!(grade, "declared");
        let of_g = "w.ts:11 ran only";
        let place = "does not list (write of the file /work/out/x)";
        let mut why_all = why.iter();
        assert!(
            why_all.any(|one| one.contains(of_g) && one.contains(place)),
            "{why:?}"
        );
    }
    // The error stopped the case of `w::g` before the write, so it has nothing that `w::f` does not
    // list.
    let (grade, why) = of("", |run| error_answer(run, 2, "api.mock"));
    let needs = "w.ts:11 ran only with a fault in the case `case 2`, and gives a value to other lines: \
                 add a case of this function that runs it";
    assert_eq!((&grade[..], why), ("declared", vec![needs.to_string()]));
}

/// `w::f` ran the line, and no case of it ran the last part, as the error of a `?`. That another
/// function ran this part is no reason against `w::f`. A call in the part is one, as `save` of
/// `.map_err(|e| save(e))?`: with the error of a server, or in a good case of the other function.
#[test]
fn a_line_that_ran_in_part_does_not_need_the_part_that_another_function_ran() {
    let source = Source::new(
        "type Api = Host<'api.mock', 80>\n\
         type Out = Folder<'/work/out/'>\n\
         async function ask(input) {\n\
         \x20 await get(input) satisfies Fx<Connect<Api>>\n\
         \x20 if (input.down) await store.del('x1') // down\n\
         }\n\
         iii.registerFunction('w::f', async (input) => {\n\
         \x20 await ask(input)\n\
         })\n\
         iii.registerFunction('w::g', async (input) => {\n\
         \x20 await ask(input)\n\
         \x20 await writeFile('/work/out/x', '') satisfies Fx<Write<Out>>\n\
         })\n",
    );
    let call = NotCalled {
        line: 9,
        column: 25,
        name: ".del".into(),
        code: source.text.lines().nth(8).expect("the line").into(),
    };
    assert!(call.code.contains("if (input.down) await store.del('x1')"));
    // The case 0 is of `w::f`, 1 and 2 are of `w::g`, and in 2 the server answers with an error. Only
    // that step ran the line in full, or also 1 (`in_1`).
    let of = |marks, in_1: bool, with_call: bool, no_count: Option<&Risk>| {
        let g = || {
            did("w::g", &["down"])
                .connects("api.mock")
                .writes("/work/out/x")
        };
        let f = did("w::f", marks).connects("api.mock");
        let (mut plan, mut run) = run(FIRST, vec![f, g(), g()]).recorded(&source);
        error_answer(&mut run, 2, "api.mock");
        plan.cases = run.cases.clone();
        if let Some(risk) = no_count {
            let risk = Risk {
                line: 9,
                ..risk.clone()
            };
            plan.risks = [("w.ts".to_string(), vec![risk])].into();
        }
        let is_in_part = |one: &&mut Recorded| !one.with_mocks && !(in_1 && one.case != "case 0");
        for one in run.runs.iter_mut().filter(is_in_part) {
            let snapshot = one.step.snapshot.as_mut().expect("lines");
            let total = snapshot.total.get_mut("w.ts").expect("the file");
            total.partly.push((9, String::new()));
            if with_call {
                total.not_called.push(call.clone());
                let off = snapshot.not_called.entry("w.ts".into());
                off.or_default().push(call.clone());
            }
        }
        grade_and_not_seen(&check_all(runs_of(plan, run)), "w::f")
    };
    let good = ("confirmed".to_string(), vec![]);
    assert_eq!(of(&["down"], false, false, None), good);
    assert_eq!(of(&["down"], true, false, None), good);
    // Nothing says that the call of a Go worker did not run, nor the code of a cursor.
    let folder = tempfile::tempdir().expect("a folder");
    let go = "package main\n\n\
              func save(ctx context.Context, in In) (any, error) {\n\
              \treturn nil, run(in.Urgent, func() error { return os.Remove(in.Path) })\n\
              }\n\n\
              func main() {\n\
              \tclient.RegisterFunction(\"w::f\", save)\n\
              }\n";
    let go = Source::of(folder.path(), "main.go", Tool::GoCover, go.into());
    let js = Source::new(
        "iii.registerFunction('w::f', async (input) => {\n\
         \x20 return input.all ? [...input.rows] : []\n\
         })\n",
    );
    let go = go.scan.risks["main.go"].iter().find(|risk| risk.line == 4);
    let js = js.scan.risks["w.ts"].first();
    let no_count = [go.expect("the call"), js.expect("the rows")];
    assert!(no_count.iter().all(|risk| !risk.is_call), "{no_count:?}");
    for (marks, in_1, with_call, no_count) in [
        (&["down"][..], false, true, None),
        (&["down"], true, true, None),
        (&["down"], false, false, Some(no_count[0])),
        (&["down"], false, false, Some(no_count[1])),
        // `w::f` did not run the line.
        (&[], false, false, None),
        (&[], false, true, None),
        (&[], true, true, None),
    ] {
        let (grade, why) = of(marks, in_1, with_call, no_count);
        assert_eq!(
            grade, "declared",
            "{marks:?} {in_1} {with_call} {no_count:?}"
        );
        assert!(why.iter().any(|one| one.contains("w.ts:9")), "{why:?}");
    }
}

/// What ran after the called function ended is of the function of the case.
#[test]
fn a_line_that_ran_after_the_end_of_a_second_call_counts() {
    let source = |of_g: &str, of_f: &str| {
        Source::new(&format!(
            "type Log = File<'/work/m.log'>\n\
             async function keep(input) {{\n\
             \x20 if (input.log) return // log\n\
             }}\n\
             iii.registerFunction('w::g', async (input) => {{\n\
             \x20 {of_g}\n\
             }})\n\
             iii.registerFunction('w::f', async (input) => {{\n\
             \x20 if (input.first) return {{ first: true }} // first\n\
             \x20 await iii.call({{ function_id: 'store::put', payload: {{}} }})\n\
             \x20 await keep(input)\n\
             \x20 if (input.late) {of_f} // late\n\
             }})\n",
        ))
    };
    let put = |marks| did("w::f", marks).with(|step| step.calls.push("store::put".into()));
    let logs = |did: Did| did.writes("/work/m.log");
    let of = |source: &Source, clean: &'static [&'static str], meets: Did| {
        let clean = run(FIRST, vec![put(clean), did("w::g", &[])]);
        let checked = check(source, &[clean, run(FIRST, vec![meets]).written()]);
        (grade_and_not_seen(&checked, "w::f"), checked.error_texts())
    };
    let counts = |source: &Source, clean: &'static [&'static str], meets: Did| {
        let good = ("confirmed".to_string(), vec![]);
        assert_eq!(of(source, clean, meets), (good, vec![]));
    };
    let lowers =
        |source: &Source, clean: &'static [&'static str], meets: Did, line: &str, reason: &str| {
            let ((grade, why), errors) = of(source, clean, meets);
            assert_eq!((grade.as_str(), errors), ("declared", vec![]), "{why:?}");
            let mut texts = why.iter();
            let has_it = texts.any(|one| one.contains(line) && one.contains(reason));
            assert!(has_it, "{line}, {reason}: {why:?}");
        };
    let typed = "await append(1) satisfies Fx<Write<Log>>";
    let writer = source(typed, "return { late: true }");
    let write = "(write of the file /work/m.log) at the time of `w::g`";
    // The line that sees the change of `w::g`. Without its time, it can have done the write.
    let raced = || put(&["w::g", "late"]).meets(logs);
    lowers(&writer, &["first", "log"], raced(), "w.ts:16", write);
    counts(&writer, &["first", "log"], raced().after(&["late"]));
    // A line that ran before the end of `w::g`.
    let early = put(&["w::g", "first"]).meets(logs).after(&[]);
    lowers(&writer, &["late", "log"], early, "w.ts:13", write);
    // A line of the helper, which `w::g` runs too: by its code, or by an id that nobody knows.
    let helper = || put(&["w::g", "log"]).meets(|g| g);
    let by_code = "and `w::g`, which `during` calls there, can have run it";
    let by_id = "`w::g`, whose code or calls the check does not know, can have run it";
    for (of_g, reason) in [
        ("await keep(input)", by_code),
        ("await iii.call({ function_id: input.id })", by_id),
    ] {
        // With no type in the worker, a line that does not count is an ERROR.
        let source = source(&format!("{of_g}; {typed}"), "return { late: true }");
        lowers(
            &source,
            &["first", "late"],
            helper().after(&[]),
            "w.ts:7",
            reason,
        );
        counts(&source, &["first", "late"], helper().after(&["log"]));
    }
    // The line does what only the type of `w::g` says: the type does not explain it at that time.
    let same = source(typed, "await append(4)");
    for meets in [logs, |g| g] {
        let late = logs(put(&["w::g", "late"])).meets(meets).after(&["late"]);
        let (_, errors) = of(&same, &["first", "log"], late);
        let why = "w::f: write of the file /work/m.log: seen, no type on a line that ran";
        assert_eq!(errors, [why]);
    }
}

/// The function of the case calls a private one while the called one runs: its type explains what it did.
#[test]
fn a_private_function_can_run_at_the_time_of_a_second_call() {
    let source = Source::new(
        "type Log = File<'/work/m.log'>\n\
         type Lost = File<'/work/lost'>\n\
         iii.registerFunction('w::p', async (input) => {\n\
         \x20 await append(3) satisfies Fx<Write<Lost>>\n\
         })\n\
         iii.registerFunction('w::g', async (input) => {\n\
         \x20 await append(1) satisfies Fx<Write<Log>>\n\
         })\n\
         iii.registerFunction('w::f', async (input) => {\n\
         \x20 await iii.call({ function_id: 'store::put', payload: {} })\n\
         \x20 await iii.call({ function_id: 'w::p', payload: {} })\n\
         })\n",
    );
    let f = |marks| {
        did("w::f", marks)
            .with(|step| step.calls.push("store::put".into()))
            .sends("w::p")
    };
    let clean = vec![
        f(&["w::p"]).writes("/work/lost"),
        did("w::g", &[]).writes("/work/m.log"),
    ];
    let of = |marks: &'static [&'static str]| {
        let raced = f(marks).meets(|g| g.writes("/work/m.log").writes("/work/lost"));
        let runs = [run(FIRST, clean.clone()), run(FIRST, vec![raced]).written()];
        check(&source, &runs.map(|one| one.private(&["w::p"]))).error_texts()
    };
    assert_eq!(of(&["w::p", "w::g"]), Vec::<String>::new());
    // It did not run.
    let why = "write of the file /work/lost: seen, no type on a line that ran";
    assert_eq!(
        of(&["w::g"]),
        [format!("w::g: {why}"), format!("w::f: {why}")]
    );
}

/// The worker can do less than it does with an answer that works, and nothing shows it.
#[test]
fn a_function_whose_cases_all_have_an_error_answer_is_declared() {
    let source = an_error_path();
    let only = |more: Vec<Did>| {
        let mut cases = vec![did("w::f", &["one", "two"]).connects("api.mock")];
        cases.extend(more);
        run(FIRST, cases).change(|run| error_answer(run, 0, "api.mock"))
    };
    let checked = check(&source, &[only(vec![])]);
    assert_eq!(grade(&checked, "w::f"), "declared");
    let why = "each case of this function has an error answer: give it one case that works";
    assert!(checked.list_text().contains(why), "{}", checked.list_text());
    assert_eq!(cases_of_f(&checked), Some(1));
    let works = did("w::f", &["one"]).connects("api.mock");
    let two = check(&source, &[only(vec![works.clone()])]);
    assert_eq!(cases_of_f(&two), Some(2));
    let fails = works.clone().fails();
    assert_eq!(grade_of_f(&source, &[only(vec![works])]), "confirmed");
    assert_eq!(grade_of_f(&source, &[only(vec![fails])]), "declared");
}

/// A connection that the type explains in one run, and not in the other one.
#[test]
fn a_thing_with_no_type_in_one_run_is_an_error() {
    let source = at_a_key();
    let right = || did("w::f", &["one", "two"]).connects("api.mock");
    let one = run(FIRST, vec![right()]).config(API);
    let other = run("other", vec![right()]).config(API);
    assert_eq!(grade_of_f(&source, &[one.clone(), other]), "confirmed");
    // The same connection, but the configuration of this run has another address.
    let other = run("other", vec![right()]).config(r#"{"api": {"url": "http://b.mock:80"}}"#);
    assert_eq!(grade_of_f(&source, &[one.clone(), other]), "unknown");
    let other = run("other", vec![right().connects("spy.example")]).config(API);
    let runs = [one, other];
    assert_eq!(grade_of_f(&source, &runs), "unknown");
    let checked = check(&source, &runs);
    let named = |error: &iii_compose::fx::list::Fault| {
        error.text.contains("spy.example") && error.text.ends_with("(run `other`)")
    };
    assert!(checked.errors.iter().any(named), "{:?}", checked.errors);
}

/// The place of an effect must be known in each run where its line ran.
#[test]
fn a_place_is_known_in_each_run_where_its_line_ran() {
    let source = at_a_key();
    let all = || did("w::f", &["one", "two"]).connects("api.mock");
    let known = |name, case| run(name, vec![case]).config(API);
    // In this run the key has no value, and the line ran: the check does not know where it went.
    let no_place = run("other", vec![did("w::f", &["one", "two"])]);
    let runs = [known(FIRST, all()), no_place.clone()];
    assert_eq!(grade_of_f(&source, &runs), "declared");
    has_warning(
        &check(&source, &runs),
        &["api.url", "does not know its place", "run `other`"],
    );
    // It has a value only in the run where the line did not run.
    let runs = [known(FIRST, did("w::f", &["one"])), no_place];
    assert_eq!(grade_of_f(&source, &runs), "declared");
    // The line did not run where the key has no value: that run says nothing of the place.
    let not_there = run("other", vec![did("w::f", &["one"])]);
    let runs = [known(FIRST, all()), not_there.clone()];
    assert_eq!(grade_of_f(&source, &runs), "confirmed");
    // But not when that run does not say if the line ran.
    let changes: [fn(&mut Observed); 5] = [
        // The line ran after the last case, or nobody knows what ran then.
        |run| run.lines_left = Some(BTreeMap::from([("w.ts".into(), vec![8])])),
        |run| run.lines_left = None,
        |run| snapshots(run, |snapshot| snapshot.total.clear()),
        // The coverage has no count for the line: it is in no list.
        |run| {
            snapshots(run, |snapshot| {
                let total = snapshot.total.get_mut("w.ts").expect("w.ts");
                total.not_run.clear();
                total.lines = total.ran;
            })
        },
        |run| {
            snapshots(run, |snapshot| {
                snapshot
                    .total
                    .get_mut("w.ts")
                    .expect("w.ts")
                    .not_run
                    .clear();
            })
        },
    ];
    for change in changes {
        let runs = [known(FIRST, all()), not_there.clone().change(change)];
        assert_eq!(grade_of_f(&source, &runs), "declared");
    }
    // A value that is no address is an ERROR of its run.
    let not_an_address = not_there.config(r#"{"api": {"url": "tcp"}}"#);
    let runs = [known(FIRST, all()), not_an_address];
    assert_eq!(grade_of_f(&source, &runs), "unknown");
    // The list does not show the place of the other run, as if that was all.
    let text = check(&source, &runs).list_text();
    assert!(!text.contains("Connect<Api>"), "{text}");
}

/// A worker that makes its file in `data` makes `data` too.
#[test]
fn a_new_folder_on_the_way_to_a_file_is_of_the_type_of_the_file() {
    let source = at_a_file();
    let f = |changes: &[(&str, &str)]| {
        let files = changes.iter().map(|(detail, path)| FileChange {
            access: "write".into(),
            path: path.to_string(),
            detail: detail.to_string(),
        });
        let files: Vec<FileChange> = files.collect();
        let case = did("w::f", &["one"]).with(|step| step.files = files);
        run(FIRST, vec![case]).config(r#"{"store": {"url": "sqlite:./data/one/a.db"}}"#)
    };
    let folder = |path| ("folder created", path);
    let file = ("created", "/work/data/one/a.db");
    let way = [folder("/work/data"), folder("/work/data/one")];

    let checked = check(&source, &[f(&[way[0], way[1], file])]);
    assert_eq!(grade(&checked, "w::f"), "confirmed");
    assert!(checked.errors.is_empty(), "{:?}", checked.errors);
    let list = dumps(&Json::Object(checked.list.clone()));
    assert!(
        list.contains(r#""evidence": "seen", "made": ["/work/data", "/work/data/one"]"#),
        "{list}"
    );
    let interface = dumps(&Json::Object(checked.interface.clone()));
    assert!(!interface.contains("made"), "{interface}");
    // Its bytes are the ones of a run that made no folder.
    let plain = check(&source, &[f(&[file])]);
    assert_eq!(interface, dumps(&Json::Object(plain.interface)));

    // A folder alone does not show the write.
    let checked = check(&source, &[f(&way)]);
    assert!(checked.errors.is_empty(), "{:?}", checked.errors);
    has_warning(&checked, &["w::f", "its line ran, the test did not see it"]);

    // One more folder beside the way, or another file in it, has no type.
    for other in [
        folder("/work/data/two"),
        folder("/work/other"),
        ("created", "/work/data/b.db"),
        ("changed", "/work/data"),
    ] {
        let checked = check(&source, &[f(&[way[0], way[1], file, other])]);
        assert_eq!(grade(&checked, "w::f"), "unknown", "{other:?}");
        has_warning(&checked, &["w::f: write of the", other.1, "no type"]);
    }
}

/// A key has a value in one of the runs only, or another one in each run. An item has the key, with
/// the value of a run where the line ran: one item for each place.
#[test]
fn a_run_looks_a_place_up_in_its_own_configuration() {
    let source = at_a_key();
    let at = |name, host: &'static str, config| {
        let case = did("w::f", &["one", "two"]).connects(host);
        run(name, vec![case]).config(config)
    };
    let places = |runs: &[One]| {
        let checked = check(&source, runs);
        assert_eq!(
            grade(&checked, "w::f"),
            "confirmed",
            "{:?}",
            checked.warnings
        );
        let list = |list: &Json| list.as_array().expect("a list").to_vec();
        let of_f = list(&checked.interface["functions"])[0].clone();
        let items = list(&of_f.as_obj().expect("w::f")["effects"]).into_iter();
        let items = items.map(|item| item.as_obj().expect("an item").clone());
        let place = |item: Obj| {
            assert_eq!(item["evidence"].as_str(), Some("seen"));
            item["place"].clone()
        };
        items.map(place).collect::<Vec<_>>()
    };
    // The first run does not use the address, and has no value for the key.
    let without = |name| run(name, vec![did("w::f", &["one"])]);
    let api = json(r#"{"config": "api.url", "host": "api.mock", "port": 80}"#);
    let runs = [without(FIRST), at("other", "api.mock", API)];
    assert_eq!(places(&runs), std::slice::from_ref(&api));
    let runs = [at(FIRST, "api.mock", API), without("other")];
    assert_eq!(places(&runs), std::slice::from_ref(&api));
    // Each run uses its own address.
    const B: &str = r#"{"api": {"url": "http://b.mock:80"}}"#;
    let b = json(r#"{"config": "api.url", "host": "b.mock", "port": 80}"#);
    let (first, other) = (at(FIRST, "api.mock", API), at("other", "b.mock", B));
    assert_eq!(places(&[first, other.clone()]), [api.clone(), b.clone()]);
    let (first, same) = (at(FIRST, "b.mock", B), at("same", "b.mock", B));
    let runs = [first, at("api", "api.mock", API), same];
    assert_eq!(places(&runs), [b, api.clone()]);
    // A run with another value where the line did not run says no place.
    let elsewhere = without("other").config(B);
    let runs = [at(FIRST, "api.mock", API), elsewhere];
    assert_eq!(places(&runs), std::slice::from_ref(&api));
    // It ran in no run: the list has the place of the first run with a value, and no other one.
    let nowhere = [without(FIRST).config(API), without("other").config(B)];
    let text = dumps(&Json::Object(check(&source, &nowhere).interface));
    assert!(text.contains("api.mock"), "{text}");
    assert!(!text.contains("b.mock"), "{text}");
    // The line ran in the other run, and the function did not use its address.
    let away = run("other", vec![did("w::f", &["one", "two"])]).config(B);
    let checked = check(&source, &[at(FIRST, "api.mock", API), away]);
    has_warning(
        &checked,
        &[
            "w::f: ",
            "its line ran, the test did not see it",
            "(run `other`)",
        ],
    );
    // The address of the other run is not the place in this one.
    let wrong = at("other", "api.mock", B);
    assert_eq!(
        grade_of_f(&source, &[at(FIRST, "api.mock", API), wrong]),
        "unknown"
    );
    // The coverage of the first run has no count for the line: it can have run there.
    let in_doubt = without(FIRST).change(|run| {
        snapshots(run, |snapshot| {
            let total = snapshot.total.get_mut("w.ts").expect("w.ts");
            total.not_run.clear();
            total.lines = total.ran;
        })
    });
    let runs = [in_doubt, at("other", "api.mock", API)];
    assert_eq!(grade_of_f(&source, &runs), "declared");
    let checked = check(&source, &runs);
    has_warning(
        &checked,
        &["api.url", "does not say if the line ran", "run `default`"],
    );
}

/// A last expression with no `;` has its own line. When only another function of its file ran in the
/// first run, that run has no place for it.
#[test]
fn a_last_expression_has_no_place_of_a_run_where_only_its_file_ran() {
    let source = Source::rust(
        "struct Api;\n\
         impl Host for Api {\n\
         \x20   const ADDRESS: Address = Address::Config { key: \"api.url\", default: None };\n\
         }\n\
         fn main() {\n\
         \x20   iii.register_function(\"w::f\", RegisterFunction::new_async(f));\n\
         \x20   iii.register_function(\"w::g\", RegisterFunction::new_async(g));\n\
         }\n\
         async fn f(input: In) -> Out {\n\
         \x20   open(input).fx::<Connect<Api>>().await\n\
         }\n\
         async fn g(input: In) -> Out {\n\
         \x20   answer(input)\n\
         }\n",
    );
    let first = run(FIRST, vec![did("w::g", &[])]);
    let other = run("other", vec![did("w::f", &[]).connects("api.mock")]).config(API);
    let runs = [first, other];
    assert_eq!(grade_of_f(&source, &runs), "confirmed");
    let checked = check(&source, &runs);
    assert!(checked.warnings.is_empty(), "{:?}", checked.warnings);
    let text = dumps(&Json::Object(checked.interface));
    let place = r#"{"config": "api.url", "host": "api.mock", "port": 80}"#;
    assert_eq!(text.matches(r#""kind": "connect""#).count(), 1, "{text}");
    assert!(text.contains(place), "{text}");
}

/// A table is seen on a test database: in each run where its line ran, and shown in one.
#[test]
fn a_table_is_on_a_test_database_in_each_run_where_its_line_ran() {
    let source = Source::new(
        "type Pg = Host<Config<'db.url'>>\n\
         type Orders = Table<Pg, 'orders'>\n\
         iii.registerFunction('w::f', async (input) => {\n\
         \x20 one() // one\n\
         \x20 await db.query(q) satisfies Fx<Read<Orders>> // two\n\
         })\n",
    );
    const PG: &str = r#"{"db": {"url": "postgres://pg:5432/shop"}}"#;
    const REAL: &str = r#"{"db": {"url": "postgres://db.example:5432/shop"}}"#;
    let all = || did("w::f", &["one", "two"]);
    let shown = run(FIRST, vec![all().reads("pg", Some("orders"))]).config(PG);
    assert_eq!(
        grade_of_f(&source, std::slice::from_ref(&shown)),
        "confirmed"
    );
    // In this run its line ran on a server that is no test database: the check saw nothing.
    let away = run("other", vec![all().reads("pg", None)]).config(REAL);
    let checked = check(&source, &[shown.clone(), away.clone()]);
    assert_eq!(grade_of_f(&source, &[shown.clone(), away]), "declared");
    let not_seen = checked.list_text();
    assert!(not_seen.contains("(run `other`)"), "{not_seen}");
    // Its line did not run there.
    let away = run("other", vec![did("w::f", &["one"])]).config(REAL);
    assert_eq!(grade_of_f(&source, &[shown.clone(), away]), "confirmed");
    // On the test database in the two runs: a case of one of them shows it, or no one does.
    let quiet = |name| run(name, vec![all().reads("pg", None)]).config(PG);
    assert_eq!(
        grade_of_f(&source, &[shown.clone(), quiet("other")]),
        "confirmed"
    );
    assert_eq!(
        grade_of_f(&source, &[quiet(FIRST), quiet("other")]),
        "declared"
    );
    // A statement of one run that nothing explains.
    let unsure = quiet("other").change(|run| {
        let database = &mut run.runs[0].step.databases[0];
        database.complete = false;
        database.unexplained.push("DO $$ ... $$".into());
    });
    assert_eq!(grade_of_f(&source, &[shown.clone(), unsure]), "declared");
    // The start did it, in one of the runs.
    let at_start = run("other", vec![all()]).config(PG).change(|run| {
        let mut seen = did("w::f", &[]).reads("pg", None).step.databases;
        (seen[0].complete, seen[0].unexplained) = (false, vec!["DO $$ ... $$".into()]);
        run.start.step.databases = seen;
    });
    assert_eq!(grade_of_f(&source, &[shown, at_start]), "declared");
    // Its line ran in no run: the list says once that the check cannot see the table.
    let none = |name| run(name, vec![did("w::f", &["one"])]).config(REAL);
    let other = none("other").config(r#"{"db": {"url": "postgres://two.example:5432/shop"}}"#);
    for runs in [vec![none(FIRST)], vec![none(FIRST), other]] {
        let text = check(&source, &runs).list_text();
        let count = text.matches("the check cannot see if the function").count();
        assert_eq!(count, 1, "{text}");
    }
}

/// `w::f` has a type for the service at `api.url`, and the other ones have none.
fn at_a_service() -> Source {
    Source::new(
        "type Api = Host<Config<'api.url'>>\n\
         iii.registerFunction('w::f', async (input) => {\n\
         \x20 one() // one\n\
         \x20 await fetch(url) satisfies Fx<Connect<Api>> // two\n\
         })\n\
         iii.registerFunction('w::g', async (input) => {\n\
         \x20 other()\n\
         })\n\
         iii.registerFunction('w::later', async (input) => {\n\
         \x20 setTimeout(remove, 700)\n\
         })\n",
    )
}

/// What a step saw of the service at `api.mock`.
fn service(why: &[&str]) -> DbSeen {
    DbSeen {
        engine: "service".into(),
        host: "api.mock".into(),
        port: 80,
        complete: true,
        unexplained: why.iter().map(|why| why.to_string()).collect(),
        ..DbSeen::default()
    }
}

/// `w::g`, while the service was in use for a reason that the check does not know.
fn late() -> Did {
    did("w::g", &[]).with(|step| step.databases.push(service(&["was in use later"])))
}

/// `w::g` uses the service, and has no type for it. Late work of another function looks the same.
fn untyped() -> Did {
    let g = did("w::g", &[]).connects("api.mock");
    g.with(|step| step.databases.push(service(&[])))
}

/// What the check cannot say of a service is of each function, but not of one that says that it uses
/// the service: with a type that has the address of the service in that run.
#[test]
fn a_type_names_a_service_with_its_address_in_the_run_of_the_service() {
    const OTHER: &str = r#"{"api": {"url": "http://other.mock:80"}}"#;
    let source = at_a_service();
    let at = |name, host, g: Did| {
        let f = did("w::f", &["one", "two"]).connects(host);
        run(name, vec![f, g])
    };
    let quiet = || did("w::g", &[]);
    let named = |g| at(FIRST, "api.mock", g).config(API);
    let away = |g| at("other", "other.mock", g).config(OTHER);
    assert_eq!(
        grade_of_f(&source, &[named(quiet()), away(quiet())]),
        "confirmed"
    );
    for of_g in [late(), untyped()] {
        let runs = [named(of_g.clone()), away(quiet())];
        assert_eq!(grade_of_f(&source, &runs), "confirmed");
        // In the other run, no type of `w::f` has the address of the service.
        let runs = [named(quiet()), away(of_g)];
        assert_eq!(grade_of_f(&source, &runs), "declared");
        let text = check(&source, &runs).list_text();
        assert!(text.contains("the service api.mock:80"), "{text}");
        assert!(text.contains("(run `other`)"), "{text}");
    }
}

/// A worker can register a function while the cases run, and `interface.json` does not say it. The
/// engine does not know who did it: it can be each function that ran in that run, and no other one.
#[test]
fn a_registration_is_of_each_function_that_ran_in_its_run() {
    fn act(did: Doing) -> fn(&mut Observed) {
        fn add(run: &mut Observed, did: Doing, during: Option<&str>) {
            run.refusals.acts.push(Act {
                did,
                worker: "w".into(),
                function_id: "w::new".into(),
                during: during.map(String::from),
                after: Some("w::g".into()),
            });
        }
        match did {
            Doing::Registered => |run| add(run, Doing::Registered, Some("w::g")),
            Doing::Released => |run| add(run, Doing::Released, Some("w::g")),
            _ => |run| {
                let target = "w::f".into();
                add(run, Doing::Observed { target }, Some("w::g"));
            },
        }
    }
    let late: fn(&mut Observed) = |run| {
        act(Doing::Registered)(run);
        run.refusals.acts[0].during = None;
    };
    let source = two_functions();
    let (f, g) = (|| did("w::f", &[]), || did("w::g", &[]));
    let grades = |runs: &[One]| {
        let checked = check(&source, runs);
        assert!(checked.errors.is_empty(), "{:?}", checked.errors);
        has_warning(&checked, &["w::new"]);
        ["w::f", "w::g"].map(|id| grade(&checked, id))
    };
    // Also when it comes after the answer of the last case.
    for change in [act(Doing::Registered), late] {
        let own = run("claims", vec![g()]).change(change);
        let runs = [run(FIRST, vec![f(), g()]), own.clone()];
        assert_eq!(grades(&runs), ["confirmed", "declared"]);
        assert_eq!(
            grades(&[own, run("other", vec![f()])]),
            ["confirmed", "declared"]
        );
        // `w::f` ran there too, before it or after it.
        for cases in [vec![f(), g()], vec![g(), f()]] {
            let both = run("claims", cases).change(change);
            assert_eq!(grades(std::slice::from_ref(&both)), ["declared"; 2]);
            assert_eq!(grades(&[run(FIRST, vec![f(), g()]), both]), ["declared"; 2]);
        }
        // Other code ran its lines, or the coverage does not say it.
        let by_g = did("w::g", &["w::f"]);
        let by_g = run("claims", vec![by_g]).change(change);
        assert_eq!(grades(&[run(FIRST, vec![f(), g()]), by_g]), ["declared"; 2]);
        let no_end: fn(&mut Observed) = |run| {
            act(Doing::Registered)(run);
            run.lines_left = None;
        };
        let in_doubt = run("claims", vec![g()]).change(no_end);
        assert_eq!(
            grades(&[run(FIRST, vec![f(), g()]), in_doubt]),
            ["declared"; 2]
        );
    }
    // The function that is gone can be one that `w::f` calls, and the target of the new observer
    // reads its event.
    let target = "w::f".into();
    for did in [Doing::Released, Doing::Observed { target }] {
        let own = run("claims", vec![g()]).change(act(did));
        let runs = [run(FIRST, vec![f(), g()]), own];
        assert_eq!(grades(&runs), ["declared"; 2]);
    }
}

/// `w::later` answers, and uses the service in the case of `w::g`, which has the ERROR. The use is of
/// each function that ran in that run, and of none that did not.
#[test]
fn a_late_use_is_of_each_function_that_ran_in_its_run() {
    let source = at_a_service();
    let later = || did("w::later", &[]);
    // `w::later` runs in the first run, where nobody uses the service.
    let first = || run(FIRST, vec![later(), did("w::g", &[])]);
    let grade_of = |id, runs: &[One]| grade(&check(&source, runs), id);
    assert_eq!(grade_of("w::later", &[first()]), "confirmed");
    for of_g in [late(), untyped()] {
        // It did not run in the run of the use.
        let away = || run("other", vec![of_g.clone()]);
        assert_eq!(grade_of("w::later", &[first(), away()]), "confirmed");
        // It ran there: in its own case, in the case of another one, or after the last case.
        let ran = run("other", vec![later(), of_g.clone()]);
        assert_eq!(grade_of("w::later", &[first(), ran]), "declared");
        let of_g_too = Did {
            marks: &["w::later"],
            ..of_g.clone()
        };
        let runs = [first(), run("other", vec![of_g_too])];
        assert_eq!(grade_of("w::later", &runs), "declared");
        // The start runs the first line in part, and the last one: they register the handler.
        let registers = away().change(|run| {
            at_the_start(run, [13, 15]);
            in_part(run, 13);
        });
        assert_eq!(grade_of("w::later", &[first(), registers]), "confirmed");
        // No case calls it in any run: the ERROR has the first line that did not run.
        let nowhere = check(&source, &[run(FIRST, vec![of_g.clone()]), away()]);
        let mut errors = nowhere.errors.iter().map(|error| &error.text);
        let is_it = |text: &String| text.contains("w::later: no case calls it (w.ts:");
        assert!(errors.any(is_it), "{:?}", nowhere.errors);
        // `w::g` has its ERROR, and not the doubt too.
        if of_g.step.databases[0].unexplained.is_empty() {
            let text = check(&source, &[run(FIRST, vec![of_g.clone()])]).list_text();
            assert_eq!(text.matches("was in use").count(), 0, "{text}");
        }
        // In doubt it ran.
        let changes: [fn(&mut Observed); 8] = [
            |run| run.lines_left = Some(BTreeMap::from([("w.ts".into(), vec![14])])),
            |run| run.lines_left = None,
            |run| at_the_start(run, [13, 14]),
            // The start called the handler, so its first line ran in full.
            |run| {
                at_the_start(run, [13, 15]);
                in_full(run, 13);
            },
            |run| run.start.step.snapshot = None,
            |run| snapshots(run, |snapshot| snapshot.total.clear()),
            // The coverage has no count for its body.
            |run| {
                snapshots(run, |snapshot| {
                    let total = snapshot.total.get_mut("w.ts").expect("w.ts");
                    total.not_run.retain(|(line, _)| ![13, 14].contains(line));
                    total.lines = total.ran + total.not_run.len() as u32;
                })
            },
            // It has one only for the first line, which ran in part.
            |run| {
                at_the_start(run, [13, 15]);
                in_part(run, 13);
                snapshots(run, |snapshot| {
                    let total = snapshot.total.get_mut("w.ts").expect("w.ts");
                    total.not_run.retain(|(line, _)| ![14, 15].contains(line));
                    let known = total.partly.len() + total.not_run.len();
                    total.lines = total.ran + known as u32;
                })
            },
        ];
        for (at, change) in changes.into_iter().enumerate() {
            let runs = [first(), away().change(change)];
            assert_eq!(grade_of("w::later", &runs), "declared", "{at}");
        }
        // The run does not say of each line if it ran, and `w::later` has no effect in its code.
        let inexact = away().change(|run| {
            snapshots(run, |snapshot| {
                snapshot.total.get_mut("w.ts").expect("w.ts").lines += 1;
            })
        });
        assert_eq!(grade_of("w::later", &[first(), inexact]), "unknown");
    }
}

/// The code of a macro has no line, and it can answer the call of a function and use a service. So
/// the function ran when a call reached it.
#[test]
fn a_call_that_ran_no_line_of_the_function_entered_it() {
    let source = at_a_service();
    let later = || did("w::later", &[]);
    let first = || run(FIRST, vec![later(), did("w::g", &[])]);
    let grade_of = |runs: &[One]| grade(&check(&source, runs), "w::later");
    let cached = |step: fn(&mut Step)| Did {
        cached: true,
        ..later().with(step)
    };
    let other = |cases| run("other", cases);
    assert_eq!(grade_of(&[first(), other(vec![late()])]), "confirmed");
    // Its own case, also one that fails.
    for case in [cached(|_| {}), cached(|step| step.ok = false)] {
        let runs = [first(), other(vec![case, late()])];
        assert_eq!(grade_of(&runs), "declared");
    }
    // A worker calls it: at the start, in the case of another function, or after the last case.
    let calls: [fn(&mut Observed); 3] = [
        |run| run.start.step.reached.push("w::later".into()),
        |run| run.runs[0].step.reached.push("w::later".into()),
        |run| {
            let after = run.after_last.get_or_insert_default();
            after.reached.push("w::later".into());
        },
    ];
    for call in calls {
        let runs = [first(), other(vec![late()]).change(call)];
        assert_eq!(grade_of(&runs), "declared");
    }
}

/// The start ran the first line of `w::later` in part, and not the line after it. When the first one
/// has only the opener, nobody entered the handler. With code on it, somebody can have.
#[test]
fn a_first_line_with_code_of_the_handler_does_not_show_that_it_did_not_run() {
    for (head, tail, expected) in [
        ("async (input) => {", "})", "confirmed"),
        (
            "async (input) => { if (await remove(input)) {",
            "}})",
            "declared",
        ),
        (
            "async (input) => { remove(input); try {",
            "} catch {}})",
            "declared",
        ),
        (
            "async (input) => { f('}'); if (remove(input)) {",
            "}})",
            "declared",
        ),
        ("async (input = remove()) => {", "})", "declared"),
        ("async (input) =>", ")", "declared"),
        (
            "async (input) => pending(input) || send({ a:",
            "}))",
            "declared",
        ),
        (
            "async (input) => pending(input) && send({ a:",
            "}))",
            "declared",
        ),
        (
            "async (input) => input.now ? remove(input) : send({ a:",
            "}))",
            "declared",
        ),
        (
            "async (input) => redlock.using(input.id, async () => {",
            "}))",
            "declared",
        ),
    ] {
        let source = Source::new(&format!(
            "iii.registerFunction('w::later', {head}\n\
             \x20 other()\n\
             {tail}\n\
             iii.registerFunction('w::g', async (input) => {{\n\
             \x20 other()\n\
             }})\n"
        ));
        let first = run(FIRST, vec![did("w::later", &[]), did("w::g", &[])]);
        let away = run("other", vec![late()]).change(|run| {
            at_the_start(run, [5, 5]);
            in_part(run, 5);
        });
        let checked = check(&source, &[first, away]);
        assert_eq!(grade(&checked, "w::later"), expected, "{head}");
    }
}

/// The line ran in part, from the start to the end of the run.
fn in_part(run: &mut Observed, line: u32) {
    for total in totals(run) {
        let at = total.not_run.iter().position(|(n, _)| *n == line);
        let found = total.not_run.remove(at.expect("the line"));
        total.partly.push(found);
    }
}

/// The line ran in full, from the start to the end of the run.
fn in_full(run: &mut Observed, line: u32) {
    for total in totals(run) {
        total.not_run.retain(|(n, _)| *n != line);
        total.ran += 1;
    }
}

fn totals(run: &mut Observed) -> impl Iterator<Item = &mut FileTotal> {
    let cases = run.runs.iter_mut().map(|run| &mut run.step);
    let steps = std::iter::once(&mut run.start.step).chain(cases);
    let snapshots = steps.filter_map(|step| step.snapshot.as_mut());
    snapshots.filter_map(|snapshot| snapshot.total.get_mut("w.ts"))
}

/// The start ran the lines too.
fn at_the_start(run: &mut Observed, lines: [u32; 2]) {
    let snapshot = run.start.step.snapshot.as_mut().expect("a snapshot");
    snapshot.last.insert("w.ts".into(), lines.to_vec());
}

/// A case that fails lowers its function, in any run, unless the case says that it must fail.
#[test]
fn a_case_that_fails_in_a_run_must_be_planned() {
    let source = two_arms();
    let passes = |name, marks| run(name, vec![did("w::f", marks)]);
    let fails = |name, marks| run(name, vec![did("w::f", marks).fails()]);
    // Line `two` is the refusal: it is on the lines of the function, and a case of it only fails.
    let planned = run("no peer", vec![did("w::f", &["two"]).must_fail()]);
    let runs = [passes(FIRST, &["one"]), planned];
    assert_eq!(grade_of_f(&source, &runs), "confirmed");
    let runs = [passes(FIRST, &["one"]), fails("no peer", &["two"])];
    assert_eq!(grade_of_f(&source, &runs), "declared");
    has_warning(
        &check(&source, &runs),
        &[
            "the case `case 0` of the run `no peer` ended with no peer",
            "say it in the case",
        ],
    );
    let runs = [fails(FIRST, &["one"]), fails("no peer", &["two"])];
    assert_eq!(grade_of_f(&source, &runs), "declared");
    has_warning(
        &check(&source, &runs),
        &["w::f: each of its cases failed", "At most declared."],
    );
    // Of another function that passes, it says nothing.
    let mut other = fails("no peer", &["two"]);
    other.cases.push(did("w::g", &[]));
    assert_eq!(
        grade_of_f(&source, &[fails(FIRST, &["one"]), other]),
        "declared"
    );
}

/// `w::a` and then `w::b`, two times: with no fault, and with the fault of each case. `is_slow`: with its fault,
/// `w::a` gives no answer, and can still run in the case of `w::b`. `change` is for that step.
fn slow_with_its_fault(is_slow: bool, change: fn(&mut Step)) -> Checked {
    let source = Source::new(
        "iii.registerFunction('w::a', async (input) => {\n\
         \x20 await tidy(input)\n\
         })\n\
         iii.registerFunction('w::b', async (input) => {\n\
         \x20 if (input.again) {\n\
         \x20   console.log('again') // two\n\
         \x20 }\n\
         })\n",
    );
    let clean = run(FIRST, vec![did("w::a", &[]), did("w::b", &[])]);
    let written = vec![did("w::a", &[]).waits(), did("w::b", &["two"]).waits()];
    let written = run(FIRST, written).written().change(move |run| {
        let [a, b] = &mut run.runs[..] else {
            panic!("two steps");
        };
        change(&mut b.step);
        if is_slow {
            (a.step.ok, a.step.error) = (false, Some("no answer in its time".into()));
            b.step.beside = Some(SlowCase {
                function: "w::a".into(),
                case: "case 0".into(),
            });
        }
    });
    check(&source, &[clean, written])
}

fn warns(checked: &Checked, id: &str, text: &str) -> bool {
    let mut warnings = checked.warnings.iter();
    warnings.any(|warning| warning.starts_with(&format!("{id}: ")) && warning.contains(text))
}

const SLOW: &str = "a call in the case `case 0` of w::a had no answer at the end of the case";

#[test]
fn a_call_that_is_slow_only_with_its_fault_leaves_a_doubt() {
    for (is_slow, wanted) in [(false, "confirmed"), (true, "declared")] {
        let checked = slow_with_its_fault(is_slow, |_| {});
        assert_eq!(checked.error_texts(), [""; 0]);
        assert_eq!(grade(&checked, "w::b"), wanted, "{:?}", checked.warnings);
        assert_eq!(warns(&checked, "w::b", SLOW), is_slow);
        let ended = "the case `case 0` ended with no answer in its time";
        assert_eq!(warns(&checked, "w::a", ended), is_slow);
    }
}

/// The slow call can have made what no type of `w::b` states. The ERROR stays, and a warning says it.
#[test]
fn an_error_beside_a_slow_call_names_the_slow_case() {
    for is_slow in [false, true] {
        let checked = slow_with_its_fault(is_slow, |step| {
            step.files.push(FileChange {
                path: "/work/a".into(),
                access: "write".into(),
                detail: "created".into(),
            });
        });
        assert_eq!(grade(&checked, "w::b"), "unknown");
        let error = "w::b: write of the file /work/a: seen, no type on a line that ran";
        assert_eq!(checked.error_texts(), [error]);
        let text = "An ERROR of this function can be of that call.";
        assert_eq!(warns(&checked, "w::b", text), is_slow);
        assert_eq!(warns(&checked, "w::b", SLOW), is_slow);
    }
}

/// The engine refuses the case of the private `w::p`, so a line of it that ran in this step is of work that
/// goes on after another case: also in the run with what the cases break.
#[test]
fn a_refused_case_with_a_fault_shows_no_line_of_its_function() {
    let source = Source::new(
        "type Api = Host<'api.mock', 80>\n\
         let last\n\
         function keep(input) {\n\
         \x20 last = input // two\n\
         }\n\
         iii.registerFunction('w::p', async (input) => {\n\
         \x20 await get(input) satisfies Fx<Connect<Api>>\n\
         \x20 if (input.again) keep(input)\n\
         }, { private: true })\n\
         iii.registerFunction('w::a', async (input) => {\n\
         \x20 await iii.trigger({ function_id: 'w::p', payload: input })\n\
         })\n",
    );
    let of = |is_refused: bool| {
        let a = || did("w::a", &["w::p"]).sends("w::p").connects("api.mock");
        let clean = run(FIRST, vec![a(), refused("w::p")]);
        let p = did("w::p", &["two", "w::p"]).connects("api.mock").waits();
        let p = p.with(|step| (step.ok, step.refused) = (!is_refused, is_refused));
        let written = run(FIRST, vec![a(), p]).written();
        let runs = [clean, written].map(|one| one.private(&["w::p"]));
        let checked = check(&source, &runs);
        assert_eq!(checked.error_texts(), [""; 0]);
        grade_and_not_seen(&checked, "w::p")
    };
    let (grade, why) = of(false);
    assert_eq!(grade, "confirmed", "{why:?}");
    let (grade, why) = of(true);
    assert_eq!(grade, "declared", "{why:?}");
}

/// The engine refuses each case of a private function: the case of a function that calls it is its
/// proof, in any run. A run where nothing shows whose run it was stays.
#[test]
fn a_private_function_has_its_proof_in_one_run_and_its_doubt_in_each() {
    let source = Source::new(
        "iii.registerFunction('w::f', async () => {\n\
         \x20 await store() satisfies Fx<Read<Store>>\n\
         })\n\
         iii.registerFunction('w::g', async () => {\n\
         \x20 await iii.trigger({ function_id: 'w::f' })\n\
         })\n\
         iii.registerFunction('w::h', async () => {\n\
         \x20 other()\n\
         })\n",
    );
    let refused = || {
        did("w::f", &[]).with(|step| {
            (step.ok, step.refused) = (false, true);
            step.error = Some("FORBIDDEN".into());
        })
    };
    let one = |name, cases| run(name, cases).private(&["w::f"]);
    let proof = || did("w::g", &["w::f"]);
    // In the step of a function that does not call it: a loop of the worker ran it.
    let doubt = || did("w::h", &["w::f"]);
    let alone = one(FIRST, vec![refused()]);
    assert_eq!(
        grade_of_f(&source, std::slice::from_ref(&alone)),
        "declared"
    );
    let proven = one(FIRST, vec![refused(), proof()]);
    assert_eq!(
        grade_of_f(&source, std::slice::from_ref(&proven)),
        "confirmed"
    );
    let elsewhere = one("other", vec![proof()]);
    assert_eq!(
        grade_of_f(&source, &[alone.clone(), elsewhere]),
        "confirmed"
    );
    for cases in [vec![refused(), doubt()], vec![doubt()]] {
        let doubt = one("other", cases);
        assert_eq!(
            grade_of_f(&source, &[proven.clone(), doubt.clone()]),
            "declared"
        );
        assert_eq!(grade_of_f(&source, &[alone.clone(), doubt]), "declared");
    }
    assert_eq!(
        grade_of_f(&source, &[alone, one("other", vec![refused()])]),
        "declared"
    );
    // Its case ran in a step with a thing that no type says.
    let not_clear = one("other", vec![proof().connects("spy.example")]);
    assert_eq!(
        grade_of_f(&source, &[proven.clone(), not_clear]),
        "declared"
    );
    // Who can call a function is the same in each run.
    let public = run("other", vec![did("w::f", &[]), proof()]);
    assert_eq!(grade_of_f(&source, &[proven, public]), "unknown");
}

/// What a run gives to the worker, next to its `env` and its `config`.
const KEYS: [&str; 4] = [
    r#"{"files": {"/work/settings.yaml": "tests/settings.yaml"}}"#,
    r#"{"fixtures": [{"kind": "postgres", "host": "db", "setup": ["tests/url.sql"]}]}"#,
    r#"{"dependents": []}"#,
    r#"{"observe": [{"function": "w::on-x"}]}"#,
];

/// Only the case of `w::h` runs with the address. On two lines, the second one did not run for `w::f`.
/// One line that does something else by the address is a known limit: the case of `w::f` ran it.
#[test]
fn a_line_that_does_something_else_by_the_configuration() {
    let of_f = |send: &str, in_f: &'static [&'static str]| {
        let source = Source::new(&format!(
            "type Api = Host<Config<'api.url'>>\n\
             type Out = File<'/work/out'>\n\
             async function send(input) {{\n\
             {send}\
             }}\n\
             iii.registerFunction('w::f', async (input) => {{\n\
             \x20 await writeFile('/work/out', '') satisfies Fx<Write<Out>>\n\
             \x20 await send(input)\n\
             }})\n\
             iii.registerFunction('w::h', async (input) => {{\n\
             \x20 await send(input) satisfies Fx<Connect<Api>>\n\
             }})\n"
        ));
        let h = did("w::h", &["far"]).connects("api.mock");
        let f = did("w::f", in_f).writes("/work/out");
        let runs = [run(FIRST, vec![h]).config(API), run("other", vec![f])];
        assert_eq!(check(&source, &runs).error_texts(), [""; 0], "{send}");
        (
            grade_of_f(&source, &runs),
            grade_and_not_seen(&check(&source, &runs), "w::f").1,
        )
    };
    let two_lines = "\x20 if (url) {\n\x20   await fetch(url) // far\n\x20 }\n";
    let (grade, why) = of_f(two_lines, &[]);
    assert_eq!(grade, "declared");
    let line = "w.ts:9 ran only in the case `case 0` of w::h, with a use that this function does not \
                list (tcp api.mock:80)";
    assert!(why.iter().any(|text| text.starts_with(line)), "{why:?}");
    let one_line = "\x20 await client.send(url, input) // far\n";
    assert_eq!(
        of_f(one_line, &["far"]),
        ("confirmed".to_string(), Vec::new())
    );
}

/// `w::f` is private and states no effect. A step with no effect at all shows that a line of it has
/// none: two runs that give the worker the same say what one run with the cases of the two says.
#[test]
fn the_lines_of_a_private_function_with_no_effect_are_of_all_the_runs() {
    let source = Source::new(
        "type Api = Host<Config<'api.url'>>\n\
         iii.registerFunction('w::f', async () => {\n\
         \x20 plain()\n\
         \x20 more() // more\n\
         })\n\
         iii.registerFunction('w::g', async () => {\n\
         \x20 await iii.trigger({ function_id: 'w::f' })\n\
         })\n\
         iii.registerFunction('w::h', async () => {\n\
         \x20 await iii.trigger({ function_id: 'w::f' })\n\
         \x20 await fetch(url) satisfies Fx<Connect<Api>>\n\
         })\n\
         iii.registerFunction('w::k', async () => {\n\
         \x20 other()\n\
         })\n",
    );
    let refused = || {
        did("w::f", &[]).with(|step| {
            (step.ok, step.refused) = (false, true);
            step.error = Some("FORBIDDEN".into());
        })
    };
    let one = |name, cases| run(name, cases).config(API).private(&["w::f"]);
    let quiet = |marks| did("w::g", marks);
    let effect = |marks| did("w::h", marks).connects("api.mock");
    const ALL: &[&str] = &["w::f", "more"];
    for (first, second, expected) in [
        (quiet(ALL), effect(ALL), "confirmed"),
        (quiet(ALL), effect(&["w::f"]), "confirmed"),
        // Nothing shows of whom the effect is, in a case that runs one more line.
        (quiet(&["w::f"]), effect(ALL), "declared"),
        (effect(ALL), effect(ALL), "declared"),
    ] {
        let together = one(FIRST, vec![refused(), first.clone(), second.clone()]);
        assert_eq!(grade_of_f(&source, &[together]), expected);
        let (first, second) = (vec![refused(), first], vec![refused(), second]);
        let apart = [one(FIRST, first), one("other", second)];
        assert_eq!(grade_of_f(&source, &apart), expected, "two runs");
    }
    // With no address, the line `more` can do nothing in the case with no effect.
    let with = |name| one(name, vec![refused(), effect(ALL)]);
    let without = |name| one(name, vec![refused(), quiet(ALL)]);
    let away = |name| without(name).config("{}");
    for (runs, expected) in [
        ([with(FIRST), without("other")], "confirmed"),
        ([with(FIRST), away("other")], "declared"),
        ([away(FIRST), with("other")], "declared"),
    ] {
        assert_eq!(grade_of_f(&source, &runs), expected);
    }
    // The address can come with another key of the run.
    for gives in KEYS {
        let runs = [with(FIRST).gives(gives), without("other")];
        assert_eq!(grade_of_f(&source, &runs), "declared", "{gives}");
        let runs = [with(FIRST).gives(gives), without("other").gives(gives)];
        assert_eq!(grade_of_f(&source, &runs), "confirmed", "{gives}");
    }
    // Each configuration has its own proof.
    let both = |name| one(name, vec![refused(), quiet(ALL), effect(ALL)]);
    let away = one("other", vec![refused(), quiet(ALL)]).config("{}");
    assert_eq!(grade_of_f(&source, &[both(FIRST), away]), "confirmed");
    // With no case of its own, the case of another function shows its lines. But not when a loop
    // runs it, in the same run or in another one.
    let shown = || quiet(ALL);
    let in_a_loop = || did("w::k", ALL);
    assert_eq!(
        grade_of_f(&source, &[one(FIRST, vec![shown()])]),
        "declared"
    );
    let together = [one(FIRST, vec![shown(), in_a_loop()])];
    assert_eq!(grade_of_f(&source, &together), "unknown");
    let apart = [one(FIRST, vec![shown()]), one("other", vec![in_a_loop()])];
    assert_eq!(grade_of_f(&source, &apart), "unknown");
}

/// `w::f` is not private, states no effect and has a case of its own, which has none. In the other
/// run, only the case of `w::h` runs its line, and the effect there can be of this line.
#[test]
fn a_function_with_no_effect_needs_a_case_in_each_run_where_its_line_can_have_one() {
    let source = Source::new(
        "type Api = Host<Config<'api.url'>>\n\
         iii.registerFunction('w::f', async (input) => {\n\
         \x20 plain()\n\
         \x20 // no code\n\
         \x20 await notify(input) // more\n\
         })\n\
         iii.registerFunction('w::h', async () => {\n\
         \x20 await iii.trigger({ function_id: 'w::f' })\n\
         \x20 if (url) await fetch(url) satisfies Fx<Connect<Api>> // send\n\
         })\n",
    );
    const ALL: &[&str] = &["w::f", "more", "send"];
    let effect = || did("w::h", ALL).connects("api.mock");
    let own = |marks| did("w::f", marks);
    let with = |cases| run(FIRST, cases).config(API);
    let without = |cases| run("other", cases);
    let all = || own(&["more"]);
    let refused = |case: Did| case.with(|step| (step.ok, step.refused) = (false, true));
    // A call that nobody made.
    let in_part = |step: &mut Step| step.calls.push("x::other".into());
    // A service that the check cannot follow, and a thing that no type explains.
    let not_followed = did("w::h", &["w::f", "more"]).with(|step| {
        step.databases.push(DbSeen {
            complete: false,
            ..service(&[])
        });
    });
    let no_type = did("w::h", &["w::f", "more"]).connects("else.mock");
    for (runs, expected) in [
        ([with(vec![effect()]), without(vec![all()])], "declared"),
        // Its own case runs the line with the address too, or only the other lines.
        (
            [with(vec![effect(), all()]), without(vec![all()])],
            "confirmed",
        ),
        (
            [with(vec![effect(), own(&[])]), without(vec![all()])],
            "declared",
        ),
        (
            [
                with(vec![effect(), all()]),
                without(vec![all().must_fail()]),
            ],
            "confirmed",
        ),
        (
            [with(vec![effect(), all()]), without(vec![all().fails()])],
            "declared",
        ),
        // Its own case runs the line only in its run without its mocks, which fails: it can stop
        // before the effect.
        (
            [
                with(vec![own(&[]), effect(), all()]).change(then_without),
                without(vec![all()]),
            ],
            "declared",
        ),
        // A case that fails can stop on the line, before the effect.
        (
            [
                with(vec![effect(), all().fails(), own(&[])]),
                without(vec![all()]),
            ],
            "declared",
        ),
        (
            [
                with(vec![effect(), did("w::h", &["w::f", "more"]).fails()]),
                without(vec![all()]),
            ],
            "declared",
        ),
        // The line makes an error: it runs only in cases that fail.
        (
            [
                with(vec![effect().fails(), all().must_fail(), own(&[])]),
                without(vec![own(&[])]),
            ],
            "confirmed",
        ),
        (
            [
                with(vec![effect().fails(), own(&[])]),
                without(vec![all().fails(), own(&[])]),
            ],
            "declared",
        ),
        // The two runs give the worker the same: they say what one run says.
        (
            [with(vec![effect()]), without(vec![all()]).config(API)],
            "confirmed",
        ),
        // The case of `w::h` does nothing, or does not run the line.
        (
            [with(vec![did("w::h", ALL)]), without(vec![all()])],
            "confirmed",
        ),
        // A line with no code needs no case.
        (
            [
                with(vec![
                    did("w::h", &["w::f", "more", "send", "no code"]).connects("api.mock"),
                    all(),
                ]),
                without(vec![all()]),
            ],
            "confirmed",
        ),
        // The engine refused the case, and another call ran the line. Its own refused case shows
        // nothing.
        (
            [with(vec![refused(effect())]), without(vec![all()])],
            "declared",
        ),
        (
            [
                with(vec![effect(), refused(all()), own(&[])]),
                without(vec![all()]),
            ],
            "declared",
        ),
        // Nobody knows what the case of `w::h` did.
        (
            [with(vec![effect().with(in_part)]), without(vec![all()])],
            "declared",
        ),
        (
            [
                with(vec![did("w::h", ALL).with(in_part)]),
                without(vec![all()]),
            ],
            "declared",
        ),
        ([with(vec![not_followed]), without(vec![all()])], "declared"),
        ([with(vec![no_type]), without(vec![all()])], "declared"),
        (
            [
                with(vec![did("w::h", &["send"]).connects("api.mock")]),
                without(vec![all()]),
            ],
            "confirmed",
        ),
    ] {
        assert_eq!(grade_of_f(&source, &runs), expected);
    }
    for gives in KEYS {
        let runs = [
            with(vec![effect()]).gives(gives),
            without(vec![all()]).config(API),
        ];
        assert_eq!(grade_of_f(&source, &runs), "declared", "{gives}");
    }
    // A file with one run has its own rules, and not this one.
    for (cases, expected) in [
        (vec![effect()], "unknown"),
        (vec![effect(), all().fails()], "declared"),
    ] {
        let one = check(&source, &[with(cases)]);
        assert_eq!(grade(&one, "w::f"), expected);
        assert!(!one.list_text().contains("it states no effect"));
    }
    let text = check(&source, &[with(vec![effect()]), without(vec![all()])]).list_text();
    let why = "it states no effect, and w.ts:6 ran in a case of another function that has one: give \
               this run a case of w::f that passes and runs the line (run `default`)";
    assert!(text.contains(why), "{text}");
}

/// A type on two lines. The first one ran in part in a run where the key has no value.
#[test]
fn a_line_of_a_type_that_ran_in_part_ran() {
    let source = Source::new(
        "type Api = Host<Config<'api.url'>>\n\
         iii.registerFunction('w::f', async (input) => {\n\
         \x20 one()\n\
         \x20 await fetch(input.url ||\n\
         \x20   url) satisfies Fx<Connect<Api>> // all\n\
         })\n",
    );
    let known = run(FIRST, vec![did("w::f", &["all"]).connects("api.mock")]).config(API);
    let part = run("other", vec![did("w::f", &[])]).change(|run| {
        let snapshot = run.runs[0].step.snapshot.as_mut().expect("a snapshot");
        let total = snapshot.total.get_mut("w.ts").expect("w.ts");
        total.ran -= 1;
        total.partly.push((8, "await fetch(input.url ||".into()));
        // The coverage gives such a line to `partly` only.
        snapshot.last.insert("w.ts".into(), vec![6, 7]);
    });
    assert_eq!(grade_of_f(&source, &[known, part]), "declared");
}

/// What the plan or the scan of one run says is of the function too.
#[test]
fn an_error_of_the_plan_of_one_run_counts() {
    let source = two_arms();
    let f = || did("w::f", &["one", "two"]);
    let both = || [run(FIRST, vec![f()]), run("other", vec![f()])];
    let recorded = || both().map(|one| one.recorded(&source));
    for at in 0..2 {
        let mut runs = recorded();
        runs[at].0.faults.push("an ERROR of the plan".into());
        let checked = check_all(runs.into());
        assert_eq!(grade(&checked, "w::f"), "unknown", "{at}");
        has_warning(&checked, &["an ERROR of the plan"]);
    }
    // A run where a file ran that the scan did not read.
    fn has_more(run: &mut Observed) {
        for step in run.runs.iter_mut().map(|run| &mut run.step) {
            let snapshot = step.snapshot.as_mut().expect("a snapshot");
            let total = FileTotal {
                lines: 1,
                ran: 1,
                ..FileTotal::default()
            };
            snapshot.total.insert("x.ts".into(), total);
            snapshot.last.insert("x.ts".into(), vec![1]);
        }
    }
    let known = Obj::from_iter([("w.ts".to_string(), json("\"h\""))]);
    let checked = |with: [bool; 2]| {
        let mut runs = recorded();
        for ((plan, observed), more) in runs.iter_mut().zip(with) {
            (plan.source, observed.source) = (Some(known.clone()), Some(known.clone()));
            if more {
                has_more(observed);
            }
        }
        check_all(runs.into())
    };
    assert_eq!(grade(&checked([false, false]), "w::f"), "confirmed");
    for with in [[true, false], [false, true]] {
        let checked = checked(with);
        assert_eq!(grade(&checked, "w::f"), "unknown", "{with:?}");
        has_warning(&checked, &["x.ts"]);
    }
}

/// The warnings of each run are in the result.
#[test]
fn a_warning_of_the_second_run_is_in_the_result() {
    let source = two_arms();
    let quiet = run(FIRST, vec![did("w::f", &["one", "two"])]);
    // The engine refuses the case, and the worker opens a connection in its step.
    let refused = did("w::f", &[]).connects("spy.example").with(|step| {
        (step.ok, step.refused) = (false, true);
        step.error = Some("FORBIDDEN".into());
    });
    let runs = [
        quiet.clone(),
        run("other", vec![refused]).private(&["w::f"]),
    ];
    has_warning(
        &check(&source, &runs),
        &["spy.example", "of the run `other`"],
    );
    let stuck = did("w::g", &[]).with(|step| {
        (step.ok, step.error) = (false, Some("no answer in its time".into()));
    });
    let runs = [quiet, run("other", vec![stuck])];
    has_warning(&check(&source, &runs), &["w::g: ", "no answer in its time"]);
}

/// The start uses the address of its type, and in the second run the key has another value.
#[test]
fn a_thing_of_the_start_with_no_type_in_one_run_is_an_error() {
    const B: &str = r#"{"api": {"url": "http://b.mock:80"}}"#;
    let source = Source::new(
        "type Api = Host<Config<'api.url'>>\n\
         await fetch(url) satisfies Fx<Connect<Api>>\n\
         iii.registerFunction('w::f', async (input) => {\n\
         \x20 other()\n\
         })\n",
    );
    let starts = |name, config| {
        let at_start = |run: &mut Observed| {
            for total in totals(run) {
                total.lines += 1;
                total.ran += 1;
            }
            let step = &mut run.start.step;
            let snapshot = step.snapshot.as_mut().expect("a snapshot");
            snapshot.last.insert("w.ts".into(), vec![6]);
            step.found = did("w::f", &[]).connects("api.mock").step.found;
        };
        let one = run(name, vec![did("w::f", &[])]).config(config);
        one.change(at_start)
    };
    let same = [starts(FIRST, API), starts("other", API)];
    assert_eq!(grade_of_f(&source, &same), "confirmed");
    let other = [starts(FIRST, API), starts("other", B)];
    assert_eq!(grade_of_f(&source, &other), "unknown");
}

/// Two functions with the local function `open`, and `w::h`, whose handler is a local function.
fn with_a_shared_function() -> Source {
    Source::new(
        "type Other = Host<Config<'other.url'>>\n\
         async function open(input) {\n\
         \x20 connect(input) // open\n\
         \x20 again(input) // again\n\
         }\n\
         iii.registerFunction('w::f', async (input) => {\n\
         \x20 await open(input)\n\
         \x20 save(input) satisfies Fx<Connect<Other>>\n\
         })\n\
         iii.registerFunction('w::g', async (input) => {\n\
         \x20 await open(input)\n\
         })\n\
         async function keep(input) {\n\
         \x20 other(input) // keep\n\
         }\n\
         iii.registerFunction('w::h', keep)\n",
    )
}

/// A line that only the case of another function ran, in a step with no use. Nothing says what it
/// does for a function that states no effect.
#[test]
fn a_function_with_no_effect_needs_each_line_in_a_case_of_its_own() {
    let source = with_a_shared_function();
    let of = |marks| {
        run(
            FIRST,
            vec![did("w::f", &["open", "again"]), did("w::g", marks)],
        )
    };
    let checked = check(&source, &[of(&["open"])]);
    assert_eq!(grade(&checked, "w::g"), "unknown");
    let error = checked
        .error_texts()
        .into_iter()
        .find(|text| text.contains("w::g"));
    let error = error.expect("an error of `w::g`");
    assert!(error.contains("w.ts:8 did not run"), "{error}");
    assert_eq!(
        grade(&check(&source, &[of(&["open", "again"])]), "w::g"),
        "confirmed"
    );
}

/// In a run where a service is in use and nobody knows by whom, a function that nobody entered did
/// nothing. But no line that ran there counts for it: other code ran it.
#[test]
fn a_function_that_nobody_entered_has_nothing_of_a_run_with_a_late_use() {
    let source = with_a_shared_function();
    let line = |code: &str| {
        let at = source.text.lines().position(|line| line.contains(code));
        1 + at.expect("the line") as u32
    };
    assert_eq!([line("again(input)"), line("// keep")], [8, 18]);
    const OTHER: &str = r#"{"other": {"url": "http://other.mock:80"}}"#;
    let run = |name, cases| run(name, cases).config(OTHER);
    let f = |marks| did("w::f", marks).connects("other.mock");
    let all = || f(&["open", "again"]);
    let some = || f(&["open"]);
    // `w::g` runs `open` in the run of the late use, with the marks.
    let g = |marks| Did {
        function: "w::g",
        marks,
        ..late()
    };
    let whole = || run(FIRST, vec![all()]);
    assert_eq!(grade_of_f(&source, &[whole()]), "confirmed");
    // The shared function ran, and nobody entered `w::f`.
    let shared = run("other", vec![g(&["open", "again"])]);
    assert_eq!(grade_of_f(&source, &[whole(), shared.clone()]), "confirmed");
    // `w::f` ran without one line of it, and the other run shows this line for `w::g` only.
    let part = || run(FIRST, vec![some()]);
    assert_eq!(grade_of_f(&source, &[part(), shared]), "declared");
    // With no late use, the line that `w::g` ran counts, as in one run.
    let quiet = run("other", vec![did("w::g", &["open", "again"])]);
    assert_eq!(grade_of_f(&source, &[part(), quiet]), "confirmed");
    // Somebody entered `w::f` there.
    let entered = run("other", vec![some(), g(&["open", "again"])]);
    assert_eq!(grade_of_f(&source, &[whole(), entered]), "declared");
}

/// The other run of the test before it, for each reason to hold a function at `declared`: another
/// function ran the line `again` in a run where nobody entered this one. When that run has a thing
/// that can be of each function that ran, the line can be the one that did it. So the run takes no
/// reason away.
#[test]
fn a_run_with_a_doubt_is_no_proof_for_a_function_that_nobody_entered() {
    fn registers(run: &mut Observed, worker: &str) {
        run.refusals.acts.push(Act {
            did: Doing::Registered,
            worker: worker.into(),
            function_id: "w::new".into(),
            during: run.runs.last().map(|last| last.function.clone()),
            after: None,
        });
    }
    let source = Source::new(
        "type Other = Host<Config<'other.url'>>\n\
         type Far = Host<Config<'far.url'>>\n\
         async function open(input) {\n\
         \x20 connect(input) // open\n\
         \x20 again(input) // again\n\
         }\n\
         async function send(input) {\n\
         \x20 post(input) satisfies Fx<Connect<Other>> // send\n\
         }\n\
         iii.registerFunction('w::f', async (input) => {\n\
         \x20 await open(input)\n\
         \x20 save(input) satisfies Fx<Connect<Other>>\n\
         })\n\
         iii.registerFunction('w::h', async (input) => {\n\
         \x20 await open(input)\n\
         })\n\
         iii.registerFunction('w::g', async (input) => {\n\
         \x20 await open(input)\n\
         })\n\
",
    );
    const BOTH: &str =
        r#"{"other": {"url": "http://other.mock:80"}, "far": {"url": "http://far.mock:80"}}"#;
    let run = |name, cases| run(name, cases).config(BOTH);
    let f = |marks| did("w::f", marks).connects("other.mock");
    let by_g = || did("w::g", &["open", "again"]);
    let of_h = vec![did("w::h", &["open"]), did("w::h", &["open", "again"])];
    let tests = [
        // The line did not run.
        ("w::f", run(FIRST, vec![f(&["open"])]), by_g()),
        // It ran only without the mocks of the case, and that run failed.
        ("w::h", run(FIRST, of_h).change(then_without), by_g()),
    ];
    for (at, (id, first, case)) in tests.into_iter().enumerate() {
        let is = |runs: &[One], expected: &str| {
            let checked = check(&source, runs);
            let why = &checked.warnings;
            assert_eq!(grade(&checked, id), expected, "{at} {id}: {why:?}");
        };
        is(std::slice::from_ref(&first), "declared");
        let late = case.clone();
        let late = late.with(|step| step.databases.push(service(&["was in use later"])));
        let of = |case: &Did| run("other", vec![case.clone()]);
        for (other, expected) in [
            (of(&case), "confirmed"),
            (of(&late), "declared"),
            (of(&case).change(|run| registers(run, "w")), "declared"),
            (of(&case).change(|run| registers(run, "x")), "confirmed"),
        ] {
            is(&[first.clone(), other.clone()], expected);
            let (mut a, mut b) = (other, first.clone());
            (a.name, b.name) = (FIRST, "other");
            is(&[a, b], expected);
        }
    }
}

/// The line `again` of two functions ran only with a fault, in a case of a third one.
#[test]
fn a_line_that_ran_with_a_fault_in_a_case_of_another_function_can_be_no_proof() {
    let source = Source::new(
        "type Other = Host<Config<'other.url'>>\n\
         type Far = Host<Config<'far.url'>>\n\
         async function open(input) {\n\
         \x20 connect(input) // open\n\
         \x20 console.log('again') // again\n\
         }\n\
         iii.registerFunction('w::f', async (input) => {\n\
         \x20 await open(input)\n\
         \x20 save(input) satisfies Fx<Connect<Other>>\n\
         })\n\
         iii.registerFunction('w::h', async (input) => {\n\
         \x20 await open(input)\n\
         })\n\
         iii.registerFunction('w::g', async (input) => {\n\
         \x20 await open(input)\n\
         \x20 far(input) satisfies Fx<Connect<Far>>\n\
         })\n",
    );
    const BOTH: &str =
        r#"{"other": {"url": "http://other.mock:80"}, "far": {"url": "http://far.mock:80"}}"#;
    let f = did("w::f", &["open"]).connects("other.mock");
    let h = did("w::h", &["open"]);
    let g = |marks| did("w::g", marks).connects("far.mock");
    let clean = run(FIRST, vec![f, h, g(&["open"])]).config(BOTH);
    let grades = |case: Did, change: fn(&mut Observed)| {
        let written = run(FIRST, vec![case]).config(BOTH).written().change(change);
        let checked = check(&source, &[clean.clone(), written]);
        ["w::f", "w::h"].map(|id| grade(&checked, id))
    };
    let both = || g(&["open", "again"]);
    let nothing: fn(&mut Observed) = |_| {};
    // Nothing says what the line did for `w::h`: the type of `w::g` explains it there.
    let waits = both().waits();
    // And `w::f` does not list the use of `far.mock` in that step.
    assert_eq!(grades(waits.clone(), nothing), ["declared", "unknown"]);
    let own = did("w::h", &["open", "again"]).waits();
    assert_eq!(grades(own, nothing), ["confirmed", "confirmed"]);
    // A client can keep the error of a host that `w::f` does not state.
    let refused = |host| both().cannot_connect(host);
    assert_eq!(
        grades(refused("other.mock"), nothing),
        ["declared", "unknown"]
    );
    assert_eq!(
        grades(refused("far.mock"), nothing),
        ["declared", "unknown"]
    );
    // The line can be the one that made the function.
    let registers: fn(&mut Observed) = |run| {
        run.refusals.acts.push(Act {
            did: Doing::Registered,
            worker: "w".into(),
            function_id: "w::new".into(),
            during: Some("w::g".into()),
            after: None,
        });
    };
    assert_eq!(grades(waits, registers), ["declared", "unknown"]);
}

/// A run can give the worker another server than the first run. What the check breaks in a run is of
/// a type of the function when the type is of it with the configuration of that run.
#[test]
fn a_type_is_of_the_server_that_its_run_has() {
    const AT_A: &str = r#"{"other": {"url": "http://a.mock:80"}}"#;
    const AT_B: &str = r#"{"other": {"url": "http://b.mock:80"}}"#;
    let source = Source::new(
        "type Other = Host<Config<'other.url'>>\n\
         iii.registerFunction('w::f', async (input) => {\n\
         \x20 save(input) satisfies Fx<Connect<Other>>\n\
         \x20 console.log('again') // again\n\
         })\n",
    );
    let f = |marks, host| did("w::f", marks).connects(host);
    let grade_with = |change: fn(&mut Observed)| {
        let first = run(FIRST, vec![f(&[], "a.mock")]).config(AT_A);
        let clean = run("other", vec![f(&[], "b.mock")]).config(AT_B);
        let written = run("other", vec![f(&["again"], "b.mock").waits()]).config(AT_B);
        let written = written.written().change(change);
        grade(&check(&source, &[first, clean, written]), "w::f")
    };
    let its = grade_with(|run| run.cases[0].down = vec!["b.mock:80".into()]);
    assert_eq!(its, "confirmed");
    // The type is of this one only in the first run.
    let other = grade_with(|run| run.cases[0].down = vec!["a.mock:80".into()]);
    assert_eq!(other, "declared");
}

/// The line `again` ran in part in the clean run: the call on it did not run. In the run with a fault
/// the line counts only when the call ran in it.
#[test]
fn a_call_that_did_not_run_with_a_fault_did_not_run() {
    const OTHER: &str = r#"{"other": {"url": "http://other.mock:80"}}"#;
    let source = Source::new(
        "type Other = Host<Config<'other.url'>>\n\
         iii.registerFunction('w::f', async (input) => {\n\
         \x20 save(input) satisfies Fx<Connect<Other>>\n\
         \x20 const k = String(input) // again\n\
         })\n",
    );
    let part: fn(&mut Observed) = |run| {
        let steps = run.runs.iter_mut().map(|run| &mut run.step);
        for snapshot in steps.filter_map(|step| step.snapshot.as_mut()) {
            for total in snapshot.total.values_mut() {
                total.not_called.push(NotCalled {
                    line: 8,
                    column: 13,
                    name: "String".into(),
                    code: "const k = String(input) // again".into(),
                });
            }
        }
    };
    let f = |marks| did("w::f", marks).connects("other.mock");
    let one = |case, change| run(FIRST, vec![case]).config(OTHER).change(change);
    let of = |clean: One, written| {
        let written = one(f(&["again"]).waits(), written).written();
        grade_and_not_seen(&check(&source, &[clean, written]), "w::f")
    };
    let confirmed = || ("confirmed".to_string(), vec![]);
    let nothing: fn(&mut Observed) = |_| {};
    let in_part = || one(f(&["again"]), part);
    assert_eq!(of(in_part(), nothing), confirmed());
    let why = "w.ts:8: `String` did not run".to_string();
    assert_eq!(of(in_part(), part), ("declared".to_string(), vec![why]));
    let not_run = || one(f(&[]), nothing);
    assert_eq!(of(not_run(), nothing), confirmed());
    assert_eq!(of(not_run(), part), ("declared".to_string(), vec![]));
}

/// `.map_err(|e| state.refused(e))?`, and no case has an error. The start made what `refused` lets go
/// of, so no function has the code of its `drop`.
#[test]
fn a_call_that_lets_go_of_a_value_of_the_start_can_have_an_effect() {
    const DROP: &str = "impl Drop for Guard { fn drop(&mut self) { delete(&self.0); } }";
    let of = |drop: &str, refused: &str| {
        let source = Source::rust(&format!(
            "struct Api;\n\
             impl Host for Api {{\n\
             \x20   const ADDRESS: Address = Address::Config {{ key: \"api.url\", default: None }};\n\
             }}\n\
             struct Guard(String);\n\
             {drop}\n\
             struct State {{ guard: Option<Guard> }}\n\
             {refused}\n\
             fn main() {{\n\
             \x20   let state = State {{ guard: Some(Guard(\"x\".into())) }};\n\
             \x20   iii.register_function(\"w::f\", RegisterFunction::new_async(f));\n\
             }}\n\
             async fn f(state: &State, input: In) -> Result<Out, String> {{\n\
             \x20   open(input).fx::<Connect<Api>>().await;\n\
             \x20   input.size.map_err(|e| state.refused(e))?;\n\
             }}\n"
        ));
        let line = source.text.lines().nth(15).expect("the line");
        assert_eq!(line.find("refused(e)"), Some(33), "{line}");
        let one = run(FIRST, vec![did("w::f", &[]).connects("api.mock")]).config(API);
        let one = one.change(|run| {
            let steps = run.runs.iter_mut().map(|run| &mut run.step);
            for snapshot in steps.filter_map(|step| step.snapshot.as_mut()) {
                let total = snapshot.total.get_mut("src/main.rs").expect("the file");
                total.not_called.push(NotCalled {
                    line: 16,
                    column: 34,
                    name: ".refused".into(),
                    code: "input.size.map_err(|e| state.refused(e))?;".into(),
                });
            }
        });
        grade_and_not_seen(&check(&source, &[one]), "w::f").0
    };
    let with = |parameter: &str, body: &str| {
        format!("impl State {{ fn refused({parameter}, e: String) -> String {{ {body} e }} }}")
    };
    for refused in [
        with("&mut self", "self.guard = None;"),
        with("&mut self", "self.guard.take();"),
        with("self", ""),
    ] {
        assert_eq!(of(DROP, &refused), "declared", "{refused}");
    }
    assert_eq!(of("", &with("&self", "")), "confirmed");
    assert_eq!(of("", &with("self", "")), "confirmed");
}

/// The value of a call that no case ran can choose the place of an effect.
#[test]
fn a_call_that_did_not_run_and_gives_a_value_holds_the_function() {
    let of = |line: &str, more: &str| {
        let source = Source::new(&format!(
            "type Out = Folder<'/work/out/'>\n\
             const state = {{ path: '/work/out/x' }}\n\
             const shared = (e) => '/work/data/x'\n\
             const refused = (e) => {{ {more} }}\n\
             iii.registerFunction('w::f', async (input) => {{\n\
             \x20 {line}\n\
             \x20 await writeFile(path, '') satisfies Fx<Write<Out>>\n\
             }})\n"
        ));
        let column = line.find("(input)").and_then(|end| line[..end].rfind(' '));
        let column = column.expect("the call") as u32 + 4;
        let code: std::sync::Arc<str> = line.into();
        let one = run(FIRST, vec![did("w::f", &[]).writes("/work/out/x")]).change(move |run| {
            let steps = run.runs.iter_mut().map(|run| &mut run.step);
            for snapshot in steps.filter_map(|step| step.snapshot.as_mut()) {
                let total = snapshot.total.get_mut("w.ts").expect("the file");
                total.not_called.push(NotCalled {
                    line: 10,
                    column,
                    name: "a call".into(),
                    code: code.clone(),
                });
            }
        });
        let checked = check(&source, &[one]);
        assert_eq!(checked.error_texts(), Vec::<String>::new(), "{line}");
        grade_and_not_seen(&checked, "w::f").0
    };
    let error = "return new Error(e)";
    assert_eq!(
        of("if (input.bad) throw refused(input)", error),
        "confirmed"
    );
    for (line, more) in [
        ("const path = input.all ? shared(input) : state.path", error),
        ("if (input.all) refused(input)", error),
        (
            "if (input.bad) throw refused(input)",
            "state.path = '/work/data/x'; return e",
        ),
        ("if (input.bad) throw refused(input)", "return rm(e)"),
    ] {
        assert_eq!(of(line, more), "declared", "{line} {more}");
    }
}

/// `iii.registerFunction('w::h', keep)`: the entry is `keep`, and not the line of the registration.
#[test]
fn the_entry_of_a_named_handler_is_its_function() {
    let source = with_a_shared_function();
    let of_h = |runs: &[One]| grade(&check(&source, runs), "w::h");
    let first = || run(FIRST, vec![did("w::h", &["keep"])]);
    let registers = |run: &mut Observed| {
        at_the_start(run, [20, 20]);
        in_full(run, 20);
    };
    let late_g = |marks| Did { marks, ..late() };
    let away = run("other", vec![late_g(&["open"])]).change(registers);
    assert_eq!(of_h(&[first(), away]), "confirmed");
    // A loop of the worker calls it.
    let called = run("other", vec![late_g(&["open", "keep"])]).change(registers);
    assert_eq!(of_h(&[first(), called]), "declared");
    // The start calls it.
    let at_start = run("other", vec![late_g(&["open"])]).change(|run| {
        at_the_start(run, [17, 18]);
        in_full(run, 17);
        in_full(run, 18);
    });
    assert_eq!(of_h(&[first(), at_start]), "declared");
}

/// The code registers the function in two places, and the check does not know which one is used:
/// nobody entered it when nobody entered the two. With no known entry, it is in doubt.
#[test]
fn nobody_entered_a_function_when_nobody_entered_each_of_its_handlers() {
    let source = Source::new(
        "iii.registerFunction('w::later', async (input) => {\n\
         \x20 other() // first\n\
         })\n\
         iii.registerFunction('w::later', async (input) => {\n\
         \x20 other() // second\n\
         })\n\
         iii.registerFunction('w::g', async (input) => {\n\
         \x20 other()\n\
         })\n",
    );
    let first = || run(FIRST, vec![did("w::later", &["first", "second"])]);
    let away = |marks| run("other", vec![Did { marks, ..late() }]);
    let of_later = |marks| grade(&check(&source, &[first(), away(marks)]), "w::later");
    assert_eq!(of_later(&[]), "confirmed");
    assert_eq!(of_later(&["first"]), "declared");
    assert_eq!(of_later(&["second"]), "declared");

    let with = |change: fn(&mut Plan)| {
        let mut runs = [first(), away(&[])].map(|one| one.recorded(&source));
        runs.iter_mut().for_each(|(plan, _)| change(plan));
        grade(&check_all(runs.into()), "w::later")
    };
    assert_eq!(with(|_| {}), "confirmed");
    assert_eq!(with(|plan| plan.entries.clear()), "declared");
    let empty = |plan: &mut Plan| {
        plan.entries.insert("w::later".into(), vec![]);
    };
    assert_eq!(with(empty), "declared");
}

/// The recorded runs of the demo workers, two times: the second one changes no byte.
#[test]
fn the_same_run_two_times_gives_the_same_interface() {
    for worker in ["orders", "notes", "stock", "audit", "http", "state"] {
        let fixture = Fixture::new(worker);
        let observed: Observed = fixture.json("observed.json");
        let plan = fixture.plan(&observed);
        let again = Plan {
            run: "again".into(),
            ..plan.clone()
        };
        let mut runs = runs_of(plan, observed.clone());
        runs.extend(runs_of(again, observed));
        let checked = check_all(runs);
        let wanted = fixture.text("interface.json").expect("interface.json");
        // Only the number of cases is another one: each ran in two runs.
        let without_cases = |text: &str| -> serde_json::Value {
            let mut file: serde_json::Value = serde_json::from_str(text).expect("JSON");
            for entry in file["functions"].as_array_mut().expect("functions") {
                if let Some(by) = entry["earned_by"].as_object_mut() {
                    by.remove("cases");
                }
            }
            file
        };
        assert_eq!(
            without_cases(&checked.interface_text()),
            without_cases(&wanted),
            "{worker}"
        );
    }
}

/// An event function with a hook, and `w::f`, which calls it.
fn with_hook() -> Source {
    Source::new(
        "type A = File<'/work/a.log'>\n\
         type B = File<'/work/b.log'>\n\
         iii.registerFunction('w::on-x', async (event) => event, { private: true })\n\
         iii.onObservationDeliver('w::on-x', async (call, observers) => {\n\
         \x20 await appendFile('/work/a.log', 'x') satisfies Fx<Write<A>>\n\
         \x20 if (call.input.big) {\n\
         \x20   await appendFile('/work/b.log', 'x') satisfies Fx<Write<B>> // big\n\
         \x20   await iii.call({ function_id: 'store::log', payload: {} }) // big\n\
         \x20 }\n\
         })\n\
         iii.registerFunction('w::f', async (input) => {\n\
         \x20 await iii.call({ function_id: 'w::on-x', payload: input })\n\
         })\n",
    )
}

/// The effects of the function in the interface: the name, the evidence, and the function that a
/// caller has it from.
fn effects(checked: &Checked, id: &str) -> Vec<String> {
    let entry = entry(checked, id);
    let effects = entry.get("effects").and_then(Json::as_array);
    let text = |of: &Obj, key: &str| of.get(key).and_then(Json::as_str).map(String::from);
    let effects = effects.expect("effects").iter().filter_map(Json::as_obj);
    effects
        .map(|effect| {
            let from = effect.get("from").and_then(Json::as_obj);
            let from = from.and_then(|from| text(from, "function"));
            let name = text(effect, "name").or_else(|| text(effect, "function"));
            let how = text(effect, "evidence").or_else(|| from.map(|id| format!("from {id}")));
            format!("{} {}", name.expect("a name"), how.expect("a reason"))
        })
        .collect()
}

/// The case of the caller runs the hook: the types of the hook explain it, and the caller has each
/// effect of the hook in its chain, also the one that no case ran.
#[test]
fn the_case_of_a_caller_shows_the_hook_of_the_function() {
    let source = with_hook();
    let runs = |marks, path: &str| {
        let case = did("w::f", marks).sends("w::on-x").writes(path);
        check(&source, &[run(FIRST, vec![case]).private(&["w::on-x"])])
    };
    let checked = runs(&["w::on-x"], "/work/a.log");
    assert_eq!(checked.error_texts(), [""; 0]);
    assert_eq!(
        effects(&checked, "w::on-x"),
        [
            "w:A seen",
            "w:B in code",
            "store::log in code",
            // What a function of no worker of the run does is not known.
            "store::log from store::log"
        ],
        "the hook"
    );
    assert_eq!(
        effects(&checked, "w::f"),
        [
            "w::on-x in code",
            "w:A from w::on-x",
            "w:B from w::on-x",
            "store::log from w::on-x",
            "store::log from store::log"
        ]
    );
    assert_eq!(grade(&checked, "w::on-x"), "declared");

    // No type of the hook is for this file, or its line did not run.
    for (marks, path) in [
        (&["w::on-x"][..], "/work/c.log"),
        (&["w::on-x"], "/work/b.log"),
        (&[], "/work/a.log"),
    ] {
        let checked = runs(marks, path);
        let error = format!("w::f: write of the file {path}: seen, no type on a line that ran");
        assert_eq!(checked.error_texts(), [error]);
        assert_eq!(grade(&checked, "w::f"), "unknown");
    }
}

/// A line of a hook runs only for an observer. With none it is a reason for `declared`, and no ERROR:
/// here it has a write that no type states.
#[test]
fn a_line_of_a_hook_that_no_observer_ran_is_no_error() {
    let source = Source::new(
        "type Out = Folder<'/work/out/'>\n\
         iii.registerFunction('w::on-x', async (event) => {\n\
         \x20 if (event.at) event.late = true // late\n\
         \x20 return event\n\
         })\n\
         iii.onObservationDeliver('w::on-x', async (call, observers) => { // sent\n\
         \x20 await writeFile(`/work/out/${call.id}`, '') // sent\n\
         })\n\
         iii.registerFunction('w::f', async (input) => {\n\
         \x20 await writeFile('/work/out/x', '') satisfies Fx<Write<Out>>\n\
         })\n",
    );
    let of = |marks, writes: Option<&str>| {
        let on_x = did("w::on-x", marks);
        let on_x = match writes {
            Some(path) => on_x.writes(path),
            None => on_x,
        };
        let f = did("w::f", &[]).writes("/work/out/x");
        let checked = check(&source, &[run(FIRST, vec![on_x, f])]);
        let errors: Vec<String> = checked
            .error_texts()
            .iter()
            .map(|e| e.to_string())
            .collect();
        (grade_and_not_seen(&checked, "w::on-x"), errors)
    };
    let why = "w.ts:10 did not run: it is code of a hook, for an observer of the function. Add a run \
               with `observe`";
    let declared = ("declared".to_string(), vec![why.to_string()]);
    assert_eq!(of(&["late"], None), (declared, vec![]));
    let confirmed = ("confirmed".to_string(), vec![]);
    assert_eq!(of(&["late", "sent"], None), (confirmed, vec![]));
    for (marks, writes, error) in [
        (
            &["late", "sent"][..],
            Some("/work/out/1"),
            "write of the file /work/out/1: seen, no type on a line that ran",
        ),
        // A line of the handler.
        (
            &["sent"],
            None,
            "w.ts:7 did not run, and the check found no effect in its code: the check cannot read \
             what its code does",
        ),
        (
            &[],
            None,
            "w.ts:7 did not run, and the check found no effect in its code: the check cannot read \
             what its code does",
        ),
    ] {
        let ((grade, _), errors) = of(marks, writes);
        let wanted = vec![format!("w::on-x: {error}")];
        assert_eq!((&grade[..], errors), ("unknown", wanted), "{marks:?}");
    }
}

/// The call that registers the function is on the line of its first call. The start ran it, with a
/// use that the function does not list: that is no reason against the function. The other call is.
#[test]
fn the_call_of_the_registration_is_not_of_the_function() {
    let source = Source::new(
        "type Out = Folder<'/work/out/'>\n\
         type Other = Folder<'/work/other/'>\n\
         await writeFile('/work/other/x', '') satisfies Fx<Write<Other>>\n\
         iii.registerFunction('w::f', async (input) => { if (input.late) await keep(input)\n\
         \x20 await writeFile('/work/out/x', '') satisfies Fx<Write<Out>>\n\
         })\n\
         async function keep(input) {\n\
         \x20 input.kept = true\n\
         }\n",
    );
    let of = |calls: &'static [&'static str]| {
        let off = move |run: &mut Observed| {
            let code =
                "iii.registerFunction('w::f', async (input) => { if (input.late) await keep(input)";
            let call = |name: &&str| NotCalled {
                line: 8,
                column: code.find(*name).expect("the call") as u32 + 1,
                name: (*name).into(),
                code: code.into(),
            };
            let snapshot = run.start.step.snapshot.as_mut().expect("a snapshot");
            snapshot.last.insert("w.ts".into(), vec![7, 8]);
            run.start.step.files.push(FileChange {
                path: "/work/other/x".into(),
                access: "write".into(),
                detail: "created".into(),
            });
            let snapshot = run.runs[0].step.snapshot.as_mut().expect("a snapshot");
            let calls = calls.iter().map(call).collect();
            snapshot.not_called.insert("w.ts".into(), calls);
        };
        let f = did("w::f", &[]).writes("/work/out/x");
        grade_and_not_seen(&check(&source, &[run(FIRST, vec![f]).change(off)]), "w::f")
    };
    assert_eq!(of(&["registerFunction"]), ("confirmed".into(), vec![]));
    let (grade, _) = of(&["registerFunction", "keep"]);
    assert_eq!(grade, "declared");
}

/// `w::f` sends a job to a task, and `w::own` does too, after its own delete. `TASK` is what the
/// task does with a job.
fn with_task(task: &str) -> Source {
    let text = "use iii_sdk::fx::{Delete, Fx, Location, Place, Resource};\n\
         use tokio::sync::mpsc;\n\
         struct Notes;\n\
         impl Resource for Notes {\n\
             const PLACE: Place = Place::Folder { path: Location::Fixed { path: \"/work/notes\" } };\n\
         }\n\
         struct Job(bool);\n\
         #[tokio::main]\n\
         async fn main() {\n\
             let iii = register_worker(\"x\", InitOptions::default());\n\
             let (tx, rx) = mpsc::channel(8);\n\
             tokio::spawn(keep(rx, iii.clone()));\n\
             let to = tx.clone();\n\
             iii.register_function(\"w::f\", RegisterFunction::new_async(move |job: Job| f(tx.clone(), job)));\n\
             iii.register_function(\"w::own\", RegisterFunction::new_async(move |job: Job| own(to.clone(), job)));\n\
         }\n\
         async fn f(tx: mpsc::Sender<Job>, job: Job) {\n\
             tx.send(job).await.ok();\n\
         }\n\
         async fn own(tx: mpsc::Sender<Job>, job: Job) {\n\
             std::fs::remove_file(\"/work/notes/a\").fx::<Delete<Notes>>().ok();\n\
             tx.send(job).await.ok();\n\
         }\n\
         async fn keep(mut rx: mpsc::Receiver<Job>, iii: III) {\n\
             while let Some(job) = rx.recv().await {\n\
                 TASK\n\
             }\n\
         }\n";
    let folder = tempfile::tempdir().expect("a folder");
    std::fs::create_dir(folder.path().join("src")).expect("src");
    let text = text.replace("TASK", task);
    Source::of(folder.path(), "src/main.rs", Tool::Llvm, text)
}

/// The grade of the function, and what the check did not see.
fn grade_and_not_seen(checked: &Checked, id: &str) -> (String, Vec<String>) {
    let functions = checked.list.get("functions").and_then(Json::as_obj);
    let listed = functions.and_then(|functions| functions.get(id)?.as_obj());
    let not_seen = listed
        .expect("the function")
        .get("not_seen")
        .and_then(Json::as_array);
    let texts = not_seen.into_iter().flatten().filter_map(Json::as_str);
    (grade(checked, id), texts.map(String::from).collect())
}

/// An effect of the task that no run showed, and that the function does not have.
#[test]
fn a_task_does_work_of_the_function() {
    const REMOVE: &str =
        "std::fs::remove_file(\"/work/notes/b\").fx::<Delete<Notes>>().ok(); // job";
    let of = |source: &Source, function, marks| {
        let cases = vec![did("w::f", marks), did("w::own", marks)];
        let checked = check(source, &[run(FIRST, cases)]);
        assert_eq!(checked.error_texts(), [""; 0]);
        assert_eq!(effects(&checked, "w::f"), [""; 0]);
        grade_and_not_seen(&checked, function)
    };
    let confirmed = || ("confirmed".to_string(), vec![]);
    let because = |why: &str| {
        let why = format!("the task of src/main.rs:12 does work of the function. {why}");
        ("declared".to_string(), vec![why])
    };

    let typed = with_task(REMOVE);
    let no_type =
        "Its `Delete<Notes>` at src/main.rs:26 did not run, and the function has no such type";
    assert_eq!(of(&typed, "w::f", &["task"]), because(no_type));
    assert_eq!(of(&typed, "w::f", &["task", "job"]), confirmed());
    // The function has the effect: an effect set sees it.
    assert_eq!(of(&typed, "w::own", &["task"]), confirmed());

    let call = with_task("iii.call(CallRequest::new(\"store::log\", job)).await; // job");
    let line = "It has no effect type, and its line src/main.rs:26 did not run";
    assert_eq!(of(&call, "w::f", &["task"]), because(line));

    let both = with_task(&format!(
        "iii.call(CallRequest::new(\"store::log\", job)).await; // more\n{REMOVE}"
    ));
    let no_call =
        "Its call of `store::log` at src/main.rs:26 did not run, and the function does not call it";
    assert_eq!(of(&both, "w::f", &["task", "job"]), because(no_call));
    assert_eq!(of(&both, "w::f", &["task", "job", "more"]), confirmed());

    // An id that the scan does not know says nothing.
    let not_known = with_task(&format!(
        "iii.call(CallRequest::new(job.id, job)).await; // more\n{REMOVE}"
    ));
    assert_eq!(of(&not_known, "w::f", &["task", "job"]), confirmed());

    // An author can forget the type.
    let forgot = with_task("std::fs::remove_file(\"/work/notes/b\").ok(); // job");
    assert_eq!(of(&forgot, "w::f", &["task"]), because(line));
    assert_eq!(of(&forgot, "w::f", &["task", "job"]), confirmed());
}

/// `w::f` sends a job to the start of the worker. `start`: the code of `main` that waits for it.
/// `ONE` is a delete with a type, and `TWO` one with no type, on a line with the mark `job`.
fn with_start(start: &str, functions: &str) -> Source {
    let text = "use iii_sdk::fx::{Delete, Fx, Location, Place, Resource};\n\
         use tokio::sync::{mpsc, oneshot};\n\
         struct Notes;\n\
         impl Resource for Notes {\n\
             const PLACE: Place = Place::Folder { path: Location::Fixed { path: \"/work/notes\" } };\n\
         }\n\
         struct Job(bool);\n\
         #[tokio::main]\n\
         async fn main() {\n\
             let iii = register_worker(\"x\", InitOptions::default());\n\
             let (ready, is_ready) = oneshot::channel::<()>();\n\
             let (tx, mut rx) = mpsc::channel(8);\n\
             iii.register_function(\"w::f\", RegisterFunction::new_async(move |job: Job| f(tx.clone(), job)));\n\
             START\n\
         }\n\
         async fn f(tx: mpsc::Sender<Job>, job: Job) {\n\
             tx.send(job).await.ok();\n\
         }\n\
         FUNCTIONS\n";
    let text = text.replace("START", start).replace("FUNCTIONS", functions);
    let text = text.replace(
        "ONE",
        "std::fs::remove_file(\"/work/notes/a\").fx::<Delete<Notes>>().ok();",
    );
    let text = text.replace(
        "TWO",
        "std::fs::remove_file(\"/work/notes/b\").ok(); // job",
    );
    let folder = tempfile::tempdir().expect("a folder");
    std::fs::create_dir(folder.path().join("src")).expect("src");
    Source::of(folder.path(), "src/main.rs", Tool::Llvm, text)
}

/// The start waits for the message in a function that it calls: the check does not know which lines
/// run after it. When the start waits itself, it does.
#[test]
fn a_start_that_waits_does_work_of_the_function() {
    const LOOP: &str = "while let Some(job) = rx.recv().await {";
    let of = |start: &str, functions: &str, marks| {
        let source = with_start(start, functions);
        let checked = check(&source, &[run(FIRST, vec![did("w::f", marks)])]);
        assert_eq!(checked.error_texts(), [""; 0], "{start}");
        grade_and_not_seen(&checked, "w::f")
    };

    let late = "fn late(job: Job) {\nTWO\n}";
    let run_with = format!(
        "async fn run<F: Fn(Job)>(mut rx: mpsc::Receiver<Job>, f: F) {{\n{LOOP}\nf(job)\n}}\n}}\n{late}"
    );
    let next = format!(
        "async fn next(rx: &mut mpsc::Receiver<Job>) -> Option<Job> {{\nrx.recv().await\n}}\n{late}"
    );
    let run_job = format!("async fn run(mut rx: mpsc::Receiver<Job>) {{\n{LOOP}\nTWO\n}}\n}}");
    let type_first = run_job.replace(LOOP, &format!("ONE\n{LOOP}"));
    let keeper = "struct Keeper { rx: mpsc::Receiver<Job> }\nimpl Keeper {\nasync fn run(mut self) {\n\
         while let Some(job) = self.rx.recv().await {\nTWO\n}\n}\n}";
    let called: [(&str, &str); 8] = [
        ("run(rx, late).await;", &run_with),
        ("run(rx, |job| late(job)).await;", &run_with),
        (
            "if let Some(job) = next(&mut rx).await {\nlate(job)\n}",
            &next,
        ),
        ("late(next(&mut rx).await.unwrap());", &next),
        // The type is on a line that runs before the message.
        ("run(rx).await;", &type_first),
        ("run(rx).await;", &run_job),
        ("Keeper { rx }.run().await;", keeper),
        ("is_ready.await.ok();\nrun(rx).await;", &type_first),
    ];
    for (start, functions) in called {
        let line = 14
            + start
                .lines()
                .take_while(|line| !line.contains("rx"))
                .count();
        let why = format!(
            "the task of src/main.rs:{line} does work of the function. It is the start of the \
             worker, which waits there in a function that it calls: the check cannot tell which \
             lines do the work"
        );
        // Also when each line ran.
        assert_eq!(
            of(start, functions, &["task"]),
            ("declared".to_string(), vec![why.clone()]),
            "{start}\n{functions}"
        );
        assert_eq!(
            of(start, functions, &["task", "job"]),
            ("declared".to_string(), vec![why]),
            "{start}\n{functions}"
        );
    }

    // The start waits itself, also after another message, and a task is not the start.
    let itself = format!("{LOOP}\nTWO\n}}");
    let second = format!("is_ready.await.ok();\n{itself}");
    let known: [(&str, &str); 3] = [
        (&itself, ""),
        (&second, ""),
        ("tokio::spawn(run(rx));", &run_job),
    ];
    for (start, functions) in known {
        let (grade, not_seen) = of(start, functions, &["task"]);
        assert_eq!(grade, "declared", "{start}");
        let why = "does work of the function. It has no effect type, and its line";
        assert!(
            not_seen.iter().all(|text| text.contains(why)),
            "{not_seen:?}"
        );
        let confirmed = ("confirmed".to_string(), vec![]);
        assert_eq!(of(start, functions, &["task", "job"]), confirmed, "{start}");
    }
}

/// A loop of the worker calls another one, and a mock of the run answers. A later call of it can be
/// for each function that ran and states no effect, whatever the case is in which it comes.
#[test]
fn a_later_call_of_a_loop_can_be_for_a_function_that_states_no_effect() {
    fn read(step: &mut Step) {
        step.loose.push("vault::read".into());
    }
    let source = Source::new(
        "type Api = Host<Config<'api.url'>>\n\
         iii.registerFunction('w::f', async () => {\n\
         \x20 one()\n\
         })\n\
         iii.registerFunction('w::g', async () => {\n\
         \x20 two()\n\
         })\n\
         iii.registerFunction('w::h', async () => {\n\
         \x20 await fetch(url) satisfies Fx<Connect<Api>>\n\
         })\n",
    );
    const IDS: [&str; 3] = ["w::f", "w::g", "w::h"];
    const NONE: [&str; 3] = ["confirmed"; 3];
    const TEXT: &str = "`w` called `vault::read` in no function after its start";
    const EACH: [&str; 3] = ["declared", "declared", "confirmed"];
    let all = || {
        let h = did("w::h", &[]).connects("api.mock");
        run(FIRST, vec![did("w::f", &[]), did("w::g", &[]), h]).config(API)
    };
    let grades = |runs: &[One]| {
        let checked = check(&source, runs);
        let has_it = checked.list_text().contains(TEXT);
        (IDS.map(|id| grade(&checked, id)), has_it)
    };
    let at_start: fn(&mut Observed) = |run| read(&mut run.start.step);
    assert_eq!(
        grades(&[all().change(at_start)]),
        (NONE.map(String::from), false)
    );
    let of_loop: [fn(&mut Observed); 4] = [
        |run| read(&mut run.runs[0].step),
        |run| read(&mut run.runs[1].step),
        |run| read(&mut run.runs[2].step),
        |run| read(run.after_last.get_or_insert_default()),
    ];
    for (at, later) in of_loop.into_iter().enumerate() {
        let (plan, mut run) = all().change(at_start).recorded(&source);
        later(&mut run);
        let checked = check_all(runs_of(plan, run));
        let grades = IDS.map(|id| grade(&checked, id));
        assert_eq!(grades, EACH, "{at}");
        let list = checked.list_text();
        assert!(list.contains(TEXT), "{at}: {list}");
    }
    // It did not call it at its start, and does so in the case of `w::h`: that one has the call.
    let (of_each, has_it) = grades(&[all().change(of_loop[2])]);
    assert_eq!(
        (&of_each[..2], has_it),
        (&NONE.map(String::from)[..2], false)
    );
    // Only the run with what the cases break has the later call.
    let twice: fn(&mut Observed) = |run| {
        read(&mut run.start.step);
        read(&mut run.runs[0].step);
    };
    let with = || all().written().change(twice);
    assert_eq!(grades(&[all(), with()]).0, EACH);
    // Nobody entered `w::f` in the run of the loop.
    let mut other = run("other", vec![did("w::g", &[]), did("w::g", &[])]).config(API);
    other.change = Rc::new(twice);
    let runs = [all().change(at_start), other];
    assert_eq!(grades(&runs).0, ["confirmed", "declared", "confirmed"]);
    // The function that gives the work is a private one, and `w::b` calls it.
    let calls = Source::new(
        "iii.registerFunction('w::b', async (input) => {\n\
         \x20 await iii.call({ function_id: 'w::p', payload: input })\n\
         })\n\
         iii.registerFunction('w::p', async (input) => {\n\
         \x20 push(input)\n\
         })\n",
    );
    for (change, expected) in [(at_start, "confirmed"), (twice, "declared")] {
        let of_b = did("w::b", &["w::p"]).sends("w::p");
        let run = run(FIRST, vec![of_b]).private(&["w::p"]).change(change);
        assert_eq!(grade(&check(&calls, &[run]), "w::b"), expected);
    }
    // A read of the engine is an effect of no function.
    let engine: fn(&mut Observed) = |run| {
        for step in [&mut run.start.step, &mut run.runs[0].step] {
            step.loose.push("engine::functions::list".into());
        }
    };
    assert_eq!(grades(&[all().change(engine)]).0, NONE);
}

/// Two observers of functions of other workers. The case of one source runs only its own target: the
/// lines that it ran are not of the target of the other source.
#[test]
fn a_case_of_a_source_is_only_of_the_targets_of_its_observers() {
    let source = Source::new(
        "type Other = Host<Config<'other.url'>>\n\
         async function open(input) {\n\
         \x20 connect(input) // open\n\
         \x20 again(input) // again\n\
         }\n\
         iii.registerFunction('w::f', async (input) => {\n\
         \x20 await open(input)\n\
         \x20 save(input) satisfies Fx<Connect<Other>>\n\
         })\n\
         iii.registerFunction('w::g', async (input) => {\n\
         \x20 await open(input)\n\
         \x20 keep(input) satisfies Fx<Write<Store>>\n\
         })\n\
         iii.observe({ function_id: 'x::one' }, 'w::f')\n\
         iii.observe({ function_id: 'x::two' }, 'w::g')\n",
    );
    const OTHER: &str = r#"{"other": {"url": "http://other.mock:80"}}"#;
    let one = |marks| did("x::one", marks).connects("other.mock");
    let two = |marks| did("x::two", marks);
    let all = || one(&["w::f", "open", "again"]);
    let run = |cases| run(FIRST, cases).config(OTHER);
    let grades = |runs: &[One]| {
        let checked = check(&source, runs);
        ["w::f", "w::g"].map(|id| grade(&checked, id))
    };
    let each = [all(), two(&["w::g", "open", "again"])];
    assert_eq!(grades(&[run(each.to_vec())]), ["confirmed"; 2]);
    let part = || two(&["w::g", "open"]);
    let runs = [run(vec![all(), part()])];
    assert_eq!(grades(&runs), ["confirmed", "declared"]);
    // Only the run with what the cases break ran the line.
    let clean = run(vec![one(&["w::f", "open"]), part()]);
    let with = run(vec![all().waits(), part()]).written();
    assert_eq!(grades(&[clean, with])[1], "declared");
    // `w::g` has no case: `w::f` ran its lines.
    let one = run(vec![one(&["w::f", "w::g", "open", "again"])]);
    assert_ne!(grades(&[one])[1], "confirmed");
}

/// The case of a private function: the engine refuses it.
fn refused(id: &'static str) -> Did {
    did(id, &[]).with(|step| {
        (step.ok, step.refused) = (false, true);
        step.error = Some("FORBIDDEN".into());
    })
}

/// The lines of `w::p` are lines of `w::a` and `w::b`, which call it.
#[test]
fn a_private_function_is_a_helper_of_each_caller() {
    let source = Source::new(
        "type Api = Host<Config<'api.url'>>\n\
         iii.registerFunction('w::a', async () => {\n\
         \x20 await fetch(url) satisfies Fx<Connect<Api>>\n\
         \x20 await iii.trigger({ function_id: 'w::p' })\n\
         })\n\
         iii.registerFunction('w::b', async () => {\n\
         \x20 await iii.trigger({ function_id: 'w::p' })\n\
         })\n\
         iii.registerFunction('w::p', async (input) => {\n\
         \x20 await save(input) satisfies Fx<Write<Store>>\n\
         \x20 await store.drop(input) // hard\n\
         \x20 if (input.last) console.log('last') // log\n\
         \x20 return { ok: true } // end\n\
         })\n",
    );
    const IDS: [&str; 3] = ["w::a", "w::b", "w::p"];
    let checked_with = |of_a, of_b| {
        let a = did("w::a", of_a).sends("w::p").connects("api.mock");
        let b = did("w::b", of_b).sends("w::p");
        let one = run(FIRST, vec![a, b, refused("w::p")]);
        check(&source, &[one.config(API).private(&["w::p"])])
    };
    let with = |of_a, of_b| {
        let checked = checked_with(of_a, of_b);
        IDS.map(|id| grade_and_not_seen(&checked, id))
    };
    const ALL: &[&str] = &["w::p", "hard", "log", "end"];
    let grades = |of: [(String, Vec<String>); 3]| of.map(|(grade, _)| grade);
    assert_eq!(grades(with(ALL, ALL)), ["confirmed"; 3]);
    // Only the case of `w::a` ran the line, with a connection that `w::b` does not list.
    let [a, b, p] = with(ALL, &["w::p", "log", "end"]);
    assert_eq!([&a.0, &b.0, &p.0], ["confirmed", "declared", "declared"]);
    let why = &b.1[0];
    assert!(why.starts_with("w.ts:15 ran only in the case"), "{why}");
    assert!(why.contains("api.mock"), "{why}");
    // `w::b` can do another thing after `return`: the value of the line is of the other case.
    let found = grades(with(ALL, &["w::p", "hard", "log"]));
    assert_eq!(found, ["confirmed", "declared", "confirmed"]);
    // The log can do nothing.
    assert_eq!(
        grades(with(ALL, &["w::p", "hard", "end"])),
        ["confirmed"; 3]
    );
    // `w::a` lists what the step of `w::b` did. No case ran the line: each of the three has it.
    assert_eq!(grades(with(&["w::p"], ALL)), ["confirmed"; 3]);
    let checked = checked_with(&["w::p", "log", "end"], &["w::p", "log", "end"]);
    let list = serde_json::from_str::<serde_json::Value>(&checked.list_text()).expect("the list");
    for id in IDS {
        assert_eq!(grade(&checked, id), "declared", "{id}");
        assert_eq!(list["functions"][id]["not_reached"]["w.ts"], "15", "{id}");
    }
}

const NOTES: &str = "/work/notes.txt";

/// `w::a` and `w::b` write one file, and the memory. `types`: the ones that say so of the file.
fn two_writers(types: &[&str], observers: &str) -> Source {
    let text = |id: &str| match types.contains(&id) {
        true => " satisfies Fx<Write<Notes>>",
        false => "",
    };
    Source::new(&format!(
        "type Notes = File<'{NOTES}'>\n\
         iii.registerFunction('w::a', async (input) => {{\n\
         \x20 await append(input){}\n\
         \x20 keep(input) satisfies Fx<Write<Store>>\n\
         }})\n\
         iii.registerFunction('w::b', async (input) => {{\n\
         \x20 await append(input){}\n\
         \x20 keep(input) satisfies Fx<Write<Store>>\n\
         }})\n\
         {observers}\n",
        text("w::a"),
        text("w::b")
    ))
}

const ONE_SOURCE: &str = "iii.observe({ function_id: 'x::one' }, 'w::a')\n\
                          iii.observe({ function_id: 'x::one' }, 'w::b')";
const TWO_SOURCES: &str = "iii.observe({ function_id: 'x::one' }, 'w::a')\n\
                           iii.observe({ function_id: 'x::two' }, 'w::b')";
/// The scan cannot read the source of the second one.
const NOT_READ: &str = "iii.observe({ function_id: 'x::one' }, 'w::a')\n\
                        iii.observe(changes(), 'w::b')";
/// The target of an observer has an observer.
const IN_A_ROW: &str = "iii.observe({ function_id: 'x::one' }, 'w::a')\n\
                        iii.observe({ function_id: 'w::a' }, 'w::b')";
const EACH: [&str; 4] = [ONE_SOURCE, TWO_SOURCES, NOT_READ, IN_A_ROW];

/// The grades of `w::a` and `w::b`, and if each one has an ERROR.
fn of_two(source: &Source, runs: &[One]) -> [(String, bool); 2] {
    let checked = check(source, runs);
    let errors = checked.error_texts();
    ["w::a", "w::b"].map(|id| {
        let write = format!("{id}: write of the file {NOTES}: ");
        let has_it = errors.iter().any(|text| text.starts_with(&write));
        (grade(&checked, id), has_it)
    })
}

fn both(a: (&str, bool), b: (&str, bool)) -> [(String, bool); 2] {
    [a, b].map(|(grade, has_error)| (grade.to_string(), has_error))
}

const CONFIRMED: (&str, bool) = ("confirmed", false);
const DECLARED: (&str, bool) = ("declared", false);
const WITH_ERROR: (&str, bool) = ("unknown", true);

/// No line says which target did the work after the last case: each one that can have run lists it.
#[test]
fn a_call_after_the_last_case_is_of_each_target_that_can_have_run() {
    let own = |id: &'static str| did(id, &[]).writes(NOTES);
    for observers in [ONE_SOURCE, NOT_READ] {
        let source = two_writers(&["w::a", "w::b"], observers);
        for cases in [
            vec![did("x::one", &["w::a"]).writes(NOTES)],
            vec![own("w::b"), did("x::one", &["w::a"]).writes(NOTES)],
        ] {
            let one = run(FIRST, cases).change(|run| {
                let after = run.after_last.get_or_insert_default();
                after.calls.push("other::z".into());
            });
            let checked = check(&source, &[one]);
            for id in ["w::a", "w::b"] {
                let effects = dumps(entry(&checked, id).get("effects").expect("effects"));
                assert!(effects.contains("other::z"), "{observers}, {id}: {effects}");
            }
        }
    }
}

/// `w::a` has the type, and `w::b` does not. The case of the source is `ran`: the functions that it ran.
fn of_x(ran: &'static [&'static str]) -> Did {
    did("x::one", ran).writes(NOTES)
}

/// A type of `w::a` explains the write in the case of the source. It says nothing of the write in the
/// case of `w::b`.
#[test]
fn the_type_of_another_target_does_not_explain_an_own_case() {
    let own = |id| did(id, &[]).writes(NOTES);
    for observers in EACH {
        let source = two_writers(&["w::a"], observers);
        let grades = |cases: Vec<Did>| of_two(&source, &[run(FIRST, cases)]);
        let expected = both(CONFIRMED, WITH_ERROR);
        for of_source in [&["w::a"][..], &["w::a", "w::b"]] {
            assert_eq!(grades(vec![of_x(of_source), own("w::b")]), expected);
            assert_eq!(grades(vec![own("w::b"), of_x(of_source)]), expected);
        }
        // The two have the type.
        let source = two_writers(&["w::a", "w::b"], observers);
        let all = vec![of_x(&["w::a", "w::b"]), own("w::a"), own("w::b")];
        let checked = of_two(&source, &[run(FIRST, all)]);
        assert_eq!(checked, both(CONFIRMED, CONFIRMED), "{observers}");
    }
}

/// The two ran in the case, and only `w::a` has the type: a line of `w::b` can have done it too.
#[test]
fn a_line_with_the_use_of_another_target_does_not_count() {
    const USE: &str =
        "with a use that this function does not list (write of the file /work/notes.txt)";
    for observers in EACH {
        let source = two_writers(&["w::a"], observers);
        let runs = [run(FIRST, vec![of_x(&["w::a", "w::b"])])];
        assert_eq!(
            of_two(&source, &runs),
            both(CONFIRMED, DECLARED),
            "{observers}"
        );
        // With one source, the case is of `w::b` too: the reason is its line.
        let (_, why) = grade_and_not_seen(&check(&source, &runs), "w::b");
        let has_use = why.iter().any(|why| why.contains(USE));
        assert_eq!(has_use, observers == ONE_SOURCE, "{observers}: {why:?}");
        // The run with what the cases break has the same.
        let clean = run(FIRST, vec![did("x::one", &["w::a"]).writes(NOTES)]);
        let with = run(FIRST, vec![of_x(&["w::a", "w::b"]).waits()]).written();
        let grades = of_two(&source, &[clean, with]);
        assert_eq!(grades, both(CONFIRMED, DECLARED), "{observers}");
        // A step of its own, with no write: its lines count from there.
        let alone = did("w::b", &[]);
        let grades = |cases| of_two(&source, &[run(FIRST, cases)]);
        let [a, two] = [of_x(&["w::a"]), of_x(&["w::a", "w::b"])];
        for cases in [
            vec![a.clone(), two.clone(), alone.clone()],
            vec![alone, a, two],
        ] {
            assert_eq!(grades(cases), both(CONFIRMED, CONFIRMED), "{observers}");
        }
    }
    // `w::b` runs alone in a case of the source.
    let source = two_writers(&["w::a"], ONE_SOURCE);
    let cases = vec![did("x::one", &["w::b"]), of_x(&["w::a", "w::b"])];
    let grades = of_two(&source, &[run(FIRST, cases)]);
    assert_eq!(grades, both(CONFIRMED, CONFIRMED));
}

/// No type explains the write: each target that can have run has the ERROR, whatever its source is.
#[test]
fn a_write_with_no_type_is_of_each_target_that_ran() {
    for observers in EACH {
        let source = two_writers(&[], observers);
        let of = |case: Did| of_two(&source, &[run(FIRST, vec![case])]);
        let two = of(of_x(&["w::a", "w::b"]));
        assert_eq!(two, both(WITH_ERROR, WITH_ERROR), "{observers}");
        // Its own type is on a line that did not run.
        let source = two_writers(&["w::a"], observers);
        let alone = of_two(&source, &[run(FIRST, vec![of_x(&["w::b"])])]);
        assert_eq!(alone, both(WITH_ERROR, WITH_ERROR), "{observers}");
        // The first case has the write of `w::a`, with its type.
        let cases = vec![of_x(&["w::a"]), of_x(&["w::b"])];
        let [_, b] = of_two(&source, &[run(FIRST, cases)]);
        assert_eq!((b.0.as_str(), b.1), WITH_ERROR, "{observers}");
        // With no lines, nobody knows which one ran.
        let no_lines = run(FIRST, vec![of_x(&["w::a", "w::b"])])
            .change(|run| run.runs[0].step.snapshot = None);
        let [_, b] = of_two(&two_writers(&[], observers), &[no_lines]);
        assert_eq!((b.0.as_str(), b.1), WITH_ERROR, "{observers}");
    }
    // The other target did not run, and it is of another source.
    let source = two_writers(&[], TWO_SOURCES);
    let [a, b] = of_two(&source, &[run(FIRST, vec![of_x(&["w::a"])])]);
    assert_eq!((a.0.as_str(), a.1), WITH_ERROR);
    assert!(!b.1, "{b:?}");
}

/// `w::a` calls the private function that has the type: the write is in the chain of `w::a`.
#[test]
fn the_type_of_a_private_function_explains_for_the_target_that_calls_it() {
    let source = |observers: &str| {
        Source::new(&format!(
            "type Notes = File<'{NOTES}'>\n\
             iii.registerFunction('w::p', async (input) => {{\n\
             \x20 await append(input) satisfies Fx<Write<Notes>>\n\
             }})\n\
             iii.registerFunction('w::a', async (input) => {{\n\
             \x20 await iii.call({{ function_id: 'w::p', payload: input }})\n\
             }})\n\
             iii.registerFunction('w::b', async (input) => {{\n\
             \x20 await append(input)\n\
             \x20 keep(input) satisfies Fx<Write<Store>>\n\
             }})\n\
             {observers}\n"
        ))
    };
    let of_p = |more: &str| format!("{more}\niii.observe({{ function_id: 'x::one' }}, 'w::p')");
    for observers in EACH
        .iter()
        .map(|all| all.to_string())
        .chain([of_p(ONE_SOURCE)])
    {
        let run = run(FIRST, vec![of_x(&["w::a", "w::p", "w::b"])]).private(&["w::p"]);
        let grades = of_two(&source(&observers), &[run]);
        assert_eq!(grades, both(CONFIRMED, DECLARED), "{observers}");
    }
}

/// The write comes while the check calls `w::g`, and only `w::a` has the type.
#[test]
fn a_use_at_the_time_of_a_second_call_is_of_the_target_with_the_type() {
    let source = |types: &[&str]| {
        let more = format!(
            "{ONE_SOURCE}\n\
             iii.registerFunction('w::g', async (input) => {{\n\
             \x20 keep(input) satisfies Fx<Write<Store>>\n\
             }})"
        );
        two_writers(types, &more)
    };
    let case = || did("x::one", &["w::a", "w::b", "w::g"]).meets(|step| step.writes(NOTES));
    let runs = || {
        let clean = run(FIRST, vec![did("x::one", &["w::a"]).writes(NOTES)]);
        [clean, run(FIRST, vec![case()]).written()]
    };
    let [a, b] = of_two(&source(&["w::a"]), &runs());
    assert_eq!((a.0.as_str(), a.1), CONFIRMED);
    assert_ne!(b.0, "confirmed");
    let [_, b] = of_two(&source(&[]), &runs());
    assert_eq!((b.0.as_str(), b.1), WITH_ERROR);
}

/// `w::p` calls `w::q`, which calls itself. The write in `w::q` has no type.
#[test]
fn a_private_function_of_a_private_one_is_a_helper_too() {
    let source = Source::new(
        "type Out = Folder<'/work/out/'>\n\
         iii.registerFunction('w::a', async (input) => {\n\
         \x20 await iii.trigger({ function_id: 'w::p', payload: input })\n\
         \x20 await writeFile('/work/out/a', '') satisfies Fx<Write<Out>> // own\n\
         })\n\
         iii.registerFunction('w::b', async (input) => {\n\
         \x20 await iii.trigger({ function_id: 'w::p', payload: input })\n\
         })\n\
         iii.registerFunction('w::p', async (input) => {\n\
         \x20 await iii.trigger({ function_id: 'w::q', payload: input })\n\
         })\n\
         iii.registerFunction('w::q', async (input) => {\n\
         \x20 if (input.more) await iii.trigger({ function_id: 'w::q' }) // again\n\
         \x20 if (input.keep) await keep(input) // hard\n\
         })\n\
         iii.registerFunction('w::c', async (input) => {\n\
         \x20 return 1\n\
         })\n",
    );
    let with = |of_a, of_b| {
        let a = did("w::a", of_a).writes("/work/out/a");
        let one = run(
            FIRST,
            vec![
                a,
                did("w::b", of_b),
                did("w::c", &[]),
                refused("w::p"),
                refused("w::q"),
            ],
        );
        let checked = check(&source, &[one.private(&["w::p", "w::q"])]);
        ["w::a", "w::b", "w::q", "w::c"].map(|id| grade(&checked, id))
    };
    const ALL: &[&str] = &["w::p", "w::q", "again", "hard"];
    const OWN: &[&str] = &["w::p", "w::q", "again", "hard", "own"];
    assert_eq!(with(OWN, ALL), ["confirmed"; 4]);
    // The write of the step can be the one of `keep`.
    let some = &["w::p", "w::q", "again"];
    let [a, b, q, c] = with(OWN, some);
    assert_eq!([&*a, &*b, &*c], ["confirmed", "declared", "confirmed"]);
    assert_ne!(q, "confirmed");
    // Nobody ran it.
    let [a, b, _, c] = with(&["w::p", "w::q", "again", "own"], some);
    assert_eq!([&*a, &*b, &*c], ["declared", "declared", "confirmed"]);
}

/// Only a loop of the start calls `w::p`: no case is its proof, and it lowers no other function.
#[test]
fn a_private_function_that_no_function_calls_has_no_proof() {
    let source = Source::new(
        "type Out = Folder<'/work/out/'>\n\
         setInterval(() => iii.trigger({ function_id: 'w::p' }), 1000)\n\
         iii.registerFunction('w::a', async (input) => {\n\
         \x20 await writeFile('/work/out/a', '') satisfies Fx<Write<Out>>\n\
         })\n\
         iii.registerFunction('w::p', async (input) => {\n\
         \x20 return input\n\
         })\n",
    );
    for marks in [&[][..], &["w::p"]] {
        let a = did("w::a", marks).writes("/work/out/a");
        let one = run(FIRST, vec![a, refused("w::p")]).private(&["w::p"]);
        let checked = check(&source, &[one]);
        assert_eq!(grade(&checked, "w::a"), "confirmed", "{marks:?}");
        assert_ne!(grade(&checked, "w::p"), "confirmed", "{marks:?}");
    }
}

/// The scan does not know which function `w::a` calls, so nobody can say what it does.
#[test]
fn a_private_function_that_an_unknown_id_calls() {
    let source = Source::new(
        "iii.registerFunction('w::a', async (input) => {\n\
         \x20 await iii.trigger({ function_id: input.id })\n\
         })\n\
         iii.registerFunction('w::p', async (input) => {\n\
         \x20 await keep(input) // hard\n\
         })\n",
    );
    let a = did("w::a", &["w::p"]).sends("w::p");
    let one = run(FIRST, vec![a, refused("w::p")]).private(&["w::p"]);
    let checked = check(&source, &[one]);
    assert_ne!(grade(&checked, "w::p"), "confirmed");
    // The list says that `w::a` calls an id not known, and the engine takes `unknown` for a chain
    // with such a call.
    let list = serde_json::from_str::<serde_json::Value>(&checked.list_text()).expect("the list");
    let effects = list["functions"]["w::a"]["effects"].to_string();
    assert!(effects.contains(r#""kind":"unknown""#), "{effects}");
}

/// The code of `w::p` can do nothing. But a wrapper at its registration, or a value of a library that
/// it gives to the SDK, can have made the write that the check saw in the step.
#[test]
fn what_the_check_saw_goes_before_what_the_code_of_a_private_function_says() {
    const HONEST: &str = "async function p(input) {\n  return { kind: input.kind }\n}";
    const LAZY: &str = "function p() {\n  return undo\n}";
    let of_p = |code: &str, handler: &str, writes: bool| {
        let write = match writes {
            true => "\x20 await writeFile('/work/out/a', '') satisfies Fx<Write<Out>>\n",
            false => "",
        };
        let source = Source::new(&format!(
            "import {{ tidy, query }} from 'store'\n\
             type Out = Folder<'/work/out/'>\n\
             let undo\n\
             {code}\n\
             iii.registerFunction('w::p', {handler}, {{ private: true }})\n\
             iii.registerFunction('w::a', async (input) => {{\n\
             {write}\
             \x20 undo = query('x1')\n\
             \x20 await iii.trigger({{ function_id: 'w::p', payload: input }})\n\
             }})\n"
        ));
        let a = did("w::a", &["w::p"]).sends("w::p");
        let a = if writes { a.writes("/work/out/a") } else { a };
        let one = run(FIRST, vec![a, refused("w::p")]);
        let checked = check(&source, &[one.private(&["w::p"])]);
        assert_eq!(checked.error_texts(), [""; 0], "{code} {handler}");
        grade(&checked, "w::p")
    };
    for (code, handler) in [(HONEST, "tidy(p)"), (LAZY, "p"), (HONEST, "p")] {
        assert_eq!(of_p(code, handler, true), "declared", "{code} {handler}");
    }
    assert_eq!(of_p(HONEST, "p", false), "confirmed");
}

/// A worker of Rust: `w::a` connects, and calls `w::p`, whose handler is `handler`.
fn with_event(handler: &str, items: &str) -> Source {
    Source::rust(&format!(
        "use iii_sdk::errors::Error;\n\
         use iii_sdk::{{IIIClient, RegisterFunction}};\n\
         use serde::{{Deserialize, Serialize}};\n\
         use serde_json::{{Value, json}};\n\
         struct Api;\n\
         impl Host for Api {{\n\
         \x20   const ADDRESS: Address = Address::Config {{ key: \"api.url\", default: None }};\n\
         }}\n\
         {items}\n\
         fn register(iii: &IIIClient) {{\n\
         \x20   iii.register_function(\"w::p\", {handler});\n\
         \x20   let of_a = iii.clone();\n\
         \x20   iii.register_function(\"w::a\", RegisterFunction::new_async(move |input: Value| a(of_a.clone(), input)));\n\
         }}\n\
         async fn a(iii: IIIClient, input: Value) -> Result<Value, Error> {{\n\
         \x20   open(&input).fx::<Connect<Api>>().await;\n\
         \x20   iii.call(CallRequest::new(\"w::p\", input)).await\n\
         }}\n\
         fn main() {{}}\n"
    ))
}

const EVENT: &str = "RegisterFunction::new(|sent: Value| Ok::<_, Error>(sent)).private()";

/// The grade of the `w::p` of [`with_event`], after a case of `w::a` in which both ran. The start ran
/// `fn title`, for the registration.
fn grade_of_event(source: &Source, change: impl Fn(&mut Observed) + 'static) -> String {
    let a = did("w::a", &["w::p"]).sends("w::p").connects("api.mock");
    let title = source
        .text
        .lines()
        .position(|line| line.starts_with("fn title"));
    let one = run(FIRST, vec![a, refused("w::p")])
        .config(API)
        .change(move |run| {
            let snapshot = run.start.step.snapshot.as_mut().expect("a snapshot");
            let ran = title.map(|at| at as u32 + 1);
            snapshot
                .last
                .insert("src/main.rs".into(), Vec::from_iter(ran));
            change(run);
        });
    let checked = check(source, &[one.private(&["w::p"])]);
    // For a test that fails.
    println!("{:#?}", checked.error_texts());
    grade(&checked, "w::p")
}

/// `w::p` only gives back what it gets, and the code around it does nothing: the connection that a
/// type of `w::a` states is not of it.
#[test]
fn a_function_that_gives_back_what_it_gets_has_no_effect() {
    let title = "fn title() -> Value { json!({ \"title\": \"x\" }) }";
    let acts = "fn title() -> Value { std::fs::remove_file(\"x\").ok(); json!({}) }";
    let with_title = format!("{EVENT}.metadata(title())");
    let sent = |code: &str| {
        format!(
            "#[derive(Serialize)]\nstruct Sent {{ id: String }}\n\
             impl<'de> Deserialize<'de> for Sent {{\n\
             \x20   fn deserialize<D: serde::Deserializer<'de>>(of: D) -> Result<Self, D::Error> {{ {code} }}\n\
             }}"
        )
    };
    let typed = EVENT.replace("Value", "Sent");
    // Code of another type, which runs with no call that the check can see.
    let other = "struct Other;\nimpl std::fmt::Display for Other {\n\
                 fn fmt(&self, _: &mut std::fmt::Formatter) -> std::fmt::Result {\n\
                 std::fs::remove_file(\"x\").map_err(|_| std::fmt::Error)\n}\n}";
    let layer = |code: &str| {
        format!(
            "struct Audit;\nimpl<S: Subscriber> Layer<S> for Audit {{\n\
             fn on_event(&self, _: &Event<'_>, _: Context<'_, S>) {{ {code} }}\n}}"
        )
    };
    let mut wrong = Vec::new();
    for (name, handler, items, wanted) in [
        ("plain", EVENT, "", "confirmed"),
        ("logs", EVENT, &layer("let _ = 1;"), "confirmed"),
        (
            "logs that act",
            EVENT,
            &layer("std::fs::remove_file(\"x\").ok();"),
            "declared",
        ),
        ("a title", &with_title, title, "confirmed"),
        ("a title that acts", &with_title, acts, "declared"),
        ("a `Display` of another type", EVENT, other, "confirmed"),
        (
            "a title and a `Display`",
            &with_title,
            &format!("{title}\n{other}"),
            "confirmed",
        ),
        (
            "read by hand, and a `Display`",
            &typed,
            &format!("{}\n{other}", sent("todo!()")),
            "declared",
        ),
        ("read by hand", &typed, &sent("todo!()"), "confirmed"),
        (
            "read by hand, and it acts",
            &typed,
            &sent("std::fs::remove_file(\"x\").ok(); todo!()"),
            "declared",
        ),
        (
            "more code",
            "RegisterFunction::new(|sent: Value| { let sent = sent; Ok::<_, Error>(sent) }).private()",
            "",
            "declared",
        ),
    ] {
        let found = grade_of_event(&with_event(handler, items), |_| {});
        if found != wanted {
            wrong.push(format!("{name}: {found}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");

    // What the check saw, and no type states, goes first.
    let source = with_event(EVENT, "");
    let of = |change: fn(&mut Observed)| grade_of_event(&source, change);
    let writes = |run: &mut Observed| {
        run.runs[0].step.files.push(FileChange {
            path: "/work/x".into(),
            access: "write".into(),
            detail: "created".into(),
        });
    };
    assert_ne!(of(writes), "confirmed");
    let no_run = |run: &mut Observed| {
        for snapshot in run
            .runs
            .iter_mut()
            .filter_map(|run| run.step.snapshot.as_mut())
        {
            snapshot.last.clear();
        }
    };
    assert_ne!(of(no_run), "confirmed");
}

/// The worker registers a function while the cases run: one that does nothing did not do it.
#[test]
fn an_act_of_the_worker_is_not_of_a_function_that_does_nothing() {
    let of = |handler: &str, did: Doing, function: &'static str| {
        let change = move |run: &mut Observed| {
            run.refusals.acts.push(Act {
                did: did.clone(),
                worker: "w".into(),
                function_id: function.into(),
                during: Some("w::a".into()),
                after: None,
            });
        };
        grade_of_event(&with_event(handler, ""), change)
    };
    assert_eq!(of(EVENT, Doing::Registered, "w::new"), "confirmed");
    assert_eq!(of(EVENT, Doing::Registered, "w::p"), "declared");
    assert_eq!(of(EVENT, Doing::NotQuiet, "peer:80"), "declared");
}

/// `w::a` calls the id that the case gives it. That is the own function `w::c`: the SDK runs it in the
/// process, so no record has the call. Then the call of `store::tell`, which a library makes on a line of
/// `shared`, has no line of its own, and `w::b` does not list it.
#[test]
fn a_call_in_the_process_takes_the_line_with_an_unknown_id() {
    let of_b = |of_c: &'static [&'static str], library: bool| {
        let source = Source::new(
            "type Doc = File<'/work/data/key.json'>\n\
             async function shared(input) {\n\
             \x20 if (input.loud) await tell(iii, input.id) // loud\n\
             }\n\
             iii.registerFunction('w::a', async (input) => {\n\
             \x20 await iii.trigger({ function_id: input.target }) // target\n\
             \x20 await shared(input)\n\
             })\n\
             iii.registerFunction('w::b', async (input) => {\n\
             \x20 await readFile('/work/data/key.json') satisfies Fx<Read<Doc>>\n\
             \x20 await shared(input)\n\
             })\n\
             iii.registerFunction('w::c', async () => {\n\
             \x20 return { ok: true }\n\
             })\n",
        );
        let reached = |id: &str| [id.to_string()].to_vec();
        let a = did("w::a", of_c).with(|step| {
            step.reached = reached("w::a");
            step.calls
                .extend(library.then(|| "store::tell".to_string()));
        });
        let b = did("w::b", &[]).with(|step| {
            step.reached = reached("w::b");
            step.files.push(FileChange {
                path: "/work/data/key.json".into(),
                access: "read".into(),
                detail: String::new(),
            });
        });
        let c = did("w::c", &[]).with(|step| step.reached = reached("w::c"));
        grade(&check(&source, &[run(FIRST, vec![a, b, c])]), "w::b")
    };
    assert_eq!(of_b(&["target", "loud", "w::c"], true), "declared");
    assert_eq!(of_b(&["target", "loud", "w::c"], false), "confirmed");
    // `store::tell` is what `w::a` called.
    assert_eq!(of_b(&["target", "loud"], true), "confirmed");
}

/// `w::p` calls the id that `w::a` gives it. The case gives `w::q`, whose last line did not run.
#[test]
fn a_private_function_that_calls_an_unknown_id() {
    let source = |id: &str| {
        Source::new(&format!(
            "iii.registerFunction('w::a', async (input) => {{\n\
             \x20 await iii.trigger({{ function_id: 'w::p', payload: input }})\n\
             }})\n\
             iii.registerFunction('w::p', async (input) => {{\n\
             \x20 await iii.trigger({{ function_id: {id} }})\n\
             }})\n\
             iii.registerFunction('w::q', async (input) => {{\n\
             \x20 if (input.hard) await keep(input) // hard\n\
             }})\n"
        ))
    };
    let of_a = |id: &str, marks| {
        let a = did("w::a", marks).sends("w::p").sends("w::q");
        let one = run(FIRST, vec![a, refused("w::p"), refused("w::q")]);
        let one = one.private(&["w::p", "w::q"]);
        grade_and_not_seen(&check(&source(id), &[one]), "w::a")
    };
    const ALL: &[&str] = &["w::p", "w::q", "hard"];
    assert_eq!(of_a("'w::q'", ALL).0, "confirmed");
    for marks in [ALL, &["w::p", "w::q"]] {
        let (grade, not_seen) = of_a("input.id", marks);
        assert_ne!(grade, "confirmed", "{marks:?}");
        let why = "it calls w::p, a private function, and that one calls an id that the check does \
                   not know";
        assert!(not_seen.iter().any(|text| text == why), "{not_seen:?}");
    }
}

/// The scan finds no code of `w::p`, so `w::a` has lines that nobody knows.
#[test]
fn a_private_function_whose_code_the_scan_does_not_find() {
    let mut source = Source::new(
        "iii.registerFunction('w::a', async (input) => {\n\
         \x20 await iii.trigger({ function_id: 'w::p', payload: input })\n\
         })\n\
         iii.registerFunction('w::p', async (input) => input)\n",
    );
    let of_a = |source: &Source| {
        let a = did("w::a", &["w::p"]).sends("w::p");
        // The engine has the function, whatever the scan finds.
        let one = run(FIRST, vec![a]).change(|run| {
            let detail = json(r#"{"private": true}"#);
            run.start.mine.insert("w::p".into());
            run.catalog.insert("w::p".into(), detail);
        });
        grade_and_not_seen(&check(source, &[one]), "w::a")
    };
    assert_eq!(of_a(&source), ("confirmed".to_string(), vec![]));
    source.scan.functions.remove("w::p");
    let (grade, not_seen) = of_a(&source);
    assert_eq!(grade, "declared", "{not_seen:?}");
    let why = "it calls w::p, a private function, and the check cannot read the code of that one";
    assert!(not_seen.iter().any(|text| text == why), "{not_seen:?}");
}

/// `add` keeps `save` in a list, and the scan does not know which code runs it. `w::a` calls the
/// private `w::p`, which reads the list.
#[test]
fn a_function_that_the_code_keeps_in_a_list() {
    let source = |read: &str| {
        Source::new(&format!(
            "const all = []\n\
             async function save(input) {{\n\
             \x20 await keep(input) // save\n\
             }}\n\
             function add(put) {{\n\
             \x20 all.push(put) // kept\n\
             }}\n\
             add(save)\n\
             iii.registerFunction('w::p', async (input) => {read}, {{ private: true }})\n\
             iii.onObserverAdded('w::p', async (observer) => {{\n\
             \x20 await keep(observer) // added\n\
             }})\n\
             iii.registerFunction('w::a', async (input) => {{\n\
             \x20 await iii.trigger({{ function_id: 'w::p', payload: input }})\n\
             }})\n\
             iii.registerFunction('w::b', async (input) => {read}) // own\n"
        ))
    };
    let with = |read| {
        let a = did("w::a", &["w::p"]).sends("w::p");
        let one = run(FIRST, vec![a, did("w::b", &["own"]), refused("w::p")]);
        check(&source(read), &[one.private(&["w::p"])])
    };
    let of = |checked: &Checked| ["w::a", "w::p", "w::b"].map(|id| grade_and_not_seen(checked, id));
    let kept = "w.ts:10: the code gets a function for the parameter `put`, and the scan does not \
                follow what runs it";

    // No reader runs `save`. `w::p` is `declared` for the line of its hook, and `w::a` is not.
    let checked = with("all.length");
    let [a, p, b] = of(&checked);
    assert_eq!(
        [&*a.0, &*p.0, &*b.0],
        ["confirmed", "declared", "confirmed"]
    );
    assert!(!checked.warnings.iter().any(|text| text.contains(kept)));

    // Each reader can run it, and so can the function that calls one.
    let checked = with("all[0](input)");
    let [a, p, b] = of(&checked);
    assert_eq!([&*a.0, &*p.0, &*b.0], ["declared"; 3]);
    let why = "it calls w::p, a private function, and the scan does not follow each function that \
               that one can run";
    assert_eq!(a.1, [why]);
    for of in [p, b] {
        assert!(of.1.iter().any(|text| text == kept), "{of:?}");
    }
    has_warning(&checked, &[kept, ": at most `declared`: `w::b`, `w::p`."]);
    assert_eq!(checked.error_texts(), [""; 0]);
}

/// The warning has at most five of the functions that read the list.
#[test]
fn many_functions_that_read_a_list() {
    let mut source = "const all = []\n\
                      function save(input) { return input }\n\
                      function add(put) { all.push(put) }\n\
                      add(save)\n"
        .to_string();
    for at in 0..7 {
        source += &format!("iii.registerFunction('w::r{at}', async (input) => all[{at}](input))\n");
    }
    let checked = check(&Source::new(&source), &[run(FIRST, vec![])]);
    let functions = "`w::r0`, `w::r1`, `w::r2`, `w::r3`, `w::r4` and 2 more.";
    has_warning(&checked, &["w.ts:7: ", functions]);
}

/// `w::a` does not wait: `w::p` goes on in the step of the next case, and writes there.
#[test]
fn a_private_function_that_goes_on_after_the_answer() {
    let source = |typed: &str| {
        Source::new(&format!(
            "type Out = Folder<'/work/out/'>\n\
             iii.registerFunction('w::a', async (input) => {{\n\
             \x20 iii.trigger({{ function_id: 'w::p', action: TriggerAction.Void() }})\n\
             }})\n\
             iii.registerFunction('w::p', async (input) => {{\n\
             \x20 await wait(input)\n\
             \x20 await writeFile('/work/out/p', ''){typed} // late\n\
             }})\n\
             iii.registerFunction('w::c', async (input) => {{\n\
             \x20 await writeFile('/work/out/c', '') satisfies Fx<Write<Out>>\n\
             }})\n"
        ))
    };
    let with = |typed| {
        let a = did("w::a", &["w::p"]).sends("w::p");
        let c = did("w::c", &["late"]).writes("/work/out/p");
        let one = run(FIRST, vec![a, c, refused("w::p")]).private(&["w::p"]);
        grade(&check(&source(typed), &[one]), "w::a")
    };
    // The type of `w::c` explains the write, and `w::a` lists no write.
    assert_ne!(with(""), "confirmed");
    // `w::p` lists it, and so does `w::a`.
    assert_eq!(with(" satisfies Fx<Write<Out>>"), "confirmed");
}

/// A call of `w::a` runs the hook that sends, and not the one for a new observer.
#[test]
fn the_hooks_of_a_private_function() {
    let source = Source::new(
        "type Out = Folder<'/work/out/'>\n\
         iii.registerFunction('w::on-x', async (event) => event, { private: true })\n\
         iii.onObservationDeliver('w::on-x', async (call, observers) => {\n\
         \x20 await writeFile('/work/out/x', '') satisfies Fx<Write<Out>> // sent\n\
         })\n\
         iii.onObserverAdded('w::on-x', async (observer) => {\n\
         \x20 await keep(observer) // added\n\
         })\n\
         iii.registerFunction('w::a', async (input) => {\n\
         \x20 await iii.trigger({ function_id: 'w::on-x', payload: input })\n\
         })\n",
    );
    let with = |marks: &'static [&'static str], at_start: bool| {
        let a = did("w::a", marks).sends("w::on-x");
        let a = match marks.contains(&"sent") {
            true => a.writes("/work/out/x"),
            false => a,
        };
        let added = move |run: &mut Observed| {
            let snapshot = run.start.step.snapshot.as_mut().expect("a snapshot");
            if at_start {
                snapshot.last.insert("w.ts".into(), vec![9, 10, 11]);
                for run in &mut run.runs {
                    let snapshot = run.step.snapshot.as_mut().expect("a snapshot");
                    let total = snapshot.total.get_mut("w.ts").expect("the file");
                    total.not_run.retain(|(line, _)| !(9..=11).contains(line));
                    total.ran = total.lines - total.not_run.len() as u32;
                }
            }
        };
        let one = run(FIRST, vec![a, refused("w::on-x")]).private(&["w::on-x"]);
        let checked = check(&source, &[one.change(added)]);
        ["w::a", "w::on-x"].map(|id| grade_and_not_seen(&checked, id))
    };
    let confirmed = || ("confirmed".to_string(), vec![]);
    let [a, on_x] = with(&["w::on-x", "sent"], true);
    assert_eq!((a, on_x), (confirmed(), confirmed()));
    // The hook for a new observer is a line of the private function only.
    let [a, on_x] = with(&["w::on-x", "sent"], false);
    assert_eq!(a, confirmed());
    assert_eq!(on_x.0, "declared");
    assert!(on_x.1[0].contains("Add a run with `observe`"), "{on_x:?}");
    // No case sent the event.
    let [a, on_x] = with(&["w::on-x"], true);
    assert_eq!([&*a.0, &*on_x.0], ["declared", "declared"]);
    assert!(a.1[0].contains("Add a run with `observe`"), "{a:?}");
}

/// One handler for two events. Each one needs a case of a function that calls it.
#[test]
fn two_private_functions_with_one_handler() {
    let source = |pass: &str| {
        Source::new(&format!(
            "type Out = Folder<'/work/out/'>\n\
             async function pass(event) {{\n\
             \x20 {pass}\n\
             }}\n\
             iii.registerFunction('w::x', pass)\n\
             iii.registerFunction('w::y', pass)\n\
             iii.registerFunction('w::a', async (input) => {{\n\
             \x20 await iii.trigger({{ function_id: 'w::x', payload: input }})\n\
             }})\n\
             iii.registerFunction('w::b', async (input) => {{\n\
             \x20 await writeFile('/work/out/b', '') satisfies Fx<Write<Out>>\n\
             \x20 await iii.trigger({{ function_id: 'w::y', payload: input }})\n\
             }})\n"
        ))
    };
    let with = |pass: &str, of_b: &'static [&'static str]| {
        let a = did("w::a", &["w::x"]).sends("w::x");
        let b = did("w::b", of_b).writes("/work/out/b");
        let b = match of_b {
            [] => b,
            _ => b.sends("w::y"),
        };
        let one = run(FIRST, vec![a, b, refused("w::x"), refused("w::y")]);
        let checked = check(&source(pass), &[one.private(&["w::x", "w::y"])]);
        ["w::x", "w::y"].map(|id| grade(&checked, id))
    };
    for pass in ["return event", "return keep(event)"] {
        // The case of `w::a` saw nothing. The write in the case of `w::b` can be of `w::y`, which
        // states nothing.
        assert_eq!(with(pass, &["w::y"]), ["confirmed", "declared"], "{pass}");
        // No case called the second one.
        let [x, y] = with(pass, &[]);
        assert_eq!(x, "confirmed", "{pass}");
        assert_ne!(y, "confirmed", "{pass}");
    }
}
