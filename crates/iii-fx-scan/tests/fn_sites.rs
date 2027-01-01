// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The `fn` definitions: the scan finds each one as it finds a registration.
//!
//! `tests/fixtures/workers/fn/<name>` is the demo worker `<name>` with `fn`.
//! The TypeScript and Go forms keep each handler and each type on its line, so
//! their scan is the output of the reference scanner for the registration
//! form, `tests/fixtures/expected/<name>.json`, byte for byte. The Python and
//! Rust forms move the handlers to module-level functions; their scan is
//! `tests/fixtures/expected/fn/<name>.json`, which `FX_SCAN_BLESS=1` writes again.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use iii_fx_scan::{Bindings, Scan, scan, scan_worker};

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")
}

/// The bindings of a JSON file `[[["notes", "save"], "notes::save"], ...]`.
fn read_bindings(file: &Path) -> Bindings {
    let pairs: Vec<(Vec<String>, String)> =
        serde_json::from_str(&fs::read_to_string(file).expect("the bindings file"))
            .expect("the bindings");
    pairs.into_iter().collect()
}

/// The scan of `workers/fn/<name>`, with the worker name `name`, as JSON text
/// equals `expected`. A blessed file is written again with `FX_SCAN_BLESS=1`.
/// A file of the reference scanner has no `inferred`: the scan is compared
/// without it, and without the fields that no file has. Returns the scan.
fn assert_golden(name: &str, bindings: Option<&Bindings>, expected: &str, blessed: bool) -> Scan {
    let root = fixtures();
    let folder = root.join("workers/fn").join(name);
    let found = scan_worker(&folder, bindings, Some(name)).expect("the scan");
    let mut compared = Scan {
        entries: BTreeMap::new(),
        called: BTreeMap::new(),
        echoes: BTreeMap::new(),
        bodies: BTreeMap::new(),
        risks: BTreeMap::new(),
        parts: BTreeMap::new(),
        hooks: BTreeMap::new(),
        values: BTreeMap::new(),
        flows: BTreeMap::new(),
        implicit: BTreeMap::new(),
        outside: BTreeMap::new(),
        unread_sources: Default::default(),
        ..found.clone()
    };
    if !blessed {
        compared.inferred = Vec::new();
    }
    let text = serde_json::to_string_pretty(&compared).expect("the scan as JSON") + "\n";
    let file = root.join("expected").join(expected);
    if blessed && std::env::var_os("FX_SCAN_BLESS").is_some() {
        fs::create_dir_all(file.parent().expect("a parent")).expect("make the folder");
        fs::write(&file, &text).expect("write the golden file");
    }
    let wanted = fs::read_to_string(&file).expect("the expected file");
    assert!(
        text == wanted,
        "the scan of {} differs from {}:\n{text}",
        folder.display(),
        file.display()
    );
    let read: Scan = serde_json::from_str(&wanted).expect("the expected JSON as a scan");
    assert_eq!(
        read,
        compared,
        "{} does not read back as the scan",
        file.display()
    );
    found
}

/// (line, id) of each JavaScript `fn` definition with an inferred id.
fn inferred(found: &Scan) -> Vec<(usize, &str)> {
    found
        .inferred
        .iter()
        .map(|definition| {
            assert_eq!(definition.file, "worker.ts");
            (definition.line, definition.id.as_str())
        })
        .collect()
}

#[test]
fn orders_typescript_is_the_registration_form() {
    let found = assert_golden("orders", None, "orders.json", false);
    // The definitions whose id is the name of the function; the others have `function_id`.
    assert_eq!(
        inferred(&found),
        [
            (55, "orders::price"),
            (64, "orders::track"),
            (70, "orders::notify"),
            (81, "orders::create"),
            (128, "orders::summary"),
            (133, "orders::reserve"),
            (141, "orders::remember"),
            (151, "orders::ship"),
            (190, "orders::fulfil"),
        ]
    );
    let bindings = read_bindings(&fixtures().join("orders-bindings.json"));
    assert_golden("orders", Some(&bindings), "orders-bindings.json", false);
}

#[test]
fn stock_go_is_the_registration_form() {
    let found = assert_golden("stock", None, "stock.json", false);
    assert_eq!(found.inferred, []);
}

/// What the expected files do not have: the functions that each one calls, the lines with a value,
/// the risks. The lines of the definition and of its end have other code in each form.
#[test]
fn the_two_forms_have_the_same_code() {
    for (name, file) in [("orders", "worker.ts"), ("stock", "main.go")] {
        let of = |folder: &str| {
            let folder = fixtures().join(folder).join(name);
            let text = fs::read_to_string(folder.join(file)).expect("the source");
            let scan = scan_worker(&folder, None, Some(name)).expect("the scan");
            (text, scan)
        };
        let (first, second) = (of("workers"), of("workers/fn"));
        let lines = first.0.lines().zip(second.0.lines());
        let same: BTreeSet<usize> = (1..)
            .zip(lines)
            .filter(|(_, (a, b))| a == b)
            .map(|(line, _)| line)
            .collect();
        let is_same = |of: &str, line: usize| of != file || same.contains(&line);
        let code = |scan: &Scan| {
            let names = |of: &BTreeMap<String, Vec<(String, usize, usize)>>| {
                let of = of.iter().map(|(id, all)| (id.clone(), all.len()));
                of.collect::<BTreeMap<_, _>>()
            };
            let hooks = scan.hooks.iter().map(|(id, of)| {
                let lines = (of.of_calls.len(), of.of_observers.len());
                (id.clone(), lines)
            });
            let risks = |of: &iii_fx_scan::Risks| {
                let of = of
                    .iter()
                    .flat_map(|(file, all)| all.iter().map(move |risk| (file, risk)));
                let of = of.filter(|(file, risk)| is_same(file, risk.line as usize));
                of.map(|(file, risk)| format!("{file} {risk:?}"))
                    .collect::<Vec<_>>()
            };
            let values = scan.values.iter().flat_map(|(file, all)| {
                let all = all.iter().filter(|line| is_same(file, **line as usize));
                all.map(move |line| (file.clone(), *line as usize))
            });
            (
                (
                    names(&scan.entries),
                    names(&scan.called),
                    hooks.collect::<Vec<_>>(),
                ),
                (risks(&scan.risks), risks(&scan.implicit)),
                values.collect::<Vec<_>>(),
            )
        };
        assert!(same.len() > 60, "{name}: {}", same.len());
        assert!(!first.1.risks.is_empty() && !first.1.values.is_empty());
        assert_eq!(code(&first.1), code(&second.1), "{name}");
    }
}

#[test]
fn audit_python() {
    assert_golden("audit", None, "fn/audit.json", true);
}

#[test]
fn notes_rust() {
    assert_golden("notes", None, "fn/notes.json", true);
}

// ------------------------------------------------------------------- The forms

/// A new worker folder with these files, under the temp folder of the tests.
fn worker(name: &str, files: &[(&str, &str)]) -> PathBuf {
    let folder = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("iii-fx-scan-fn")
        .join(name);
    if folder.exists() {
        fs::remove_dir_all(&folder).expect("remove the old folder");
    }
    for (file, text) in files {
        let path = folder.join(file);
        fs::create_dir_all(path.parent().expect("a parent")).expect("make the folder");
        fs::write(path, text).expect("write the file");
    }
    folder
}

type Lines<'a> = &'a [(&'a str, &'a [(&'a str, usize, usize)])];

/// The functions of a scan: `{id: [(file, first, last)]}`.
type Functions = BTreeMap<String, Vec<(String, usize, usize)>>;

fn wanted(lines: Lines) -> Functions {
    lines
        .iter()
        .map(|(id, lines)| {
            let lines = lines
                .iter()
                .map(|(file, first, last)| (file.to_string(), *first, *last))
                .collect();
            (id.to_string(), lines)
        })
        .collect()
}

fn set(ids: &[&str]) -> BTreeSet<String> {
    ids.iter().map(|id| id.to_string()).collect()
}

fn ids(found: &Scan) -> Vec<&str> {
    found.functions.keys().map(String::as_str).collect()
}

const TYPESCRIPT: &str = r#"import { fn, registerWorker } from 'iii-sdk'
import { fn as define } from "iii-sdk"
import * as sdk from 'iii-sdk'
import { fn as local } from './local'

async function create(p) {
  return p
}
const save = async (p) => p
const named = function inner(p) { return p }
const computed = () => 'w::computed'

fn(create)
define(save, { description: 'x' })
sdk.fn(named)
fn(async function price(p) { return p }, { private: true }) satisfies Fx<Idempotent>
fn(async (p) => p)
fn(async (p) => p, { function_id: 'w::arrow' })
fn(async function renamed(p) { return p }, { function_id: 'w::kept' })
fn(async function spread(p) { return p }, { ...base })
fn(async function opts(p) { return p }, options)
fn(async function made(p) { return p }, { function_id: computed() })
local(async function notSdk(p) { return p })
function wrap(fn) { fn(async function hidden(p) { return p }) }
function inside(p) {
  fn(p)
  fn(computed)
}
fn(async function $dollar(p) { return p })
const function_id = 'w::short'
fn(async function shorthand(p) { return p }, { function_id })
"#;

#[test]
fn typescript_forms() {
    let folder = worker("typescript", &[("worker.ts", TYPESCRIPT)]);
    let found = scan_worker(&folder, None, Some("w")).expect("the scan");
    assert_eq!(
        found.functions,
        wanted(&[
            ("w::arrow", &[("worker.ts", 18, 18)]),
            ("w::computed", &[("worker.ts", 11, 11)]),
            ("w::create", &[("worker.ts", 6, 8)]),
            ("w::inner", &[("worker.ts", 10, 10)]),
            ("w::kept", &[("worker.ts", 19, 19)]),
            ("w::price", &[("worker.ts", 16, 16)]),
            ("w::save", &[("worker.ts", 9, 9)]),
            ("w::short", &[("worker.ts", 31, 31)]),
        ])
    );
    assert_eq!(found.private, set(&["w::price"]));
    assert_eq!(found.laws["w::price"], ["idempotent"]);
    // The ids that a build tool can change: the ones of a name, not of `function_id`.
    assert_eq!(
        inferred(&found),
        [
            (13, "w::create"),
            (14, "w::save"),
            (15, "w::inner"),
            (16, "w::price"),
            (27, "w::computed"),
        ]
    );
}

/// An inferred id is `<worker>::<handler>`, each part `[A-Za-z0-9_-]+`, as the
/// SDKs take it. With no worker name, or a part out of the pattern, only the
/// definitions with `function_id` have an id.
#[test]
fn inferred_ids_follow_the_function_id_pattern() {
    let folder = worker("typescript-names", &[("worker.ts", TYPESCRIPT)]);
    for name in [
        None,
        Some(""),
        Some("my.worker"),
        Some("my::worker"),
        Some("my worker"),
        Some("café"),
    ] {
        let found = scan_worker(&folder, None, name).expect("the scan");
        assert_eq!(ids(&found), ["w::arrow", "w::kept", "w::short"], "{name:?}");
        assert_eq!(found.inferred, [], "{name:?}");
    }
    let found = scan(&folder, None).expect("the scan");
    assert_eq!(ids(&found), ["w::arrow", "w::kept", "w::short"]);
    let found = scan_worker(&folder, None, Some("my-Worker_2")).expect("the scan");
    assert!(ids(&found).contains(&"my-Worker_2::create"), "{found:?}");
}

const PYTHON: &str = r#"import iii
import iii.fx
import iii as sdk
from iii import fn
from iii import fn as define
from other import fn as local


@fn
def create(p):
    return p


@fn(description="x", private=True)
async def price(p):
    return p


@define(function_id="w::kept")
def renamed(p):
    return p


@sdk.fn
def plain(p):
    return p


@iii.fn(**options)
def spread(p):
    return p


@local
def not_sdk(p):
    return p


def wrap(fn):
    @fn
    def hidden(p):
        return p


@fn
def ｃｒｅａｔｅ_wide(p):
    return p


@fn
def café(p):
    return p
"#;

#[test]
fn python_forms() {
    let folder = worker("python", &[("worker.py", PYTHON)]);
    let found = scan_worker(&folder, None, Some("w")).expect("the scan");
    assert_eq!(
        found.functions,
        wanted(&[
            ("w::create", &[("worker.py", 10, 11)]),
            // Python reads the name in NFKC.
            ("w::create_wide", &[("worker.py", 46, 47)]),
            ("w::kept", &[("worker.py", 20, 21)]),
            ("w::plain", &[("worker.py", 25, 26)]),
            ("w::price", &[("worker.py", 15, 16)]),
        ])
    );
    assert_eq!(found.private, set(&["w::price"]));
    // A build tool renames no Python function.
    assert_eq!(found.inferred, []);
}

/// `import iii.fx` binds `iii` too.
#[test]
fn python_module_of_a_submodule_import() {
    let code = "import iii.fx\n\n\n@iii.fn\ndef create(p):\n    return p\n";
    let folder = worker("python-submodule", &[("worker.py", code)]);
    let found = scan_worker(&folder, None, Some("w")).expect("the scan");
    assert_eq!(ids(&found), ["w::create"]);
}

const RUST: &str = r#"use iii_sdk::function;
use iii_sdk::{function as define};
use other::function as local;

#[iii_sdk::function]
async fn create(p: In) -> Out { p }

#[function(description = "x", private = true)]
#[allow(dead_code)]
async fn price(p: In) -> Out { p }

#[define(function_id = "w::kept")]
fn renamed(p: In) -> Out { p }

#[local]
fn not_sdk(p: In) -> Out { p }

#[function]
struct NotAFunction;

#[::iii_sdk::function]
// A comment between the attribute and the function.
fn rooted(p: In) -> Out { p }

#[cfg(test)]
mod tests {
    #[iii_sdk::function]
    fn in_tests() {}
}
"#;

/// `use iii_sdk::*` brings `function`; a file with no `use` of it does not.
const RUST_GLOB: &str = "use iii_sdk::*;\n\n#[function]\nfn glob(p: In) -> Out { p }\n";
const RUST_NONE: &str = "#[function]\nfn none(p: In) -> Out { p }\n\n#[sdk::function]\nfn renamed_crate(p: In) -> Out { p }\n";
const RUST_CRATE: &str =
    "use iii_sdk as sdk;\n\n#[sdk::function]\nfn aliased(p: In) -> Out { p }\n";

#[test]
fn rust_forms() {
    let folder = worker(
        "rust",
        &[
            ("src/main.rs", RUST),
            ("src/glob.rs", RUST_GLOB),
            ("src/none.rs", RUST_NONE),
            ("src/aliased.rs", RUST_CRATE),
        ],
    );
    let found = scan_worker(&folder, None, Some("w")).expect("the scan");
    assert_eq!(
        found.functions,
        wanted(&[
            ("w::aliased", &[("src/aliased.rs", 4, 4)]),
            ("w::create", &[("src/main.rs", 6, 6)]),
            ("w::glob", &[("src/glob.rs", 4, 4)]),
            ("w::kept", &[("src/main.rs", 13, 13)]),
            ("w::price", &[("src/main.rs", 10, 10)]),
            ("w::rooted", &[("src/main.rs", 23, 23)]),
        ])
    );
    assert_eq!(found.private, set(&["w::price"]));
    assert_eq!(found.inferred, []);
}

const GO: &str = r#"package main

import (
	"context"

	sdk "github.com/iii-hq/iii/sdk/packages/go/iii"
	other "example.com/other"
)

func create(ctx context.Context, p In) (Out, error) { return Out{}, nil }

func init() {
	sdk.Fn(create)
	sdk.Fn[In, Out](price, sdk.RegisterFunctionOptions{Description: "x", Private: true})
	sdk.Fn(func(ctx context.Context, p In) (Out, error) { return Out{}, nil })
	sdk.Fn(func(ctx context.Context, p In) (Out, error) { return Out{}, nil }, sdk.RegisterFunctionOptions{FunctionID: "w::literal"})
	sdk.Fn(renamed, &sdk.RegisterFunctionOptions{FunctionID: "w::kept"})
	sdk.Fn(h.method)
	sdk.Fn(create, options)
	other.Fn(create)
	local := create
	sdk.Fn(local)
}

func price(ctx context.Context, p In) (Out, error) { return Out{}, nil }

func renamed(ctx context.Context, p In) (Out, error) { return Out{}, nil }

func shadow() {
	sdk := other.New()
	sdk.Fn(create)
}

func typed(ctx context.Context, p In) (Out, error) { return Out{}, nil }

var _ = sdk.Fn[In](typed)
var _ = sdk.Fn[In](typed, sdk.RegisterFunctionOptions{Description: "y"})
"#;

/// The default name of the package is `iii`.
const GO_PLAIN: &str = "package extra\n\nimport \"github.com/iii-hq/iii/sdk/packages/go/iii\"\n\nfunc handle(ctx context.Context, p In) (Out, error) { return Out{}, nil }\n\nvar _ = iii.Fn(handle)\n";

#[test]
fn go_forms() {
    let folder = worker("go", &[("main.go", GO), ("extra/extra.go", GO_PLAIN)]);
    let found = scan_worker(&folder, None, Some("w")).expect("the scan");
    assert_eq!(
        found.functions,
        wanted(&[
            ("w::create", &[("main.go", 10, 10), ("main.go", 13, 13)]),
            (
                "w::handle",
                &[("extra/extra.go", 5, 5), ("extra/extra.go", 7, 7)]
            ),
            ("w::kept", &[("main.go", 17, 17), ("main.go", 27, 27)]),
            ("w::literal", &[("main.go", 16, 16)]),
            ("w::price", &[("main.go", 14, 14), ("main.go", 25, 25)]),
            (
                "w::typed",
                &[
                    ("main.go", 34, 34),
                    ("main.go", 36, 36),
                    ("main.go", 37, 37)
                ]
            ),
        ])
    );
    assert_eq!(found.private, set(&["w::price"]));
    assert_eq!(found.inferred, []);
}

/// An `fn` definition whose id the scan cannot know is a registration whose id
/// it cannot know: no function, the types of its handler have no owner, and a
/// law on it is a type that the check cannot read.
#[test]
fn an_unknown_id_is_a_registration_with_a_computed_id() {
    let body = "(async (p) => {\n  await write(p) satisfies Fx<Write<Data>>\n}) satisfies Fx<Idempotent>\n";
    let head = "import { fn } from 'iii-sdk'\ntype Data = Folder<'/work/data'>\n";
    let registered = worker(
        "unknown-registered",
        &[(
            "worker.ts",
            &format!(
                "{head}iii.registerFunction(makeId(), async (p) => {{\n  await write(p) satisfies Fx<Write<Data>>\n}}) satisfies Fx<Idempotent>\n"
            ),
        )],
    );
    let defined = worker(
        "unknown-defined",
        &[("worker.ts", &format!("{head}fn{body}"))],
    );
    let registered = scan_worker(&registered, None, Some("w")).expect("the scan");
    let defined = scan_worker(&defined, None, Some("w")).expect("the scan");
    assert_eq!(defined, registered);
    assert_eq!(ids(&defined), Vec::<&str>::new());
    let typed = |text: &str| {
        let found = defined.types.iter().find(|t| t.text == text);
        found.cloned().expect("the type")
    };
    assert_eq!(typed("Write<Data>").functions, Vec::<String>::new());
    assert_eq!(
        typed("Idempotent").why,
        "a law goes on the statement that registers one function"
    );
}

const TYPESCRIPT_BINDINGS: &str = r#"import { fn } from 'iii-sdk'
function boot() {
  if (true) {
    var hoisted = async (p) => p
  }
  fn(hoisted)
}
if (true) { var top = async (p) => p }
fn(top)
function inner() {
  { var nested = async (p) => p }
  var other = 1
  fn(nested)
}
let kept = async (p) => p
fn(kept)
var direct = async (p) => p
fn(direct)
function pulled(p) { return p }
var { pulled } = handlers
fn(pulled)
const arrow = (given) => {
  var given = async (p) => p
  fn(given)
}
let moved = async (p) => p
moved = async function renamed(p) { return p }
fn(moved)
var twice = async (p) => p
var twice = async function again(p) { return p }
fn(twice)
function dup() {
  var two = async (p) => p
  if (true) { var two = async function third(p) { return p } }
  fn(two)
}
function param(given) {
  fn(given)
}
function both(shadow) {
  var shadow = async (p) => p
  fn(shadow)
}
let pattern = async (p) => p
;[pattern] = [async function swapped(p) { return p }]
fn(pattern)
let looped = async (p) => p
for (looped of []) {}
fn(looped)
let added = async (p) => p
added += ''
fn(added)
const { destructured } = handlers
fn(destructured)
"#;

/// `fn(name)` infers the id only when the scope binds the name once, to a
/// function, and no code writes the name: else the value at the call is not
/// known, and the id is not known.
#[test]
fn typescript_name_bound_once_to_a_function() {
    let folder = worker("typescript-bindings", &[("worker.ts", TYPESCRIPT_BINDINGS)]);
    let found = scan_worker(&folder, None, Some("w")).expect("the scan");
    assert_eq!(
        ids(&found),
        ["w::direct", "w::hoisted", "w::kept", "w::nested", "w::top"]
    );
}

const TYPESCRIPT_OPTIONS: &str = r#"import { fn } from 'iii-sdk'
const function_id = 'w::short'
fn(async function a(p) { return p }, { function_id: 'w::first', ...{ function_id: 'w::second' } })
fn(async function b(p) { return p }, { function_id: 'w::one', function_id: 'w::two' })
fn(async function c(p) { return p }, { function_id, ...rest })
fn(async function d(p) { return p }, { ...base, function_id: 'w::after' })
fn(async function e(p) { return p }, { ['function_id']: 'w::computed' })
fn(async function f(p) { return p }, { get function_id() { return 'w::getter' } })
fn(async function g(p) { return p }, { 'function_id': 'w::quoted' })
"#;

/// The options are read in order, as the object is built: the last field that
/// can set `function_id` gives the id, and a spread, a computed key or an
/// accessor makes it unknown.
#[test]
fn the_last_field_of_the_options_gives_the_id() {
    let folder = worker("typescript-options", &[("worker.ts", TYPESCRIPT_OPTIONS)]);
    let found = scan_worker(&folder, None, Some("w")).expect("the scan");
    assert_eq!(ids(&found), ["w::after", "w::quoted", "w::two"]);
}

const PYTHON_SCOPES: &str = r#"from iii import fn


def boot():
    from iii import fn as define

    @define
    def created(p):
        return p


def setup():
    import iii as sdk

    @sdk.fn
    def started(p):
        return p


def hidden(fn):
    @fn
    def not_sdk(p):
        return p


def other():
    from other import fn

    @fn
    def other_fn(p):
        return p


class Handlers:
    from iii import fn as method_fn

    @method_fn
    def in_class(p):
        return p


@define
def leaked(p):
    return p


def module_as_fn():
    import iii as fn

    @fn
    def module_called(p):
        return p


def setup_other():
    import other as sdk

    @sdk.fn
    def other_module(p):
        return p


import other


@other.fn
def other_attr(p):
    return p


@fn
@cache
def under(p):
    return p


@cache
@fn
def over(p):
    return p
"#;

/// A function or a class can import the SDK for a definition in it, and a
/// name of a function hides the import of the file. A decorator under `@fn`
/// gives it another function: its id is not known.
#[test]
fn python_imports_in_a_function() {
    let folder = worker("python-scopes", &[("worker.py", PYTHON_SCOPES)]);
    let found = scan_worker(&folder, None, Some("w")).expect("the scan");
    assert_eq!(
        ids(&found),
        ["w::created", "w::in_class", "w::over", "w::started"]
    );
}

const RUST_SCOPES: &str = r#"use iii_sdk::function;

#[function]
fn create(p: In) -> Out { p }

mod other {
    use std::convert::identity as function;

    #[function]
    fn not_sdk(p: In) -> Out { p }
}

mod handlers {
    use super::*;

    #[function]
    fn through_super(p: In) -> Out { p }
}

mod plain {
    #[function]
    fn unresolved(p: In) -> Out { p }
}

fn boot() {
    use iii_sdk::function as define;

    #[define]
    fn in_block(p: In) -> Out { p }
}

#[define]
fn outside(p: In) -> Out { p }
"#;

/// A `use` names the attribute in its block or module: a module sees the
/// `use` of its parent only through `use super::*`.
#[test]
fn rust_use_in_its_scope() {
    let folder = worker("rust-scopes", &[("src/main.rs", RUST_SCOPES)]);
    let found = scan_worker(&folder, None, Some("w")).expect("the scan");
    assert_eq!(
        ids(&found),
        ["w::create", "w::in_block", "w::through_super"]
    );
}

const GO_NAMES: &str = r#"package main

import (
	"context"

	"github.com/iii-hq/iii/sdk/packages/go/iii"
)

func create(ctx context.Context, p In) (Out, error) { return Out{}, nil }

func generic[T any](ctx context.Context, p T) (Out, error) { return Out{}, nil }

var alias = create

var literal = func(ctx context.Context, p In) (Out, error) { return Out{}, nil }

var _ = iii.Fn(create)
var _ = iii.Fn(alias)
var _ = iii.Fn(literal)
var _ = iii.Fn(generic[In])
var _ = iii.Fn(elsewhere)
"#;

/// The other file of the package `main`.
const GO_OTHER_FILE: &str = "package main\n\nfunc elsewhere(ctx context.Context, p In) (Out, error) { return Out{}, nil }\n";

/// Go names the handler by its function: a variable holds a function of
/// another name (`alias` is `create` at run time), or a function literal, so
/// only the name of a function declaration infers the id.
#[test]
fn go_names_of_function_declarations() {
    let folder = worker(
        "go-names",
        &[("main.go", GO_NAMES), ("other.go", GO_OTHER_FILE)],
    );
    let found = scan_worker(&folder, None, Some("w")).expect("the scan");
    assert_eq!(ids(&found), ["w::create", "w::elsewhere"]);
}

const TYPESCRIPT_BLOCKS: &str = r#"import { fn } from 'iii-sdk'
switch (0) {
  case 0:
    const cased = async (p) => p
  case 1:
    fn(cased)
}
function early() {
  var late = async function first(p) { return p }
  if (true) {
    fn(late)
    var late = async (p) => p
  }
}
function single() {
  if (true) {
    var inBlock = async (p) => p
    fn(inBlock)
  }
}
function declared() {
  function decl(p) { return p }
  if (true) { var decl = async function replaced(p) { return p } }
  fn(decl)
}
function switched() {
  var sw = async function outer(p) { return p }
  switch (0) {
    case 0:
      fn(sw)
      var sw = async (p) => p
  }
}
"#;

/// A `const` in a case of a switch is seen by the next cases. A `var` in a
/// block belongs to the function: another `var` of the name there can hold
/// the value at the call.
#[test]
fn typescript_switch_cases_and_var_in_blocks() {
    let folder = worker("typescript-blocks", &[("worker.ts", TYPESCRIPT_BLOCKS)]);
    let found = scan_worker(&folder, None, Some("w")).expect("the scan");
    assert_eq!(ids(&found), ["w::cased", "w::inBlock"]);
}

const TYPESCRIPT_METHODS: &str = r#"import { fn } from 'iii-sdk'
fn(async function a(p) { return p }, { function_id: 'w::first', get 'function_id'() { return 'w::second' } })
fn(async function b(p) { return p }, { function_id: 'w::one', [key]() { return 'w::two' } })
fn(async function c(p) { return p }, { function_id: 'w::three', 'function_id': 'w::four' })
fn(async function d(p) { return p }, { function_id: 'w::kept', get other() { return 1 } })
fn(async function e(p) { return p }, { function_id: 'w::five', 'function\u005fid': 'w::six' })
fn(async function f(p) { return p }, { function_id: 'w::seven', function\u005fid: 'w::eight' })
fn(async function g(p) { return p }, { function_id: 'w::nine', function\u005fid })
"#;

/// A method or an accessor with a quoted or computed name, or a key with an
/// escape, can set `function_id`: the id is not known. A quoted key is the key.
#[test]
fn quoted_and_computed_names_in_the_options() {
    let folder = worker("typescript-methods", &[("worker.ts", TYPESCRIPT_METHODS)]);
    let found = scan_worker(&folder, None, Some("w")).expect("the scan");
    assert_eq!(ids(&found), ["w::four", "w::kept"]);
}

const RUST_ROOTED: &str = r#"use std as iii_sdk;

#[::iii_sdk::function]
fn rooted(p: In) -> Out { p }

#[iii_sdk::function]
fn aliased(p: In) -> Out { p }
"#;

/// `::iii_sdk` is the crate, whatever a `use` names `iii_sdk`.
#[test]
fn rust_rooted_path() {
    let folder = worker("rust-rooted", &[("src/main.rs", RUST_ROOTED)]);
    let found = scan_worker(&folder, None, Some("w")).expect("the scan");
    assert_eq!(ids(&found), ["w::rooted"]);
}

const TYPESCRIPT_STATIC: &str = r#"import { fn } from 'iii-sdk'
var create = async function wrong(p) { return p }
class Boot {
  static {
    var create = async (p) => p
    fn(create)
  }
}
class Deep {
  static {
    if (true) { var deep = async (p) => p }
    fn(deep)
  }
}
"#;

/// A class static block owns its `var`s, as a function does.
#[test]
fn typescript_static_block_owns_its_var() {
    let folder = worker("typescript-static", &[("worker.ts", TYPESCRIPT_STATIC)]);
    let found = scan_worker(&folder, None, Some("w")).expect("the scan");
    assert_eq!(ids(&found), ["w::create", "w::deep"]);
}

const RUST_ROOTED_USE: &str = r#"use ::iii_sdk::function;

#[function]
fn create(p: In) -> Out { p }

mod globbed {
    use ::iii_sdk::*;

    #[function]
    fn from_glob(p: In) -> Out { p }
}
"#;

/// `use ::iii_sdk::function` and `use ::iii_sdk::*` import the crate.
#[test]
fn rust_rooted_use() {
    let folder = worker("rust-rooted-use", &[("src/main.rs", RUST_ROOTED_USE)]);
    let found = scan_worker(&folder, None, Some("w")).expect("the scan");
    assert_eq!(ids(&found), ["w::create", "w::from_glob"]);
}
