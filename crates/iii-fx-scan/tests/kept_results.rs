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

/// The code of `w::f` has a line with `gone()`. The folder has `files`: (name, code).
fn has_gone(files: &[(&str, &str)]) -> bool {
    let folder = tempfile::tempdir().expect("a folder");
    let package = r#"{ "name": "w", "dependencies": { "iii-sdk": "1" } }"#;
    std::fs::write(folder.path().join("package.json"), package).expect("write");
    for (name, code) in files {
        std::fs::write(folder.path().join(name), code).expect("write");
    }
    let scan = scan(folder.path(), None).expect("the scan");
    scan.functions["w::f"].iter().any(|(file, first, last)| {
        let (_, code) = files.iter().find(|(name, _)| name == file).expect("a file");
        let mut lines = code.lines().skip(first - 1).take(last + 1 - first);
        lines.any(|line| line.contains("gone()"))
    })
}

/// The programs where [`has_gone`] is not `wanted`. `call`: what `w::f` does.
fn wrong<'t>(name: &str, programs: &[(&'t str, &str)], wanted: bool) -> Vec<&'t str> {
    let is_wrong = |(code, call): &&(&str, &str)| {
        let whole = match name {
            "a.py" => format!(
                "{PYTHON}{code}\n\ndef f(x):\n    return {call}\nworker.register_function('w::f', f)\n"
            ),
            _ => format!(
                "{TYPESCRIPT}{code}\niii.registerFunction('w::f', async (x: any) => {{\n  return {call}\n}})\n"
            ),
        };
        has_gone(&[(name, &whole)]) != wanted
    };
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
    let programs: Vec<_> = (programs.iter())
        .map(|code| (code.as_str(), "store.run(x)"))
        .collect();
    assert_eq!(wrong("a.py", &programs, true), [""; 0]);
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
    assert_eq!(wrong("a.ts", &programs, true), [""; 0]);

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
