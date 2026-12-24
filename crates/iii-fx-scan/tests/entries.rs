// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The functions that run first in a registered function: `Scan::entries`.

use iii_fx_scan::scan;

/// For each head of a handler, whether the function that it opens is the one entry. `source` is
/// `HEAD`, the line `body()` and `TAIL`. The last line of the head is the first one of the function.
fn check(file: &str, source: &str, heads: &[(&str, &str, bool)]) {
    for (head, tail, expected) in heads {
        let folder = tempfile::tempdir().expect("a folder");
        let text = source.replace("HEAD", head).replace("TAIL", tail);
        let path = folder.path().join(file);
        std::fs::create_dir_all(path.parent().expect("a parent")).expect("mkdir");
        std::fs::write(path, &text).expect("write");
        let scan = scan(folder.path(), None).expect("the scan");
        // The body is on the line after the head.
        let line = text
            .lines()
            .position(|line| line.trim_start().starts_with("body()"));
        let line = line.expect("the body");
        assert_eq!(scan.functions.len(), 1, "{text}\n{:?}", scan.functions);
        let entries: Vec<_> = scan.entries.values().flatten().collect();
        if !expected {
            assert!(entries.is_empty(), "{text}\n{entries:?}");
            continue;
        }
        let [(_, first, last)] = entries[..] else {
            panic!("{text}\n{entries:?}");
        };
        assert_eq!(*first, line, "{text}");
        assert!(*last > line, "{text}\n{entries:?}");
    }
}

#[test]
fn a_typescript_function() {
    let source = "import { registerWorker } from 'iii-sdk'\n\
                  const iii = registerWorker()\n\
                  iii.registerFunction('w::f', HEAD\n\
                  \x20 body()\n\
                  TAIL)\n";
    check(
        "w.ts",
        source,
        &[
            ("async (input) => {", "}", true),
            ("async (input) => { // a comment", "}", true),
            (
                "async ({ id, to: [first] }: In): Promise<Out<{ a: 1 }>> => {",
                "}",
                true,
            ),
            ("async function save(input: In) {", "}", true),
            // `wrap` runs before it.
            ("wrap(async (input) => {", "})", false),
            ("wrap(async (input) => send({ a:", "}))", false),
            ("wrap(() => 1, async (input) => {", "})", false),
            // Code of the handler, or of another function.
            ("async (input) => pending(input) || send({ a:", "})", false),
            ("async (input) => pending(input) && send({ a:", "})", false),
            (
                "async (input) => input.now ? remove(input) : send({ a:",
                "})",
                false,
            ),
            (
                "async (input) => redlock.using(input.id, async () => {",
                "})",
                false,
            ),
            ("async (input) => ({ a:", "})", false),
            ("async (input) =>", "", false),
            (
                "async (input) => { remove(input); if (input) {",
                "}}",
                false,
            ),
            ("async (input) => { if (await remove(input)) {", "}}", false),
            ("async (input) => { label: {", "}}", false),
            // A default value.
            ("async (input = remove()) => {", "}", false),
            ("async (input?: In, to: In = remove()) => {", "}", false),
            ("async ({ id = remove() }) => {", "}", false),
            ("async ({ to: { id = remove() } }) => {", "}", false),
            ("async ({ [remove()]: id }) => {", "}", false),
        ],
    );
}

/// Other code of the line can be the part that did not run, also when somebody entered the handler.
#[test]
fn a_line_with_other_code() {
    let source = "import { registerWorker } from 'iii-sdk'\n\
                  const iii = registerWorker()\n\
                  const more = () => {\n\
                  HEAD\n\
                  \x20 body()\n\
                  TAIL\n";
    check(
        "w.ts",
        source,
        &[
            (
                "}\niii.registerFunction('w::f', async (input) => {",
                "})",
                true,
            ),
            (
                "}\nconst ref = iii.registerFunction('w::f', async (input) => {",
                "})",
                true,
            ),
            (
                "}\nawait iii.registerFunction('w::f', async (input) => {",
                "})",
                true,
            ),
            (
                "}\nconst f = async (input) => {",
                "}\niii.registerFunction('w::f', f)",
                true,
            ),
            (
                "}\niii.registerFunction(\n'w::f',\nasync (input) => {",
                "})",
                true,
            ),
            (
                "}; iii.registerFunction('w::f', async (input) => {",
                "})",
                false,
            ),
            (
                "}\nother(() => 1); iii.registerFunction('w::f', async (input) => {",
                "})",
                false,
            ),
            (
                "}\nif (on) iii.registerFunction('w::f', async (input) => {",
                "})",
                false,
            ),
            (
                "}\non && iii.registerFunction('w::f', async (input) => {",
                "})",
                false,
            ),
            (
                "}\nawait on; iii.registerFunction('w::f', async (input) => {",
                "})",
                false,
            ),
            (
                "}\nkeep(await on, iii.registerFunction('w::f', async (input) => {",
                "}))",
                false,
            ),
        ],
    );
}

#[test]
fn a_rust_function() {
    let source = "use iii_sdk::{RegisterFunction, register_worker};\n\
                  fn main() {\n\
                  \x20   let iii = register_worker();\n\
                  \x20   iii.register_function(\"w::f\", RegisterFunction::new_async(HEAD\n\
                  \x20       body();\n\
                  \x20   TAIL));\n\
                  }\n";
    check(
        "src/main.rs",
        source,
        &[
            ("move |input: In| async move {", "}", true),
            ("|input: Vec<In>| {", "}", true),
            (
                "|input: In| async move { remove(input); if on {",
                "}}",
                false,
            ),
            ("|input: In| remove(input, async move {", "})", false),
            ("|input: In| pending(&input) || send(&In {", "})", false),
            ("|input: In| match input {", "}", false),
        ],
    );
}

/// The lines of a chain register the handler, and are not of it.
#[test]
fn what_a_rust_registration_gives() {
    let source = "use iii_sdk::{RegisterFunction, register_worker};\n\
                  HEAD\n\
                  \x20   body();\n\
                  TAIL\n";
    let in_main = |head: &str, tail: &str| {
        (
            format!("fn main() {{\niii.register_function(\"w::f\", {head}"),
            format!("{tail});\n}}"),
        )
    };
    let named = |function: &str, main: &str| {
        let main = format!("}}\nfn main() {{\n{main}\n}}");
        (function.to_string(), main)
    };
    let register = "iii.register_function(\"w::f\", RegisterFunction::new_async(save));";
    let in_store = |attribute: &str| {
        (
            format!("{attribute}mod store {{\npub async fn save(input: In) -> Out {{"),
            "}\n}\nfn main() {\n\
             iii.register_function(\"w::f\", RegisterFunction::new_async(store::save));\n}"
                .to_string(),
        )
    };
    let cases = [
        (
            in_main(
                "RegisterFunction::new_async(move |input: In| {",
                "})\n.description(\n\"Saves.\",\n)\n.metadata(json!({ \"a\": 1 }))",
            ),
            true,
        ),
        (
            in_main("RegisterFunction::new_async(\nmove |input: In| {", "},\n)"),
            true,
        ),
        (
            in_main(
                "iii_sdk::RegisterFunction::new(|input: In| {",
                "}).fx::<Idempotent>()",
            ),
            true,
        ),
        // Code that the scan does not know can run before the handler, or in its place.
        (
            in_main("RegisterFunction::new(cached(|input: In| {", "}))"),
            false,
        ),
        (
            in_main("RegisterFunction::new(|input: In| {", "}).cached()"),
            false,
        ),
        (in_main("Cached::new(|input: In| {", "})"), false),
        // The name of a function.
        (named("async fn save(input: In) -> Out {", register), true),
        (
            named(
                "pub async fn save<T: Into<In>>(input: T) -> Out {",
                register,
            ),
            true,
        ),
        (
            named(
                "async fn save(input: In) -> Out {",
                "iii.register_function(\"w::f\", RegisterFunction::new_async(cached(save)));",
            ),
            false,
        ),
        // The wrapper of an attribute macro has no line, and it can answer before the body.
        (
            named(
                "#[io_cached(redis = true)]\nasync fn save(input: In) -> Out {",
                register,
            ),
            false,
        ),
        (
            named(
                "#[allow(dead_code)]\n/// Saves it.\n#[tracing::instrument(skip(input))]\n\
                 async fn save(input: In) -> Out {",
                register,
            ),
            true,
        ),
        (in_store(""), true),
        (in_store("#[cached_all]\n"), false),
        // `save` is a value of `main`: it can call other code first.
        (
            named(
                "async fn save(input: In) -> Out {",
                &format!("let save = cached(save);\n{register}"),
            ),
            false,
        ),
        // One of the two functions with the name is on one line.
        (
            named(
                "async fn save(input: In) -> Out {",
                &format!(
                    "{register}\n}}\nmod other {{\npub async fn save(input: In) -> Out {{ 1 }}"
                ),
            ),
            false,
        ),
    ];
    for ((head, tail), expected) in &cases {
        check("src/main.rs", source, &[(head, tail, *expected)]);
    }
}

/// The macro of the SDK keeps the function as it is. Another one can put code around it.
#[test]
fn a_rust_function_with_the_attribute_of_the_sdk() {
    let source = "HEAD\n\
                  async fn save(input: In) -> Out {\n\
                  \x20   body();\n\
                  }\n\
                  fn main() {}TAIL\n";
    let with = |attributes: &str| source.replace("HEAD", attributes);
    let cases = [
        ("#[iii_sdk::function(function_id = \"w::f\")]", true),
        (
            "use iii_sdk::function;\n#[allow(dead_code)]\n#[function(function_id = \"w::f\")]",
            true,
        ),
        (
            "#[cached]\n#[iii_sdk::function(function_id = \"w::f\")]",
            false,
        ),
        (
            "#[iii_sdk::function(function_id = \"w::f\")]\n#[other::function]",
            false,
        ),
    ];
    for (attributes, expected) in cases {
        check("src/main.rs", &with(attributes), &[("", "", expected)]);
    }
}

#[test]
fn a_go_function() {
    let source = "package main\n\
                  import iii \"github.com/iii-hq/iii/sdk/packages/go/iii\"\n\
                  func main() {\n\
                  \tclient := iii.RegisterWorker(url)\n\
                  \tclient.RegisterFunction(\"w::f\", HEAD\n\
                  \t\tbody()\n\
                  \tTAIL)\n\
                  }\n";
    check(
        "main.go",
        source,
        &[
            ("func(ctx context.Context, in In) (any, error) {", "}", true),
            (
                "func(ctx context.Context, in In) (any, error) { if remove(in) {",
                "}}",
                false,
            ),
            (
                "func(ctx context.Context, in In) (any, error) { return run(func() {",
                "})}",
                false,
            ),
        ],
    );
}

/// The entry of `iii.registerFunction('w::f', save)` is `save`, in its file.
#[test]
fn the_name_of_a_typescript_function() {
    let source = "import { registerWorker } from 'iii-sdk'\n\
                  import { cached } from './cached'\n\
                  const iii = registerWorker()\n\
                  HEAD\n\
                  \x20 body()\n\
                  }\n\
                  TAIL\n";
    let register = "iii.registerFunction('w::f', save)";
    check(
        "w.ts",
        source,
        &[
            ("const save = async (input: In) => {", register, true),
            ("async function save(input: In) {", register, true),
            (
                "async function save(input: In) {",
                "iii.registerFunction('w::f', cached(save))",
                false,
            ),
            (
                "async function keep(input: In) {",
                "const save = cached(keep)\niii.registerFunction('w::f', save)",
                false,
            ),
            // The name has another value there, or can have one.
            (
                "async function save(input: In) {",
                "save = cached(save)\niii.registerFunction('w::f', save)",
                false,
            ),
            ("let save = async (input: In) => {", register, false),
            (
                "async function save(input: In) {",
                "for (const save of cached.all) iii.registerFunction('w::f', save)",
                false,
            ),
            (
                "async function save(input: In) {",
                "const add = (save) => iii.registerFunction('w::f', save)\nadd(cached(save))",
                false,
            ),
            // Each of its registrations.
            (
                "async function save(input: In) {",
                "iii.registerFunction('w::f', save)\niii.registerFunction('w::f', cached(save))",
                false,
            ),
        ],
    );
}

/// The `def` line runs in full where the worker registers the handler.
#[test]
fn a_python_function_is_in_doubt() {
    let source = "from iii import register_worker\n\
                  iii = register_worker()\n\
                  HEAD\n\
                  \x20   body()\n\
                  iii.register_function('w::f', TAIL)\n";
    check(
        "main.py",
        source,
        &[
            ("def save(input):", "save", false),
            ("def save(input=remove()):", "save", false),
        ],
    );
}
