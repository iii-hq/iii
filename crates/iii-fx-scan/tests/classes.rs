// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! Code that runs with no call by its name: a constructor, the methods that a statement calls, the
//! code of a decorator, and the function in a `var` of Go.

use iii_fx_scan::{Scan, scan};

const PACKAGE: &str = r#"{ "name": "w", "dependencies": { "iii-sdk": "1", "kit": "1" } }"#;

/// The program `files`: (name, code). The first one registers `w::f`.
fn scan_of(files: &[(&str, String)]) -> Scan {
    let folder = tempfile::tempdir().expect("a folder");
    std::fs::write(folder.path().join("package.json"), PACKAGE).expect("write");
    for (name, code) in files {
        let path = folder.path().join(name);
        std::fs::create_dir_all(path.parent().expect("a folder")).expect("mkdir");
        std::fs::write(path, code).expect("write");
    }
    scan(folder.path(), None).expect("the scan")
}

/// The texts of `wanted` whose line is in the code of `w::f`, of all files.
fn found<'t>(files: &[(&str, String)], wanted: &[&'t str]) -> Vec<&'t str> {
    let scan = scan_of(files);
    let spans = &scan.functions["w::f"];
    let is_in = |text: &&&str| {
        files.iter().any(|(name, code)| {
            let lines = code.lines().enumerate();
            let mut lines = lines.filter(|(_, line)| line.contains(**text));
            lines.any(|(at, _)| {
                let holds = |(file, first, last): &(String, usize, usize)| {
                    file == name && (*first..=*last).contains(&(at + 1))
                };
                spans.iter().any(holds)
            })
        })
    };
    wanted.iter().filter(is_in).copied().collect()
}

/// `w::f` can run `in gone` of each program, and not `in kept`.
fn check(file: &str, head: &str, programs: &[(&str, &str)]) {
    check_files(
        file,
        head,
        &programs
            .iter()
            .map(|(name, code)| (*name, *code, &[][..]))
            .collect::<Vec<_>>(),
    );
}

type Files<'t> = &'t [(&'t str, &'t str)];

fn check_files(file: &str, head: &str, programs: &[(&str, &str, Files)]) {
    let mut wrong = Vec::new();
    for (name, code, others) in programs {
        let mut files = vec![(file, format!("{head}{code}"))];
        files.extend(others.iter().map(|(name, code)| (*name, code.to_string())));
        let found = found(&files, &["in gone", "in kept"]);
        let codes = (others.iter().map(|(_, code)| code)).chain([code]);
        let is_honest = !codes.into_iter().any(|code| code.contains("gone"));
        if found != if is_honest { vec![] } else { vec!["in gone"] } {
            wrong.push(format!("{name}: {found:?}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

const JAVASCRIPT: &str = "
import { registerWorker } from 'iii-sdk'
const iii = registerWorker('x')
iii.registerFunction('w::f', f)
function gone() {
  return 'in gone'
}
function kept() {
  return 'in kept'
}
";

/// The object can have the code that a library calls, and the scan does not find it.
#[test]
fn a_new_object_is_no_handler() {
    let code = "
import { registerWorker } from 'iii-sdk'
import { handler } from 'kit'
class Store {
  constructor() {
    this.n = 1
  }
  run() {
    return 2
  }
}
const iii = registerWorker('x')
iii.registerFunction('w::f', handler(new Store()))
";
    let scan = scan_of(&[("a.ts", code.to_string())]);
    let of = |unread: &iii_fx_scan::Unread| unread.id.as_deref() == Some("w::f");
    assert!(scan.unread.iter().any(of), "{:?}", scan.unread);
}

const TYPESCRIPT: &str = "
import { registerWorker } from 'iii-sdk'
const iii = registerWorker('x')
iii.registerFunction('w::f', f)
";

#[test]
fn a_new_object_of_javascript_runs_the_constructor() {
    check(
        "a.ts",
        JAVASCRIPT,
        &[
            (
                "the constructor",
                "
class Store {
  constructor(all) {
    if (all) gone()
  }
  rows() {
    kept()
  }
}
async function f(x) {
  return new Store(x.all)
}
",
            ),
            (
                "the constructor of the base",
                "
class Base {
  constructor() {
    gone()
  }
}
class Middle extends Base {}
class Store extends Middle {
  n = 1
}
async function f() {
  const store = new Store()
  return store.n
}
",
            ),
            (
                "super",
                "
class Base {
  constructor() {
    gone()
  }
}
class Store extends Base {
  constructor() {
    super()
  }
}
async function f() {
  return new Store()
}
",
            ),
            (
                "the value of a field",
                "
class Store {
  static all = kept()
  n = gone()
  rows = () => kept()
}
async function f() {
  return new Store()
}
",
            ),
            (
                "a function in the value of a field",
                "
class Store {
  run = { save: gone }
}
async function f(x) {
  return new Store().run[x.kind]()
}
",
            ),
            (
                "the default of a parameter",
                "
class Store {
  constructor(n = gone()) {
    this.n = n
  }
}
async function f() {
  return new Store()
}
",
            ),
            (
                "a method of the class makes it",
                "
class Store {
  constructor() {
    gone()
  }
  static make() {
    return new Store()
  }
}
async function f() {
  return Store.make()
}
",
            ),
            (
                "new this()",
                "
class Base {
  static make() {
    return new this()
  }
}
class Store extends Base {
  constructor() {
    super()
    gone()
  }
}
async function f() {
  return Store.make()
}
",
            ),
            (
                "a static method of a class of the language",
                "
class Rows extends Array {
  constructor(...all) {
    super(...all)
    gone()
  }
}
async function f(x) {
  return Rows.from(x)
}
",
            ),
            (
                "a value",
                "
class Store {
  constructor() {
    gone()
  }
}
function make(Kind) {
  return new Kind()
}
async function f() {
  return make(Store)
}
",
            ),
            (
                "one of two classes",
                "
class Memory {}
class Store {
  constructor() {
    gone()
  }
}
async function f(x) {
  const Kind = x.all ? Store : Memory
  return new Kind()
}
",
            ),
            (
                "another name",
                "
const Kept = class Store {
  constructor() {
    gone()
  }
}
const Other = Kept
async function f() {
  return new Other()
}
",
            ),
            (
                "a name with two classes",
                "
let Store = class {
  save() {}
}
class Other {
  constructor() {
    gone()
  }
}
if (process.env.OTHER) Store = Other
async function f(x) {
  return new Store()
}
",
            ),
            (
                "an iterator by its name",
                "
class Store {
  *[Symbol.iterator]() {
    gone()
  }
  *[Symbol.asyncIterator]() {
    kept()
  }
}
const store = new Store()
async function f(x) {
  return store[Symbol.iterator]().next()
}
",
            ),
            (
                "a table of classes",
                "
class Memory {}
class Store {
  constructor() {
    gone()
  }
}
class Other {
  constructor() {
    kept()
  }
}
const kinds = { memory: Memory, store: Store }
const other = new Other()
async function f(x) {
  return new kinds[x.kind]()
}
",
            ),
            (
                "a field of a table of classes",
                "
class Store {
  constructor() {
    gone()
  }
}
const kinds = { pg: Store }
async function f(x) {
  return new kinds.pg()
}
",
            ),
            (
                "a class that a call gives",
                "
class Store {
  constructor() {
    gone()
  }
}
const pick = () => Store
async function f(x) {
  return new (pick())()
}
",
            ),
            (
                "a class that a closure has",
                "
class Store {
  constructor() {
    gone()
  }
}
const maker = (Kind) => () => new Kind()
const make = maker(Store)
async function f(x) {
  return make()
}
",
            ),
            (
                "a class that a function gives",
                "
const mixed = (Base) => class extends Base {
  constructor() {
    super()
    gone()
  }
}
class Plain {}
class Store extends mixed(Plain) {}
async function f() {
  return new Store()
}
",
            ),
            (
                "an iterator",
                "
class Rows {
  *[Symbol.iterator]() {
    gone()
  }
}
const rows = new Rows()
async function f() {
  for (const row of rows) return row
}
",
            ),
            (
                "an error",
                "
class Failed extends Error {
  constructor(text) {
    super(text)
    gone()
  }
}
async function f(x) {
  if (x.all) throw new Failed('no')
}
",
            ),
            (
                "it makes no object",
                "
class Store {
  constructor() {
    kept()
  }
  static size = 3
  static rows() {
    return 1
  }
}
async function f(x: Store) {
  if (x instanceof Store) return Store.size
  return Store.rows()
}
",
            ),
            (
                "an object of the start",
                "
class Store {
  constructor() {
    kept()
  }
  rows() {
    return 1
  }
}
const store = new Store()
async function f() {
  return store.rows()
}
",
            ),
            (
                "a class of a library with the same name",
                "
import { Hub } from 'kit'
async function f() {
  return new Hub()
}
class Own {
  Hub = class Hub {
    constructor() {
      kept()
    }
  }
}
",
            ),
        ],
    );
}

#[test]
fn a_class_of_another_file_of_javascript() {
    let store = "
export class Store {
  constructor() {
    this.n = 'in gone'
  }
}
export class Other {
  constructor() {
    this.n = 'in kept'
  }
}
";
    let default = "
export default class {
  constructor() {
    this.n = 'in gone'
  }
}
";
    let kept_store = store.replace("in gone", "in kept");
    let kept_store = kept_store.as_str();
    let other = kept_store.replace("Store", "Other");
    let two = format!("{store}{other}");
    let two = two.as_str();
    let workspace = "minimumReleaseAgeExclude:\n  - iii-sdk@0.27.0\n  - kit@1\n";
    let common = "
class Store {
  constructor() {
    this.n = 'in gone'
  }
}
module.exports = Store
";
    check_files(
        "a.ts",
        TYPESCRIPT,
        &[
            (
                "its name",
                "import { Store } from './store'
async function f() {
  return new Store()
}
",
                &[("store.ts", store)],
            ),
            (
                "another name",
                "import { Store as Kept } from './store'
async function f() {
  return new Kept()
}
",
                &[("store.ts", store)],
            ),
            (
                "the module",
                "import * as all from './store'
async function f() {
  return new all.Store()
}
",
                &[("store.ts", store)],
            ),
            (
                "an export of another file",
                "import { Kept } from './index'
async function f() {
  return new Kept()
}
",
                &[
                    ("index.ts", "export { Store as Kept } from './store'\n"),
                    ("store.ts", store),
                ],
            ),
            (
                "the default",
                "import Kept from './store'
async function f() {
  return new Kept()
}
",
                &[("store.ts", default)],
            ),
            (
                "the base of another file",
                "import { Store } from './store'
class Own extends Store {}
async function f() {
  return new Own()
}
",
                &[("store.ts", store)],
            ),
            (
                "require()",
                "const Kept = require('./store')
async function f() {
  return new Kept()
}
",
                &[("store.js", common)],
            ),
            (
                "a name of require()",
                "const { Store } = require('./store')
async function f() {
  return new Store()
}
",
                &[(
                    "store.js",
                    "class Store {
  constructor() {
    this.n = 'in gone'
  }
}
module.exports = { Store }
",
                )],
            ),
            (
                "a class of a library, and own ones with a name",
                "import { Refused } from 'iii-sdk'
import { Store } from './store'
import kit from 'kit'
const { Pool } = kit
export const stores = { file: Store }
async function f(x) {
  if (x) throw new Refused(x)
  if (x instanceof Store) return new Pool(x)
  return new kit.Client()
}
",
                &[("store.ts", kept_store), ("pnpm-workspace.yaml", workspace)],
            ),
            (
                "a class of a table",
                "import { Store } from './store'
const stores = { file: Store }
async function f(x) {
  return new stores[x]()
}
",
                &[("store.ts", store), ("pnpm-workspace.yaml", workspace)],
            ),
            (
                "a class of a parameter, and an import with no other use",
                "import { Store, Other } from './store'
async function f(x) {
  return make(Store)
}
function make(Kind) {
  return new Kind()
}
",
                &[("store.ts", two)],
            ),
            (
                "import()",
                "async function f() {
  const { Store } = await import('./store')
  return new Store()
}
",
                &[("store.ts", store)],
            ),
        ],
    );
}

#[test]
fn a_decorator_of_typescript_runs_with_the_function_under_it() {
    check(
        "a.ts",
        JAVASCRIPT,
        &[
            (
                "it gives the function",
                "
function audit(target, name, all) {
  const save = all.value
  all.value = function (...given) {
    gone()
    return save.apply(this, given)
  }
}
class Store {
  @audit
  save() {
    return 1
  }
}
const store = new Store()
async function f() {
  return store.save()
}
",
            ),
            (
                "with an argument",
                "
function audit(name) {
  return (save) => {
    return function (...given) {
      gone()
      return save.apply(this, given)
    }
  }
}
class Store {
  @audit('x')
  save() {
    return 1
  }
  @audit('y') rows() {}
}
const store = new Store()
async function f() {
  return store.save()
}
",
            ),
            (
                "of the descriptor",
                "
function logged(save) {
  return function (...given) {
    gone()
    return save.apply(this, given)
  }
}
function audit(target, name, descriptor) {
  const text = 'in kept'
  const save = descriptor.value
  descriptor.value = logged(save)
  return descriptor
}
class Store {
  @audit
  save() {
    return 1
  }
}
const store = new Store()
async function f() {
  return store.save()
}
",
            ),
            (
                "of a key of the class",
                "
function logged(save) {
  return function (...given) {
    gone()
    return save.apply(this, given)
  }
}
function audit(target, name) {
  const text = 'in kept'
  target[name] = logged(target[name])
}
class Store {
  @audit
  save() {
    return 1
  }
}
const store = new Store()
async function f() {
  return store.save()
}
",
            ),
            (
                "of a parameter with a new value",
                "
function logged(save) {
  return function (...given) {
    gone()
    return save.apply(this, given)
  }
}
function audit(save, context) {
  const text = 'in kept'
  save = logged(save)
  return save
}
class Store {
  @audit
  save() {
    return 1
  }
}
const store = new Store()
async function f() {
  return store.save()
}
",
            ),
            (
                "of a library",
                "
import { audit } from 'kit'
class Store {
  @audit
  save() {
    return 1
  }
  audit() {
    kept()
  }
}
const store = new Store()
async function f() {
  return store.save()
}
",
            ),
        ],
    );
}

const PYTHON: &str = "
import asyncio
import contextlib
import functools
from dataclasses import dataclass, field
from iii import register_worker

worker = register_worker()


def gone():
    return 'in gone'


def kept():
    return 'in kept'

";

/// A name in a decorator that has more than one value: all of the decorator counts.
#[test]
fn a_decorator_of_typescript_with_a_second_value() {
    check(
        "a.ts",
        JAVASCRIPT,
        &[
            (
                "in a branch",
                "
const DEBUG = true
function logged(save) {
  return function (...given) {
    gone()
    return save.apply(this, given)
  }
}
function plain(save) {
  return save
}
function audit(save) {
  let run = save
  if (DEBUG) run = logged(save)
  return run
}
class Store {
  @audit
  save() {
    return 1
  }
}
const store = new Store()
async function f() {
  return store.save()
}
",
            ),
            (
                "in one of two branches",
                "
const DEBUG = true
function logged(save) {
  return function (...given) {
    gone()
    return save.apply(this, given)
  }
}
function plain(save) {
  return save
}
function audit(save) {
  let run
  if (DEBUG) {
    run = plain(save)
  } else {
    run = logged(save)
  }
  return run
}
class Store {
  @audit
  save() {
    return 1
  }
}
const store = new Store()
async function f() {
  return store.save()
}
",
            ),
            (
                "one after the other",
                "
const DEBUG = true
function logged(save) {
  return function (...given) {
    gone()
    return save.apply(this, given)
  }
}
function plain(save) {
  return save
}
function audit(save) {
  let run = plain(save)
  run = logged(run)
  return run
}
class Store {
  @audit
  save() {
    return 1
  }
}
const store = new Store()
async function f() {
  return store.save()
}
",
            ),
            (
                "when it has none",
                "
const DEBUG = true
function logged(save) {
  return function (...given) {
    gone()
    return save.apply(this, given)
  }
}
function plain(save) {
  return save
}
function audit(save) {
  let run
  run ??= logged(save)
  return run
}
class Store {
  @audit
  save() {
    return 1
  }
}
const store = new Store()
async function f() {
  return store.save()
}
",
            ),
            (
                "when the parameter has one",
                "
const DEBUG = true
function logged(save) {
  return function (...given) {
    gone()
    return save.apply(this, given)
  }
}
function plain(save) {
  return save
}
function audit(save) {
  save &&= logged(save)
  return save
}
class Store {
  @audit
  save() {
    return 1
  }
}
const store = new Store()
async function f() {
  return store.save()
}
",
            ),
            (
                "of a pattern",
                "
const DEBUG = true
function logged(save) {
  return function (...given) {
    gone()
    return save.apply(this, given)
  }
}
function plain(save) {
  return save
}
function audit(save) {
  let run = save
  ;[run] = [logged(save)]
  return run
}
class Store {
  @audit
  save() {
    return 1
  }
}
const store = new Store()
async function f() {
  return store.save()
}
",
            ),
            (
                "in a function in it",
                "
const DEBUG = true
function logged(save) {
  return function (...given) {
    gone()
    return save.apply(this, given)
  }
}
function plain(save) {
  return save
}
function audit(save) {
  let run = save
  const set = () => {
    run = logged(save)
  }
  set()
  return run
}
class Store {
  @audit
  save() {
    return 1
  }
}
const store = new Store()
async function f() {
  return store.save()
}
",
            ),
            (
                "of the function in it",
                "
const DEBUG = true
function logged(save) {
  return function (...given) {
    gone()
    return save.apply(this, given)
  }
}
function plain(save) {
  return save
}
function audit(save) {
  let run = function () {
    return save()
  }
  run = logged(run)
  return run
}
class Store {
  @audit
  save() {
    return 1
  }
}
const store = new Store()
async function f() {
  return store.save()
}
",
            ),
            (
                "of the loop",
                "
const DEBUG = true
function logged(save) {
  return function (...given) {
    gone()
    return save.apply(this, given)
  }
}
function plain(save) {
  return save
}
function audit(save) {
  let run = save
  for (run of [logged(save)]) {
    plain(run)
  }
  return run
}
class Store {
  @audit
  save() {
    return 1
  }
}
const store = new Store()
async function f() {
  return store.save()
}
",
            ),
            (
                "of the decorator",
                "
const DEBUG = true
function logged(save) {
  return function (...given) {
    gone()
    return save.apply(this, given)
  }
}
function plain(save) {
  return save
}
function first() {
  return plain
}
function second() {
  return logged
}
function audit(name) {
  let use = first()
  if (DEBUG) use = second()
  return use
}
class Store {
  @audit('x')
  save() {
    return 1
  }
}
const store = new Store()
async function f() {
  return store.save()
}
",
            ),
            (
                "of the decorator in it",
                "
const DEBUG = true
function logged(save) {
  return function (...given) {
    gone()
    return save.apply(this, given)
  }
}
function plain(save) {
  return save
}
function second(of) {
  return logged
}
function audit(name) {
  let use = (save) => save
  if (DEBUG) use = second(use)
  return use
}
class Store {
  @audit('x')
  save() {
    return 1
  }
}
const store = new Store()
async function f() {
  return store.save()
}
",
            ),
            (
                "another name for the descriptor",
                "
const DEBUG = true
function logged(save) {
  return function (...given) {
    gone()
    return save.apply(this, given)
  }
}
function plain(save) {
  return save
}
function audit(target, name, descriptor) {
  const other = descriptor
  other.value = logged(descriptor.value)
  return other
}
class Store {
  @audit
  save() {
    return 1
  }
}
const store = new Store()
async function f() {
  return store.save()
}
",
            ),
            (
                "another name, and no return",
                "
const DEBUG = true
function logged(save) {
  return function (...given) {
    gone()
    return save.apply(this, given)
  }
}
function plain(save) {
  return save
}
function audit(target, name, descriptor) {
  const other = descriptor
  other.value = logged(other.value)
}
class Store {
  @audit
  save() {
    return 1
  }
}
const store = new Store()
async function f() {
  return store.save()
}
",
            ),
            (
                "a name of that name",
                "
const DEBUG = true
function logged(save) {
  return function (...given) {
    gone()
    return save.apply(this, given)
  }
}
function plain(save) {
  return save
}
function audit(save) {
  let run = save
  if (DEBUG) run = logged(save)
  const out = run
  return out
}
class Store {
  @audit
  save() {
    return 1
  }
}
const store = new Store()
async function f() {
  return store.save()
}
",
            ),
            (
                "a member that has one",
                "
const DEBUG = true
function logged(save) {
  return function (...given) {
    gone()
    return save.apply(this, given)
  }
}
function plain(save) {
  return save
}
function audit(target, name, descriptor) {
  descriptor.value &&= logged(descriptor.value)
  return descriptor
}
class Store {
  @audit
  save() {
    return 1
  }
}
const store = new Store()
async function f() {
  return store.save()
}
",
            ),
            (
                "with another name than the method",
                "
const DEBUG = true
function logged(save) {
  return function (...given) {
    gone()
    return save.apply(this, given)
  }
}
function plain(save) {
  return save
}
function audit(method) {
  let run = method
  if (DEBUG) run = logged(method)
  return run
}
class Store {
  @audit
  save() {
    return 1
  }
}
const store = new Store()
async function f() {
  return store.save()
}
",
            ),
            (
                "of a function in it that it calls",
                "
const DEBUG = true
function logged(save) {
  return function (...given) {
    gone()
    return save.apply(this, given)
  }
}
function plain(save) {
  return save
}
function second(of) {
  return logged
}
function audit(save) {
  let use = (save) => save
  if (DEBUG) use = second(use)
  return use(save)
}
class Store {
  @audit
  save() {
    return 1
  }
}
const store = new Store()
async function f() {
  return store.save()
}
",
            ),
            (
                "of the function around",
                "
const DEBUG = true
function logged(save) {
  return function (...given) {
    gone()
    return save.apply(this, given)
  }
}
function plain(save) {
  return save
}
function second() {
  return logged
}
function audit(name) {
  let use = plain
  if (name) use = second()
  return (save) => use(save)
}
class Store {
  @audit('x')
  save() {
    return 1
  }
}
const store = new Store()
async function f() {
  return store.save()
}
",
            ),
            (
                "of the function that it calls",
                "
const DEBUG = true
function logged(save) {
  return function (...given) {
    gone()
    return save.apply(this, given)
  }
}
function plain(save) {
  return save
}
function audit(save) {
  let use = plain
  if (DEBUG) use = logged
  return use(save)
}
class Store {
  @audit
  save() {
    return 1
  }
}
const store = new Store()
async function f() {
  return store.save()
}
",
            ),
            (
                "of the function that it calls, from a call",
                "
const DEBUG = true
function logged(save) {
  return function (...given) {
    gone()
    return save.apply(this, given)
  }
}
function plain(save) {
  return save
}
function second() {
  return logged
}
function audit(save) {
  let use = plain
  if (DEBUG) use = second()
  return use(save)
}
class Store {
  @audit
  save() {
    return 1
  }
}
const store = new Store()
async function f() {
  return store.save()
}
",
            ),
            (
                "a name for the function in it",
                "
const DEBUG = true
function logged(save) {
  return function (...given) {
    return save.apply(this, given)
  }
}
function plain(save) {
  return save
}
function audit(save) {
  const text = 'in kept'
  const run = (...given) => save(...given)
  run.count = 1
  return run
}
class Store {
  @audit
  save() {
    return 1
  }
}
const store = new Store()
async function f() {
  return store.save()
}
",
            ),
            (
                "a name with one value",
                "
const DEBUG = true
function logged(save) {
  return function (...given) {
    return save.apply(this, given)
  }
}
function plain(save) {
  return save
}
function audit(save) {
  const text = 'in kept'
  const run = plain(save)
  return run
}
class Store {
  @audit
  save() {
    return 1
  }
}
const store = new Store()
async function f() {
  return store.save()
}
",
            ),
        ],
    );
}

/// The class `Store` with `save` under `@audit` or `@route(routes)`, and that decorator.
fn audited(audit: &str) -> String {
    let used = match audit.contains("function route(") {
        true => "route(routes)",
        false => "audit",
    };
    format!(
        "
function logged(save) {{
  return function (...given) {{
    gone()
    return save.apply(this, given)
  }}
}}
{audit}
class Store {{
  @{used}
  save() {{
    return 1
  }}
}}
const store = new Store()
async function f() {{
  return store.save()
}}
"
    )
}

/// A decorator writes the descriptor by another name than the one of its parameter.
#[test]
fn a_decorator_of_typescript_that_writes_by_another_name() {
    let mut wrong = Vec::new();
    for audit in [
        "function audit(target, key, descriptor) {\n  let other = descriptor\n  other = descriptor\n  other.value = logged(other.value)\n}",
        "function audit(...args) {\n  const [target, key, descriptor] = args\n  descriptor.value = logged(descriptor.value)\n}",
        "function audit(...args) {\n  args[2].value = logged(args[2].value)\n}",
        "function audit() {\n  arguments[2].value = logged(arguments[2].value)\n}",
        "function audit(target, key, { descriptor }) {\n  descriptor.get = logged(descriptor.get)\n}",
        "function audit(...args) {\n  args[0][args[1]] = logged(args[0][args[1]])\n}",
        "let last\nfunction audit(target, key, descriptor) {\n  last = descriptor\n  last.value = logged(last.value)\n}",
        "function audit(target, key, descriptor) {\n  let other\n  other = descriptor\n  other.value = logged(other.value)\n}",
        "function audit(context) {\n  const { descriptor } = context\n  descriptor.value = logged(descriptor.value)\n}",
        "function audit(target, key, descriptor) {\n  descriptor.value! = logged(descriptor.value)\n}",
        "function audit(target, key) {\n  (target[key] as any) = logged(target[key])\n}",
        "function audit(target, key, descriptor?: any) {\n  descriptor!.value = logged(descriptor!.value)\n}",
        "function audit(target, key, descriptor) {\n  (descriptor as any).value = logged(descriptor.value)\n}",
    ] {
        let code = format!("{JAVASCRIPT}{}", audited(audit));
        if found(&[("a.ts", code)], &["gone()"]).is_empty() {
            wrong.push(audit);
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Another write of a decorator gives no code to the function under it.
#[test]
fn a_decorator_of_typescript_that_writes_something_else() {
    let mut wrong = Vec::new();
    for audit in [
        "function audit(...args) {\n  const text = 'body'\n  args[2].enumerable = true\n}",
        "function audit(target, key, descriptor) {\n  const text = 'body'\n  let other = descriptor\n  other = descriptor\n  other.enumerable = false\n}",
        "const names = {}\nfunction audit(target, key, descriptor) {\n  const text = 'body'\n  names[key] = logged(kept)\n}",
        "const routes = {}\nfunction route(routes) {\n  return (target, key, descriptor) => {\n    const text = 'body'\n    routes[key] = logged(target)\n  }\n}",
        "class Registry { static items = {} }\nfunction audit(target, key, descriptor) {\n  const text = 'body'\n  Registry.items[key] = logged(target)\n}",
        "const { routes } = kept\nfunction audit(target, key, descriptor) {\n  const text = 'body'\n  routes[key] = logged(target)\n}",
        "let routes = {}\nif (kept) routes = kept\nfunction audit(target, key, descriptor) {\n  const text = 'body'\n  routes[key] = logged(target)\n}",
        "const cache = { value: null }\nfunction audit(...args) {\n  const text = 'body'\n  const [, key] = args\n  cache.value = key\n}",
    ] {
        let code = format!("{JAVASCRIPT}{}", audited(audit));
        let found = found(&[("a.ts", code)], &["gone()", "'body'"]);
        if !found.is_empty() {
            wrong.push((audit, found));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// A decorator of Python that writes the function into a registry, and one that gives what it wrote.
#[test]
fn a_decorator_of_python_that_keeps_the_function() {
    let mut wrong = Vec::new();
    for (runs, audit, used) in [
        (
            false,
            "def tool(registry):\n    def deco(call):\n        registry[call.__name__] = logged(call)\n        return call\n    return deco",
            "tool({})",
        ),
        (
            false,
            "def audit(call):\n    audit.registry[call.__name__] = logged(call)\n    return call\n\n\naudit.registry = {}",
            "audit",
        ),
        (
            false,
            "class Registry:\n    items = {}\n\n\ndef audit(call):\n    Registry.items[call.__name__] = logged(call)\n    return call",
            "audit",
        ),
        (
            false,
            "class Registry:\n    def tool(self, call):\n        self.tools[call.__name__] = logged(call)\n        return call\n\n\nregistry = Registry()",
            "registry.tool",
        ),
        (
            false,
            "class Registry:\n    @classmethod\n    def tool(cls, call):\n        cls.last = logged(call)\n        return call",
            "Registry.tool",
        ),
        (
            false,
            "class Registry:\n    if True:\n        def tool(self, call):\n            self.tools[call.__name__] = logged(call)\n            return call\n\n\nregistry = Registry()",
            "registry.tool",
        ),
        (
            false,
            "TOOLS = {}\n\n\ndef audit(call):\n    global TOOLS\n    TOOLS[call.__name__] = logged(call)\n    return call",
            "audit",
        ),
        (
            false,
            "def tool(registry):\n    def deco(call):\n        nonlocal registry\n        registry[call.__name__] = logged(call)\n        return call\n    return deco",
            "tool({})",
        ),
        (
            true,
            "LAST = None\n\n\ndef audit(call):\n    global LAST\n    LAST = logged(call)\n    return LAST",
            "audit",
        ),
        (
            true,
            "class Registry:\n    def tool(self, call):\n        self.last = logged(call)\n        return self.last\n\n\nregistry = Registry()",
            "registry.tool",
        ),
    ] {
        let code = format!(
            "{PYTHON}
def logged(save):
    gone()
    return save


{audit}


@{used}
async def f():
    return 1


worker.register_function('w::f', f)
"
        );
        if found(&[("a.py", code)], &["  gone()"]).is_empty() == runs {
            wrong.push(audit);
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

#[test]
fn a_new_object_of_python_runs_its_methods() {
    let methods = |name: &str, code: &str, of: &str| {
        (
            name.to_string(),
            format!(
                "
class Store:
{of}

    def rows(self):
        kept()


async def f(x):
{code}


worker.register_function('w::f', f)
"
            ),
        )
    };
    let mut programs = vec![
        methods(
            "__init__",
            "    return Store()",
            "    def __init__(self):\n        gone()",
        ),
        methods(
            "a private method of the class",
            "    return Store.make()",
            "    @classmethod\n    def make(cls):\n        return Store.__drop()\n    @staticmethod\n    def __drop():\n        gone()",
        ),
        methods(
            "the name with the class",
            "    return Store.__drop()",
            "    @staticmethod\n    def __drop():\n        gone()",
        ),
        methods(
            "__del__",
            "    return str(Store())",
            "    def __del__(self):\n        gone()",
        ),
        methods(
            "__new__",
            "    return Store()",
            "    def __new__(cls):\n        gone()\n        return object.__new__(cls)",
        ),
        methods(
            "__post_init__",
            "    return Store()",
            "    def __post_init__(self):\n        gone()",
        ),
        methods(
            "with",
            "    with Store() as store:\n        return store",
            "    def __enter__(self):\n        return self\n\n    def __exit__(self, *_):\n        gone()",
        ),
        methods(
            "async with",
            "    async with Store():\n        pass",
            "    async def __aenter__(self):\n        gone()\n\n    async def __aexit__(self, *_):\n        pass",
        ),
        methods(
            "for",
            "    for row in Store():\n        return row",
            "    def __iter__(self):\n        gone()\n        yield 1",
        ),
        methods(
            "an entry",
            "    return Store()[x]",
            "    def __getitem__(self, key):\n        gone()",
        ),
        methods(
            "a call of the object",
            "    return Store()(x)",
            "    def __call__(self, x):\n        gone()",
        ),
        methods(
            "a validator",
            "    return Store(n=x)",
            "    @field_validator('n')\n    @classmethod\n    def check(cls, n):\n        gone()",
        ),
        methods(
            "a method of a library makes it",
            "    return Store.model_validate(x)",
            "    @kit.model_validator(mode='after')\n    def check(self):\n        gone()",
        ),
        methods(
            "cls()",
            "    return Store.make()",
            "    def __init__(self):\n        gone()\n\n    @classmethod\n    def make(cls):\n        return cls()",
        ),
        methods(
            "type(self)()",
            "    return x.again()",
            "    def __init__(self):\n        gone()\n\n    def again(self):\n        return type(self)()",
        ),
        methods(
            "raise",
            "    raise Store",
            "    def __init__(self):\n        gone()",
        ),
        methods(
            "the default of a field",
            "    return Store()",
            "    rows: list = field(default_factory=gone)",
        ),
        methods(
            "a lambda in the default of a field",
            "    return Store()",
            "    rows: list = field(\n        default_factory=lambda: 'in gone',\n    )",
        ),
        methods(
            "a value",
            "    return [make() for make in (dict, Store)]",
            "    def __init__(self):\n        gone()",
        ),
        // Each one makes no object.
        methods(
            "a type",
            "    y: Store = x\n    return isinstance(y, Store) or type(y) is Store",
            "    def __init__(self):\n        kept()",
        ),
        methods(
            "except",
            "    try:\n        return 1\n    except (KeyError, Store):\n        return Store.name",
            "    name = 'x'\n\n    def __init__(self):\n        kept()",
        ),
        methods(
            "a static method",
            "    return Store.name(x)",
            "    @staticmethod\n    def name(x):\n        return 1\n\n    def __init__(self):\n        kept()",
        ),
    ];
    let more = [
        (
            "the base",
            "
class Base:
    def __init__(self):
        gone()


class Other:
    def __init__(self):
        kept()


class Store(Base):
    def __init__(self):
        super().__init__()


async def f(x):
    return Store()
",
        ),
        (
            "the base with no code",
            "
class Base:
    def __init__(self):
        gone()


class Store(Base):
    pass


async def f(x):
    return Store()
",
        ),
        (
            "cls() of a class that extends it",
            "
class Base:
    @classmethod
    def make(cls):
        return cls()


class Store(Base):
    def __init__(self):
        gone()


async def f(x):
    return Store.make()
",
        ),
        (
            "with an object of the start",
            "
class Store:
    def __enter__(self):
        gone()

    def __exit__(self, *_):
        pass


class Hub:
    def __init__(self):
        kept()
        self.store = Store()


hub = Hub()


async def f(x):
    with hub.store:
        return 1
",
        ),
        (
            "a call of an object of the start",
            "
class Limit:
    def __init__(self):
        kept()

    def __call__(self, x):
        gone()


limit = Limit()


async def f(x):
    return limit(x)
",
        ),
        (
            "with an object of a library",
            "
class Store:
    def __enter__(self):
        kept()

    def __exit__(self, *_):
        pass


lock = asyncio.Lock()


async def f(x):
    with contextlib.suppress(KeyError), open(x) as file:
        return file
    with lock:
        return 1
",
        ),
    ];
    for (name, code) in more {
        let register = "\n\nworker.register_function('w::f', f)\n";
        programs.push((name.to_string(), format!("{code}{register}")));
    }
    let programs: Vec<(&str, &str)> = (programs.iter())
        .map(|(name, code)| (name.as_str(), code.as_str()))
        .collect();
    check("a.py", PYTHON, &programs);
}

/// A method with `__` that no new object runs: the code has its name.
#[test]
fn a_method_of_the_base_runs_by_its_name() {
    let of = |method: &str, call: &str| {
        format!(
            "
class Base:
    def {method}(self, *all):
        gone()
class Store(Base):
    def __init__(self, x):
        self.x = x
    def {method}(self, *all):
        {call}
    def reset(self):
        {call}
async def f(x):
    x.reset()

worker.register_function('w::f', f)
"
        )
    };
    let programs: Vec<(String, String)> = [
        ("__setitem__", "super().__setitem__(*all)"),
        ("__setitem__", "super(Store, self).__setitem__(*all)"),
        ("__setitem__", "Base.__setitem__(self, *all)"),
        ("__setattr__", "super().__setattr__(*all)"),
        ("__str__", "return super().__str__()"),
        ("__delitem__", "super().__delitem__(*all)"),
        ("__call__", "return super().__call__(*all)"),
        ("__enter__", "return super().__enter__()"),
        ("__init__", "super().__init__()"),
        ("__init__", "Base.__init__(self)"),
    ]
    .iter()
    .map(|(method, call)| {
        (
            call.to_string(),
            of(method, call).replacen(INIT, "", usize::from(*method == "__init__")),
        )
    })
    .collect();
    let programs: Vec<(&str, &str)> = programs
        .iter()
        .map(|(name, code)| (&**name, &**code))
        .collect();
    check("a.py", PYTHON, &programs);
    let of = |code: &str| {
        format!(
            "
class Other:
    def __init__(self, x):
        gone()
class Store:
    def __init__(self, x):
        self.x = x
{code}

worker.register_function('w::f', f)
"
        )
    };
    let programs: Vec<(&str, String)> = [
        (
            "the constructor as a value",
            "async def f(x):\n    await asyncio.to_thread(Other.__init__, x)",
        ),
        (
            "the constructor of the base as a value",
            "class One(Other):\n    def __init__(self, x):\n        functools.partial(super().__init__, x)()\nasync def f(x):\n    return One(x)",
        ),
        (
            "the constructor of a name with two classes",
            "if worker:\n    Store = Other\nasync def f(x):\n    Store.__init__(x, x)",
        ),
        (
            "a name with two classes",
            "if worker:\n    Store = Other\nasync def f(x):\n    return Store(x)",
        ),
        (
            "an object with the name of a class",
            "class One:\n    def __call__(self, x):\n        gone()\nclass store:\n    def __call__(self, x):\n        pass\nstore = One()\nasync def f(x):\n    return store.__call__(x)",
        ),
        (
            "an object in a parameter with the name of a class",
            "class One:\n    def __enter__(self):\n        gone()\none = One()\ndef take(Store):\n    return Store.__enter__()\nasync def f(x):\n    return take(one)",
        ),
        (
            "a class for a module that is not there",
            "try:\n    from fast import Base\nexcept ImportError:\n    class Base:\n        def __init__(self, x):\n            gone()\nasync def f(x):\n    return Base(x)",
        ),
        (
            "a base for a module that is not there",
            "try:\n    from fast import Base\nexcept ImportError:\n    class Base:\n        def __init__(self, x):\n            gone()\nclass One(Base):\n    pass\nasync def f(x):\n    return One(x)",
        ),
        (
            "a class beside an import of all names",
            "from fast import *\nclass One:\n    def __init__(self, x):\n        gone()\nasync def f(x):\n    return One(x)",
        ),
        (
            "a parameter with the name of a class",
            "def make(Store, x):\n    Store.__init__(x, x)\nasync def f(x):\n    return make(Other, x)",
        ),
    ]
    .iter()
    .map(|(name, code)| (*name, of(code)))
    .collect();
    let programs: Vec<(&str, &str)> = programs
        .iter()
        .map(|(name, code)| (*name, &**code))
        .collect();
    check("a.py", PYTHON, &programs);
    // The class with the name is no base.
    check(
        "a.py",
        PYTHON,
        &[(
            "the constructor of another class",
            "
class Store:
    def __init__(self):
        gone()
async def f(x):
    Store.__init__(x)

worker.register_function('w::f', f)
",
        )],
    );
}

const INIT: &str = "    def __init__(self, x):\n        self.x = x\n";

/// The object comes from other code: the statement runs the method of a class of the worker.
#[test]
fn a_statement_on_an_object_of_other_code() {
    let python = "class Store:\n    def __enter__(self):\n        return self\n    def __exit__(self, *all):\n        gone()\n    def __iter__(self):\n        gone()\n    def __await__(self):\n        gone()\nSTORE = Store()\ndef get_store():\n    return STORE\n";
    let rows = [
        (
            "with a call",
            "    with get_store() as s:\n        pass",
            true,
        ),
        (
            "with a name of a call",
            "    store = get_store()\n    with store:\n        pass",
            true,
        ),
        ("with parentheses", "    with (x.lock):\n        pass", true),
        (
            "with two",
            "    with (open(x)), (get_store()):\n        pass",
            true,
        ),
        (
            "for with or",
            "    for row in x.rows or []:\n        pass",
            true,
        ),
        (
            "for with a name of a field",
            "    rows = x.rows\n    for row in rows:\n        pass",
            true,
        ),
        (
            "for with a choice",
            "    for row in x.rows if x else []:\n        pass",
            true,
        ),
        (
            "for with await",
            "    for row in await x.rows():\n        pass",
            true,
        ),
        (
            "enumerate()",
            "    for at, row in enumerate(x.rows):\n        pass",
            true,
        ),
        ("list()", "    return list(get_store())", true),
        ("two names", "    first, last = get_store()", true),
        (
            "yield from",
            "    def each():\n        yield from get_store()\n    return each()",
            true,
        ),
        ("await", "    await x.job", true),
        (
            "for of a list",
            "    for row in [1, 2]:\n        pass",
            false,
        ),
        (
            "for of a local list",
            "    rows = [row for row in (1, 2)]\n    for row in rows:\n        pass",
            false,
        ),
        (
            "for of range()",
            "    for row in range(3):\n        pass",
            false,
        ),
        (
            "for of a list of the module",
            "    for row in ROWS:\n        pass",
            false,
        ),
        (
            "with of a library",
            "    with open(\"x\") as file:\n        pass",
            false,
        ),
        ("two names of a tuple", "    first, last = 1, 2", false),
    ];
    for (name, code, runs) in rows {
        let code = format!(
            "{python}ROWS = [1, 2]\nasync def f(x):\n{code}\n\nworker.register_function('w::f', f)\n"
        );
        check_one("a.py", PYTHON, name, &code, runs);
    }
    let javascript = "class Store {\n  *[Symbol.iterator]() {\n    gone()\n  }\n}\nconst STORE = new Store()\nfunction getStore() {\n  return STORE\n}\nconst ROWS = [1, 2]\n";
    let rows = [
        ("a call", "  for (const row of getStore()) continue", true),
        (
            "a name of a call",
            "  const rows = getStore()\n  for (const row of rows) continue",
            true,
        ),
        ("??", "  for (const row of x.rows ?? []) continue", true),
        (
            "a type",
            "  for (const row of x.rows as number[]) continue",
            true,
        ),
        (
            "a name of a field",
            "  const rows = x.rows\n  return [...rows]",
            true,
        ),
        ("a pattern", "  const [first] = getStore()", true),
        ("a pattern later", "  let first\n  ;[first] = x.rows", true),
        (
            "yield*",
            "  function* each() {\n    yield* x.rows\n  }\n  return each()",
            true,
        ),
        ("Array.from()", "  return Array.from(x.rows)", true),
        ("new Map()", "  return new Map(x.rows)", true),
        ("of a list", "  for (const row of [1, 2]) continue", false),
        (
            "of a local list",
            "  const rows = [1, 2]\n  return [...rows]",
            false,
        ),
        (
            "of a list of the module",
            "  for (const row of ROWS) continue",
            false,
        ),
        (
            "of a text",
            "  const [first] = `${x}`\n  return first",
            false,
        ),
    ];
    for (name, code, runs) in rows {
        let code = format!("{javascript}async function f(x) {{\n{code}\n}}\n");
        check_one("a.ts", TYPESCRIPT, name, &code, runs);
    }
}

/// See [`check`]. With `runs` false, `w::f` does not run `in gone`.
fn check_one(file: &str, head: &str, name: &str, code: &str, runs: bool) {
    let found = found(&[(file, format!("{head}{code}"))], &["gone()"]);
    assert_eq!(!found.is_empty(), runs, "{name}\n{code}");
}

#[test]
fn a_class_of_another_file_of_python() {
    let store = "
class Store:
    def __init__(self):
        self.n = 'in gone'


class Other:
    def __init__(self):
        self.n = 'in kept'
";
    let code = |import: &str, call: &str| {
        format!(
            "from iii import register_worker
{import}

worker = register_worker()


async def f(x):
    return {call}


worker.register_function('w::f', f)
"
        )
    };
    let programs = [
        ("its name", code("from store import Store", "Store()")),
        (
            "another name",
            code("from store import Store as Kept", "Kept()"),
        ),
        ("the module", code("import store", "store.Store()")),
        ("in a function", code("", "__import__('store').Store()")),
        ("all names", code("from store import *", "Store()")),
    ];
    for (name, code) in &programs {
        check_files("a.py", "", &[(name, code, &[("store.py", store)])]);
    }
}

#[test]
fn a_decorator_of_python_runs_with_the_function_under_it() {
    check(
        "a.py",
        PYTHON,
        &[
            (
                "it gives the function",
                "
def audit(call):
    name = 'in kept'

    @functools.wraps(call)
    def run(*given):
        gone()
        return call(*given)

    return run


@audit
def rows():
    return 1


async def f(x):
    return rows()


worker.register_function('w::f', f)
",
            ),
            (
                "of the handler",
                "
def audit(call):
    name = 'in kept'

    async def run(*given):
        gone()
        return await call(*given)

    return functools.wraps(call)(run)


@audit
async def f(x):
    return 1


worker.register_function('w::f', f)
",
            ),
            (
                "with an argument",
                "
def audit(name):
    first = 'in kept'

    def wrap(call):
        second = 'in kept'

        def run(*given):
            gone()
            return call(*given)

        return run

    return wrap


@audit('x')
def rows():
    return 1


async def f(x):
    return rows()


worker.register_function('w::f', f)
",
            ),
            (
                "with an argument or not",
                "
def audit(call=None, *, name=''):
    if call is None:
        return functools.partial(audit, name=name)

    def run(*given):
        gone()
        return call(*given)

    return run


@audit(name='x')
def rows():
    return 1


async def f(x):
    return rows()


worker.register_function('w::f', f)
",
            ),
            (
                "a name that holds the function of another one",
                "
def logged(call):
    def run(*given):
        gone()
        return call(*given)

    return run


def audit(call):
    wrapped = logged(call)
    return wrapped


@audit
def rows():
    return 1


async def f(x):
    return rows()


worker.register_function('w::f', f)
",
            ),
            (
                "a parameter with a new value",
                "
def logged(call):
    def run(*given):
        gone()
        return call(*given)

    return run


def audit(call):
    if call:
        call = logged(call)
    return call


@audit
def rows():
    return 1


async def f(x):
    return rows()


worker.register_function('w::f', f)
",
            ),
            (
                "a method of the object that it is",
                "
def logged(call):
    def run(*given):
        gone()
        return call(*given)

    return run


class Audit:
    def wrap(self, call):
        return logged(call)

    def __call__(self, call):
        return self.wrap(call)


audit = Audit()


@audit
def rows():
    return 1


async def f(x):
    return rows()


worker.register_function('w::f', f)
",
            ),
            (
                "a value of a function of the worker",
                "
def logged(name):
    def wrap(call):
        def run(*given):
            gone()
            return call(*given)

        return run

    return wrap


audit = logged('x')


@audit
def rows():
    return 1


async def f(x):
    return rows()


worker.register_function('w::f', f)
",
            ),
            (
                "a parameter with a value of a pattern",
                "
def logged(call):
    def run(*given):
        gone()
        return call(*given)

    return run



def audit(call):
    call, name = logged(call), 1
    return call


@audit
def rows():
    return 1


async def f(x):
    return rows()


worker.register_function('w::f', f)
",
            ),
            (
                "a call of a name with a second value",
                "
def logged(call):
    def run(*given):
        gone()
        return call(*given)

    return run



def plain(call):
    return call


def audit(call):
    use = plain
    if call:
        use = logged
    return use(call)


@audit
def rows():
    return 1


async def f(x):
    return rows()


worker.register_function('w::f', f)
",
            ),
            (
                "a call of a name with the value of a call",
                "
def logged(call):
    def run(*given):
        gone()
        return call(*given)

    return run



def plain(call):
    return call


def second():
    return logged


def audit(call):
    use = plain
    if call:
        use = second()
    return use(call)


@audit
def rows():
    return 1


async def f(x):
    return rows()


worker.register_function('w::f', f)
",
            ),
            (
                "a name of a with",
                "
def logged(call):
    def run(*given):
        gone()
        return call(*given)

    return run



class Kit:
    def __enter__(self):
        return logged(self)

    def __exit__(self, *given):
        return None


def audit(call):
    with Kit() as call:
        return call


@audit
def rows():
    return 1


async def f(x):
    return rows()


worker.register_function('w::f', f)
",
            ),
            (
                "an argument with a new value",
                "
def audit(name):
    name = name or 'in kept'

    def wrap(call):
        def run(*given):
            gone()
            return call(*given)

        return run

    return wrap


@audit('x')
def rows():
    return 1


async def f(x):
    return rows()


worker.register_function('w::f', f)
",
            ),
            (
                "a function of an object",
                "
class Kit:
    def save(self):
        gone()


kit = Kit()


def audit(call):
    return kit.save


@audit
def rows():
    return 1


async def f(x):
    return rows()


worker.register_function('w::f', f)
",
            ),
            (
                "a function of a table that it computes",
                "
def logged(call):
    def run(*given):
        gone()
        return call(*given)

    return run


WRAPPERS = {'x': logged}


def audit(call):
    gone()
    return WRAPPERS[call.__name__](call)


@audit
def rows():
    return 1


async def f(x):
    return rows()


worker.register_function('w::f', f)
",
            ),
            (
                "a name in a function of a library",
                "
def logged(call):
    def run(*given):
        gone()
        return call(*given)

    return run


def audit(call):
    wrapped = logged(call)
    return functools.wraps(call)(wrapped)


@audit
def rows():
    return 1


async def f(x):
    return rows()


worker.register_function('w::f', f)
",
            ),
            (
                "a method of a class that it changes",
                "
def logged(call):
    def run(*given):
        gone()
        return call(*given)

    return run


def audit(kind):
    kind.save = logged(kind.save)
    return kind


@audit
class Store:
    def save(self):
        pass


async def f(x):
    return Store()


worker.register_function('w::f', f)
",
            ),
            (
                "only names of functions",
                "
def audit(call):
    text = 'in kept'

    def run(*given):
        gone()

    wrapped = functools.wraps(call)(run)
    return wrapped if text else call


@audit
def rows():
    return 1


async def f(x):
    return rows()


worker.register_function('w::f', f)
",
            ),
            (
                "a function in its arguments",
                "
@kit.retry(before=gone)
def rows():
    return 1


async def f(x):
    return rows()


worker.register_function('w::f', f)
",
            ),
            (
                "an object",
                "
class Audit:
    def __init__(self, call):
        self.first = 'in kept'
        self.call = call

    def __call__(self, *given):
        gone()
        return self.call(*given)


@Audit
def rows():
    return 1


async def f(x):
    return rows()


worker.register_function('w::f', f)
",
            ),
            (
                "it calls another one",
                "
def logged(call):
    def run(*given):
        gone()
        return call(*given)

    return run


def audit(call):
    return logged(call)


@audit
def rows():
    return 1


async def f(x):
    return rows()


worker.register_function('w::f', f)
",
            ),
            (
                "a decorator of the class",
                "
def audited(kind):
    save = kind.save

    def run(self):
        gone()
        return save(self)

    kind.save = run
    return kind


@audited
class Store:
    def save(self):
        return 1


store = Store()


async def f(x):
    return store.save()


worker.register_function('w::f', f)
",
            ),
            (
                "of a library, and one that only keeps the function",
                "
handlers = {}


def keep(call):
    handlers[call.__name__] = 'in kept'
    return call


class Kit:
    def lru_cache(self):
        kept()


@functools.lru_cache(maxsize=1)
@keep
def rows():
    return 1


async def f(x):
    return rows()


worker.register_function('w::f', f)
",
            ),
            (
                "of another function",
                "
def audit(call):
    def run(*given):
        kept()
        return call(*given)

    return run


@audit
def other():
    return 1


def rows():
    return 1


async def f(x):
    return rows()


worker.register_function('w::f', f)
",
            ),
        ],
    );
}

const GO: &str = "package main

import (
\t\"context\"
\t\"encoding/json\"

\tiii \"github.com/iii-hq/iii/sdk/packages/go/iii\"
)

func main() {
\tclient := iii.RegisterWorker(\"\")
\tclient.RegisterFunction(\"w::f\", f)
}

func gone() string {
\treturn \"in gone\"
}

func kept() string {
\treturn \"in kept\"
}
";

#[test]
fn a_function_in_a_var_of_go() {
    let handler = "
func f(ctx context.Context, data json.RawMessage) (any, error) {
\treturn CALL, nil
}
";
    let of = |code: &str, call: &str| format!("{code}{}", handler.replace("CALL", call));
    let programs = [
        (
            "a var of the package",
            of("var save = func() string {\n\treturn gone()\n}\n", "save()"),
        ),
        (
            "a group of them",
            of(
                "var (\n\tsave = func() string {\n\t\treturn gone()\n\t}\n\tother = func() string {\n\t\treturn kept()\n\t}\n)\n",
                "save()",
            ),
        ),
        (
            "sync.OnceFunc",
            of(
                "var save = sync.OnceFunc(func() {\n\tgone()\n})\n",
                "save()",
            ),
        ),
        (
            "sync.OnceValue of a name",
            of(
                "var save = sync.OnceValue(gone)\n\nvar other = sync.OnceValue(kept)\n",
                "save()",
            ),
        ),
        (
            "another name",
            of("var (\n\tsave = gone\n\tother = kept\n)\n", "save()"),
        ),
        (
            "a function that ran at the start",
            of("var rows = func() string {\n\treturn kept()\n}()\n", "rows"),
        ),
        (
            "a function that ran at the start for another one",
            of(
                "var rows = limit(func() int {\n\tkept()\n\treturn 1\n}(), func() string {\n\treturn gone()\n})\n\nfunc limit(n int, load func() string) func() string {\n\treturn load\n}\n",
                "rows()",
            ),
        ),
        (
            "a third name",
            of(
                "var third = second\n\nvar second = first\n\nvar first = sync.OnceValue(gone)\n",
                "third()",
            ),
        ),
        (
            "a fourth name",
            of(
                "var first = gone\n\nvar second = first\n\nvar third = second\n\nvar fourth = third\n",
                "fourth()",
            ),
        ),
        (
            "two names with two values",
            of("var other, save = kept, gone\n", "save()"),
        ),
        (
            "two names with two functions",
            of(
                "var other, save = func() string { return \"x\" }, func() string {\n	return gone()\n}\n",
                "save()",
            ),
        ),
        (
            "a call with its type in a var",
            of("var save = sync.OnceValue[string](gone)\n", "save()"),
        ),
        (
            "a function in a call with its type",
            of(
                "var save = sync.OnceValue[string](func() string {\n	return gone()\n})\n",
                "save()",
            ),
        ),
        (
            "a var that is no function",
            of(
                "var rows = load(kept())\n\nfunc load(x string) string {\n\treturn \"x\"\n}\n",
                "rows",
            ),
        ),
        (
            "a call with its type",
            of(
                "func save[T any](all bool) string {\n\treturn gone()\n}\n",
                "save[int](true)",
            ),
        ),
        (
            "a call with two types",
            of(
                "func save[T, U any](all bool) string {\n\treturn gone()\n}\n",
                "save[int, []string](true)",
            ),
        ),
        (
            "a conversion to a type",
            of(
                "type list[T any] []T\n\nfunc lists() string {\n\treturn kept()\n}\n",
                "list[int](nil)",
            ),
        ),
    ];
    for (name, code) in &programs {
        check("main.go", GO, &[(name, code)]);
    }
    let store = "package store

var Save = func() string {
\treturn \"in gone\"
}

func Load[T any](all bool) string {
\treturn \"in gone\"
}
";
    for call in ["store.Save()", "store.Load[int](true)"] {
        let head = GO.replace("\tiii \"", "\t\"w/store\"\n\tiii \"");
        let code = of("", call);
        let module = "module w\n\ngo 1.23\n";
        let store = store.replace(
            "in gone",
            if call.contains("Save") {
                "in gone"
            } else {
                "x"
            },
        );
        let store = store.replacen("\"x\"", "\"in kept\"", 1);
        let store = store.replacen("\"x\"", "\"in gone\"", 1);
        let others = [("go.mod", module), ("store/store.go", store.as_str())];
        let head = head.replace("in gone", "a").replace("in kept", "b");
        check_files("main.go", &head, &[(call, &code, &others)]);
    }
}
