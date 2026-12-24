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

/// The functions of `source`, by their first lines `fn name(`, that a call of `w::f` cannot run.
fn only_registered(file: &str, source: &str) -> Vec<String> {
    let folder = tempfile::tempdir().expect("a folder");
    let path = folder.path().join(file);
    std::fs::create_dir_all(path.parent().expect("a parent")).expect("mkdir");
    std::fs::write(path, source).expect("write");
    let scan = scan(folder.path(), None).expect("the scan");
    let own = &scan.functions["w::f"];
    let called = scan.called.get("w::f").unwrap_or(own);
    let lines: Vec<&str> = source.lines().collect();
    let names = own.iter().filter(|span| !called.contains(span));
    let names = names.filter_map(|span| {
        let head = lines[span.1 - 1].trim_start_matches("async ");
        let name = ["fn ", "function ", "def ", "func "].iter();
        let name = name.filter_map(|word| head.strip_prefix(word)).next()?;
        Some(name.split('(').next().unwrap_or_default().to_string())
    });
    names.collect()
}

/// `text` calls `words` and `shared`; `save` calls `step` and `shared`; `cached` makes a closure.
#[test]
fn what_only_the_registration_of_a_rust_function_runs() {
    let of = |registration: &str| {
        let source = format!(
            "use iii_sdk::{{RegisterFunction, register_worker}};\n\
             fn save(x: In) -> u8 {{\n    shared() + step(x)\n}}\n\
             fn step(x: In) -> u8 {{\n    1\n}}\n\
             fn shared() -> u8 {{\n    1\n}}\n\
             fn text() -> String {{\n    shared();\n    words()\n}}\n\
             fn words() -> String {{\n    String::new()\n}}\n\
             fn cached(f: fn(In) -> u8, name: String) -> impl Fn(In) -> u8 {{\n    \
             let name = keep(name);\n    move |x| {{\n        used(&name);\n        f(x)\n    }}\n}}\n\
             fn keep(name: String) -> String {{\n    name\n}}\n\
             fn used(name: &str) {{\n    drop(name)\n}}\n\
             fn table() -> Vec<fn(In) -> u8> {{\n    let first = save;\n    vec![first, step]\n}}\n\
             async fn later() -> String {{\n    words()\n}}\n\
             fn block() -> impl Future<Output = String> {{\n    async {{\n        words()\n    }}\n}}\n\
             fn options(f: fn(In) -> u8) -> RegisterFunction {{\n    \
             let text = text();\n    RegisterFunction::new(move |x| {{\n        f(x)\n    }}).description(text)\n}}\n\
             fn main() {{\n    let iii = register_worker(\"x\");\n    \
             iii.register_function(\"w::f\", {registration});\n}}\n"
        );
        only_registered("src/main.rs", &source).join(" ")
    };
    let new = "RegisterFunction::new";
    assert_eq!(of(&format!("{new}(save)")), "");
    // `shared` is also of the call.
    for handler in ["save", "|x| save(x)", "move |x| {\n    save(x)\n}"] {
        let registration = format!("{new}({handler}).description(text())");
        assert_eq!(of(&registration), "text words", "{registration}");
    }
    assert_eq!(of("options(save)"), "text words options");
    let cached = format!("{new}(cached(save, text()))");
    assert_eq!(of(&cached), "text words cached keep");
    // A call can run them too.
    let both = format!("{new}(|x| (save(x), text())).description(text())");
    assert_eq!(of(&both), "");
    let calls = format!("{new}(|x| cached(save, text())(x))");
    assert_eq!(of(&calls), "");
    // A value can run later: a function in a list, a future.
    assert_eq!(of(&format!("{new}(pick(table()))")), "");
    assert_eq!(of(&format!("{new}(kept(later()))")), "");
    assert_eq!(of(&format!("{new}(kept(block()))")), "block");
    // In doubt: the names in a macro, a call of a value.
    assert_eq!(of(&format!("{new}(save).metadata(json!(text()))")), "");
    assert_eq!(of(&format!("{new}(save).description((text)())")), "");
}

#[test]
fn what_only_the_registration_of_other_languages_runs() {
    let of = |registration: &str| {
        let source = format!(
            "import {{ registerWorker }} from 'iii-sdk'\nconst iii = registerWorker()\n\
             async function save(input) {{\n  return step(input)\n}}\n\
             function step(input) {{\n  return 1\n}}\n\
             function cached(run) {{\n  const kept = open()\n  return async (input) => {{\n    \
             return kept.get(input) ?? run(input)\n  }}\n}}\n\
             function open() {{\n  return new Map()\n}}\n\
             iii.registerFunction('w::f', {registration})\n"
        );
        only_registered("w.ts", &source).join(" ")
    };
    assert_eq!(of("save"), "");
    assert_eq!(of("cached(save)"), "cached open");
    assert_eq!(of("(input) => cached(save)(input)"), "");
    assert_eq!(
        of("cached(async (input) => {\n  open()\n  return save(input)\n})"),
        "cached"
    );
    let python = "from iii import register_worker\niii = register_worker('x')\n\
                  async def save(input):\n    return 1\n\
                  def cached(run):\n    kept = make()\n    async def ask(input):\n        \
                  return kept.get(input) or await run(input)\n    return ask\n\
                  def make():\n    return {}\n\
                  iii.register_function('w::f', cached(save))\n";
    assert_eq!(only_registered("w.py", python).join(" "), "cached make");
    // The start waits for `build`. A coroutine that nobody waits for can run later.
    let python = |code: &str| {
        let source = format!(
            "from iii import register_worker\niii = register_worker('x')\n\
             async def save(input):\n    return 1\n\
             async def build(run):\n    kept = await make()\n    async def ask(input):\n        \
             return kept.get(input) or await run(input)\n    return ask\n\
             async def make():\n    return {{}}\n\
             async def rows(run):\n    yield make()\n\
             async def main():\n    {code}\n"
        );
        only_registered("w.py", &source).join(" ")
    };
    for (code, expected) in [
        (
            "iii.register_function('w::f', await build(save))",
            "build make",
        ),
        ("iii.register_function('w::f', kept(build(save)))", ""),
        ("iii.register_function('w::f', await kept(build(save)))", ""),
        ("iii.register_function('w::f', await kept(rows(save)))", ""),
        (
            "iii.register_function('w::f', await kept(await build(save), build(save)))",
            "",
        ),
        ("iii.register_function('w::f', lambda x: build(save))", ""),
    ] {
        assert_eq!(python(code), expected, "{code}");
    }
    let go = "package main\nfunc save(input In) (Out, error) {\n\treturn step(input)\n}\n\
              func step(input In) (Out, error) {\n\treturn Out{}, nil\n}\n\
              func cached(run Handler) Handler {\n\tkept := open()\n\treturn func(input In) (Out, error) {\n\t\t\
              return run(kept(input))\n\t}\n}\n\
              func open() Kept {\n\treturn Kept{}\n}\n\
              func main() {\n\tiii.RegisterFunction(\"w::f\", cached(save))\n}\n";
    assert_eq!(only_registered("main.go", go).join(" "), "cached open");
}

/// The registration calls `guarded`, which holds `purge`: a call of `w::f` can run it.
#[test]
fn what_a_called_name_holds_is_of_the_call() {
    let of = |code: &str| {
        let source = format!(
            "import {{ registerWorker }} from 'iii-sdk'\nconst iii = registerWorker()\n\
             async function save(input) {{\n  return undefined\n}}\n\
             function purge() {{\n  return 1\n}}\n\
             function withFallback(last) {{\n  \
             return (step) => async (input) => (await step(input)) ?? last()\n}}\n\
             class Kit {{\n  guard = withFallback(purge)\n}}\n{code}\n"
        );
        only_registered("w.ts", &source).join(" ")
    };
    let inline = "iii.registerFunction('w::f', withFallback(purge)(save))";
    assert_eq!(of(inline), "withFallback");
    for (before, guarded) in [
        ("const guarded = withFallback(purge)", "guarded(save)"),
        (
            "const guarded = input ? withFallback(purge) : noop",
            "guarded(save)",
        ),
        (
            "let guarded\nguarded = withFallback(purge)",
            "guarded(save)",
        ),
        (
            "const all = [purge]\nconst guarded = withFallback(...all)",
            "guarded(save)",
        ),
        (
            "const kit = { guard: withFallback(purge) }",
            "kit.guard(save)",
        ),
        (
            "const { guard } = { guard: withFallback(purge) }",
            "guard(save)",
        ),
        ("const kit = new Kit()", "kit.guard(save)"),
        ("const make = withFallback", "make(purge)(save)"),
        (
            "const guarded = withFallback(purge)",
            "guarded.call(null, save)",
        ),
        (
            "const guarded = withFallback.bind(null, purge)()",
            "guarded(save)",
        ),
    ] {
        let code = format!("{before}\niii.registerFunction('w::f', {guarded})");
        let lost = of(&code);
        assert!(!lost.contains("purge"), "{code}: {lost}");
    }
    let python = |code: &str| {
        let source = format!(
            "from iii import register_worker\niii = register_worker('x')\n\
             def save(input):\n    return None\n\
             def purge():\n    return 1\n\
             def with_fallback(last):\n    return lambda step: lambda input: step(input) or last()\n\
             {code}\n"
        );
        only_registered("w.py", &source).join(" ")
    };
    for (before, guarded) in [
        ("guarded = with_fallback(purge)", "guarded(save)"),
        (
            "kit = {'guard': with_fallback(purge)}",
            "kit['guard'](save)",
        ),
        (
            "class Kit:\n    guard = with_fallback(purge)",
            "Kit.guard(save)",
        ),
        ("make = with_fallback", "make(purge)(save)"),
    ] {
        let code = format!("{before}\niii.register_function('w::f', {guarded})");
        let lost = python(&code);
        assert!(!lost.contains("purge"), "{code}: {lost}");
    }
}

/// What the registration starts and does not wait for goes on after it.
#[test]
fn what_goes_on_after_the_registration_is_of_the_call() {
    let of = |start: &str, handler: &str| {
        let source = format!(
            "import {{ registerWorker }} from 'iii-sdk'\nconst iii = registerWorker()\n\
             async function save(input) {{\n  return 1\n}}\n\
             function purge() {{\n  return 1\n}}\n\
             async function serve() {{\n  await tick()\n  purge()\n}}\n\
             const watch = async () => {{\n  await tick()\n  purge()\n}}\n\
             {start}\niii.registerFunction('w::f', {handler})\n"
        );
        only_registered("w.ts", &source).join(" ")
    };
    let sync = |body: &str| format!("function start() {{\n  {body}\n  return save\n}}");
    for body in [
        "serve()",
        "watch()",
        "void serve()",
        "serve().catch(noop)",
        "const done = serve()",
        "Promise.all([serve()])",
    ] {
        assert_eq!(of(&sync(body), "start()"), "start", "{body}");
    }
    let ready = "async function start() {\n  await serve()\n  return save\n}";
    assert_eq!(of(ready, "await start()"), "purge serve start");
    assert_eq!(of(ready, "start()"), "");
    let both = "async function start() {\n  await serve()\n  serve()\n  return save\n}";
    assert_eq!(of(both, "await start()"), "start");
    let python = "from iii import register_worker\niii = register_worker('x')\n\
                  def late(x):\n    return x\n\
                  def first(x):\n    return x\n\
                  def start(all):\n    rows = (late(x) for x in all)\n    first(1)\n    \
                  return lambda input: next(rows)\n\
                  iii.register_function('w::f', start([1]))\n";
    assert_eq!(only_registered("w.py", python).join(" "), "first start");
    let go = "package main\nfunc late() {\n}\nfunc serve() {\n\tlate()\n}\nfunc first() {\n}\n\
              func start() Handler {\n\tgo serve()\n\tfirst()\n\treturn func(input In) (Out, error) {\n\t\t\
              return Out{}, nil\n\t}\n}\n\
              func main() {\n\tiii.RegisterFunction(\"w::f\", start())\n}\n";
    assert_eq!(only_registered("main.go", go).join(" "), "first start");
}

/// Of each source, the code of `w::f` on each line that has other code too.
#[test]
fn the_part_of_a_line_that_is_of_the_function() {
    let of = |file: &str, code: &str| {
        let folder = tempfile::tempdir().expect("a folder");
        let head = match file {
            "w.ts" => "import { registerWorker } from 'iii-sdk'\nconst iii = registerWorker()\n",
            _ => "use iii_sdk::{RegisterFunction, register_worker};\n",
        };
        std::fs::write(folder.path().join(file), format!("{head}{code}")).expect("write");
        let text = format!("{head}{code}");
        let lines: Vec<&str> = text.lines().collect();
        let scan = scan(folder.path(), None).expect("the scan");
        let parts = scan.parts.get("w::f").into_iter().flatten();
        let parts = parts.map(|(_, line, from, to)| lines[line - 1][from - 1..to - 1].to_string());
        parts.collect::<Vec<_>>()
    };
    let rust = |registration: &str| {
        let main =
            "fn main() {\n    let iii = register_worker(\"w\", InitOptions::default());\n    ";
        of("w.rs", &format!("{main}{registration}\n}}\n"))
    };
    let whole = [""; 0];
    let f = "iii.register_function(\"w::f\", RegisterFunction::new_async(";
    let found = rust(&format!("{f}move |x: In| {{\n        save(x)\n    }}));"));
    assert_eq!(found, ["move |x: In| {"]);
    let found = rust(&format!(
        "{f}|x: In| async {{ save(x) }}).description(text()));"
    ));
    assert_eq!(found, ["|x: In| async { save(x) }"]);
    let found = rust(&format!(
        "{f}|x: In| {{\n        save(x)\n    }}).description(text()));"
    ));
    assert_eq!(found, ["|x: In| {", "    }"]);
    // The closure has its line alone.
    let found = rust(&format!(
        "{f}\n        move |x: In| {{\n            save(x)\n        }}\n    ));"
    ));
    assert_eq!(found, whole);
    assert_eq!(
        rust(&format!(
            "{f}save));\n}}\nfn save(x: In) {{ keep(x) }}\nfn g() {{"
        )),
        whole
    );
    let f = "iii.registerFunction('w::f', ";
    let found = of(
        "w.ts",
        &format!("{f}async (x) => {{\n  await save(x)\n}})\n"),
    );
    assert_eq!(found, ["async (x) => {"]);
    let both = "const run = async (x) => save(x), id = made(), save = async (x) => keep(x)\n";
    let found = of("w.ts", &format!("{both}{f}run)\n"));
    assert_eq!(found, ["async (x) => save(x)", "async (x) => keep(x)"]);
}
