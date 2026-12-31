// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! Each suffix of JavaScript and TypeScript has the same reader: a function that ends with a
//! call of `db::a` in `store.<suffix>` has that call.

use std::fs;

use iii_fx_scan::{Derived, Scan, scan, sources};

const SUFFIXES: [&str; 8] = ["js", "mjs", "cjs", "jsx", "ts", "mts", "cts", "tsx"];

fn worker(files: &[(&str, &str)]) -> tempfile::TempDir {
    let folder = tempfile::tempdir().expect("a folder");
    for (file, text) in files {
        let path = folder.path().join(file);
        fs::create_dir_all(path.parent().expect("a parent")).expect("make the folder");
        fs::write(path, text).expect("write the file");
    }
    folder
}

fn scan_of(files: &[(&str, &str)]) -> Scan {
    scan(worker(files).path(), None).expect("the scan")
}

/// The calls of the function `w::run`; `?` is a call with no known target.
fn called(scan: &Scan) -> Vec<&str> {
    let of_run = |functions: &[String]| functions.iter().any(|id| id == "w::run");
    let calls = scan.calls.iter().filter(|call| of_run(&call.functions));
    calls
        .map(|call| call.target.as_deref().unwrap_or("?"))
        .collect()
}

#[test]
fn a_registration_and_its_handler_in_each_suffix() {
    for suffix in SUFFIXES {
        let code = "import { iii } from './iii.js'\n\
            iii.registerFunction('w::run', async (p) => iii.trigger({ function_id: 'db::a', payload: p }))\n";
        let main = format!("import './on-run.{suffix}'\n");
        let scan = scan_of(&[
            (&format!("src/on-run.{suffix}"), code),
            ("src/index.ts", &main),
        ]);
        assert_eq!(called(&scan), ["db::a"], "{suffix}");
    }
}

/// The import has the name of the file, the name of the output, or no suffix.
#[test]
fn a_helper_in_each_suffix() {
    let helper = "import { iii } from './iii.js'\n\
        export async function save(p) {\n\
          if (p.urgent) {\n\
            await iii.trigger({ function_id: 'db::a', payload: p })\n\
          }\n\
        }\n";
    let run = |import: &str, call: &str| {
        format!(
            "import {{ iii }} from './iii.js'\n{import}\n\
             iii.registerFunction('w::run', async (p) => {{ await {call}(p) }})\n"
        )
    };
    for suffix in SUFFIXES {
        let output = match suffix {
            "mts" => "mjs",
            "cts" => "cjs",
            "ts" | "tsx" | "jsx" => "js",
            other => other,
        };
        for name in [
            format!("./store.{suffix}"),
            format!("./store.{output}"),
            "./store".to_string(),
        ] {
            for code in [
                run(&format!("import {{ save }} from '{name}'"), "save"),
                run(&format!("import * as store from '{name}'"), "store.save"),
                run(&format!("const {{ save }} = require('{name}')"), "save"),
                run("", &format!("(await import('{name}')).save")),
            ] {
                let files = [
                    (&*format!("src/store.{suffix}"), helper),
                    ("src/index.ts", &code),
                ];
                assert_eq!(called(&scan_of(&files)), ["db::a"], "{suffix}: {code}");
            }
        }
    }
}

/// `<Page/>` calls the function `Page`; code in the JSX is code of its function. The
/// registration is in a file that the entry of the worker imports.
#[test]
fn a_component_is_code_of_the_function_that_renders_it() {
    let page = "import { iii } from './iii.js'\n\
        export function Page(props) {\n\
          return <main><p>{iii.trigger({ function_id: 'db::a', payload: props })}</p></main>\n\
        }\n";
    for suffix in ["jsx", "tsx"] {
        for (import, element) in [
            ("import { Page } from './page'", "<Page id={p.id} />"),
            (
                "import { Page } from './page'",
                "<div><Page>text</Page></div>",
            ),
            ("import * as ui from './page'", "<ui.Page id={p.id} />"),
        ] {
            let main = format!(
                "import {{ iii }} from './iii.js'\n{import}\n\
                 iii.registerFunction('w::run', async (p) => renderToString({element}))\n"
            );
            let scan = scan_of(&[
                (&format!("src/page.{suffix}"), page),
                (&format!("src/run.{suffix}"), &main),
                ("src/index.ts", "import './run.js'\n"),
            ]);
            assert_eq!(called(&scan), ["db::a"], "{suffix}: {element}");
        }
    }
}

/// The page of a worker has functions with the names of the ones of the worker, and it
/// registers functions in the browser.
#[test]
fn a_page_is_not_read() {
    let page = "import { iii } from './host'\n\
        import { Row } from './row'\n\
        function register(id) { iii.registerFunction(id, async () => load()) }\n\
        async function load(p) { await iii.trigger({ function_id: 'page::a', payload: p }) }\n\
        register('w::page')\n\
        export const Page = () => <Row onClick={load} />\n";
    let main = "import { iii } from './iii.js'\n\
        async function load(p) { await iii.trigger({ function_id: 'db::a', payload: p }) }\n\
        iii.registerFunction('w::run', async (p) => load(p))\n";
    let files = [
        ("ui/page.tsx", page),
        ("ui/row.jsx", "export const Row = (p) => <a {...p} />\n"),
        ("src/index.ts", main),
    ];
    let folder = worker(&files);
    let read = sources(folder.path()).expect("the sources");
    let read: Vec<&str> = read.iter().map(|src| src.name.as_str()).collect();
    assert_eq!(read, ["src/index.ts"]);
    let scan = scan(folder.path(), None).expect("the scan");
    assert_eq!(called(&scan), ["db::a"]);
    assert_eq!(scan.functions.keys().collect::<Vec<_>>(), ["w::run"]);
}

/// The page is a package of its own: its files with JSX are pages, also when an import of the
/// worker has their path or the end of it.
#[test]
fn a_file_with_jsx_of_another_package_is_not_read() {
    for (main, package, read) in [
        ("run()", true, false),
        ("import '../ui/mail'", true, false),
        ("import '@/mail'", true, false),
        ("import { rows } from '../ui/rows'", true, false),
        ("run()", false, true),
        ("import '@/mail'", false, true),
    ] {
        let mut files = vec![
            ("src/index.ts", main),
            ("ui/rows.ts", "import { Mail } from './mail'"),
            ("ui/mail.tsx", "export const Mail = () => <p />"),
        ];
        if package {
            files.push(("ui/package.json", "{}"));
        }
        let folder = worker(&files);
        let sources = sources(folder.path()).expect("the sources");
        let mail = sources.iter().any(|src| src.name == "ui/mail.tsx");
        assert_eq!(mail, read, "{main}, package: {package}");
    }
}

/// The forms of an import that reach a file with JSX, also from another such file.
#[test]
fn an_import_reaches_a_file_with_jsx() {
    for import in [
        "import { Order } from './mail/order'",
        "import { Order } from './mail/order.tsx'",
        "import * as mail from './mail/order.js'",
        "import './mail/order'",
        "import mail = require('./mail/order')",
        "export { Order } from './mail/order'",
        "export * from './mail/order'",
        "const { Order } = require('./mail/order')",
        "const load = () => import('./mail/order')",
        "const load = () => import(/* webpackChunkName: \"mail\" */ './mail/order')",
        "import { Order } from '@/mail/order'",
    ] {
        let folder = worker(&[
            ("src/index.ts", import),
            (
                "src/mail/order.tsx",
                "import { Row } from '../ui/index.jsx'\n",
            ),
            ("src/ui/index.tsx", "export const Row = () => <p />\n"),
            ("src/page.tsx", "import './mail/order'\n"),
        ]);
        let read = sources(folder.path()).expect("the sources");
        let read: Vec<&str> = read.iter().map(|src| src.name.as_str()).collect();
        let expected = ["src/index.ts", "src/mail/order.tsx", "src/ui/index.tsx"];
        assert_eq!(read, expected, "{import}");
    }
}

#[test]
fn a_type_in_each_suffix_of_typescript() {
    for (file, import) in [
        ("types.ts", "./types"),
        ("types.ts", "./types.js"),
        ("types.d.ts", "./types.js"),
        ("types.tsx", "./types"),
        ("types.tsx", "./types.tsx"),
        ("types.tsx", "./types.js"),
        ("types.tsx", "./types.jsx"),
        ("types.mts", "./types.mts"),
        ("types.mts", "./types.mjs"),
        ("types.d.mts", "./types.mjs"),
        ("types.cts", "./types.cjs"),
        ("types.d.cts", "./types.cjs"),
        ("types/index.ts", "./types"),
        ("types/index.tsx", "./types"),
    ] {
        let main = format!(
            "import type {{ Order }} from '{import}'\n\
             iii.registerFunction('w::run', async (p: Order) => p)\n"
        );
        let scan = scan_of(&[
            (
                &format!("src/{file}"),
                "export interface Order { id: string }\n",
            ),
            ("src/index.ts", &main),
        ]);
        let request = scan.schemas["w::run"].request.as_ref();
        assert!(
            matches!(request, Some(Derived::Schema(_))),
            "{file} by {import}: {request:?}"
        );
    }
}

/// A constant counts for code of its own language: a name of the page is no name of the
/// worker. TypeScript and JavaScript are one language.
#[test]
fn a_constant_of_the_page_is_not_one_of_the_worker() {
    let call = "async fn send(ctx: &Ctx, target: String, p: Value) -> R {\n\
        ctx.iii.trigger(TriggerRequest { function_id: target, payload: p }).await\n\
        }\n\
        async fn run(p: Value) -> R { send(&ctx, read_target().await?, p).await }\n\
        fn main() { iii.register_function(\"w::run\", RegisterFunction::new_async(run)); }\n";
    let helper = "fn register<F>(ctx: &Ctx, id: &'static str, handler: F) {\n\
        ctx.iii.register_function(id, RegisterFunction::new_async(handler));\n\
        }\n\
        async fn run(p: Value) -> R { ctx.iii.trigger(TriggerRequest { function_id: \"db::a\".into(), payload: p }).await }\n\
        fn main() { register(&ctx, \"w::run\", run); register(&ctx, \"w::other\", other); }\n";
    let same_name = "const TARGET: &str = \"db::a\";\n\
        async fn run(p: Value) -> R { iii.trigger(TriggerRequest { function_id: TARGET.into(), payload: p }).await }\n\
        fn main() { iii.register_function(\"w::run\", RegisterFunction::new_async(run)); }\n";
    let page = "const target = 'page::x'\nconst id = 'page::x'\nexport const TARGET = 'page::x'\n\
        iii.registerFunction('w::page', async (p) => iii.trigger({ function_id: TARGET, payload: p }))\n";
    for (code, expected) in [(call, "?"), (helper, "db::a"), (same_name, "db::a")] {
        for file in ["ui/a.ts", "ui/z.js"] {
            let alone = scan_of(&[("src/main.rs", code)]);
            let scan = scan_of(&[("src/main.rs", code), (file, page)]);
            assert_eq!(called(&alone), [expected], "{code}");
            assert_eq!(called(&scan), [expected], "{file}: {code}");
            let of_page = scan.calls.iter().find(|call| call.functions == ["w::page"]);
            assert_eq!(of_page.unwrap().target.as_deref(), Some("page::x"));
            for id in alone.functions.keys() {
                assert_eq!(scan.functions[id], alone.functions[id], "{file}: {id}");
            }
        }
    }
    let scan = scan_of(&[
        ("src/ids.js", "export const SAVE = 'db::a'\n"),
        (
            "src/index.ts",
            "iii.registerFunction('w::run', async (p) => iii.trigger({ function_id: SAVE, payload: p }))\n",
        ),
    ]);
    assert_eq!(called(&scan), ["db::a"]);
}

#[test]
fn a_test_file_is_not_read() {
    let names = [
        "a.test.js",
        "a.spec.jsx",
        "a.test.ts",
        "a.test.tsx",
        "a.spec.mts",
        "a.test.cts",
    ];
    let mut files: Vec<(&str, &str)> = names.iter().map(|name| (*name, "run()\n")).collect();
    files.push(("test.mts", "run()\n"));
    let folder = worker(&files);
    let read = sources(folder.path()).expect("the sources");
    let read: Vec<&str> = read.iter().map(|src| src.name.as_str()).collect();
    assert_eq!(read, ["test.mts"]);
}
