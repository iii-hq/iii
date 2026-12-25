// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! A member that keeps the result of a call: `self.put = logged(save)`, and then `self.put(x)`.

use iii_fx_scan::scan;

const PYTHON: &str = "
import functools
from iii import register_worker
worker = register_worker('x')


def logged(call):
    'the wrapper'
    def inner(x):
        gone()
        return call(x)
    return inner


def retry(times):
    def around(call):
        def inner(x):
            gone()
            return call(x)
        return inner
    return around


def through(call=None):
    return lambda other: call(other)


def connect(url):
    gone()
    return {'url': url}


def save(x):
    return x
";

const TYPESCRIPT: &str = "
import { registerWorker } from 'iii-sdk'
import library from 'library'
const iii = registerWorker('x')
function logged(call: any) {
  return (x: any) => {
    gone()
    return call(x)
  }
}
function retry(times: number) {
  return (call: any) => (x: any) => {
    gone()
    return call(x)
  }
}
function through(...calls: any[]) {
  return (call: any) => calls.reduce((last, next) => next(last), call)
}
function connect(url: any) {
  gone()
  const names = [url].map((one) => one.name)
  return { names, on(x: any) { return x } }
}
function save(x: any) {
  return x
}
";

fn scanned(files: &[(&str, &str)]) -> iii_fx_scan::Scan {
    let folder = tempfile::tempdir().expect("a folder");
    let package = r#"{ "name": "w", "dependencies": { "iii-sdk": "1" } }"#;
    std::fs::write(folder.path().join("package.json"), package).expect("write");
    for (name, code) in files {
        std::fs::write(folder.path().join(name), code).expect("write");
    }
    scan(folder.path(), None).expect("the scan")
}

/// The code of `w::f` has a line with `gone()`. The folder has `files`: (name, code).
fn has_gone(files: &[(&str, &str)]) -> bool {
    scanned(files).functions["w::f"]
        .iter()
        .any(|(file, first, last)| {
            let (_, code) = files.iter().find(|(name, _)| name == file).expect("a file");
            let mut lines = code.lines().skip(first - 1).take(last + 1 - first);
            lines.any(|line| line.contains("gone()"))
        })
}

/// The worker with `code`, whose function `w::f` gives back `call`.
fn whole(name: &str, code: &str, call: &str) -> String {
    match name {
        "a.py" => format!(
            "{PYTHON}{code}\n\ndef f(x):\n    return {call}\nworker.register_function('w::f', f)\n"
        ),
        _ => format!(
            "{TYPESCRIPT}{code}\niii.registerFunction('w::f', async (x: any) => {{\n  return {call}\n}})\n"
        ),
    }
}

/// The programs where [`has_gone`] is not `wanted`. `call`: what `w::f` does.
fn wrong<'t>(name: &str, programs: &[(&'t str, &str)], wanted: bool) -> Vec<&'t str> {
    let is_wrong =
        |(code, call): &&(&str, &str)| has_gone(&[(name, &whole(name, code, call))]) != wanted;
    (programs.iter().filter(is_wrong))
        .map(|(code, _)| *code)
        .collect()
}

/// A class with `init` in its constructor, and `run`.
fn python(init: &str, run: &str) -> String {
    format!(
        "class Store:\n    def __init__(self, call=None):\n        {init}\n    def run(self, x):\n        return {run}\nstore = Store(save)"
    )
}

fn typescript(init: &str, run: &str) -> String {
    format!(
        "class Store {{\n  constructor(call?: any) {{\n    {init}\n  }}\n  run(x: any) {{\n    return {run}\n  }}\n}}\nconst store = new Store(save)"
    )
}

#[test]
fn a_member_of_python_that_keeps_a_wrapper() {
    let of = |init, run| python(init, run);
    let classes = [
        of("self.put = logged(save)", "self.put(x)"),
        of("self.put = logged(call)", "self.put(x)"),
        of("self.put = retry(3)(save)", "self.put(x)"),
        of("self.put = through(logged)(save)", "self.put(x)"),
        of("self.put = through(call=logged)(save)", "self.put(x)"),
        of("self.put = functools.partial(logged)(save)", "self.put(x)"),
        of("self.put = call or logged(save)", "self.put(x)"),
        of("self.put: object = logged(save)", "self.put(x)"),
        of("setattr(self, 'put', logged(save))", "self.put(x)"),
        of("put = logged(save)\n        self.put = put", "self.put(x)"),
        of(
            "self.one = logged(save)\n        self.put = self.one",
            "self.put(x)",
        ),
        // The method gives the member to other code.
        of("self.put = logged(save)", "list(map(self.put, [x]))"),
        of("self.put = logged(save)", "[put(x) for put in [self.put]]"),
    ];
    let mut programs: Vec<(&str, &str)> =
        (classes.iter().map(|code| (code.as_str(), "store.run(x)"))).collect();
    programs.extend([
        (classes[0].as_str(), "store.put(x)"),
        ("class Store:\n    put = staticmethod(logged(save))\nstore = Store()", "store.put(x)"),
        ("class Store:\n    put = logged(save)\nstore = Store()", "store.put(x)"),
        (
            "class Store:\n    def open(self):\n        self.put = logged(save)\nstore = Store()\nstore.open()",
            "store.put(x)",
        ),
        ("table = {'put': logged(save)}", "table['put'](x)"),
        ("from types import SimpleNamespace\nstore = SimpleNamespace(put=logged(save))", "store.put(x)"),
        (
            "class Store:\n    def around(self, call):\n        def inner(x):\n            gone()\n            return call(x)\n        return inner\n    def __init__(self):\n        self.put = self.around(save)\nstore = Store()",
            "store.put(x)",
        ),
        (
            "def twice(call):\n    return logged(call)\nclass Store:\n    put = twice(save)\nstore = Store()",
            "store.put(x)",
        ),
    ]);
    assert_eq!(wrong("a.py", &programs, true), [""; 0]);
}

#[test]
fn a_member_of_typescript_that_keeps_a_wrapper() {
    let of = |init, run| typescript(init, run);
    let classes = [
        of("this.put = logged(save)", "this.put(x)"),
        of("this.put = logged(call)", "this.put(x)"),
        of("this.put = retry(3)(save)", "this.put(x)"),
        of("this.put = through(logged)(save)", "this.put(x)"),
        of(
            "this.put = through(save, logged)(save)(save)",
            "this.put(x)",
        ),
        of(
            "const wrap = through(logged); this.put = wrap(save)",
            "this.put(x)",
        ),
        of("this.put = library(logged)(save)", "this.put(x)"),
        of("this.put = call ?? logged(save)", "this.put(x)"),
        of(
            "this.one = logged(save); this.put = this.one",
            "this.put(x)",
        ),
        of("this.put = logged(save)", "this.put.call(this, x)"),
        of("this.put = logged(save)", "[x].map(this.put)"),
        of("this.put = logged(save)", "[this.put].map((put) => put(x))"),
    ];
    let mut programs: Vec<(&str, &str)> =
        (classes.iter().map(|code| (code.as_str(), "store.run(x)"))).collect();
    programs.extend([
        ("class Store {\n  put = logged(save)\n}\nconst store = new Store()", "store.put(x)"),
        (
            "class Store {\n  #put = logged(save)\n  run(x: any) {\n    return this.#put(x)\n  }\n}\nconst store = new Store()",
            "store.run(x)",
        ),
        ("class Store {\n  static put = logged(save)\n}", "Store.put(x)"),
        ("const store = { put: logged(save) }", "store.put(x)"),
        ("const put = logged(save)\nconst store = { put }", "store.put(x)"),
        ("const store: any = {}\nstore.put = logged(save)", "store.put(x)"),
        (
            "class Store {\n  put: any\n  constructor() {\n    this.put = this.around(save)\n  }\n  around(call: any) {\n    return (x: any) => {\n      gone()\n      return call(x)\n    }\n  }\n}\nconst store = new Store()",
            "store.put(x)",
        ),
        (
            "const all = (...steps: any[]) => steps.reduce((first, next) => (x: any) => {\n  gone()\n  return next(first(x))\n})\nconst store = { put: all(save, save) }",
            "store.put(x)",
        ),
    ]);
    assert_eq!(wrong("a.ts", &programs, true), [""; 0]);
}

/// The other forms of a function that gives a function: (its code, the value of the member).
#[test]
fn the_functions_that_give_the_value_of_a_member() {
    let python: Vec<String> = [
        ("def make(call):\n    return retry(3)(call)", "make(save)"),
        ("def make(call):\n    wrap = retry(3)\n    return wrap(call)", "make(save)"),
        ("def make(call, all=True):\n    if not all:\n        return call\n    return logged(call)", "make(save)"),
        ("def make(call):\n    out = call\n    out = logged(out)\n    return out", "make(save)"),
        ("def make(call):\n    return lambda x: gone() or call(x)", "make(save)"),
        ("def other(x):\n    gone()\ndef make(call):\n    return other if call else call", "make(save)"),
        ("known = {}\ndef make(name):\n    if name not in known:\n        known[name] = logged(save)\n    return known[name]", "make('a')"),
        ("known = {}\ndef make(name):\n    known.setdefault(name, logged(save))\n    return known.get(name)", "make('a')"),
        ("from functools import partial\ndef run(call, x):\n    gone()\n    return call(x)\ndef make(call):\n    return partial(run, call)", "make(save)"),
        ("class Job:\n    def go(self, x):\n        gone()\ndef make():\n    return Job().go", "make()"),
        ("wrap = retry(3)", "wrap(save)"),
        ("ready = logged(save)\ndef make():\n    return ready", "make()"),
        ("class Kit:\n    def __init__(self):\n        self.wrap = retry(3)\nkit = Kit()", "kit.wrap(save)"),
        ("class Kit:\n    def __init__(self):\n        self.ready = logged(save)\n    def make(self):\n        return self.ready\nkit = Kit()", "kit.make()"),
    ]
    .iter()
    .map(|(maker, value)| format!("{maker}\n{}", python(&format!("self.put = {value}"), "self.put(x)")))
    .collect();
    let programs: Vec<_> = python
        .iter()
        .map(|code| (code.as_str(), "store.run(x)"))
        .collect();
    assert_eq!(wrong("a.py", &programs, true), [""; 0]);

    let typescript: Vec<String> = [
        ("const make = (call: any) => retry(3)(call)", "make(save)"),
        ("function make(call: any) {\n  const wrap = retry(3)\n  return wrap(call)\n}", "make(save)"),
        ("function make(call: any, all = true) {\n  if (!all) return call\n  return logged(call)\n}", "make(save)"),
        ("function make(call: any) {\n  return inner\n  function inner(x: any) {\n    gone()\n    return call(x)\n  }\n}", "make(save)"),
        ("const known: any = {}\nfunction make(name: string) {\n  known[name] ??= logged(save)\n  return known[name]\n}", "make('a')"),
        ("const known = new Map()\nfunction make(name: string) {\n  if (!known.has(name)) known.set(name, logged(save))\n  return known.get(name)\n}", "make('a')"),
        ("class Job {\n  go(x: any) {\n    gone()\n  }\n}\nfunction make() {\n  const job = new Job()\n  return job.go.bind(job)\n}", "make()"),
        ("function make(call: any) {\n  const put = logged(call)\n  return { put }\n}", "make(save).put"),
        ("function make(call: any) {\n  return new Promise<any>((resolve) => {\n    call(() => resolve((x: any) => {\n      gone()\n    }))\n  })\n}", "make(save)"),
        ("async function make(call: any) {\n  const opened = new Promise<any>((resolve) => resolve(logged(call)))\n  return await opened\n}", "make(save)"),
        ("let ready: any\nfunction make() {\n  return (ready ??= logged(save))\n}", "make()"),
        ("const make = (call: any) => new Proxy(call, { apply() { gone() } })", "make(save)"),
        ("", "(0, logged)(save)"),
        ("", "logged(save).bind(null)"),
        ("const wrap = retry(3)", "wrap(save)"),
        ("let ready: any = null\nfunction make() {\n  return ready\n}\nready = logged(save)", "make()"),
        ("function make(call: any) {\n  const out = (() => {\n    return (x: any) => {\n      gone()\n      return call(x)\n    }\n  })()\n  return out\n}", "make(save)"),
        ("interface Send {\n  (x: any): any\n}\nfunction make(call: any): Send {\n  return logged(call)\n}", "make(save)"),
        ("interface Row {\n  id: string\n}\nfunction make(call: any): Row {\n  return logged(call) as any\n}", "make(save)"),
        ("let last: Promise<any> = Promise.resolve()\nfunction lock(work: () => Promise<any>) {\n  const now = last.catch(() => {}).then(work)\n  last = now\n  return now\n}\nconst make = (call: any) => lock(async () => logged(call))", "make(save)"),
    ]
    .iter()
    .map(|(maker, value)| format!("{maker}\n{}", typescript(&format!("this.put = {value}"), "this.put(x)")))
    .collect();
    let programs: Vec<_> = typescript
        .iter()
        .map(|code| (code.as_str(), "store.run(x)"))
        .collect();
    assert_eq!(wrong("a.ts", &programs, true), [""; 0]);
}

/// The wrapper is in another file.
#[test]
fn a_member_that_keeps_a_wrapper_of_another_file() {
    let python = "from iii import register_worker\nfrom wraps import logged\nworker = register_worker('x')\n\nclass Store:\n    def __init__(self):\n        self.put = logged(abs)\nstore = Store()\n\ndef f(x):\n    return store.put(x)\nworker.register_function('w::f', f)\n";
    assert!(has_gone(&[("a.py", python), ("wraps.py", PYTHON)]));
    let typescript = "import { registerWorker } from 'iii-sdk'\nimport { logged } from './wraps'\nconst iii = registerWorker('x')\nconst store = { put: logged(String) }\niii.registerFunction('w::f', async (x: any) => store.put(x))\n";
    let wraps = TYPESCRIPT.replace("function logged", "export function logged");
    assert!(has_gone(&[("a.ts", typescript), ("wraps.ts", &wraps)]));
}

/// The member keeps no function of the worker, or the function only reads it.
#[test]
fn a_member_that_keeps_another_result() {
    let registry = |write| {
        format!(
            "class Store:\n    def __init__(self):\n        self.tools = {{}}\n    def tool(self, call):\n        {write} = logged(call)\n        return call\nstore = Store()\n@store.tool\ndef put(x):\n    return x"
        )
    };
    let (one, last) = (registry("self.tools[call.__name__]"), registry("self.last"));
    let (data, given) = (
        python("self.db = connect('x')", "self.db.get(x)"),
        python("self.db = connect('x')", "print(self.db)"),
    );
    let rows = format!(
        "def load(x):\n    gone()\n    return sorted(x, key=lambda row: row.id)\n{}",
        python("self.rows = load([])", "print(self.rows)")
    );
    let client = format!(
        "import kit\ndef load(x):\n    gone()\n    return kit.Client(x)\n{}",
        python("self.kit = load('x')", "print(self.kit)")
    );
    let programs = [
        (one.as_str(), "put(x)"),
        (last.as_str(), "put(x)"),
        (data.as_str(), "store.run(x)"),
        (given.as_str(), "store.run(x)"),
        (
            "def other():\n    last = logged(save)\n    return last",
            "x.last(x)",
        ),
        (rows.as_str(), "store.run(x)"),
        (client.as_str(), "store.run(x)"),
    ];
    assert_eq!(wrong("a.py", &programs, false), [""; 0]);

    let (data, given) = (
        typescript("this.db = through(logged)(connect('x'))", "this.db.on(x)"),
        typescript("this.db = connect('x')", "String(this.db)"),
    );
    let makers = [
        "interface Row {\n  id: string\n  find: any\n}\nconst rows = { find: save, load: save }\nasync function load(x: any): Promise<Row[] | undefined> {\n  gone()\n  return x.find\n}",
        "const load = (x: any) => fetch(x).then((r) => {\n  gone()\n  return r.json()\n})",
        "let last: Promise<any> = Promise.resolve()\nfunction lock(work: any) {\n  last = last.catch(() => {}).then(work)\n  return last\n}\nconst load = (x: any) => lock(async () => {\n  gone()\n  return { x }\n})",
        "function load(x: any): Promise<string> {\n  gone()\n  return new Promise((resolve) => resolve(x.name))\n}",
        "function load(x: any) {\n  gone()\n  return String(x.message ?? JSON.stringify(x))\n}",
    ];
    let held = typescript("this.rows = load('x')", "String(this.rows)");
    let makers = makers.map(|maker| format!("{maker}\n{held}"));
    let programs: Vec<(&str, &str)> = makers
        .iter()
        .map(|code| (code.as_str(), "store.run(x)"))
        .collect();
    assert_eq!(wrong("a.ts", &programs, false), [""; 0]);
    let programs = [
        (data.as_str(), "store.run(x)"),
        (given.as_str(), "store.run(x)"),
        ("const store: any = { put: logged(save) }", "store.put.name"),
    ];
    assert_eq!(wrong("a.ts", &programs, false), [""; 0]);
}

/// The function comes out of a function that the call writes, or out of a list.
#[test]
fn a_member_keeps_a_function_that_the_maker_takes() {
    let typescript = [
        "const store: any = { put: (() => (x: any) => { gone(); return x })() }",
        "const store: any = { put: (() => { const inner = (x: any) => { gone() }; return inner })() }",
        "const store: any = { put: ((n: any) => (call: any) => logged(call))(3)(save) }",
        "function make(call: any) { return [logged(call)].pop() }\nconst store: any = { put: make(save) }",
        "function make(call: any) { return [save, logged(call)].at(-1) }\nconst store: any = { put: make(save) }",
        "function make(call: any) { return [logged(call)].find((one) => one) }\nconst store: any = { put: make(save) }",
        "function make(call: any) { const all = [logged(call)]; return all.shift() }\nconst store: any = { put: make(save) }",
        "function make(call: any) { let all = [logged(call)]; all = all.filter(Boolean); return all.pop() }\nconst store: any = { put: make(save) }",
        "function make(call: any) { let all: any[] = [logged(call)]; if (!call) all = []; return all.pop() }\nconst store: any = { put: make(save) }",
        "function make(call: any) { var all = [logged(call)]; var all = all.slice(); return all.pop() }\nconst store: any = { put: make(save) }",
        "function make(call: any) { return ([logged(call)]).pop() }\nconst store: any = { put: make(save) }",
        "function make(call: any) { return ([logged(call)] as any[]).at(0) }\nconst store: any = { put: make(save) }",
        "function make(call: any) { const all = ([logged(call)] as any[]); return (all).shift() }\nconst store: any = { put: make(save) }",
        "function make(call: any) { return (call ? [logged(call)] : [save]).pop() }\nconst store: any = { put: make(save) }",
    ];
    let typescript: Vec<_> = typescript.map(|code| (code, "store.put(x)")).into();
    assert_eq!(wrong("a.ts", &typescript, true), Vec::<&str>::new());
    let python = [
        "class Store:\n    def __init__(self):\n        self.put = (lambda: (lambda x: gone()))()\nstore = Store()",
        "def make(call):\n    return [logged(call)].pop()\nclass Store:\n    def __init__(self):\n        self.put = make(save)\nstore = Store()",
        "def make(call):\n    both = [save, logged(call)]\n    return both.pop()\nclass Store:\n    def __init__(self):\n        self.put = make(save)\nstore = Store()",
    ];
    let python: Vec<_> = python.map(|code| (code, "store.put(x)")).into();
    assert_eq!(wrong("a.py", &python, true), Vec::<&str>::new());
}

/// A member with data: what made it is not in the function.
#[test]
fn a_member_keeps_data_that_the_maker_takes() {
    let typescript = [
        "const store: any = { put: (() => { gone(); return { url: 'x' } })() }",
        "function first(url: any) { gone(); return [url, 'x'].pop() }\nconst store: any = { put: first('y') }",
        "function first(url: any) { gone(); const rows = [{ url }]; return rows.find((row) => row.url) }\nconst store: any = { put: first('y') }",
        "function make(call: any) { const all = ['x'], other = [logged(call)]; other.pop(); return all.pop() }\nconst store: any = { put: make(save) }",
        "function first() { gone(); return [/* the first */ 'x'].pop() }\nconst store: any = { put: first() }",
    ];
    let typescript: Vec<_> = typescript.map(|code| (code, "store.put(x)")).into();
    assert_eq!(wrong("a.ts", &typescript, false), Vec::<&str>::new());
}

/// The worker has a method of its own with the name `get` or `pop`: a `Map`, a dictionary or a list
/// keeps the function also then.
#[test]
fn a_method_of_the_worker_has_the_name_of_the_one_of_a_list() {
    let maker = |method: &str, body: &str| {
        format!(
            "class Api {{ {method} }}\nconst kept = new Map()\n\
             function make(call: any): any {{ {body} }}\nconst store: any = {{ put: make(save) }}"
        )
    };
    let get = "kept.set(call, logged(call)); return kept.get(call)";
    let pop = "return [logged(call)].pop()";
    let of_call = "const kept = call.kept; kept.set(call, logged(call)); return kept.get(call)";
    let all_of_call = "const all = call.all; all.push(logged(call)); return all.pop()";
    let typescript = [
        maker("get(path: string) { return 'x' }", get),
        maker("get(path: string) { return fetch(path) }", get),
        maker("get(run: any) { return run() }", get),
        maker("pop(path: string) { return 'x' }", pop),
        maker("pop(path: string) { return fetch(path) }", pop),
        maker("pop(run: any) { return run() }", pop),
        maker("get(path: string) { return 'x' }", of_call),
        maker("get(path: string) { return fetch(path) }", of_call),
        maker("get(path: string) { return library(path) }", of_call),
        maker("get(run: any) { return run() }", of_call),
        maker("pop(path: string) { return library(path) }", all_of_call),
        maker("pop(run: any) { return run() }", all_of_call),
    ];
    let typescript: Vec<_> = (typescript.iter())
        .map(|code| (code.as_str(), "store.put(x)"))
        .collect();
    assert_eq!(wrong("a.ts", &typescript, true), [""; 0]);
    let python = [
        "def get(self, name) -> str:\n        return os.getenv(name)",
        "def get(self, name):\n        return os.getenv(name)",
        "def get(self, name):\n        return 'x'",
        "def get(self, run):\n        return run()",
        "def pop(self, name):\n        return 'x'",
        "def pop(self, name):\n        return os.getenv(name)",
        "def pop(self, run):\n        return run()",
    ]
    .map(|method| {
        let body = match method.starts_with("def get") {
            true => "kept[topic] = logged(topic)\n    return kept.get(topic)",
            false => "return [logged(topic)].pop()",
        };
        format!(
            "import os\nclass Config:\n    {method}\nkept = {{}}\ndef sender(topic):\n    {body}\n\
             class Store:\n    def __init__(self):\n        self.put = sender('a')\nstore = Store()"
        )
    });
    let python: Vec<_> = (python.iter())
        .map(|code| (code.as_str(), "store.put(x)"))
        .collect();
    assert_eq!(wrong("a.py", &python, true), [""; 0]);
}

/// The maker gives back what it put into an object, in each form of `return`.
#[test]
fn a_maker_gives_back_what_it_put_into_an_object() {
    let typescript = [
        "return kept.get(topic)",
        "return kept.get(topic)!",
        "return kept.get(topic) as any",
        "return kept.get(topic) ?? null",
        "return (kept.get(topic))",
        "const found = kept.get(topic); return found",
        "const found = kept.get(topic); if (found) return found; return null",
    ];
    let makers = [
        (
            "const kept = new Map<string, any>()",
            "kept.set(topic, logged(topic))",
        ),
        (
            "const kept = new library.Cache()",
            "kept.set(topic, logged(topic))",
        ),
        (
            "class Api { get(path: string) { return 'x' } }\nconst kept: any = {}",
            "kept.set(topic, logged(topic))",
        ),
    ];
    let mut programs = Vec::new();
    for (kept, put) in makers {
        for back in typescript {
            programs.push(format!(
                "{kept}\nfunction sender(topic: any): any {{ {put}; {back} }}\n\
                 const store: any = {{ put: sender('a') }}"
            ));
        }
    }
    programs.push(
        "const kept = library.cache\n\
         function sender(topic: any): any { kept[topic] = logged(topic); return kept[topic]! }\n\
         const store: any = { put: sender('a') }"
            .to_string(),
    );
    programs.push(
        "class Api { get(path: string) { return 'x' } }\n\
         function sender(kept: any, topic: any): any { kept.set(topic, logged(topic)); \
         return kept.get(topic)! }\n\
         const store: any = { put: sender(new Map(), 'a') }"
            .to_string(),
    );
    programs.push(
        "class Api { get(path: string) { return 'x' } }\n\
         class Kit {\n  kept: any = new Map()\n  sender(topic: any): any {\n    \
         this.kept.set(topic, logged(topic))\n    return this.kept.get(topic)!\n  }\n}\n\
         const kit = new Kit()\nconst store: any = { put: kit.sender('a') }"
            .to_string(),
    );
    let programs: Vec<_> = (programs.iter())
        .map(|code| (code.as_str(), "store.put(x)"))
        .collect();
    assert_eq!(wrong("a.ts", &programs, true), [""; 0]);
    let python = [
        "return kept.get(topic)",
        "found = kept.get(topic)\n    return found",
        "return kept.get(topic) or None",
        "return (kept.get(topic))",
    ];
    let mut programs = Vec::new();
    for class in [
        "",
        "class Api:\n    def get(self, path):\n        return 'x'\n",
    ] {
        for back in python {
            programs.push(format!(
                "{class}kept = {{}}\ndef sender(topic):\n    kept[topic] = logged(topic)\n    {back}\n\
                 class Store:\n    def __init__(self):\n        self.put = sender('a')\nstore = Store()"
            ));
        }
    }
    let programs: Vec<_> = (programs.iter())
        .map(|code| (code.as_str(), "store.put(x)"))
        .collect();
    assert_eq!(wrong("a.py", &programs, true), [""; 0]);
}

/// The worker has a method `wrap` or `compose` that gives data. The one of an object that the scan
/// does not know can give a function.
#[test]
fn a_method_of_another_object_has_the_name_of_one_of_the_worker() {
    let own = "class Page { wrap(text: any) { return '<p>' + text } catch(error: any) {} compose(to: any) { return { to } } }";
    let forms = [
        "function make(kit: any, call: any) { return kit.wrap(logged(call)) }\nconst store: any = { put: make(library, save) }",
        "function make(kit: any, call: any) { return kit.open().catch(() => logged(call)) }\nconst store: any = { put: make(library, save) }",
        "class Store { put: any; constructor(kit: any) { this.put = kit.compose(logged)(save) } }\nconst store = new Store(library)",
    ];
    let programs: Vec<_> = (forms.iter())
        .flat_map(|form| [form.to_string(), format!("{own}\n{form}")])
        .collect();
    let programs: Vec<_> = (programs.iter())
        .map(|code| (code.as_str(), "store.put(x)"))
        .collect();
    assert_eq!(wrong("a.ts", &programs, true), [""; 0]);
    // The method of a result: with a method `timeout` of the worker, and with none.
    let results = [
        "class Flow { timeout(ms: any, run: any) { return run(ms) } }\n",
        "class Flow { timeout(ms: any) { return 'x' } }\n",
        "",
    ]
    .map(|own| {
        format!(
            "{own}async function open(call: any) {{ return logged(call) }}\n\
             async function make(call: any) {{ return await open(call).timeout(100) }}\n\
             const store: any = {{ put: await make(save) }}"
        )
    });
    let results: Vec<_> = (results.iter())
        .map(|code| (code.as_str(), "store.put(x)"))
        .collect();
    assert_eq!(wrong("a.ts", &results, true), [""; 0]);
    // The method of the worker is the one that gives a function.
    let given = "class Kit { map(run: any) { return run } }\n\
         function make(kit: any, call: any) { return kit.map(logged(call)) }\n\
         const store: any = { put: make(new Kit(), save) }";
    assert_eq!(wrong("a.ts", &[(given, "store.put(x)")], true), [""; 0]);
    // The method of the same object gives data.
    let data = "class Page {\n  put: any\n  constructor() { this.put = this.text() }\n  \
         text() { return this.each((x: any) => { gone(); return x }) }\n  \
         each(of: any) { return '<p>' + of('x') }\n}\nconst store = new Page()";
    assert_eq!(wrong("a.ts", &[(data, "store.put(x)")], false), [""; 0]);
    let own = "class Page:\n    def wrap(self, text):\n        return '<p>'\n    def compose(self, to):\n        return {}\n";
    let forms = [
        "def make(kit, call):\n    return kit.wrap(logged(call))\nclass Store:\n    def __init__(self, kit):\n        self.put = make(kit, save)\nstore = Store(library)",
        "class Store:\n    def __init__(self, kit):\n        self.put = kit.compose(logged)(save)\nstore = Store(library)",
    ];
    let programs: Vec<_> = (forms.iter())
        .flat_map(|form| [form.to_string(), format!("{own}{form}")])
        .collect();
    let programs: Vec<_> = (programs.iter())
        .map(|code| (code.as_str(), "store.put(x)"))
        .collect();
    assert_eq!(wrong("a.py", &programs, true), [""; 0]);
}

/// A list with more things than the scan reads: all the code of the maker counts.
#[test]
fn a_maker_that_takes_from_a_long_list() {
    for count in [1, 63, 64, 65, 200] {
        let things = "'x', ".repeat(count);
        let code = format!(
            "function make(call: any) {{ return [{things}logged(call)].pop() }}\n\
             const store: any = {{ put: make(save) }}"
        );
        let found = wrong("a.ts", &[(&code, "store.put(x)")], true);
        assert_eq!(found, [""; 0], "{count}");
    }
}

/// Python does not check the type that a function states: what it gives decides.
#[test]
fn a_maker_of_python_with_a_stated_type() {
    let store = |maker: &str| {
        format!(
            "{maker}\nclass Store:\n    def __init__(self):\n        self.put = make(save)\nstore = Store()"
        )
    };
    let functions = [
        "def make(call) -> str:\n    return logged(call)",
        "def make(call) -> None:\n    return [logged(call)].pop()",
        "def make(call) -> int:\n    inner = logged(call)\n    return inner",
        "def make(call) -> bool:\n    def inner(x):\n        gone()\n    return inner",
        "ready = logged(save)\ndef make(call) -> str:\n    return ready",
        "def make(call) -> str:\n    return logged(call) if call else ''",
    ]
    .map(store);
    let functions: Vec<_> = (functions.iter())
        .map(|code| (code.as_str(), "store.put(x)"))
        .collect();
    assert_eq!(wrong("a.py", &functions, true), [""; 0]);
    let data = [
        "def make(call) -> str:\n    gone()\n    return 'x'",
        "def make(call) -> str:\n    gone()\n    return f'{call}'.strip()",
        "def make(call) -> int:\n    gone()\n    return len(str(call)) + 1",
        "def make(call) -> None:\n    gone()",
        "def make(call) -> bool:\n    gone()\n    return call is not None and bool(call)",
    ]
    .map(store);
    let data: Vec<_> = (data.iter())
        .map(|code| (code.as_str(), "store.put(x)"))
        .collect();
    assert_eq!(wrong("a.py", &data, false), [""; 0]);
}

/// A name of more members than the scan reads: it says so, and no function is `confirmed`.
#[test]
fn a_member_with_many_makers() {
    let limits = |count: usize| {
        let many: String = (0..count)
            .map(|n| {
                format!(
                    "function plain{n}() {{ return (call: any) => (x: any) => call(x) }}\n\
                     const kit{n}: any = {{ wrap: plain{n}() }}\n"
                )
            })
            .collect();
        let code = format!(
            "{TYPESCRIPT}{many}const kit: any = {{ wrap: retry(3) }}\n\
             const store: any = {{ put: kit.wrap(save) }}\n\
             iii.registerFunction('w::f', async (x: any) => {{ return store.put(x) }})\n"
        );
        let folder = tempfile::tempdir().expect("a folder");
        std::fs::write(folder.path().join("a.ts"), &code).expect("write");
        let doubts = scan(folder.path(), None).expect("the scan").doubts;
        let limits = doubts.iter().any(|doubt| doubt.limits);
        limits || has_gone(&[("a.ts", &code)])
    };
    assert_eq!([3, 60, 70, 300].map(limits), [true; 4]);
    // Each one is a call of the same name, so the scan finds all of them again from each one.
    let has_doubt = |count: usize| {
        let many: String = (0..count)
            .map(|n| format!("const kit{n}: any = {{ wrap: kit0.wrap({n}) }}\n"))
            .collect();
        let code = format!(
            "{TYPESCRIPT}{many}const store: any = {{ put: kit0.wrap(save) }}\n\
             iii.registerFunction('w::f', async (x: any) => {{ return store.put(x) }})\n"
        );
        let folder = tempfile::tempdir().expect("a folder");
        std::fs::write(folder.path().join("a.ts"), &code).expect("write");
        let doubts = scan(folder.path(), None).expect("the scan").doubts;
        doubts.iter().any(|doubt| doubt.limits)
    };
    assert_eq!([2, 63, 64].map(has_doubt), [false, false, true]);
}

/// `Store(save)`: the function gets its member from a parameter.
#[test]
fn a_member_of_python_that_keeps_a_parameter() {
    const STORE: &str = "class Store:
    def __init__(self, put, get=None):
        self.put = put
        self.get = get
    @classmethod
    def create(cls, put):
        return cls(put)
    def use(self, put):
        self.put = put
        return self
    def run(self, x):
        return self.put(x)
";
    const BAD: &str = "def bad(x):\n    gone()\n    return x\n";
    let of = |code: &str| format!("{BAD}{STORE}{code}");
    let programs = [
        of("store = Store(bad)"),
        of("store = Store(logged(save))"),
        of("store = Store(lambda x: gone())"),
        of("store = Store(save if save else bad)"),
        of("store = Store(functools.partial(bad))"),
        of("store = Store(save).use(bad)"),
        of("store = Store.create(bad)"),
        of("store = functools.partial(Store, bad)()"),
        of("store = Store(*[bad])"),
        of("both = [bad, save]\nstore = Store(*both)"),
        of("Kind = Store\nstore = Kind(bad)"),
        of("def make(put):\n    return Store(put)\nstore = make(bad)"),
        of("def make(*every):\n    return Store(*every)\nstore = make(bad)"),
        of("class Two(Store):\n    pass\nstore = Two(bad)"),
        of(
            "class Two(Store):\n    def __init__(self, put):\n        super().__init__(put)\nstore = Two(bad)",
        ),
        of(
            "class Two(Store):\n    def __init__(self, put):\n        Store.__init__(self, put)\nstore = Two(bad)",
        ),
        of(
            "class Two(Store):\n    def __init__(self, *every, **named):\n        super().__init__(*every, **named)\nstore = Two(bad)",
        ),
        format!(
            "{BAD}from dataclasses import dataclass\n@dataclass\nclass Base:\n    name: str\n@dataclass\nclass Store(Base):\n    put: object\n    def run(self, x):\n        return self.put(x)\nstore = Store('a', bad)"
        ),
        format!(
            "{BAD}class Store:\n    def __init__(self, put, get):\n        self.put, self.get = put, get\n    def run(self, x):\n        return self.put(x)\nstore = Store(bad, save)"
        ),
        format!(
            "{BAD}class Store:\n    def __init__(self, put):\n        self.run = lambda x: put(x)\nstore = Store(bad)"
        ),
    ];
    let mut programs: Vec<_> = (programs.iter())
        .map(|code| (code.as_str(), "store.run(x)"))
        .collect();
    let made_of_own = "def callable(one):\n    return one('x')\nclass Store:\n    def __init__(self):\n        self.put = logged(save)\nstore = Store()";
    let typed = |stated: &str| {
        format!(
            "{BAD}class Store:\n    def __init__(self, put: {stated}):\n        self.put = put\n    def run(self, x):\n        return save(self.put)\nstore = Store(bad)"
        )
    };
    let functions = ["Any", "object", "Callable[[str], str]", "str | Any", "Put"].map(typed);
    programs.extend(functions.iter().map(|code| (code.as_str(), "store.run(x)")));
    assert_eq!(wrong("a.py", &programs, true), [""; 0]);
    let data = [
        "str",
        "int | None",
        "Optional[str]",
        "dict[str, Any]",
        "'str'",
    ]
    .map(typed);
    let data: Vec<_> = data.iter().map(String::as_str).collect();
    // Python does not check a type: a function that the call names counts.
    let given = ["bad", "lambda x: gone()", "logged(save)"];
    for value in given {
        let of = format!("store = Store({value})");
        let programs = data
            .iter()
            .map(|code| code.replace("store = Store(bad)", &of));
        let programs: Vec<_> = programs.collect();
        let programs: Vec<_> = (programs.iter())
            .map(|code| (code.as_str(), "store.run(x)"))
            .collect();
        assert_eq!(wrong("a.py", &programs, true), [""; 0]);
    }
    let spread = of("def two(x):\n    gone()\n    return float(x), 1.0\nstore = Store(*two(1))");
    assert_eq!(
        wrong("a.py", &[(&*spread, "store.put + 1")], false),
        [""; 0]
    );
    let spread = of("def two(x):\n    return bad, 1.0\nstore = Store(*two(1))");
    assert_eq!(wrong("a.py", &[(&*spread, "store.put(1)")], true), [""; 0]);
    // The property ran where the code read it: at the start.
    let property = "class Settings:\n    @property\n    def url(self):\n        gone()\n        return 'a'\nsettings = Settings()\nstore = Store(settings.url)";
    let property = [(&*of(property), "store.put + 'a'")];
    assert_eq!(wrong("a.py", &property, false), [""; 0]);
    let property = "class Settings:\n    @property\n    def url(self):\n        return bad\nsettings = Settings()\nstore = Store(settings.url)";
    let property = [(&*of(property), "store.put('a')")];
    assert_eq!(wrong("a.py", &property, true), [""; 0]);
    for value in ["'bad'", "row.bad", "row['bad']"] {
        let of = format!("row = connect\nstore = Store({value})");
        let programs = data
            .iter()
            .map(|code| code.replace("store = Store(bad)", &of));
        let programs: Vec<_> = programs.collect();
        let programs: Vec<_> = (programs.iter())
            .map(|code| (code.as_str(), "store.run(x)"))
            .collect();
        assert_eq!(wrong("a.py", &programs, false), [""; 0]);
    }
    let own = of("def callable(one):\n    return one('x')\nstore = Store(bad)");
    let own = [
        (own.as_str(), "callable(store.put)"),
        (made_of_own, "callable(store.put)"),
    ];
    assert_eq!(wrong("a.py", &own, true), [""; 0]);
    let made = "def make(call):\n    def run(x):\n        return call(x)\n    return run\nrun = make(logged(save))";
    assert_eq!(wrong("a.py", &[(made, "run(x)")], true), [""; 0]);

    let other = "class Other:\n    def __init__(self, get):\n        self.get = get\nother = Other(bad)\nstore = Store(save)";
    let clean = [
        of("store = Store(save, bad)"),
        of("def rows():\n    gone()\n    return [1]\nstore = Store(save, rows())"),
        of(other),
        format!(
            "{BAD}class Store:\n    def __init__(self, name: str, put):\n        self.name = name\n        self.put = put\n    def run(self, x):\n        return save(self.name)\nbad.name = 'x'\nstore = Store(bad.name, bad)"
        ),
        format!(
            "{BAD}class Store:\n    def __init__(self, kind):\n        self.kind = kind\n    def run(self, x):\n        return isinstance(x, self.kind)\nstore = Store(bad)"
        ),
    ];
    let clean: Vec<_> = (clean.iter())
        .map(|code| (code.as_str(), "store.run(x)"))
        .collect();
    assert_eq!(wrong("a.py", &clean, false), [""; 0]);
}

/// `new Store(save)`: the function gets its member from a parameter.
#[test]
fn a_member_of_typescript_that_keeps_a_parameter() {
    const STORE: &str = "class Store {
  put: any
  constructor(put: any, private readonly get?: any) {
    this.put = put
  }
  static create(put: any) {
    return new this(put)
  }
  use(put: any) {
    this.put = put
    return this
  }
  run(x: any) {
    return this.put(x)
  }
  load(x: any) {
    return this.get?.(x)
  }
}
";
    const BAD: &str = "function bad(x: any) {\n  gone()\n  return x\n}\n";
    let of = |code: &str| format!("{BAD}{STORE}{code}");
    let programs = [
        of("const store = new Store(bad)"),
        of("const store = new Store(logged(save))"),
        of("const store = new Store((x: any) => gone())"),
        of("const store = new Store(process.env.DRY ? save : bad)"),
        of("const store = new Store(library(bad, 10))"),
        of("const store = new Store(save).use(bad)"),
        of("const store = Store.create(bad)"),
        of("const store = new (Store as any)(bad)"),
        of("const store = new Store(...[bad])"),
        of("const both = [bad, save]\nconst store = new Store(...both)"),
        of("const make = (put: any) => new Store(put)\nconst store = make(bad)"),
        of("const make = (...every: [any]) => new Store(...every)\nconst store = make(bad)"),
        of("class Two extends Store {}\nconst store = new Two(bad)"),
        of(
            "class Two extends Store {\n  constructor(put: any) {\n    super(put)\n  }\n}\nconst store = new Two(bad)",
        ),
        format!(
            "{BAD}class Store {{\n  constructor(put: any) {{\n    Object.assign(this, {{ run: put }})\n  }}\n}}\nconst store: any = new Store(bad)"
        ),
        format!(
            "{BAD}function make(put: any) {{\n  return {{ run: (x: any) => put(x) }}\n}}\nconst store = make(bad)"
        ),
        format!(
            "{BAD}function make(put: any) {{\n  function run(x: any) {{\n    return put(x)\n  }}\n  return {{ run }}\n}}\nconst store = make(bad)"
        ),
        format!(
            "{BAD}function Old(this: any, put: any) {{\n  this.run = put\n}}\nconst store = new (Old as any)(bad)"
        ),
    ];
    let mut programs: Vec<_> = (programs.iter())
        .map(|code| (code.as_str(), "store.run(x)"))
        .collect();
    let second = of("const store = new Store(save, bad)");
    programs.push((&second, "store.load(x)"));
    let made = "const make = (call: any) => (x: any) => call(x)\nconst run = make(logged(save))";
    programs.push((made, "run(x)"));
    let go = of(
        "function go(put: any, x: any) {\n  return new Store(put).run(x)\n}\nconst run = go.bind(null, bad)",
    );
    programs.push((&go, "run(x)"));
    // The stated type: the code gives the value to other code.
    let typed = |stated: &str| {
        format!(
            "{BAD}type Put = (x: any) => any\ntype Open = any\ninterface Row {{ name: string }}\nclass Store {{\n  constructor(private put: {stated}) {{}}\n  run(x: any) {{\n    return save(this.put)\n  }}\n}}\nconst store = new Store(bad as any)"
        )
    };
    let functions = [
        "any",
        "Put",
        "Put | null",
        "(x: any) => any",
        "Function",
        "Put[]",
        "Record<string, Put>",
        "Open[] | Open",
        "Missing",
    ]
    .map(typed);
    programs.extend(functions.iter().map(|code| (code.as_str(), "store.run(x)")));
    assert_eq!(wrong("a.ts", &programs, true), [""; 0]);
    let data = [
        "string",
        "string | null",
        "Row",
        "Row[]",
        "Record<string, unknown>",
        "'a' | 'b'",
    ]
    .map(typed);
    let data = data.map(|code| code.replace("bad as any", "logged(save) as any"));
    let data: Vec<_> = (data.iter())
        .map(|code| (code.as_str(), "store.run(x)"))
        .collect();
    assert_eq!(wrong("a.ts", &data, false), [""; 0]);

    let clean = [
        second.clone(),
        of("function rows() {\n  gone()\n  return [1]\n}\nconst store = new Store(save, rows())"),
        of(
            "class Other {\n  constructor(private other: any) {}\n}\nconst other = new Other(bad)\nconst store = new Store(save)",
        ),
        format!(
            "{BAD}class Store {{\n  constructor(private name: string) {{}}\n  run(x: any) {{\n    return save(this.name)\n  }}\n}}\nconst names = {{ bad: 'x' }}\nconst store = new Store(names.bad)"
        ),
        format!(
            "{BAD}class Store {{\n  constructor(private put: any) {{}}\n  run(x: any) {{\n    return this.put ? 1 : 0\n  }}\n}}\nconst store = new Store(bad)"
        ),
    ];
    let clean: Vec<_> = (clean.iter())
        .map(|code| (code.as_str(), "store.run(x)"))
        .collect();
    assert_eq!(wrong("a.ts", &clean, false), [""; 0]);
}

/// `(x) => put(x)` is the handler, and `put` is a parameter of the function around it.
#[test]
fn a_handler_that_calls_a_parameter_of_the_function_around_it() {
    let code = |of: &str| format!("{TYPESCRIPT}function bad(x: any) {{\n  gone()\n}}\n{of}\n");
    let one = code(
        "function add(put: any) {\n  iii.registerFunction('w::f', async (x: any) => put(x))\n}\nadd(bad)",
    );
    assert!(has_gone(&[("a.ts", &one)]));
    // Each caller gives its own id: `w::f` has only `save`.
    let each = code(
        "function add(id: string, put: any) {\n  iii.registerFunction(id, async (x: any) => put(x))\n}\nadd('w::f', save)\nadd('w::g', bad)",
    );
    assert!(!has_gone(&[("a.ts", &each)]));
    let python = format!(
        "{PYTHON}def bad(x):\n    gone()\ndef add(put):\n    def run(x):\n        return put(x)\n    worker.register_function('w::f', run)\nadd(bad)\n"
    );
    assert!(has_gone(&[("a.py", &python)]));
}

/// The programs where the scan says, or does not say, that it does not follow a function that `w::f`
/// can run.
fn wrong_doubt<'t>(name: &str, programs: &[(&'t str, &str)], wanted: bool) -> Vec<&'t str> {
    let is_wrong = |(code, call): &&(&str, &str)| {
        let scan = scanned(&[(name, &whole(name, code, call))]);
        let of = "w::f".to_string();
        assert!(scan.unread.is_empty(), "{:?}", scan.unread);
        (scan.limits.iter()).any(|limit| limit.functions.contains(&of)) != wanted
    };
    (programs.iter().filter(is_wrong))
        .map(|(code, _)| *code)
        .collect()
}

const BAD_TS: &str =
    "function bad(x: any) {\n  gone()\n  return x\n}\nconst noop = (x: any) => x\n";
const BAD_PY: &str = "def bad(x):\n    gone()\n    return x\n";

/// An inner function runs the parameter through a name or through another inner function.
#[test]
fn a_parameter_that_an_inner_function_runs() {
    let typescript = [
        "function make(put: any) {\n  const write = put ?? noop\n  return { run: (x: any) => write(x) }\n}",
        "function make(put: any) {\n  put(0)\n  return { run: (x: any) => put(x) }\n}",
        "function make(put: any) {\n  const write = (x: any) => put(x)\n  return { run: (x: any) => write(x) }\n}",
        "function make(put: any) {\n  return Object.freeze({ run: (x: any) => put(x) })\n}",
        "class Store {\n  constructor(public run: any) {}\n}\nfunction make(put: any) {\n  return new Store((x: any) => put(x))\n}",
        "const store_1 = { make: (put: any) => ({ run: (x: any) => put(x) }) }\nconst make = (put: any) => (0, store_1.make)(put)",
    ];
    let typescript = typescript.map(|code| format!("{BAD_TS}{code}\nconst store: any = make(bad)"));
    let typescript: Vec<_> = (typescript.iter())
        .map(|code| (code.as_str(), "store.run(x)"))
        .collect();
    assert_eq!(wrong("a.ts", &typescript, true), [""; 0]);
    let python = [
        "class Store:\n    pass\ndef make(put):\n    write = put or save\n    one = Store()\n    one.run = lambda x: write(x)\n    return one\nstore = make(bad)",
        "class Store:\n    pass\ndef make(put):\n    def write(x):\n        return put(x)\n    one = Store()\n    one.run = lambda x: write(x)\n    return one\nstore = make(bad)",
        "class Store:\n    def __init__(self, put):\n        self._put = put\n    def run(self, x):\n        return self._put(x)\ndeps = {'put': bad}\nstore = Store(**deps)",
        "class Store:\n    def __init__(self, put, get):\n        self.put, self.get = (put, get)\n    def run(self, x):\n        return self.put(x)\nstore = Store(bad, save)",
    ];
    let python = python.map(|code| format!("{BAD_PY}{code}"));
    let python: Vec<_> = (python.iter())
        .map(|code| (code.as_str(), "store.run(x)"))
        .collect();
    assert_eq!(wrong("a.py", &python, true), [""; 0]);
}

/// Two functions register a handler, and the two handlers have the name `run`.
#[test]
fn two_handlers_with_one_name() {
    let python = format!(
        "{PYTHON}{BAD_PY}def add_bad(put):\n    def run(x):\n        return put(x)\n    worker.register_function('w::f', run)\ndef add_save(get):\n    def run(x):\n        return get(x)\n    worker.register_function('w::g', run)\nadd_bad(bad)\nadd_save(save)\n"
    );
    assert!(has_gone(&[("a.py", &python)]));
    let typescript = format!(
        "{TYPESCRIPT}{BAD_TS}function add(put: any) {{\n  const write = (x: any) => put(x)\n  iii.registerFunction('w::f', async (x: any) => write(x))\n}}\nadd(bad)\n"
    );
    assert!(has_gone(&[("a.ts", &typescript)]));
    // Each caller gives its own id and its own function.
    let each = format!(
        "{TYPESCRIPT}{BAD_TS}function add(id: string, put: any) {{\n  const write = (x: any) => put(x)\n  iii.registerFunction(id, async (x: any) => write(x))\n}}\nadd('w::f', save)\nadd('w::g', bad)\n"
    );
    assert!(!has_gone(&[("a.ts", &each)]));
    assert!(scanned(&[("a.ts", &each)]).limits.is_empty());
}

/// The place of a field of a `@dataclass`.
#[test]
fn the_fields_that_the_constructor_gets() {
    let fields = [
        "    table: ClassVar[str] = 'rows'\n    put: object",
        "    table: str = field(default='rows', init=False)\n    put: object",
        "    put: object\n    _: KW_ONLY\n    table: str = 'rows'",
        "    table: object = field(default=None, kw_only=True)\n    put: object = None",
    ];
    let of = |fields: &str| {
        format!(
            "from dataclasses import KW_ONLY, dataclass, field\nfrom typing import ClassVar\n{BAD_PY}class Plain:\n    name: str\n@dataclass\nclass Store:\n{fields}\n    def run(self, x):\n        return self.put(x)\nstore = Store(bad)"
        )
    };
    let mut programs = fields.map(of).to_vec();
    programs.push(of("    put: object").replace("class Store:", "class Store(Plain):"));
    // The first class gives its field no place.
    let by_name = [
        "@dataclass(kw_only=True)\nclass Plain:\n    name: object = None",
        "@dataclass\nclass Plain:\n    _: KW_ONLY\n    name: object = None",
    ];
    for plain in by_name {
        let code = of("    put: object = None").replace("class Store:", "class Store(Plain):");
        programs.push(code.replace("class Plain:\n    name: str", plain));
    }
    let programs: Vec<_> = (programs.iter())
        .map(|code| (code.as_str(), "store.run(x)"))
        .collect();
    assert_eq!(wrong("a.py", &programs, true), [""; 0]);
}

/// The code keeps the function where the scan does not follow it.
#[test]
fn a_parameter_that_the_scan_does_not_follow() {
    let typescript = [
        (
            "const items: any[] = []\nfunction add(put: any) {\n  items.push(put)\n}\nadd(bad)",
            "items.map((one) => one(x))",
        ),
        (
            "const items = new Map()\nfunction add(put: any) {\n  items.set('a', put)\n}\nadd(bad)",
            "items.get('a')(x)",
        ),
        (
            "const items: any = {}\nfunction add(name: string, put: any) {\n  items[name] = put\n}\nadd('a', bad)",
            "items[x.name](x)",
        ),
        (
            "class Bus {\n  subs: any[] = []\n  on(put: any) {\n    this.subs.push(put)\n  }\n  emit(x: any) {\n    for (const sub of this.subs) sub(x)\n  }\n}\nconst bus = new Bus()\nbus.on(bad)",
            "bus.emit(x)",
        ),
        (
            "function make(...puts: any[]) {\n  return { run: (x: any) => puts[0](x) }\n}\nconst store = make(bad)",
            "store.run(x)",
        ),
        (
            "function make(put: any) {\n  const all = [noop, put]\n  return { run: (x: any) => all.map((one) => one(x)) }\n}\nconst store = make(bad)",
            "store.run(x)",
        ),
        (
            "function bus() {\n  const subs: any[] = []\n  return { on: (put: any) => { subs.push(put) }, emit: (x: any) => subs.map((one) => one(x)) }\n}\nconst one = bus()\none.on(bad)",
            "one.emit(x)",
        ),
        (
            "const subs = new Map()\nfunction on(name: string, put: any) {\n  const list = subs.get(name) || []\n  list.push(put)\n  subs.set(name, list)\n}\non('a', bad)",
            "subs.get('a')[0](x)",
        ),
    ];
    let typescript = typescript.map(|(code, call)| (format!("{BAD_TS}{code}"), call));
    let typescript: Vec<_> = (typescript.iter())
        .map(|(code, call)| (code.as_str(), *call))
        .collect();
    assert_eq!(wrong_doubt("a.ts", &typescript, true), [""; 0]);
    let python = [
        (
            "items = []\ndef add(put):\n    items.append(put)\nadd(bad)",
            "[one(x) for one in items]",
        ),
        (
            "items = {}\ndef add(name, put):\n    items[name] = put\nadd('a', bad)",
            "items[x['name']](x)",
        ),
        (
            "class Bus:\n    def __init__(self, *puts):\n        self.puts = puts\n    def emit(self, x):\n        for put in self.puts:\n            put(x)\nbus = Bus(bad)",
            "bus.emit(x)",
        ),
    ];
    let python = python.map(|(code, call)| (format!("{BAD_PY}{code}"), call));
    let python: Vec<_> = (python.iter())
        .map(|(code, call)| (code.as_str(), *call))
        .collect();
    assert_eq!(wrong_doubt("a.py", &python, true), [""; 0]);
}

/// The scan follows the function to its end, or `w::f` does not run it.
#[test]
fn a_parameter_with_no_doubt() {
    let typescript = [
        (
            "class Store {\n  constructor(private put: any) {}\n  run(x: any) {\n    return this.put(x)\n  }\n}\nconst store = new Store(bad)",
            "store.run(x)",
        ),
        (
            "function make(put: any) {\n  const write = put ?? noop\n  return { run: (x: any) => write(x) }\n}\nconst store = make(bad)",
            "store.run(x)",
        ),
        (
            "const items: any[] = []\nfunction add(put: any) {\n  items.push(put)\n}\nadd(bad)",
            "save(x)",
        ),
        (
            "const items: any[] = []\nfunction add(put: any) {\n  items.push(put)\n}\nadd(bad)",
            "items.length",
        ),
        (
            "function each(rows: any[], one: any) {\n  return rows.map(one)\n}\neach([1], bad)",
            "each([x], save)",
        ),
        (
            "const rows: any[] = []\nfunction add(row: any) {\n  rows.push(row)\n}\nadd('a')",
            "rows.map((row) => row.name)",
        ),
        // Another variable with the name of a local one.
        (
            "function start(put: any) {\n  const timer: any[] = [put]\n  return timer.length\n}\nstart(bad)\nconst timer: any[] = []",
            "timer.map((one) => one(x))",
        ),
        // The inner function gives it to a library.
        (
            "function filter(put: any) {\n  return logged(async (x: any) => { await library.wait(put, x) })\n}\nconst other = filter(bad)",
            "filter(save)(x)",
        ),
    ];
    let typescript = typescript.map(|(code, call)| (format!("{BAD_TS}{code}"), call));
    let typescript: Vec<_> = (typescript.iter())
        .map(|(code, call)| (code.as_str(), *call))
        .collect();
    assert_eq!(wrong_doubt("a.ts", &typescript, false), [""; 0]);
    let python = [
        (
            "class Store:\n    def __init__(self, put):\n        self.put = put\n    def run(self, x):\n        return self.put(x)\nstore = Store(bad)",
            "store.run(x)",
        ),
        (
            "rows = []\ndef add(row):\n    rows.append(row)\nadd('a')",
            "[row for row in rows]",
        ),
        // The scan does not know what a library gives: that is no function that the call names.
        (
            "rows = []\ndef add(row):\n    rows.append(row)\nadd(functools.reduce(max, [1]))",
            "[row for row in rows]",
        ),
        (
            "rows = []\ndef add(row):\n    rows.append(row)\nadd(connect('a'))",
            "[row for row in rows]",
        ),
    ];
    let python = python.map(|(code, call)| (format!("{BAD_PY}{code}"), call));
    let python: Vec<_> = (python.iter())
        .map(|(code, call)| (code.as_str(), *call))
        .collect();
    assert_eq!(wrong_doubt("a.py", &python, false), [""; 0]);
}

/// The code writes the function in a condition, or as a default.
#[test]
fn a_function_in_a_condition() {
    const STORE: &str =
        "\n  run(x: any) {\n    return this.put(x)\n  }\n}\nconst store = new Store()";
    let typescript = [
        ("const load = on ? (x: any) => gone() : save", "load(x)"),
        ("const load = on ? save : (x: any) => gone()", "load(x)"),
        ("const load = over ?? ((x: any) => gone())", "load(x)"),
        (
            "const load = (over || ((x: any) => gone())) as any",
            "load(x)",
        ),
        (
            "const store = { load: on ? (x: any) => gone() : save }",
            "store.load(x)",
        ),
        (
            "class Store {\n  load: any\n  constructor(over?: any) {\n    this.load = over ?? ((x: any) => gone())\n  }\n}\nconst store = new Store()",
            "store.load(x)",
        ),
        (
            "class Store {\n  load = over || ((x: any) => gone())\n}\nconst store = new Store()",
            "store.load(x)",
        ),
        (
            &*format!(
                "class Store {{\n  constructor(private put: any = (x: any) => gone()) {{}}{STORE}"
            ),
            "store.run(x)",
        ),
        (
            &*format!(
                "class Store {{\n  put: any\n  constructor({{ put = (x: any) => gone() }}: any = {{}}) {{\n    this.put = put\n  }}{STORE}"
            ),
            "store.run(x)",
        ),
        (
            &*format!(
                "class Store {{\n  put: any\n  constructor({{ load: put = (x: any) => gone() }}: any = {{}}) {{\n    this.put = put\n  }}{STORE}"
            ),
            "store.run(x)",
        ),
        (
            "function make(put: any = (x: any) => gone()) {\n  return { run: (x: any) => put(x) }\n}\nconst store = make()",
            "store.run(x)",
        ),
        ("let load: any\nload ??= (x: any) => gone()", "load(x)"),
        (
            "let load: any\nfunction start() {\n  load ||= (x: any) => gone()\n}\nstart()",
            "load(x)",
        ),
        (
            "let load: any = save\nload &&= (x: any) => gone()",
            "load(x)",
        ),
        (
            "const store: any = {}\nstore.load ??= (x: any) => gone()",
            "store.load(x)",
        ),
        // The two functions of one condition.
        (
            "const load = on ? (x: any) => save(x) : (x: any) => gone()",
            "load(x)",
        ),
        (
            "const load = on ? (x: any) => gone() : (x: any) => save(x)",
            "load(x)",
        ),
    ];
    assert_eq!(wrong("a.ts", &typescript, true), [""; 0]);
    let python = [
        ("load = (lambda x: gone()) if on else save", "load(x)"),
        ("load = save if on else (lambda x: gone())", "load(x)"),
        ("load = over or (lambda x: gone())", "load(x)"),
        (
            "class Store:\n    def __init__(self, put=None):\n        self.put = put or (lambda x: gone())\nstore = Store()",
            "store.put(x)",
        ),
        (
            "class Store:\n    def __init__(self, put=lambda x: gone()):\n        self.put = put\nstore = Store()",
            "store.put(x)",
        ),
        (
            "store = {'put': (lambda x: gone()) if on else save}",
            "store['put'](x)",
        ),
        ("store = {'put': lambda x: gone()}", "store['put'](x)"),
        (
            "load = (lambda x: gone()) if on else (lambda x: save(x))",
            "load(x)",
        ),
    ];
    assert_eq!(wrong("a.py", &python, true), [""; 0]);
    // A default that does nothing.
    let default = "class Store {\n  log: any\n  constructor(opts: any = {}) {\n    this.log = opts.log ?? (() => {})\n  }\n}\nconst store = new Store()";
    let default = [(default, "store.log(x)")];
    assert_eq!(wrong("a.ts", &default, false), [""; 0]);
    assert_eq!(wrong_doubt("a.ts", &default, false), [""; 0]);
    // The default is only of its parameter.
    let pattern =
        "function run(x: any, { put = (y: any) => gone() }: any = {}) {\n  return put(x)\n}";
    assert_eq!(wrong("a.ts", &[(pattern, "x.put + 1")], false), [""; 0]);
    assert_eq!(wrong("a.ts", &[(pattern, "run(x)")], true), [""; 0]);
    // The test of the condition is no value of it.
    let test = [(
        "const load = [1].some((x: any) => gone()) ? save : save",
        "load(x)",
    )];
    assert_eq!(wrong("a.ts", &test, false), [""; 0]);
}

/// A decorator keeps its function in a list or a dictionary.
#[test]
fn a_decorator_that_keeps_its_function() {
    const TABLE: &str = "TABLE = {}\ndef register(call):\n    TABLE[call.__name__] = call\n    return call\ndef named(name):\n    def wrap(call):\n        TABLE[name] = call\n        return call\n    return wrap\n";
    const APP: &str = "class App:\n    def __init__(self):\n        self.routes = {}\n    def route(self, path):\n        def wrap(call):\n            self.routes[path] = call\n            return call\n        return wrap\n    def handle(self, path, x):\n        return self.routes[path](x)\napp = App()\n";
    let with =
        |code: &str, use_: &'static str| (format!("{code}def work(x):\n    return gone()\n"), use_);
    let programs = [
        with(&format!("{TABLE}@register\n"), "TABLE[x['name']](x)"),
        with(&format!("{TABLE}@named('a')\n"), "TABLE.get(x['name'])(x)"),
        with(&format!("{APP}@app.route('/a')\n"), "app.handle('/a', x)"),
        with("ALL = []\ndef hook(call):\n    ALL.append(call)\n    return call\n@hook\n", "[call(x) for call in ALL]"),
        ("KINDS = {}\ndef kind(of):\n    KINDS[of.name] = of\n    return of\n@kind\nclass Work:\n    name = 'a'\n    def __init__(self, x):\n        gone()\n".to_string(), "KINDS[x['kind']](x)"),
    ];
    let programs: Vec<_> = programs
        .iter()
        .map(|(code, use_)| (&**code, *use_))
        .collect();
    assert_eq!(wrong_doubt("a.py", &programs, true), [""; 0]);
    // The code gets no function of the table.
    let names = [
        "len(TABLE)",
        "list(TABLE)",
        "sorted(TABLE)",
        "x['name'] in TABLE",
        "x['name'] not in TABLE",
        "list(TABLE.keys())",
        "[name for name in TABLE]",
    ];
    let code = with(&format!("{TABLE}@register\n"), "").0;
    let programs = names.map(|use_| (&*code, use_));
    assert_eq!(wrong_doubt("a.py", &programs, false), [""; 0]);
    let table = "const table: any = {}\nfunction register(name: string, call: any) {\n  table[name] = call\n}\nfunction work(x: any) {\n  return gone()\n}\nregister('a', work)";
    let programs = ["Object.keys(table)", "x.name in table"].map(|use_| (table, use_));
    assert_eq!(wrong_doubt("a.ts", &programs, false), [""; 0]);
    let programs = ["Object.values(table)", "table[x.name](x)"].map(|use_| (table, use_));
    assert_eq!(wrong_doubt("a.ts", &programs, true), [""; 0]);
    // A list gives its functions.
    let list = "ALL = []\ndef add(call):\n    ALL.append(call)\nadd(bad)";
    let list = &*format!("{BAD_PY}{list}");
    let programs = ["[call(x) for call in ALL]", "list(ALL)[0](x)"].map(|use_| (list, use_));
    assert_eq!(wrong_doubt("a.py", &programs, true), [""; 0]);
    assert_eq!(wrong_doubt("a.py", &[(list, "len(ALL)")], false), [""; 0]);
}

/// The place that keeps the function, in the forms that hide it from a look at one name.
#[test]
fn the_place_that_keeps_a_function() {
    // The method of the worker has the name of the one of the list.
    let bus = "class Bus {\n  subs = new Set<any>()\n  add(put: any) {\n    this.subs.add(put)\n  }\n  emit(x: any) {\n    for (const sub of this.subs) sub(x)\n  }\n}\nconst bus = new Bus()\nbus.add(bad)";
    let cache = "class Cache {\n  set(key: any, value: any) {}\n}\nclass Bus {\n  subs = new Map<any, any>()\n  on(name: any, put: any) {\n    this.subs.set(name, put)\n  }\n  emit(x: any) {\n    this.subs.get(x.name)(x)\n  }\n}\nconst bus = new Bus()\nbus.on('a', bad)";
    // A function with no statement.
    let arrow = "const all: any[] = []\nconst on = (put: any) => all.push(put)\non(bad)";
    let field = "class Bus {\n  subs: any[] = []\n  on = (put: any) => this.subs.push(put)\n  emit(x: any) {\n    this.subs[0](x)\n  }\n}\nconst bus = new Bus()\nbus.on(bad)";
    // The caller gives another name.
    let named = "const handlers = { save: bad }\nconst all: any[] = []\nfunction on(put: any) {\n  all.push(put)\n}\non(handlers.save)";
    // The code gets the list, or makes it.
    let made = "const subs = new Map<any, any>()\nfunction on(name: any, put: any) {\n  let list = subs.get(name)\n  if (!list) {\n    list = []\n    subs.set(name, list)\n  }\n  list.push(put)\n}\non('a', bad)";
    let typescript = [
        (bus, "bus.emit(x)"),
        (cache, "bus.emit(x)"),
        (arrow, "all[0](x)"),
        (field, "bus.emit(x)"),
        (named, "all[0](x)"),
        (made, "subs.get(x.name)[0](x)"),
    ];
    let typescript = typescript.map(|(code, call)| (format!("{BAD_TS}{code}"), call));
    let typescript: Vec<_> = (typescript.iter())
        .map(|(code, call)| (&**code, *call))
        .collect();
    assert_eq!(wrong_doubt("a.ts", &typescript, true), [""; 0]);
    let python = [
        (
            "class Bus:\n    def __init__(self):\n        self.subs = []\n    def append(self, put):\n        self.subs.append(put)\n    def emit(self, x):\n        for sub in self.subs:\n            sub(x)\nbus = Bus()\nbus.append(bad)",
            "bus.emit(x)",
        ),
        (
            "class Bus:\n    def __init__(self):\n        self.subs = {}\n    def on(self, name, put):\n        subs = self.subs.get(name)\n        if subs is None:\n            subs = self.subs[name] = []\n        subs.append(put)\n    def emit(self, x):\n        for sub in self.subs[x['name']]:\n            sub(x)\nbus = Bus()\nbus.on('a', bad)",
            "bus.emit(x)",
        ),
    ];
    let python = python.map(|(code, call)| (format!("{BAD_PY}{code}"), call));
    let python: Vec<_> = (python.iter())
        .map(|(code, call)| (&**code, *call))
        .collect();
    assert_eq!(wrong_doubt("a.py", &python, true), [""; 0]);
    // Code that only writes the place.
    let table = "let table: any = {}\nlet all: any[] = []\nfunction one(put: any) {\n  table[id] = put\n  all.push(put)\n}\nfunction two(put: any) {\n  table[id] = put\n}\nfunction three(put: any) {\n  all = [...all, put]\n}\nfunction four(put: any) {\n  ;(table[id] ??= []).push(put)\n}\nfunction five(put: any) {\n  if (table[id] === put) delete table[id]\n  if (!all.includes(put)) all ??= []\n}\none(bad)";
    // A method with the name of the field, and an object of the worker.
    let map = "class Registry {\n  map = new Map()\n  on(id: string, put: any) {\n    this.map.set(id, put)\n  }\n}\nconst registry = new Registry()\nregistry.on('a', bad)";
    let store = "class Store {\n  put: any\n  use(put: any) {\n    this.put = put\n  }\n  size() {\n    return 1\n  }\n}\nconst store = new Store()\nfunction wire(put: any) {\n  store.use(put)\n}\nwire(bad)";
    let typescript = [
        (map, "x.rows.map((row: any) => row.id)"),
        (store, "store.size()"),
        (table, "two(noop)"),
        (table, "three(noop)"),
        (table, "four(noop)"),
        (table, "five(noop)"),
    ];
    let typescript = typescript.map(|(code, call)| (format!("{BAD_TS}{code}"), call));
    let typescript: Vec<_> = (typescript.iter())
        .map(|(code, call)| (&**code, *call))
        .collect();
    assert_eq!(wrong_doubt("a.ts", &typescript, false), [""; 0]);
    // A keyword and a parameter with the name of the list.
    let names = format!(
        "{BAD_PY}items = []\ndef add(put):\n    items.append(put)\ndef count(items, more=None):\n    return more\nadd(bad)"
    );
    let python = [(&*names, "dict(items=[x])"), (&*names, "count(x)")];
    assert_eq!(wrong_doubt("a.py", &python, false), [""; 0]);
}

/// A function with no statement keeps its parameter: an arrow function or a `lambda`, also as a
/// field of a class.
#[test]
fn a_function_with_no_statement_that_keeps_a_function() {
    let has = |name: &str, code: &str| {
        let scan = scanned(&[(name, code)]);
        let of = "w::f".to_string();
        (scan.limits.iter()).any(|limit| limit.functions.contains(&of))
    };
    let javascript = [
        ("const on = (put) => all.push(put)\non(bad)", "all[0](x)"),
        ("const on = (put) => (all[1] = put)\non(bad)", "all[1](x)"),
        (
            "class Bus {\n  subs = []\n  on = (put) => this.subs.push(put)\n  emit(x) {\n    this.subs[0](x)\n  }\n}\nconst bus = new Bus()\nbus.on(bad)",
            "bus.emit(x)",
        ),
        (
            "let table = {}\nfunction on(put) {\n  table[id] = put\n}\non(bad)",
            "table.index(x)",
        ),
        (
            "let table = {}\nfunction on(put) {\n  table[id] = put\n}\nfunction pick() {\n  table = table[id]\n}\non(bad)",
            "pick()",
        ),
    ];
    let again = "class Bus {\n  on(put) {\n    ;(this.subs = this.subs || []).push(put)\n  }\n  emit(x) {\n    ;(this.subs = this.subs || []).forEach((sub) => sub(x))\n  }\n}\nconst bus = new Bus()\nbus.on(bad)";
    let javascript = javascript.into_iter().chain([(again, "bus.emit(x)")]);
    for (code, call) in javascript {
        let code = format!(
            "import {{ registerWorker }} from 'iii-sdk'\nconst iii = registerWorker('x')\nconst all = []\n\
             function bad(x) {{\n  return x\n}}\n{code}\n\
             iii.registerFunction('w::f', async (x) => {{\n  return {call}\n}})\n"
        );
        assert!(has("a.js", &code), "{code}");
        assert!(has("a.ts", &code), "{code}");
    }
    let python = [
        ("on = lambda put: ALL.append(put)\non(bad)", "ALL[0](x)"),
        (
            "class Bus:\n    on = lambda self, put: self.subs.append(put)\n    def __init__(self):\n        self.subs = []\n    def emit(self, x):\n        self.subs[0](x)\nbus = Bus()\nbus.on(bad)",
            "bus.emit(x)",
        ),
    ];
    for (code, call) in python {
        let code = whole("a.py", &format!("{BAD_PY}ALL = []\n{code}"), call);
        assert!(has("a.py", &code), "{code}");
    }
}

/// One file keeps the function, and another one reads the place.
#[test]
fn a_place_of_another_file() {
    let has = |files: &[(&str, &str)]| {
        let scan = scanned(files);
        let of = "w::f".to_string();
        (scan.limits.iter()).any(|limit| limit.functions.contains(&of))
    };
    let registry = "export const handlers: any = {}\nexport function register(name: string, put: any) {\n  handlers[name] = put\n}\n";
    for (import, call, wanted) in [
        (
            "import { handlers, register } from './registry'",
            "handlers[x.name](x)",
            true,
        ),
        (
            "import { handlers as all, register } from './registry'",
            "all[x.name](x)",
            true,
        ),
        (
            "import { register } from './registry'\nimport * as registry from './registry'",
            "registry.handlers[x.name](x)",
            true,
        ),
        (
            "import { handlers, register } from './registry'",
            "Object.keys(handlers)",
            false,
        ),
        (
            "import { register } from './registry'",
            "x.handlers.length",
            false,
        ),
    ] {
        let code = whole(
            "a.ts",
            &format!("{import}\n{BAD_TS}register('a', bad)"),
            call,
        );
        assert_eq!(
            has(&[("registry.ts", registry), ("a.ts", &code)]),
            wanted,
            "{import} {call}"
        );
    }
    let registry = "HANDLERS = {}\ndef register(name, put):\n    HANDLERS[name] = put\n";
    for (import, call) in [
        (
            "from registry import HANDLERS, register",
            "HANDLERS[x['name']](x)",
        ),
        ("from registry import *", "HANDLERS[x['name']](x)"),
        (
            "import registry\nfrom registry import register",
            "registry.HANDLERS[x['name']](x)",
        ),
    ] {
        let code = whole(
            "a.py",
            &format!("{import}\n{BAD_PY}register('a', bad)"),
            call,
        );
        assert!(
            has(&[("registry.py", registry), ("a.py", &code)]),
            "{import} {call}"
        );
    }
}
