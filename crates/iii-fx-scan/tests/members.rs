// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The id `a.NAME`: a constant of a module, an object or a class that the code names. A field
//! of a payload is not one, also when a constant of the worker has its name.

use std::fs;

use iii_fx_scan::{Scan, scan};

fn scan_of(files: &[(&str, &str)]) -> Scan {
    let folder = tempfile::tempdir().expect("a folder");
    for (file, text) in files {
        let path = folder.path().join(file);
        fs::create_dir_all(path.parent().expect("a parent")).expect("make the folder");
        fs::write(path, text).expect("write the file");
    }
    scan(folder.path(), None).expect("the scan")
}

/// The calls of the function `w::run`; `?` is a call with no known target.
fn called(scan: &Scan) -> Vec<&str> {
    let of_run = |functions: &[String]| functions.iter().any(|id| id == "w::run");
    let calls = scan.calls.iter().filter(|call| of_run(&call.functions));
    calls
        .map(|call| call.target.as_deref().unwrap_or("?"))
        .collect()
}

/// A worker whose function `w::run` calls the id `id`, with the code `before` it.
fn javascript(before: &str, id: &str) -> String {
    format!(
        "{before}\n\
         iii.registerFunction('w::run', async (p) => iii.trigger({{ function_id: {id}, payload: p }}))\n"
    )
}

fn python(before: &str, id: &str) -> String {
    format!(
        "from iii import register_worker\n{before}\n\
         iii = register_worker('ws://localhost', {{}})\n\
         def run(p):\n    return iii.trigger({{'function_id': {id}, 'payload': p}})\n\
         iii.register_function('w::run', run)\n"
    )
}

fn go(import: &str, id: &str) -> String {
    format!(
        "package main\n\nimport (\n\t\"context\"\n\tiii \"github.com/iii-hq/iii/sdk/packages/go/iii\"\n\t{import}\n)\n\n\
         type P struct {{ Target string }}\n\n\
         func run(ctx context.Context, p P) (any, error) {{\n\
         \treturn client.Trigger(ctx, iii.TriggerRequest{{FunctionID: {id}, Payload: p}})\n}}\n\n\
         func main() {{ client.RegisterFunction(\"w::run\", run) }}\n"
    )
}

/// The other files of the worker have constants with the names `SAVE`, `target` and `id`.
#[test]
fn javascript_names_the_module_or_the_object() {
    let others = [
        (
            "src/a.mts",
            "export const SAVE = 'page::x'\nexport function open() { const target = '_blank'; const id = 'x' }\n",
        ),
        (
            "src/z.ts",
            "function f() { const SAVE = 'page::y'; const target = '_self' }\n",
        ),
        (
            "src/ids.ts",
            "export const SAVE = 'db::a'\nexport const ENV = process.env.SAVE ?? 'db::b'\n",
        ),
        ("src/all.ts", "export * from './ids'\n"),
        (
            "src/held.cjs",
            "const SAVE = 'db::a'\nmodule.exports = { SAVE }\n",
        ),
    ];
    for (before, id, expected) in [
        ("import * as ids from './ids'", "ids.SAVE", "db::a"),
        ("import * as ids from './all'", "ids.SAVE", "db::a"),
        ("import ids = require('./ids')", "ids.SAVE", "db::a"),
        ("const ids = require('./held.cjs')", "ids.SAVE", "db::a"),
        ("const ids = await import('./ids')", "ids.SAVE", "db::a"),
        (
            "const SAVE = 'db::a'\nconst ids = { SAVE }",
            "ids.SAVE",
            "db::a",
        ),
        (
            "import { SAVE as save } from './ids'\nconst ids = { SAVE: save } as const",
            "ids.SAVE",
            "db::a",
        ),
        ("import * as ids from './ids'", "ids.ENV", "?"),
        ("import * as ids from './ids'", "ids.target", "?"),
        ("import * as ids from 'kit'", "ids.SAVE", "?"),
        ("import { Fn } from 'kit'", "Fn.SAVE", "?"),
        ("import { Fn } from './ids'", "Fn.SAVE", "?"),
        ("import * as ids from './ids'", "ids.db.SAVE", "?"),
        ("const ids = { ...all, SAVE: other() }", "ids.SAVE", "?"),
        // The last part that gives the key has its value.
        (
            "const ID = 'db::b'\nconst ids = { ...all, [key]: 1, SAVE: ID, run() {} }",
            "ids.SAVE",
            "db::b",
        ),
        (
            "const ID = 'db::b'\nconst ids = { SAVE: ID, ...all }",
            "ids.SAVE",
            "?",
        ),
        (
            "const ID = 'db::b'\nconst ids = { SAVE: ID, get SAVE() { return 'db::c' } }",
            "ids.SAVE",
            "?",
        ),
        (
            "const ID = 'db::b'\nconst ids = { SAVE: ID, [key]: 'db::c' }",
            "ids.SAVE",
            "?",
        ),
        (
            "const ID = 'db::b'\nconst ids = { SAVE: ID, get [key]() { return 'db::c' } }",
            "ids.SAVE",
            "?",
        ),
        // A promise has no name of the module.
        ("const ids = import('./ids')", "ids.SAVE", "?"),
        ("const ids = (await import('./ids'))", "ids.SAVE", "db::a"),
        ("const opts = await read()", "opts.id", "?"),
        ("", "p.target", "?"),
        ("", "p.input.target", "?"),
        ("", "p?.target", "?"),
        ("", "p.first ? p.id : p.target", "?"),
        ("", "'db::' + p.target", "?"),
        ("", "config.SAVE", "?"),
        // Two values, and no declaration that this file can see.
        ("", "SAVE", "?"),
    ] {
        let code = javascript(before, id);
        let mut files = others.to_vec();
        files.push(("src/index.ts", &code));
        assert_eq!(called(&scan_of(&files)), [expected], "{before}: {id}");
    }
}

/// Code that writes a member of the object can give it another id. A write of another member
/// does not.
#[test]
fn a_member_that_the_code_writes_is_not_known() {
    let same = "const ID = 'db::a'\nconst ids = { SAVE: ID }";
    let spread = "const ID = 'db::a'\nconst ids = { ...{}, SAVE: ID }";
    for (before, expected) in [
        (same, "db::a"),
        (spread, "db::a"),
        (&*format!("{same}\nids.OTHER = 'db::b'"), "db::a"),
        (&*format!("{same}\nother[key] = 'db::b'"), "db::a"),
        (
            &*format!("{same}\nimport {{ cache }} from './cache'\ncache[key] = 'db::b'"),
            "db::a",
        ),
        // The objects of a class have the field.
        (
            &*format!("{same}\nclass A {{ SAVE = 1; constructor() {{ this.SAVE = 2 }} }}"),
            "db::a",
        ),
        (
            &*format!("{same}\nother = {{ set() {{ this.SAVE = 2 }} }}"),
            "?",
        ),
        (&*format!("{same}\nids.SAVE = 'db::b'"), "?"),
        (&*format!("{spread}\nids.SAVE = 'db::b'"), "?"),
        (&*format!("{same}\nids['SAVE'] = 'db::b'"), "?"),
        (&*format!("{same}\nids[key] = 'db::b'"), "?"),
        (&*format!("{same}\nObject.assign(ids, other)"), "?"),
        (
            &*format!("{same}\nconst also = ids\nalso.SAVE = 'db::b'"),
            "?",
        ),
        (&*format!("{same}\n;[ids.SAVE] = ['db::b']"), "?"),
        (
            &*format!("{same}\nconst fill = (o, k) => {{ o[k] = 'db::b' }}\nfill(ids, 'SAVE')"),
            "?",
        ),
        (&*format!("{same}\nexport {{ ids }}"), "?"),
        (&*format!("{same}\nconsole.log(ids, ids.SAVE)"), "db::a"),
    ] {
        let code = javascript(before, "ids.SAVE");
        let scan = scan_of(&[("src/index.ts", &code)]);
        assert_eq!(called(&scan), [expected], "{before}");
    }
    let own = "class Ids:\n    SAVE = 'db::a'";
    for (before, expected) in [
        (own, "db::a"),
        (&*format!("{own}\nIds.OTHER = 'db::b'"), "db::a"),
        (
            &*format!("{own}\n    def f(self):\n        self.SAVE = 1"),
            "db::a",
        ),
        (&*format!("{own}\ncache[Ids.SAVE] = 'db::b'"), "db::a"),
        (&*format!("{own}\ncache[0], Ids.SAVE = 'ab'"), "?"),
        (&*format!("{own}\nIds.SAVE = 'db::b'"), "?"),
        (&*format!("{own}\nsetattr(Ids, 'SAVE', 'db::b')"), "?"),
        (&*format!("{own}\nsetattr(Ids, key, 'db::b')"), "?"),
        (
            &*format!("{own}\n    def f(self):\n        type(self).SAVE = 'db::b'"),
            "?",
        ),
        (&*format!("{own}\n    SAVE = pick()"), "?"),
        (&*format!("{own}\n    SAVE += '2'"), "?"),
    ] {
        let scan = scan_of(&[("main.py", &python(before, "Ids.SAVE"))]);
        assert_eq!(called(&scan), [expected], "{before}");
    }
    // The write is in another file.
    let held = [
        (
            "held.cjs",
            "exports.SAVE = void 0\nconst SAVE = 'db::a'\nexports.SAVE = SAVE\n",
        ),
        ("ids.py", "class Ids:\n    SAVE = 'db::a'\n"),
    ];
    let (js, py) = (
        "const ids = require('./held.cjs')",
        "from ids import Ids as ids",
    );
    let index = javascript(js, "ids.SAVE");
    let module = javascript("import * as ids from './held.cjs'", "ids.SAVE");
    let main = python(py, "ids.SAVE");
    for (file, code, write, expected) in [
        (
            "index.js",
            &index,
            ("z.js", js, "ids.OTHER = 'db::b'"),
            "db::a",
        ),
        ("index.js", &index, ("z.js", js, "ids.SAVE = 'db::b'"), "?"),
        ("index.js", &index, ("z.js", js, "ids[key] = 'db::b'"), "?"),
        // No code can write a member of a module that `import` gives.
        (
            "index.js",
            &module,
            ("z.js", js, "e.SAVE = 1; ids[key] = 1"),
            "db::a",
        ),
        (
            "main.py",
            &main,
            ("z.py", py, "ids.OTHER = 'db::b'"),
            "db::a",
        ),
        ("main.py", &main, ("z.py", py, "ids.SAVE = 'db::b'"), "?"),
        ("main.py", &main, ("z.py", py, "setattr(ids, key, 1)"), "?"),
    ] {
        let (other, import, write) = write;
        let write = format!("{import}\n{write}\n");
        let [first, second] = held;
        let scan = scan_of(&[first, second, (file, code), (other, &write)]);
        assert_eq!(called(&scan), [expected], "{write}");
    }
}

#[test]
fn a_registration_with_a_constant_of_a_module() {
    let code = "import * as ids from './ids'\n\
        iii.registerFunction(ids.RUN, async (p) => iii.trigger({ function_id: 'db::a', payload: p }))\n";
    let scan = scan_of(&[
        ("src/ids.ts", "export const RUN = 'w::run'\n"),
        ("src/z.mts", "const RUN = 'w::other'\n"),
        ("src/index.ts", code),
    ]);
    assert_eq!(called(&scan), ["db::a"]);
    assert_eq!(scan.functions.keys().collect::<Vec<_>>(), ["w::run"]);
}

#[test]
fn python_names_the_module_or_the_class() {
    let others = [
        ("a.py", "SAVE = 'page::x'\ndef f():\n    target = 'blank'\n"),
        ("z.py", "def f():\n    SAVE = 'page::y'\n    id = 'x'\n"),
        (
            "ids.py",
            "SAVE = 'db::a'\n\nclass Ids:\n    SAVE = 'db::b'\n\nclass More:\n    SAVE = 'db::c'\n",
        ),
        ("app/__init__.py", ""),
        ("app/ids.py", "SAVE = 'db::a'\n"),
        ("app/names.py", "SAVE = 'db::d'\n"),
    ];
    for (before, id, expected) in [
        ("import ids", "ids.SAVE", "db::a"),
        ("import app.ids", "app.ids.SAVE", "db::a"),
        ("import app.names\nimport app.ids", "app.ids.SAVE", "db::a"),
        ("import app.ids as two", "two.SAVE", "db::a"),
        ("from app import ids", "ids.SAVE", "db::a"),
        ("from ids import Ids", "Ids.SAVE", "db::b"),
        ("class Own:\n    SAVE = 'db::a'", "Own.SAVE", "db::a"),
        ("import ids", "ids.target", "?"),
        // `app` is the package, and not the module `app.ids`.
        ("import app.ids", "app.SAVE", "?"),
        ("import app", "app.ids.SAVE", "?"),
        // A `*` of a module gives the name `Ids`, and it is not the module.
        ("from ids import *", "Ids.SAVE", "?"),
        ("from ids import *", "request.SAVE", "?"),
        ("import kit", "kit.SAVE", "?"),
        ("from kit import Ids", "Ids.SAVE", "?"),
        ("opts = read()", "opts.id", "?"),
        ("", "p.target", "?"),
        ("", "p.input.target", "?"),
        ("", "'db::' + p.target", "?"),
        ("", "p.id if p.first else p.target", "?"),
    ] {
        let code = python(before, id);
        let mut files = others.to_vec();
        files.push(("main.py", &code));
        assert_eq!(called(&scan_of(&files)), [expected], "{before}: {id}");
    }
}

/// A parameter, a variable or an import with the name of a class is not the class.
#[test]
fn a_python_name_of_a_class_can_be_another_value() {
    let call = "iii.trigger({'function_id': Ids.SAVE, 'payload': p})";
    for (run, expected) in [
        ("def run(p):\n    return CALL", "db::a"),
        ("def run(p):\n    f = lambda: CALL\n    return f()", "db::a"),
        ("def run(p, Ids=Other):\n    return CALL", "?"),
        ("def run(p):\n    Ids = p\n    return CALL", "?"),
        ("def run(p):\n    for Ids in p:\n        CALL", "?"),
        ("def run(p):\n    return [CALL for Ids in p]", "?"),
        (
            "def run(p):\n    global Ids\n    Ids = p\n    return CALL",
            "?",
        ),
        ("def run(p):\n    from kit import Ids\n    return CALL", "?"),
        (
            "def run(p):\n    class Ids:\n        SAVE = 'db::a'\n    return CALL",
            "db::a",
        ),
        ("def run(p):\n    return CALL\nIds = make()", "?"),
        (
            "def run(p):\n    return CALL\ndef swap():\n    global Ids\n    Ids = 1",
            "?",
        ),
    ] {
        let code = format!(
            "from iii import register_worker\n\nclass Ids:\n    SAVE = 'db::a'\n\n\
             iii = register_worker('ws://localhost', {{}})\n\n{}\n\n\
             iii.register_function('w::run', run)\n",
            run.replace("CALL", call)
        );
        assert_eq!(called(&scan_of(&[("main.py", &code)])), [expected], "{run}");
    }
}

/// `self.SAVE` is the constant of the class, when no other class gives the name another value.
#[test]
fn python_names_a_constant_of_its_own_class() {
    let code = "from iii import register_worker\n\n\
        class Store:\n    SAVE = 'db::a'\n\n\
        \x20   def run(self, p):\n        return iii.trigger({'function_id': self.SAVE, 'payload': p})\n\n\
        iii = register_worker('ws://localhost', {})\n\
        iii.register_function('w::run', Store().run)\n";
    let next = "from main import Store\n\nclass Next(Store):\n    SAVE = 'db::b'\n";
    assert_eq!(called(&scan_of(&[("main.py", code)])), ["db::a"]);
    let two = scan_of(&[("main.py", code), ("next.py", next)]);
    assert_eq!(called(&two), ["?"]);
    // The object can have its own value.
    for (before, after) in [
        (
            "    SAVE = 'db::a'\n",
            "    SAVE = 'db::a'\n    def __init__(self, id):\n        self.SAVE = id\n",
        ),
        ("    SAVE = 'db::a'\n", "    SAVE: str = 'db::a'\n"),
    ] {
        let scan = scan_of(&[("main.py", &code.replace(before, after))]);
        assert_eq!(called(&scan), ["?"], "{after}");
    }
}

#[test]
fn go_names_the_package() {
    let others = [
        ("go.mod", "module example.com/w\n"),
        (
            "b.go",
            "package main\n\nconst Target = \"blank\"\nconst Own = \"db::c\"\n",
        ),
        ("ids/ids.go", "package ids\n\nconst Save = \"db::a\"\n"),
    ];
    for (import, id, expected) in [
        ("\"example.com/w/ids\"", "ids.Save", "db::a"),
        ("names \"example.com/w/ids\"", "names.Save", "db::a"),
        ("\"example.com/w/ids/v2\"", "ids.Save", "db::a"),
        // `w` is a part of the path, and here a value.
        ("\"example.com/w/ids\"", "w.Target", "?"),
        ("", "Own", "db::c"),
        ("", "p.Target", "?"),
        ("", "p.Input.Target", "?"),
        ("", "\"db::\" + p.Target", "?"),
    ] {
        let code = go(import, id);
        let mut files = others.to_vec();
        files.push(("main.go", &code));
        assert_eq!(called(&scan_of(&files)), [expected], "{import}: {id}");
    }
}

/// The last name of a sum is not its value, in Rust too.
#[test]
fn rust_does_not_take_the_end_of_a_sum() {
    for (id, expected) in [("ids::SAVE", "db::a"), ("prefix + ids::SAVE", "?")] {
        let code = format!(
            "mod ids {{ pub const SAVE: &str = \"db::a\"; }}\n\
             async fn run(p: Value) -> R {{ iii.trigger(TriggerRequest {{ function_id: {id}, payload: p }}).await }}\n\
             fn main() {{ iii.register_function(\"w::run\", RegisterFunction::new_async(run)); }}\n"
        );
        assert_eq!(
            called(&scan_of(&[("src/main.rs", &code)])),
            [expected],
            "{id}"
        );
    }
}
