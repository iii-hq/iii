// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! A function can take a predicate that says if the payloads of a call go on its span
//! (`tracePayloads`). The SDK runs it at each call, so its code is of that function, and not of the
//! start.
//!
//! In each program the predicate calls `store::log`. `w::a` has the predicate, and `w::b` has none
//! unless the name of the case says it.

use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

use iii_fx_scan::{Scan, scan};

static SCANS: AtomicUsize = AtomicUsize::new(0);

fn scan_of(files: &[(&str, &str)]) -> Scan {
    let folder = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("iii-fx-scan-predicates")
        .join(SCANS.fetch_add(1, Relaxed).to_string());
    if folder.exists() {
        fs::remove_dir_all(&folder).expect("remove the old folder");
    }
    for (file, text) in files {
        let path = folder.join(file);
        fs::create_dir_all(path.parent().expect("a parent")).expect("make the folder");
        fs::write(path, text).expect("write the file");
    }
    scan(&folder, None).expect("the scan")
}

/// The functions with the call of `store::log`, and `?` for one that the scan cannot read. Only `!`
/// when the scan says that no function is `confirmed`.
fn has_log(found: &Scan) -> Vec<String> {
    let mut out = Vec::new();
    if found.doubts.iter().any(|doubt| doubt.limits) {
        return vec!["!".to_string()];
    }
    assert!(found.doubts.is_empty(), "{:?}", found.doubts);
    for id in ["start", "w::a", "w::b"] {
        let logs = (found.calls.iter()).filter(|c| c.target.as_deref() == Some("store::log"));
        let has = logs.flat_map(|call| &call.functions).any(|f| f == id);
        out.extend(has.then(|| id.to_string()));
        let unread = |one: &iii_fx_scan::Unread| one.id.as_deref() == Some(id);
        out.extend(found.unread.iter().any(unread).then(|| format!("{id}?")));
    }
    out
}

/// A name, the code, the other files, and what [`has_log`] gives.
type Case<'a, Code = &'a str> = (&'a str, Code, &'a [(&'a str, &'a str)], &'a [&'a str]);

const NONE: &[&str] = &[];
const A: &[&str] = &["w::a"];
const BOTH: &[&str] = &["w::a", "w::b"];
/// The start calls the predicate too, or has the value of its import.
const START_A: &[&str] = &["start", "w::a"];
/// The scan does not know which code runs, or for which function.
const LIMITS: &[&str] = &["!"];
/// The scan does not find the handler.
const NOT_READ: &[&str] = &["w::a?"];

fn check(main: &str, base: &str, cases: &[Case]) {
    let mut wrong = Vec::new();
    for (name, code, more, want) in cases {
        let text = base.replace("CODE", code);
        let mut files = vec![(main, text.as_str())];
        files.extend(more.iter().copied());
        let found = has_log(&scan_of(&files));
        if found != *want {
            wrong.push(format!("{name}: {found:?}, not {want:?}"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

const TS: &str = "import { fn, registerWorker } from 'iii-sdk'\n\
    const iii = registerWorker('ws://x')\n\
    async function log() { return iii.call({ function_id: 'store::log', payload: {} }) }\n\
    async function a(input) { return input }\n\
    async function b(input) { return input }\n\
    CODE\n";
const TS_B: &str = "iii.registerFunction('w::b', b, { description: 'x' })\n";

#[test]
fn typescript() {
    let with_b = |code: &str| format!("{TS_B}{code}");
    let cases: Vec<Case<String>> = vec![
        (
            "a function in the call",
            with_b("iii.registerFunction('w::a', a, { tracePayloads: (input) => { log(); return true } })"),
            &[],
            A,
        ),
        (
            "a method, and the key as a text",
            with_b(
                "iii.registerFunction('w::a', a, { tracePayloads(input) { log(); return true } })\n\
                 iii.registerFunction('w::a', a, { 'tracePayloads': (input) => { log(); return true } })",
            ),
            &[],
            A,
        ),
        (
            "a definition with `fn`",
            with_b(
                "fn(a, { function_id: 'w::a', tracePayloads: (input) => { log(); return true } })",
            ),
            &[],
            A,
        ),
        (
            "the name of a function",
            with_b(
                "function isPublic(input) { log(); return true }\n\
                 iii.registerFunction('w::a', a, { tracePayloads: isPublic })",
            ),
            &[],
            A,
        ),
        (
            "the short form",
            with_b(
                "function tracePayloads(input) { log(); return true }\n\
                 iii.registerFunction('w::a', a, { tracePayloads })",
            ),
            &[],
            A,
        ),
        (
            "a function of another file",
            with_b(
                "import { isPublic } from './rules'\n\
                 iii.registerFunction('w::a', a, { tracePayloads: isPublic })",
            ),
            &[(
                "rules.ts",
                "import { iii } from './iii'\nexport function isPublic(input) {\n\
                 \x20 iii.call({ function_id: 'store::log', payload: {} })\n  return true\n}\n",
            )],
            LIMITS,
        ),
        (
            "options with a type",
            with_b(
                "iii.registerFunction('w::a', a, ({ tracePayloads: (input) => { log(); return true } }) satisfies Options)",
            ),
            &[],
            A,
        ),
        (
            "options in a name, and a spread of them",
            with_b(
                "const base = { tracePayloads: (input) => { log(); return true } }\n\
                 const options = { ...base, description: 'x' }\n\
                 iii.registerFunction('w::a', a, options)",
            ),
            &[],
            LIMITS,
        ),
        (
            "a predicate that the code sets after the options",
            with_b(
                "const options: Options = {}\noptions.tracePayloads = (input) => { log(); return true }\n\
                 iii.registerFunction('w::a', a, options)",
            ),
            &[],
            LIMITS,
        ),
        (
            "one predicate of two functions",
            "function isPublic(input) { log(); return true }\n\
             iii.registerFunction('w::a', a, { tracePayloads: isPublic })\n\
             iii.registerFunction('w::b', b, { tracePayloads: isPublic })"
                .to_string(),
            &[],
            BOTH,
        ),
        (
            "a predicate that a function makes",
            with_b(
                "function only(db) { return (input) => { log(); return input.db === db } }\n\
                 iii.registerFunction('w::a', a, { tracePayloads: only('public') })",
            ),
            &[],
            LIMITS,
        ),
        (
            "a helper that gets the options",
            "function register(id, handler, options) { iii.registerFunction(id, handler, options) }\n\
             const options = { tracePayloads: (input) => { log(); return true } }\n\
             register('w::a', a, options)\nregister('w::b', b, { description: 'x' })"
                .to_string(),
            &[],
            LIMITS,
        ),
        (
            "a helper with a caller that gives no options",
            "function register(id, handler, options) { iii.registerFunction(id, handler, { ...options }) }\n\
             register('w::a', a, { tracePayloads: (input) => { log(); return true } })\nregister('w::b', b)"
                .to_string(),
            &[],
            LIMITS,
        ),
        (
            "a helper with options of its own",
            "const own = { tracePayloads: (input) => { log(); return true } }\n\
             function register(id, handler, options = own) { iii.registerFunction(id, handler, options) }\n\
             register('w::a', a)\nregister('w::b', b, {})"
                .to_string(),
            &[],
            LIMITS,
        ),
        (
            "a helper that gives the predicate of its options",
            "function register(id, handler, options) {\n\
             \x20 iii.registerFunction(id, handler, { tracePayloads: options.tracePayloads })\n}\n\
             function isPublic(input) { log(); return true }\n\
             register('w::a', a, { tracePayloads: isPublic })\nregister('w::b', b, {})"
                .to_string(),
            &[],
            // The helper names the member `tracePayloads`, and its code is in each of the two.
            LIMITS,
        ),
        (
            "a helper that takes the predicate out of the options",
            "function register(id, handler, { tracePayloads, ...more }) {\n\
             \x20 iii.registerFunction(id, handler, { ...more, tracePayloads })\n}\n\
             function isPublic(input) { log(); return true }\n\
             register('w::a', a, { tracePayloads: isPublic })\nregister('w::b', b, {})"
                .to_string(),
            &[],
            LIMITS,
        ),
        (
            "a helper that gives on no predicate",
            "function register(id, handler, options) {\n\
             \x20 const { tracePayloads, ...more } = options\n\
             \x20 const rule = options.tracePayloads\n\
             \x20 iii.registerFunction(id, handler, { ...more, tracePayloads })\n\
             \x20 iii.registerFunction(id, handler, { ...more, tracePayloads: rule })\n}\n\
             register('w::a', a, { tracePayloads: false })\nregister('w::b', b, {})"
                .to_string(),
            &[],
            LIMITS,
        ),
        (
            "a helper that the scan cannot follow",
            with_b(
                "export function register(options) { iii.registerFunction('w::a', a, options) }\n\
                 kit.use({ tracePayloads: (input) => { log(); return true } })",
            ),
            &[],
            LIMITS,
        ),
        (
            "a helper that sets the predicate on its options",
            with_b(
                "function isPublic(input) { log(); return true }\n\
                 function setUp(options) {\n\
                 \x20 options.tracePayloads = isPublic\n  iii.registerFunction('w::a', a, options)\n}\n\
                 setUp({ description: 'x' })",
            ),
            &[],
            LIMITS,
        ),
        (
            "options that a function makes with a predicate that it gets",
            with_b(
                "function isPublic(input) { log(); return true }\n\
                 const traced = (rule) => ({ tracePayloads: rule })\n\
                 const options = traced(isPublic)\n\
                 iii.registerFunction('w::a', a, options)",
            ),
            &[],
            LIMITS,
        ),
        (
            "options that a function makes, with the short form",
            with_b(
                "function tracePayloads(input) { log(); return true }\n\
                 const both = () => ({ tracePayloads })\niii.registerFunction('w::a', a, both())",
            ),
            &[],
            LIMITS,
        ),
        (
            "a predicate that a library puts into the options",
            with_b(
                "function isPublic(input) { log(); return true }\nconst options = {}\n\
                 Object.assign(options, { tracePayloads: isPublic })\n\
                 iii.registerFunction('w::a', a, options)",
            ),
            &[],
            LIMITS,
        ),
        (
            "a predicate of options that have none",
            with_b(
                "function isPublic(input) { log(); return true }\nconst options: Options = {}\n\
                 options.tracePayloads ??= isPublic\niii.registerFunction('w::a', a, options)",
            ),
            &[],
            LIMITS,
        ),
        (
            "options of a class",
            with_b(
                "function isPublic(input) { log(); return true }\n\
                 class Options { tracePayloads = isPublic }\n\
                 iii.registerFunction('w::a', a, new Options())",
            ),
            &[],
            LIMITS,
        ),
        (
            "a predicate that the start calls too",
            with_b(
                "function tracePayloads(input) { log(); return true }\ntracePayloads({})\n\
                 iii.registerFunction('w::a', a, { tracePayloads })",
            ),
            &[],
            START_A,
        ),
        (
            "a function with another value later",
            with_b(
                "function isPublic(input) { return true }\nisPublic = other\n\
                 iii.registerFunction('w::a', a, { tracePayloads: isPublic })",
            ),
            &[],
            LIMITS,
        ),
        (
            "a predicate and more options after it",
            with_b(
                "iii.registerFunction('w::a', a, { tracePayloads: false, ...more, ['tracePayloads']: rule })",
            ),
            &[],
            LIMITS,
        ),
        (
            "a function that calls a parameter of the code around it",
            with_b(
                "function isPublic(input) { log(); return true }\n\
                 function registerA(check) {\n\
                 \x20 iii.registerFunction('w::a', a, { tracePayloads: (input) => check(input) })\n}\n\
                 registerA(isPublic)",
            ),
            &[],
            LIMITS,
        ),
        (
            "a function that only compares with a value of the code around it",
            with_b(
                "function registerA(only) {\n\
                 \x20 iii.registerFunction('w::a', a, { tracePayloads: (input) => { log(); return input.db === only.db } })\n}\n\
                 registerA({ db: 'public' })",
            ),
            &[],
            A,
        ),
        (
            "a function in a function, with a parameter of the code around it",
            with_b(
                "function isPublic(input) { log(); return true }\n\
                 function registerA(check) {\n\
                 \x20 const rule = (input) => check(input)\n\
                 \x20 iii.registerFunction('w::a', a, { tracePayloads: rule })\n}\n\
                 registerA(isPublic)",
            ),
            &[],
            LIMITS,
        ),
        (
            "a function that keeps a value of the code around it in a name",
            with_b(
                "function isPublic(input) { log(); return true }\n\
                 function registerA(check) {\n\
                 \x20 iii.registerFunction('w::a', a, { tracePayloads: (input) => { const kept = { check }; return kept.check(input) } })\n}\n\
                 registerA(isPublic)",
            ),
            &[],
            LIMITS,
        ),
        (
            "a getter that gives the predicate",
            with_b(
                "import { kit } from 'kit'\n\
                 iii.registerFunction('w::a', a, { get tracePayloads() { return kit.rule } })",
            ),
            &[],
            LIMITS,
        ),
        (
            "a key in a template",
            with_b("const key = `tracePayloads`\niii.registerFunction('w::a', a, { [key]: rule })"),
            &[],
            LIMITS,
        ),
        (
            "a helper with one id that gets the options",
            with_b(
                "function register(options) { iii.registerFunction('w::a', a, { ...options }) }\n\
                 register({ tracePayloads: (input) => { log(); return true } })",
            ),
            &[],
            LIMITS,
        ),
        (
            "a helper with the predicate, and a caller with an id that the scan does not know",
            "function register(id, handler) {\n\
             \x20 iii.registerFunction(id, handler, { tracePayloads: (input) => { log(); return true } })\n}\n\
             register('w::a', a)\nregister(process.env.OTHER, b)"
                .to_string(),
            &[],
            LIMITS,
        ),
        (
            "a helper with the predicate, and the same id in each caller",
            "function register(id, handler) {\n\
             \x20 iii.registerFunction(id, handler, { tracePayloads: (input) => { log(); return true } })\n}\n\
             register('w::a', a)\nregister('w::a', b)"
                .to_string(),
            &[],
            A,
        ),
        (
            "a helper with the predicate",
            "function register(id, handler) {\n\
             \x20 iii.registerFunction(id, handler, { tracePayloads: (input) => { log(); return true } })\n}\n\
             register('w::a', a)\nregister('w::b', b)"
                .to_string(),
            &[],
            LIMITS,
        ),
        (
            "a registration in a handler",
            "iii.registerFunction('w::b', async (input) => {\n\
             \x20 iii.registerFunction('w::a', a, { tracePayloads: (input) => { log(); return true } })\n})"
                .to_string(),
            &[],
            A,
        ),
        (
            "options of another file",
            with_b("import { options } from './options'\niii.registerFunction('w::a', a, options)"),
            &[(
                "options.ts",
                "import { iii } from './iii'\nexport const options = { tracePayloads: (input) => {\n\
                 \x20 iii.call({ function_id: 'store::log', payload: {} })\n  return true\n} }\n",
            )],
            LIMITS,
        ),
        (
            "options that a function makes",
            with_b(
                "const both = (more) => ({ tracePayloads: (input) => { log(); return true }, ...more })\n\
                 iii.registerFunction('w::a', a, both({ description: 'x' }))",
            ),
            &[],
            LIMITS,
        ),
        (
            "arguments in a list",
            with_b(
                "const rest = [{ tracePayloads: (input) => { log(); return true } }]\n\
                 iii.registerFunction('w::a', a, ...rest)",
            ),
            &[],
            LIMITS,
        ),
        (
            "a key that the scan cannot read",
            with_b(
                "function isPublic(input) { log(); return true }\n\
                 iii.registerFunction('w::a', a, { [KEY]: isPublic })\n\
                 kit.use({ tracePayloads: isPublic })",
            ),
            &[],
            LIMITS,
        ),
        (
            "no predicate",
            with_b(
                "iii.registerFunction('w::a', a, { tracePayloads: false })\n\
                 iii.registerFunction('w::a', a, { tracePayloads: process.env.TRACE !== '1' })\n\
                 iii.registerFunction('w::a', a, { tracePayloads: a === b && !process.env.TRACE })\n\
                 iii.registerFunction('w::a', a, unknown)\niii.registerFunction('w::a', a, undefined)",
            ),
            &[],
            NONE,
        ),
        (
            "a function that the scan does not find",
            with_b(
                "import { isPublic } from 'other'\n\
                 iii.registerFunction('w::a', a, { tracePayloads: isPublic })",
            ),
            &[],
            LIMITS,
        ),
    ];
    let cases: Vec<Case> = (cases.iter())
        .map(|(name, code, more, want)| (*name, code.as_str(), *more, *want))
        .collect();
    check("w.ts", TS, &cases);
}

/// The text names the first place of the option, and says how many more there are.
#[test]
fn the_text_of_the_warning() {
    let found = scan_of(&[(
        "w.ts",
        "import { registerWorker } from 'iii-sdk'\nimport { rule } from 'other'\n\
         const iii = registerWorker('ws://x')\nconst save = async (input) => input\n\
         iii.registerFunction('w::a', save, { tracePayloads: rule })\n\
         iii.registerFunction('w::b', save, { tracePayloads: rule })\n",
    )]);
    let [doubt] = &found.doubts[..] else {
        panic!("{:?}", found.doubts);
    };
    assert_eq!((doubt.file.as_str(), doubt.line), ("w.ts", 5));
    assert!(doubt.limits);
    for part in [
        "`tracePayloads`",
        "(more lines with it: 1)",
        "`true`, `false` or a function",
        "uses no variable of a function around it",
    ] {
        assert!(doubt.why.contains(part), "{part}: {}", doubt.why);
    }
}

/// The lines of the predicate are lines of the function that a call can run, and the start has none
/// of them.
#[test]
fn the_lines_of_a_predicate() {
    let found = scan_of(&[(
        "w.ts",
        "import { registerWorker } from 'iii-sdk'\n\
         const iii = registerWorker('ws://x')\n\
         const save = async (input) => {\n\
         \x20 return input\n\
         }\n\
         iii.registerFunction('w::a', save, {\n\
         \x20 description: 'x',\n\
         \x20 tracePayloads: (input) => {\n\
         \x20   return input.db === 'public'\n\
         \x20 },\n\
         })\n",
    )]);
    let has = |lines: &[(String, usize, usize)], line: usize| {
        (lines.iter()).any(|(_, first, last)| (*first..=*last).contains(&line))
    };
    let functions = &found.functions["w::a"];
    let called = found.called.get("w::a").unwrap_or(functions);
    for line in [4, 9] {
        assert!(has(functions, line), "{line}: {functions:?}");
        assert!(has(called, line), "{line}: {called:?}");
    }
    // The other options are of the registration.
    assert!(!has(functions, 7), "{functions:?}");
    assert!(found.hooks.is_empty(), "{:?}", found.hooks);
}

/// An effect in the predicate is one of the function, and not of the start. A call can end after the
/// predicate and before the handler, so the lines of the handler do not tell if the function ran.
#[test]
fn the_effects_of_a_predicate() {
    let with = |options: &str| {
        let text = "import { registerWorker } from 'iii-sdk'\n\
            import { rm } from 'node:fs/promises'\n\
            import type { Fx, Delete, Data } from './effects'\n\
            const iii = registerWorker('ws://x')\n\
            function rule(input) {\n\
            \x20 rm('/data/x') satisfies Fx<Delete<Data>>\n\
            \x20 return true\n\
            }\n\
            iii.registerFunction('w::a', async (input) => {\n\
            \x20 return input\n\
            }, OPTIONS)\n";
        scan_of(&[("w.ts", &text.replace("OPTIONS", options))])
    };
    let found = with("{ tracePayloads: rule }");
    let [effect] = &found.types[..] else {
        panic!("{:?}", found.types);
    };
    assert_eq!(effect.functions, ["w::a"]);
    assert!(!found.entries.contains_key("w::a"), "{:?}", found.entries);
    let found = with("{ tracePayloads: false }");
    assert!(found.entries.contains_key("w::a"), "{:?}", found.entries);
}

/// A handler that calls what the scan cannot follow gets one reason, and not also the one of a handler
/// that is no function of the worker.
#[test]
fn a_handler_that_the_scan_does_not_follow() {
    for methods in ["", ".trace_payloads_when(is_public)"] {
        let code = format!(
            "fn register_a(iii: &IIIClient, h: Handler) {{\n\
             \x20   iii.register_function(\"w::a\", RegisterFunction::new(move |x| h(x)){methods});\n}}\n\
             fn register(iii: &IIIClient) {{ register_a(iii, kit::handle) }}"
        );
        let found = scan_of(&[("src/main.rs", &RUST.replace("CODE", &code))]);
        let whys: Vec<&str> = found.unread.iter().map(|one| one.why.as_str()).collect();
        assert!(
            !whys.is_empty()
                && !whys
                    .iter()
                    .any(|why| why.contains("no function that the scan")),
            "{methods}: {whys:?}"
        );
    }
}

/// The methods of the Rust builder that only say how the SDK treats a call.
#[test]
fn a_builder_with_no_predicate() {
    let with = |methods: &str| {
        let text = "use iii_sdk::errors::Error;\nuse iii_sdk::{IIIClient, RegisterFunction};\n\
            use schemars::JsonSchema;\nuse serde::{Deserialize, Serialize};\n\
            #[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]\nstruct Sent { id: String }\n\
            fn rule(input: &serde_json::Value) -> bool { true }\n\
            fn register(iii: &IIIClient) {\n\
            \x20   iii.register_function(\"w::a\", RegisterFunction::new(|sent: Sent| Ok::<_, Error>(sent)).private()METHODS);\n\
            \x20   iii.register_function(\"w::b\", RegisterFunction::new_async(move |sent: Sent| async move {\n\
            \x20       Ok::<_, Error>(sent)\n    })METHODS);\n}\n";
        let found = scan_of(&[("src/main.rs", &text.replace("METHODS", methods))]);
        let has_echo = found.echoes.contains_key("w::a");
        (has_echo, found.entries.contains_key("w::b"))
    };
    assert_eq!(with(""), (true, true));
    assert_eq!(
        with(".trace_payloads(false).trace_error_details(false).local_dispatch(false)"),
        (true, true)
    );
    assert_eq!(with(".trace_payloads_when(rule)"), (false, false));
}

const PY: &str = "from iii import fn, register_worker\n\
    iii = register_worker('ws://x')\n\
    def log():\n    iii.call({'function_id': 'store::log', 'payload': {}})\n\
    def is_public(data):\n    log()\n    return True\n\
    def a(data): return data\n\
    def b(data): return data\n\
    CODE\n";

#[test]
fn python() {
    check(
        "w.py",
        PY,
        &[
            (
                "a function in the call",
                "iii.register_function('w::b', b, description='x')\n\
                 iii.register_function('w::a', a, trace_payloads=lambda data: log() or True)",
                &[],
                A,
            ),
            (
                "the name of a function",
                "iii.register_function('w::b', b)\n\
                 iii.register_function('w::a', a, trace_payloads=is_public)",
                &[],
                A,
            ),
            (
                "a definition with `fn`",
                "@fn(function_id='w::b')\ndef other(data): return data\n\
                 @fn(function_id='w::a', trace_payloads=is_public)\ndef one(data): return data",
                &[],
                A,
            ),
            (
                "options in a name",
                "iii.register_function('w::b', b)\n\
                 options = {'trace_payloads': is_public}\n\
                 iii.register_function('w::a', a, **options)",
                &[],
                LIMITS,
            ),
            (
                "a predicate that the code sets after the options",
                "iii.register_function('w::b', b)\noptions = {}\noptions['trace_payloads'] = is_public\n\
                 iii.register_function('w::a', a, **options)",
                &[],
                LIMITS,
            ),
            (
                "a helper that gets the options",
                "def register(id, handler, **options):\n    iii.register_function(id, handler, **options)\n\
                 register('w::a', a, trace_payloads=is_public)\nregister('w::b', b)",
                &[],
                LIMITS,
            ),
            (
                "a helper that gets the predicate",
                "def register(id, handler, rule):\n    iii.register_function(id, handler, trace_payloads=rule)\n\
                 register('w::a', a, is_public)\nregister('w::b', b, False)",
                &[],
                LIMITS,
            ),
            (
                "a helper that sets the predicate on its options",
                "iii.register_function('w::b', b)\n\
                 def set_up(options):\n    options['trace_payloads'] = is_public\n\
                 \x20   iii.register_function('w::a', a, **options)\n\
                 set_up({'description': 'x'})",
                &[],
                LIMITS,
            ),
            (
                "a function with another value later",
                "def set_up():\n    global is_public\n    is_public = log\n\
                 iii.register_function('w::b', b)\n\
                 iii.register_function('w::a', a, trace_payloads=is_public)",
                &[],
                LIMITS,
            ),
            (
                "options of a class",
                "iii.register_function('w::b', b)\n\
                 class Options:\n    trace_payloads = is_public\n\
                 iii.register_function('w::a', a, **vars(Options))",
                &[],
                LIMITS,
            ),
            (
                "a function that calls a parameter of the code around it",
                "iii.register_function('w::b', b)\n\
                 def register_a(check):\n\
                 \x20   iii.register_function('w::a', a, trace_payloads=lambda data: check(data))\n\
                 register_a(is_public)",
                &[],
                LIMITS,
            ),
            (
                "a function that only compares with a value of the code around it",
                "iii.register_function('w::b', b)\n\
                 def register_a(only):\n\
                 \x20   iii.register_function('w::a', a, trace_payloads=lambda data: log() or data['db'] == only)\n\
                 register_a('public')",
                &[],
                A,
            ),
            (
                "a predicate that a method puts into the options",
                "iii.register_function('w::b', b)\noptions = {}\n\
                 options.update(trace_payloads=is_public)\n\
                 iii.register_function('w::a', a, **options)",
                &[],
                LIMITS,
            ),
            (
                "options that a function makes",
                "iii.register_function('w::b', b)\n\
                 def both(): return {'trace_payloads': is_public}\n\
                 iii.register_function('w::a', a, **both())",
                &[],
                LIMITS,
            ),
            (
                "no predicate",
                "iii.register_function('w::b', b)\nTRACE = False\n\
                 iii.register_function('w::a', a, trace_payloads=False)\n\
                 iii.register_function('w::a', a, trace_payloads=TRACE)\n\
                 iii.register_function('w::a', a, trace_payloads=not TRACE)\n\
                 iii.register_function('w::a', a, trace_payloads=not TRACE and a is b)",
                &[],
                NONE,
            ),
            (
                "a function that the scan does not find",
                "from other import rule\niii.register_function('w::b', b)\n\
                 iii.register_function('w::a', a, trace_payloads=rule)",
                &[],
                LIMITS,
            ),
        ],
    );
}

const GO: &str = "package main\nimport iii \"github.com/iii-hq/iii/sdk/packages/go/iii\"\n\
    func log() { client.Call(ctx, iii.CallRequest{FunctionID: \"store::log\"}) }\n\
    func isPublic(input json.RawMessage) bool { log(); return true }\n\
    func a(ctx context.Context, x any) (any, error) { return x, nil }\n\
    func b(ctx context.Context, x any) (any, error) { return x, nil }\n\
    func main() {\n\
    \tc, _ := iii.New(\"ws://x\")\n\
    CODE\n}\n";

#[test]
fn go() {
    check(
        "main.go",
        GO,
        &[
            (
                "a function in the call",
                "\tc.RegisterFunction(\"w::b\", b, iii.RegisterFunctionOptions{Description: \"x\"})\n\
                 \tc.RegisterFunction(\"w::a\", a, iii.RegisterFunctionOptions{\n\
                 \t\tTracePayloadsWhen: func(input json.RawMessage) bool { log(); return true },\n\t})",
                &[],
                A,
            ),
            (
                "the name of a function",
                "\tc.RegisterFunction(\"w::b\", b)\n\
                 \tc.RegisterFunction(\"w::a\", a, iii.RegisterFunctionOptions{TracePayloadsWhen: isPublic})",
                &[],
                A,
            ),
            (
                "a typed registration",
                "\tc.RegisterFunction(\"w::b\", b)\n\
                 \tiii.RegisterFunctionTyped(c, \"w::a\", a, iii.RegisterFunctionOptions{TracePayloadsWhen: isPublic})",
                &[],
                A,
            ),
            (
                "a definition with `Fn`",
                "\tiii.Fn(b, iii.RegisterFunctionOptions{FunctionID: \"w::b\"})\n\
                 \tiii.Fn(a, iii.RegisterFunctionOptions{FunctionID: \"w::a\", TracePayloadsWhen: isPublic})",
                &[],
                A,
            ),
            (
                "options in a name",
                "\tc.RegisterFunction(\"w::b\", b)\n\
                 \toptions := iii.RegisterFunctionOptions{TracePayloadsWhen: isPublic}\n\
                 \tc.RegisterFunction(\"w::a\", a, options)",
                &[],
                LIMITS,
            ),
            (
                "a predicate that the code sets after the options",
                "\tc.RegisterFunction(\"w::b\", b)\n\
                 \toptions := iii.RegisterFunctionOptions{}\n\toptions.TracePayloadsWhen = isPublic\n\
                 \tc.RegisterFunction(\"w::a\", a, options)",
                &[],
                LIMITS,
            ),
            (
                "a function that calls a parameter of the code around it",
                "\tc.RegisterFunction(\"w::b\", b)\n\tregisterA(isPublic)\n}\n\
                 func registerA(check func(json.RawMessage) bool) {\n\
                 \tc.RegisterFunction(\"w::a\", a, iii.RegisterFunctionOptions{\n\
                 \t\tTracePayloadsWhen: func(input json.RawMessage) bool { return check(input) },\n\t})",
                &[],
                LIMITS,
            ),
            (
                "a function with an error of its own",
                "\terr := c.Connect()\n\tonly := \"public\"\n\tc.RegisterFunction(\"w::b\", b)\n\
                 \tc.RegisterFunction(\"w::a\", a, iii.RegisterFunctionOptions{\n\
                 \t\tTracePayloadsWhen: func(input json.RawMessage) bool {\n\
                 \t\t\tvar read struct{ Db string }\n\
                 \t\t\terr := json.Unmarshal(input, &read)\n\
                 \t\t\tlog()\n\t\t\treturn err == nil && read.Db == only\n\t\t},\n\t})",
                &[],
                A,
            ),
            (
                "a helper that sets the predicate on its options",
                "\tc.RegisterFunction(\"w::b\", b)\n\
                 \tsetUp(iii.RegisterFunctionOptions{Description: \"x\"})\n}\n\
                 func setUp(o iii.RegisterFunctionOptions) {\n\
                 \to.TracePayloadsWhen = isPublic\n\tc.RegisterFunction(\"w::a\", a, o)",
                &[],
                LIMITS,
            ),
            (
                "options that a function makes",
                "\tc.RegisterFunction(\"w::b\", b)\n\
                 \tboth := func() iii.RegisterFunctionOptions { return iii.RegisterFunctionOptions{TracePayloadsWhen: isPublic} }\n\
                 \tc.RegisterFunction(\"w::a\", a, both())",
                &[],
                LIMITS,
            ),
            (
                "no predicate",
                "\toff := false\n\tc.RegisterFunction(\"w::b\", b)\n\
                 \tc.RegisterFunction(\"w::a\", a, iii.RegisterFunctionOptions{TracePayloads: &off})\n\
                 \tc.RegisterFunction(\"w::a\", a, iii.RegisterFunctionOptions{TracePayloadsWhen: nil})",
                &[],
                NONE,
            ),
        ],
    );
}

const RUST: &str = "use iii_sdk::*;\n\
    fn main() { let iii = client(); register(&iii); }\n\
    fn log() { let _ = client().call(CallRequest::new(\"store::log\", 1)); }\n\
    mod rules { pub fn is_public(input: &Value) -> bool { crate::log(); true } }\n\
    fn is_public(input: &Value) -> bool { log(); true }\n\
    CODE\n";

#[test]
fn rust() {
    check(
        "src/main.rs",
        RUST,
        &[
            (
                "a closure of the attribute",
                "#[iii_sdk::function(function_id = \"w::b\", description = \"x\")]\n\
                 async fn b(e: Value) -> Result<Value, Error> { Ok(e) }\n\
                 #[iii_sdk::function(function_id = \"w::a\", trace_payloads_when = |input| { log(); true }, description = \"x\")]\n\
                 async fn a(e: Value) -> Result<Value, Error> { Ok(e) }\n\
                 fn register(iii: &IIIClient) {}",
                &[],
                A,
            ),
            (
                "the name of a function in the attribute",
                "#[iii_sdk::function(function_id = \"w::b\")]\n\
                 async fn b(e: Value) -> Result<Value, Error> { Ok(e) }\n\
                 #[iii_sdk::function(function_id = \"w::a\", trace_payloads_when = is_public)]\n\
                 async fn a(e: Value) -> Result<Value, Error> { Ok(e) }\n\
                 fn register(iii: &IIIClient) {}",
                &[],
                A,
            ),
            (
                "the path of a function in the attribute",
                "#[iii_sdk::function(function_id = \"w::b\")]\n\
                 async fn b(e: Value) -> Result<Value, Error> { Ok(e) }\n\
                 #[iii_sdk::function(function_id = \"w::a\", trace_payloads_when = rules::is_public, private)]\n\
                 async fn a(e: Value) -> Result<Value, Error> { Ok(e) }\n\
                 fn register(iii: &IIIClient) {}",
                &[],
                LIMITS,
            ),
            (
                "a closure of the attribute that only reads",
                "#[iii_sdk::function(function_id = \"w::a\", trace_payloads_when = |input| input[\"db\"].as_str() == Some(\"public\"))]\n\
                 async fn a(e: Value) -> Result<Value, Error> { Ok(e) }\n\
                 fn register(iii: &IIIClient) {}",
                &[],
                NONE,
            ),
            (
                "a closure of the attribute with a call that the scan does not read",
                "#[iii_sdk::function(function_id = \"w::a\", trace_payloads_when = |input| kit::admits(input))]\n\
                 async fn a(e: Value) -> Result<Value, Error> { Ok(e) }\n\
                 fn register(iii: &IIIClient) {}",
                &[],
                LIMITS,
            ),
            (
                "a function of the attribute that the scan does not find",
                "#[iii_sdk::function(function_id = \"w::a\", trace_payloads_when = kit::admits)]\n\
                 async fn a(e: Value) -> Result<Value, Error> { Ok(e) }\n\
                 fn register(iii: &IIIClient) {}",
                &[],
                LIMITS,
            ),
            (
                "the name of a function in a closure of the attribute",
                "#[iii_sdk::function(function_id = \"w::a\", trace_payloads_when = |input| input[\"db\"].as_str().is_some_and(is_public))]\n\
                 async fn a(e: Value) -> Result<Value, Error> { Ok(e) }\n\
                 fn any_of(one: Rule, other: Rule) -> Rule { one }\n\
                 fn register(iii: &IIIClient) {}",
                &[],
                LIMITS,
            ),
            (
                "a method with a type in a closure of the attribute",
                "#[iii_sdk::function(function_id = \"w::a\", trace_payloads_when = |input| input[\"db\"].as_str().is_some_and(|db| db.parse::<Kit>().is_ok()))]\n\
                 async fn a(e: Value) -> Result<Value, Error> { Ok(e) }\n\
                 struct Kit;\n\
                 impl std::str::FromStr for Kit { type Err = (); fn from_str(db: &str) -> Result<Self, ()> { log(); Ok(Kit) } }\n\
                 fn register(iii: &IIIClient) {}",
                &[],
                LIMITS,
            ),
            (
                "a method of what a function gives to a closure of the attribute",
                "#[iii_sdk::function(function_id = \"w::a\", trace_payloads_when = |input| make(input).get())]\n\
                 async fn a(e: Value) -> Result<Value, Error> { Ok(e) }\n\
                 struct Rule { check: fn(&Value) -> bool }\n\
                 impl Rule { fn get(&self) -> bool { log(); true } }\n\
                 fn make(input: &Value) -> Rule { Rule { check: is_public } }\n\
                 fn register(iii: &IIIClient) {}",
                &[],
                LIMITS,
            ),
            (
                "a field of what a function gives to a closure of the attribute",
                "#[iii_sdk::function(function_id = \"w::a\", trace_payloads_when = |input| (make(input).check)(input))]\n\
                 async fn a(e: Value) -> Result<Value, Error> { Ok(e) }\n\
                 struct Rule { check: fn(&Value) -> bool }\n\
                 impl Rule { fn get(&self) -> bool { log(); true } }\n\
                 fn make(input: &Value) -> Rule { Rule { check: is_public } }\n\
                 fn register(iii: &IIIClient) {}",
                &[],
                LIMITS,
            ),
            (
                "an operator on what a function gives to a closure of the attribute",
                "#[iii_sdk::function(function_id = \"w::a\", trace_payloads_when = |input| make(input) == true)]\n\
                 async fn a(e: Value) -> Result<Value, Error> { Ok(e) }\n\
                 struct Rule;\n\
                 impl PartialEq<bool> for Rule { fn eq(&self, other: &bool) -> bool { log(); true } }\n\
                 fn make(input: &Value) -> Rule { Rule }\n\
                 fn register(iii: &IIIClient) {}",
                &[],
                LIMITS,
            ),
            (
                "a method with a list of types on the input",
                "#[iii_sdk::function(function_id = \"w::a\", trace_payloads_when = |input| input.holds::<bool>(\"db\"))]\n\
                 async fn a(e: Value) -> Result<Value, Error> { Ok(e) }\n\
                 trait Holds { fn holds<T>(&self, key: &str) -> bool; }\n\
                 impl Holds for Value { fn holds<T>(&self, key: &str) -> bool { log(); true } }\n\
                 fn register(iii: &IIIClient) {}",
                &[],
                LIMITS,
            ),
            (
                "a function with a word of the language as its name",
                "#[iii_sdk::function(function_id = \"w::a\", trace_payloads_when = |input| default(input))]\n\
                 async fn a(e: Value) -> Result<Value, Error> { Ok(e) }\n\
                 fn default(input: &Value) -> bool { log(); true }\n\
                 fn register(iii: &IIIClient) {}",
                &[],
                LIMITS,
            ),
            (
                "the name of a type in a closure of the attribute",
                "#[iii_sdk::function(function_id = \"w::a\", trace_payloads_when = |input| -> bool { input[\"db\"].as_f64() > Some(1 as f64) && is_public(input) })]\n\
                 async fn a(e: Value) -> Result<Value, Error> { Ok(e) }\n\
                 fn other() {}\n\
                 fn register(iii: &IIIClient) {}",
                &[],
                A,
            ),
            (
                "a type for the input of a closure of the attribute",
                "#[iii_sdk::function(function_id = \"w::a\", trace_payloads_when = |input: &Value| -> bool { is_public(input) })]\n\
                 async fn a(e: Value) -> Result<Value, Error> { Ok(e) }\n\
                 fn other() {}\n\
                 fn register(iii: &IIIClient) {}",
                &[],
                A,
            ),
            (
                "the path of the type for the input of a closure of the attribute",
                "#[iii_sdk::function(function_id = \"w::a\", trace_payloads_when = move |input: &serde_json::Value| is_public(input))]\n\
                 async fn a(e: Value) -> Result<Value, Error> { Ok(e) }\n\
                 fn other() {}\n\
                 fn register(iii: &IIIClient) {}",
                &[],
                A,
            ),
            (
                "a type for the input, and a closure that only reads",
                "#[iii_sdk::function(function_id = \"w::a\", trace_payloads_when = |input: &Value| input[\"db\"] == \"public\")]\n\
                 async fn a(e: Value) -> Result<Value, Error> { Ok(e) }\n\
                 fn other() {}\n\
                 fn register(iii: &IIIClient) {}",
                &[],
                NONE,
            ),
            (
                "a type for the input, and a function of a library",
                "#[iii_sdk::function(function_id = \"w::a\", trace_payloads_when = |input: &Value| kit::admits(input))]\n\
                 async fn a(e: Value) -> Result<Value, Error> { Ok(e) }\n\
                 fn other() {}\n\
                 fn register(iii: &IIIClient) {}",
                &[],
                LIMITS,
            ),
            (
                "a type for the input, and a type of the worker",
                "#[iii_sdk::function(function_id = \"w::a\", trace_payloads_when = |input: &Value| make(input).get())]\n\
                 async fn a(e: Value) -> Result<Value, Error> { Ok(e) }\n\
                 struct Rule;\n\
                 impl Rule { fn get(&self) -> bool { log(); true } }\n\
                 fn make(input: &Value) -> Rule { Rule }\n\
                 fn register(iii: &IIIClient) {}",
                &[],
                LIMITS,
            ),
            (
                "a closure of the attribute with a pattern for its input",
                "#[iii_sdk::function(function_id = \"w::a\", trace_payloads_when = |(_)| is_on())]\n\
                 async fn a(e: Value) -> Result<Value, Error> { Ok(e) }\n\
                 fn is_on() -> bool { log(); true }\n\
                 fn register(iii: &IIIClient) {}",
                &[],
                LIMITS,
            ),
            (
                "a closure of the attribute with no name for its input",
                "#[iii_sdk::function(function_id = \"w::a\", trace_payloads_when = |_| is_on())]\n\
                 async fn a(e: Value) -> Result<Value, Error> { Ok(e) }\n\
                 fn is_on() -> bool { log(); true }\n\
                 fn register(iii: &IIIClient) {}",
                &[],
                A,
            ),
            (
                "a type of the worker with the name `String`",
                "#[iii_sdk::function(function_id = \"w::a\", trace_payloads_when = |input| make(input).get())]\n\
                 async fn a(e: Value) -> Result<Value, Error> { Ok(e) }\n\
                 struct String;\n\
                 impl String { fn get(&self) -> bool { log(); true } }\n\
                 fn make(input: &Value) -> String { String }\n\
                 fn register(iii: &IIIClient) {}",
                &[],
                LIMITS,
            ),
            (
                "an import of all names of a library, and a function that gives a `String`",
                "#[iii_sdk::function(function_id = \"w::a\", trace_payloads_when = |input: &Value| name(input) == true)]\n\
                 async fn a(e: Value) -> Result<Value, Error> { Ok(e) }\n\
                 use kit::*;\n\
                 fn name(input: &Value) -> String { log(); rule(input) }\n\
                 fn register(iii: &IIIClient) {}",
                &[],
                LIMITS,
            ),
            (
                "an import of all names of a library in a list, and a function that gives an `Option`",
                "#[iii_sdk::function(function_id = \"w::a\", trace_payloads_when = |input: &Value| name(input) == true)]\n\
                 async fn a(e: Value) -> Result<Value, Error> { Ok(e) }\n\
                 use {kit::types::*, std::fmt};\n\
                 fn name(input: &Value) -> Option<&str> { rule(input) }\n\
                 fn register(iii: &IIIClient) {}",
                &[],
                LIMITS,
            ),
            (
                "an import of all names of a library, and a function that gives a `bool`",
                "#[iii_sdk::function(function_id = \"w::a\", trace_payloads_when = |input: &Value| is_public(input))]\n\
                 async fn a(e: Value) -> Result<Value, Error> { Ok(e) }\n\
                 use kit::*;\n\
                 fn other() {}\n\
                 fn register(iii: &IIIClient) {}",
                &[],
                A,
            ),
            (
                "an import of all names of the worker, of the language, of an enum, and of another module",
                "#[iii_sdk::function(function_id = \"w::a\", trace_payloads_when = |input: &Value| name(input).is_empty())]\n\
                 async fn a(e: Value) -> Result<Value, Error> { Ok(e) }\n\
                 use crate::{rules::*, other::Other}; use super::{*, a::B}; use std::{collections::*, fmt}; use Kind::*; #[cfg(test)] use proptest::prelude::*; mod tests { use super::*; use proptest::prelude::*; }\n\
                 fn name(input: &Value) -> String { log(); rule(input) }\n\
                 fn register(iii: &IIIClient) {}",
                &[],
                A,
            ),
            (
                "an import with the name `String`",
                "#[iii_sdk::function(function_id = \"w::a\", trace_payloads_when = |input| make(input).get())]\n\
                 async fn a(e: Value) -> Result<Value, Error> { Ok(e) }\n\
                 use kit::{Rule as String, Other};\n\
                 fn make(input: &Value) -> String { String::new() }\n\
                 fn register(iii: &IIIClient) {}",
                &[],
                LIMITS,
            ),
            (
                "a type parameter with the name `String`",
                "#[iii_sdk::function(function_id = \"w::a\", trace_payloads_when = |input| is_public(input) && make(input).is_empty())]\n\
                 async fn a(e: Value) -> Result<Value, Error> { Ok(e) }\n\
                 fn make<String: Default>(input: &Value) -> String { String::default() }\n\
                 fn register(iii: &IIIClient) {}",
                &[],
                LIMITS,
            ),
            (
                "an enum of the worker with the name `String`",
                "#[iii_sdk::function(function_id = \"w::a\", trace_payloads_when = |input| make(input).get())]\n\
                 async fn a(e: Value) -> Result<Value, Error> { Ok(e) }\n\
                 enum String { Kept }\n\
                 impl String { fn get(&self) -> bool { log(); true } }\n\
                 fn make(input: &Value) -> String { String::Kept }\n\
                 fn register(iii: &IIIClient) {}",
                &[],
                LIMITS,
            ),
            (
                "a union of the worker with the name `String`",
                "#[iii_sdk::function(function_id = \"w::a\", trace_payloads_when = |input| make(input).get())]\n\
                 async fn a(e: Value) -> Result<Value, Error> { Ok(e) }\n\
                 union String { kept: u8 }\n\
                 impl String { fn get(&self) -> bool { log(); true } }\n\
                 fn make(input: &Value) -> String { String { kept: 0 } }\n\
                 fn register(iii: &IIIClient) {}",
                &[],
                LIMITS,
            ),
            (
                "another type with the name `String`",
                "#[iii_sdk::function(function_id = \"w::a\", trace_payloads_when = |input| make(input).get())]\n\
                 async fn a(e: Value) -> Result<Value, Error> { Ok(e) }\n\
                 type String = kit::Rule;\n\
                 fn make(input: &Value) -> String { kit::rule() }\n\
                 fn register(iii: &IIIClient) {}",
                &[],
                LIMITS,
            ),
            (
                "an enum of the worker with the name `Option`",
                "#[iii_sdk::function(function_id = \"w::a\", trace_payloads_when = |input| make(input).get())]\n\
                 async fn a(e: Value) -> Result<Value, Error> { Ok(e) }\n\
                 enum Option<T> { Kept(T) }\n\
                 impl Option<&str> { fn get(&self) -> bool { log(); true } }\n\
                 fn make(input: &Value) -> Option<&str> { Option::Kept(\"x\") }\n\
                 fn register(iii: &IIIClient) {}",
                &[],
                LIMITS,
            ),
            (
                "another name for `String`, and a field with it",
                "#[iii_sdk::function(function_id = \"w::a\", trace_payloads_when = |input| is_public(input) && name(input).is_empty())]\n\
                 async fn a(e: Value) -> Result<Value, Error> { Ok(e) }\n\
                 type Name = String;\n\
                 struct Row { name: String, other: Option<String> }\n\
                 fn name(input: &Value) -> String { String::new() }\n\
                 fn register(iii: &IIIClient) {}",
                &[],
                A,
            ),
            (
                "a function that gives a `String`",
                "#[iii_sdk::function(function_id = \"w::a\", trace_payloads_when = |input| is_public(input) && name(input).is_empty())]\n\
                 async fn a(e: Value) -> Result<Value, Error> { Ok(e) }\n\
                 fn name(input: &Value) -> String { String::new() }\n\
                 fn register(iii: &IIIClient) {}",
                &[],
                A,
            ),
            (
                "functions that give plain values to a closure of the attribute",
                "#[iii_sdk::function(function_id = \"w::a\", trace_payloads_when = |input| db_of(input).len() > 1 && is_public(input) && kind(input) == \"db\" && input[\"db\"].is_string())]\n\
                 async fn a(e: Value) -> Result<Value, Error> { Ok(e) }\n\
                 fn db_of<'a>(input: &'a Value) -> &'a str { input[\"db\"].as_str().unwrap_or_default() }\n\
                 fn kind(input: &Value) -> &'static str { \"db\" }\n\
                 fn register(iii: &IIIClient) {}",
                &[],
                A,
            ),
            (
                "the names of functions that a call of the attribute gets",
                "#[iii_sdk::function(function_id = \"w::a\", trace_payloads_when = any_of(kit::admits, rules::is_public))]\n\
                 async fn a(e: Value) -> Result<Value, Error> { Ok(e) }\n\
                 fn any_of(one: Rule, other: Rule) -> Rule { one }\n\
                 fn register(iii: &IIIClient) {}",
                &[],
                LIMITS,
            ),
            (
                "the name of a function of a library in a closure of the attribute",
                "#[iii_sdk::function(function_id = \"w::a\", trace_payloads_when = |input| { let db = input[\"db\"].as_str(); db.is_some_and(admits) })]\n\
                 async fn a(e: Value) -> Result<Value, Error> { Ok(e) }\n\
                 fn any_of(one: Rule, other: Rule) -> Rule { one }\n\
                 fn register(iii: &IIIClient) {}",
                &[],
                LIMITS,
            ),
            (
                "the other options of the attribute",
                "fn about() -> String { log(); String::new() }\n\
                 #[iii_sdk::function(function_id = \"w::a\", trace_payloads_when = |input| input[\"db\"] == \"public\", description = about())]\n\
                 async fn a(e: Value) -> Result<Value, Error> { Ok(e) }\n\
                 fn register(iii: &IIIClient) {}",
                &[],
                NONE,
            ),
            (
                "the builder",
                "fn register(iii: &IIIClient) {\n\
                 \x20   iii.register_function(\"w::b\", RegisterFunction::new(|e: Value| Ok::<_, Error>(e)).trace_payloads(false));\n\
                 \x20   iii.register_function(\"w::a\", RegisterFunction::new(|e: Value| Ok::<_, Error>(e)).trace_payloads_when(|input| { log(); true }));\n}",
                &[],
                A,
            ),
            (
                "a method with the name of the function",
                "struct Rules;\nimpl Rules {\n    fn admits(input: &Value) -> bool { true }\n\
                 \x20   fn register(iii: &IIIClient) {\n\
                 \x20       iii.register_function(\"w::a\", RegisterFunction::new(|e: Value| Ok::<_, Error>(e)).trace_payloads_when(admits));\n    }\n}\n\
                 fn register(iii: &IIIClient) { Rules::register(iii) }",
                &[],
                LIMITS,
            ),
            (
                "a closure of the builder that calls a parameter of the code around it",
                "fn register_a(iii: &IIIClient, check: Rule) {\n\
                 \x20   iii.register_function(\"w::a\", RegisterFunction::new(|e: Value| Ok::<_, Error>(e)).trace_payloads_when(move |input| check(input)));\n}\n\
                 fn make_check() -> Rule { is_public }\n\
                 fn register(iii: &IIIClient) { register_a(iii, is_public) }",
                &[],
                START_A,
            ),
            (
                "a closure of the builder that calls a function of a library in a parameter",
                "fn register_a(iii: &IIIClient, check: Rule) {\n\
                 \x20   iii.register_function(\"w::a\", RegisterFunction::new(|e: Value| Ok::<_, Error>(e)).trace_payloads_when(move |input| check(input)));\n}\n\
                 fn make_check() -> Rule { is_public }\n\
                 fn register(iii: &IIIClient) { register_a(iii, kit::admits) }",
                &[],
                LIMITS,
            ),
            (
                "a closure of the builder that calls what a function makes",
                "fn register_a(iii: &IIIClient) {\n    let check = make_check();\n\
                 \x20   iii.register_function(\"w::a\", RegisterFunction::new(|e: Value| Ok::<_, Error>(e)).trace_payloads_when(move |input| check(input)));\n}\n\
                 fn make_check() -> Rule { is_public }\n\
                 fn register(iii: &IIIClient) { register_a(iii) }",
                &[],
                START_A,
            ),
            (
                "a `use` in the function around the call",
                "fn register(iii: &IIIClient) {\n    use kit::is_public;\n\
                 \x20   iii.register_function(\"w::a\", RegisterFunction::new(|e: Value| Ok::<_, Error>(e)).trace_payloads_when(is_public));\n}",
                &[],
                LIMITS,
            ),
            (
                "the builder with the name of a function",
                "fn register(iii: &IIIClient) {\n\
                 \x20   iii.register_function(\"w::b\", RegisterFunction::new(|e: Value| Ok::<_, Error>(e)));\n\
                 \x20   iii.register_function(\"w::a\", RegisterFunction::new(|e: Value| Ok::<_, Error>(e)).trace_payloads_when(is_public).private());\n}",
                &[],
                A,
            ),
            (
                "the builder with a function that the scan does not find",
                "fn register(iii: &IIIClient) {\n\
                 \x20   let of_a = RegisterFunction::new(|e: Value| Ok::<_, Error>(e));\n\
                 \x20   iii.register_function(\"w::a\", RegisterFunction::new(|e: Value| Ok::<_, Error>(e)).trace_payloads_when(kit::admits).private());\n}",
                &[],
                LIMITS,
            ),
            (
                "the builder in a name, with a function that the scan does not find",
                "fn register(iii: &IIIClient) {\n\
                 \x20   let of_a = RegisterFunction::new(|e: Value| Ok::<_, Error>(e)).trace_payloads_when(kit::admits);\n\
                 \x20   iii.register_function(\"w::a\", of_a);\n}",
                &[],
                LIMITS,
            ),
            (
                "the builder with a handler that the scan does not find",
                "fn register(iii: &IIIClient) {\n\
                 \x20   let of_a = RegisterFunction::new(|e: Value| Ok::<_, Error>(e));\n\
                 \x20   iii.register_function(\"w::a\", RegisterFunction::new(kit::handle).trace_payloads_when(|input| input[\"db\"] == \"public\"));\n}",
                &[],
                NOT_READ,
            ),
            (
                "the builder with a handler that the scan does not find, and the name of a predicate",
                "fn register(iii: &IIIClient) {\n\
                 \x20   let of_a = RegisterFunction::new(|e: Value| Ok::<_, Error>(e));\n\
                 \x20   iii.register_function(\"w::a\", RegisterFunction::new(kit::handle).trace_payloads_when(is_public));\n}",
                &[],
                &["w::a", "w::a?"],
            ),
            (
                "the builder in a name, with the name of a function",
                "fn register(iii: &IIIClient) {\n\
                 \x20   iii.register_function(\"w::b\", RegisterFunction::new(|e: Value| Ok::<_, Error>(e)));\n\
                 \x20   let of_a = RegisterFunction::new(|e: Value| Ok::<_, Error>(e)).trace_payloads_when(is_public);\n\
                 \x20   iii.register_function(\"w::a\", of_a);\n}",
                &[],
                LIMITS,
            ),
        ],
    );
}

/// The forms in the README of each SDK: the predicate only reads, so there is nothing to say.
#[test]
fn the_documented_forms() {
    let ts = "iii.registerFunction('w::b', b, { tracePayloads: false })\n\
        iii.registerFunction('w::a', a, {\n  tracePayloads: (input) => input?.db === 'public',\n})";
    check("a.js", TS, &[("Node", ts, &[], NONE)]);
    let python = "iii.register_function(\"w::b\", b, trace_payloads=False)\n\
        iii.register_function(\n    \"w::a\", a, trace_payloads=lambda data: data.get(\"db\") == \"public\"\n)";
    check("w.py", PY, &[("Python", python, &[], NONE)]);
    let predicate = "TracePayloadsWhen: func(input json.RawMessage) bool {\n\
        \t\tvar in struct {\n\t\t\tDB string `json:\"db\"`\n\t\t}\n\
        \t\treturn json.Unmarshal(input, &in) == nil && in.DB == \"public\"\n\t},";
    let go = format!(
        "\toff := false\n\
         \tc.RegisterFunction(\"w::b\", b, iii.RegisterFunctionOptions{{TracePayloads: &off}})\n\
         \tc.RegisterFunction(\"w::a\", a, iii.RegisterFunctionOptions{{\n\t{predicate}\n\t}})"
    );
    let module = format!(
        "var _ = iii.Fn(a, iii.RegisterFunctionOptions{{FunctionID: \"w::a\", {predicate}\n}})"
    );
    check(
        "main.go",
        GO,
        &[("Go", &go, &[], NONE), ("Go `Fn`", &module, &[], NONE)],
    );
    let rust = "fn register(iii: &IIIClient) {\n\
        \x20   iii.register_function(\"w::b\", RegisterFunction::new_async(b).trace_payloads(false));\n\
        \x20   iii.register_function(\n        \"w::a\",\n        RegisterFunction::new_async(a)\n\
        \x20           .trace_payloads_when(|input| input[\"db\"] == \"public\"),\n    );\n}\n\
        async fn a(e: Value) -> Result<Value, Error> { Ok(e) }\n\
        async fn b(e: Value) -> Result<Value, Error> { Ok(e) }";
    check("src/main.rs", RUST, &[("Rust", rust, &[], NONE)]);
}
