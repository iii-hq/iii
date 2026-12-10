// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The JSON Schemas of TypeScript handlers: one test for each rule of the
//! types that the check reads, and for each type that it does not read.

use std::collections::BTreeMap;
use std::fs;

use iii_fx_scan::{Derived, Schemas, scan_worker};
use serde_json::{Value, json};

/// The schemas of a new worker folder with these files. The folder is gone
/// after the scan.
fn schemas(files: &[(&str, &str)]) -> BTreeMap<String, Schemas> {
    let folder = tempfile::tempdir().expect("a folder");
    for (file, text) in files {
        let path = folder.path().join(file);
        fs::create_dir_all(path.parent().expect("a parent")).expect("make the folder");
        fs::write(path, text).expect("write the file");
    }
    // The worker name gives the id of an `fn` definition with no `function_id`.
    scan_worker(folder.path(), None, Some("w"))
        .expect("the scan")
        .schemas
}

/// The schemas of `w::f`, a handler after `types` (one line of types: the handler is on line 2).
fn handler(types: &str, handler: &str) -> Schemas {
    let code = format!("{types}\niii.registerFunction('w::f', {handler})\n");
    schemas(&[("worker.ts", &code)])
        .remove("w::f")
        .unwrap_or_default()
}

/// The request of a handler whose parameter has the type `ty`.
fn request(types: &str, ty: &str) -> Option<Derived> {
    handler(types, &format!("async (p: {ty}) => p")).request
}

/// The response of a handler whose return type is `ty`.
fn response(types: &str, ty: &str) -> Option<Derived> {
    handler(types, &format!("(p): {ty} => p")).response
}

#[track_caller]
fn schema(derived: Option<Derived>) -> Value {
    match derived {
        Some(Derived::Schema(schema)) => schema,
        other => panic!("not a schema: {other:?}"),
    }
}

#[track_caller]
fn warning(derived: Option<Derived>) -> String {
    match derived {
        Some(Derived::Unread(warning)) => warning,
        other => panic!("not a warning: {other:?}"),
    }
}

// ------------------------------------------------------------ the spec example

const ORDERS: &str = r#"import postgres from 'postgres'
import { fn } from 'iii-sdk'
import { pricing } from '#workers'

type OrderId = string & { readonly brand: 'OrderId' }
type GetOrder = { id: OrderId }
type CreateOrder = { id: OrderId; sku: string; qty: number; address: string }
type Order = { id: OrderId; sku: string; qty: number; total: number }

iii.registerFunction('orders::get', async function get(p: GetOrder): Promise<Order | null> {
  return find(orders, p.id)
}, { description: 'One order by id' })

iii.registerFunction('orders::create', async function create(p: CreateOrder): Promise<Order> {
  const quote = await pricing.quote({ sku: p.sku })
  return { id: p.id, sku: p.sku, qty: p.qty, total: quote.unit * p.qty }
}, { description: 'Price an order, store it and book its shipment' })
"#;

#[test]
fn the_orders_of_the_spec() {
    let mut found = schemas(&[("worker.ts", ORDERS)]);
    let order_id = json!({ "type": "string" });
    let order = json!({
        "properties": {
            "id": { "$ref": "#/$defs/OrderId" },
            "qty": { "type": "number" },
            "sku": { "type": "string" },
            "total": { "type": "number" }
        },
        "required": ["id", "sku", "qty", "total"],
        "type": "object"
    });
    let get = found.remove("orders::get").expect("orders::get");
    assert_eq!(
        schema(get.request),
        json!({
            "$defs": { "OrderId": order_id },
            "properties": { "id": { "$ref": "#/$defs/OrderId" } },
            "required": ["id"],
            "type": "object"
        })
    );
    assert_eq!(
        schema(get.response),
        json!({
            "$defs": { "Order": order, "OrderId": order_id },
            "anyOf": [{ "$ref": "#/$defs/Order" }, { "type": "null" }]
        })
    );
    let create = found.remove("orders::create").expect("orders::create");
    assert_eq!(
        schema(create.request),
        json!({
            "$defs": { "OrderId": order_id },
            "properties": {
                "address": { "type": "string" },
                "id": { "$ref": "#/$defs/OrderId" },
                "qty": { "type": "number" },
                "sku": { "type": "string" }
            },
            "required": ["id", "sku", "qty", "address"],
            "type": "object"
        })
    );
    let mut inline = order.clone();
    inline["$defs"] = json!({ "OrderId": order_id });
    assert_eq!(schema(create.response), inline);
    assert!(found.is_empty(), "{found:?}");
}

// ------------------------------------------------------------ the types that the check reads

#[test]
fn primitives_any_and_null() {
    for (ty, wanted) in [
        ("string", json!({ "type": "string" })),
        ("number", json!({ "type": "number" })),
        ("boolean", json!({ "type": "boolean" })),
        ("null", json!({ "type": "null" })),
        ("any", json!({})),
        ("unknown", json!({})),
        ("(string)", json!({ "type": "string" })),
    ] {
        assert_eq!(schema(request("", ty)), wanted, "{ty}");
    }
}

#[test]
fn literal_types_are_constants() {
    for (ty, wanted) in [
        ("'a'", json!("a")),
        (r#""a\"bA""#, json!("a\"bA")),
        ("7", json!(7)),
        ("1_000", json!(1000)),
        ("-1.5", json!(-1.5)),
        ("-3", json!(-3)),
        // The value that JavaScript gives: the nearest double, an integer when it is one.
        ("2.5e1", json!(25)),
        ("2.0", json!(2)),
        ("9007199254740993", json!(9_007_199_254_740_992_i64)),
        ("18446744073709551615", json!(2f64.powi(64))),
        ("true", json!(true)),
        ("false", json!(false)),
    ] {
        assert_eq!(schema(request("", ty)), json!({ "const": wanted }), "{ty}");
    }
}

#[test]
fn a_union_is_any_of_and_a_union_of_literals_is_an_enum() {
    assert_eq!(
        schema(request("", "string | number")),
        json!({ "anyOf": [{ "type": "string" }, { "type": "number" }] })
    );
    assert_eq!(
        schema(request("", "string | null")),
        json!({ "anyOf": [{ "type": "string" }, { "type": "null" }] })
    );
    assert_eq!(
        schema(request("", "'a' | 2 | true | null")),
        json!({ "enum": ["a", 2, true, null] })
    );
    // A union in parentheses is one member; `A | B | C` is three.
    assert_eq!(
        schema(request("", "'a' | ('b' | string)")),
        json!({ "anyOf": [{ "const": "a" }, { "anyOf": [{ "const": "b" }, { "type": "string" }] }] })
    );
    // One member left.
    assert_eq!(schema(request("", "| 'a'")), json!({ "const": "a" }));
}

#[test]
fn undefined_and_void_have_no_value() {
    // At the top: no schema, and no warning.
    for ty in ["void", "undefined", "undefined | void"] {
        assert_eq!(request("", ty), None, "{ty}");
        assert_eq!(response("", ty), None, "{ty}");
    }
    assert_eq!(response("", "Promise<void>"), None);
    // In a union: dropped.
    assert_eq!(
        schema(request("", "string | undefined")),
        json!({ "type": "string" })
    );
    assert_eq!(
        schema(request("", "'a' | undefined | 'b'")),
        json!({ "enum": ["a", "b"] })
    );
}

#[test]
fn an_object_type_has_its_properties_and_the_required_ones() {
    assert_eq!(
        schema(request(
            "",
            "{ b: string; readonly a?: number, 'c-d': boolean; 3: null; e: string | undefined; f; g: null | void }"
        )),
        json!({
            "properties": {
                "3": { "type": "null" },
                "a": { "type": "number" },
                "b": { "type": "string" },
                "c-d": { "type": "boolean" },
                "e": { "type": "string" },
                "f": {},
                "g": { "type": "null" }
            },
            "required": ["b", "c-d", "3", "f"],
            "type": "object"
        })
    );
    assert_eq!(schema(request("", "{}")), json!({ "type": "object" }));
}

#[test]
fn an_index_signature_is_additional_properties() {
    assert_eq!(
        schema(request("", "{ id: string; [key: string]: number }")),
        json!({
            "additionalProperties": { "type": "number" },
            "properties": { "id": { "type": "string" } },
            "required": ["id"],
            "type": "object"
        })
    );
    assert_eq!(
        schema(request("", "Record<string, boolean>")),
        json!({ "additionalProperties": { "type": "boolean" }, "type": "object" })
    );
}

#[test]
fn an_interface_is_an_object_type() {
    let types = "interface In { readonly id: string; note?: string }";
    let wanted = json!({
        "properties": { "id": { "type": "string" }, "note": { "type": "string" } },
        "required": ["id"],
        "type": "object"
    });
    // At the top: in place.
    assert_eq!(schema(request(types, "In")), wanted);
    // Inside: a `$ref`.
    assert_eq!(
        schema(request(types, "In[]")),
        json!({ "$defs": { "In": wanted }, "items": { "$ref": "#/$defs/In" }, "type": "array" })
    );
}

#[test]
fn a_named_type_is_one_entry_of_defs() {
    let types = "type Id = string; export type Pair = { a: Id; b: Id }";
    assert_eq!(
        schema(request(types, "{ x: Pair; y: Id }")),
        json!({
            "$defs": {
                "Id": { "type": "string" },
                "Pair": {
                    "properties": { "a": { "$ref": "#/$defs/Id" }, "b": { "$ref": "#/$defs/Id" } },
                    "required": ["a", "b"],
                    "type": "object"
                }
            },
            "properties": { "x": { "$ref": "#/$defs/Pair" }, "y": { "$ref": "#/$defs/Id" } },
            "required": ["x", "y"],
            "type": "object"
        })
    );
    // An alias of `void` has no entry; in a union, it makes the property optional.
    assert_eq!(request("type Nothing = void", "Nothing"), None);
    assert_eq!(
        schema(request(
            "type Nothing = undefined",
            "{ a: string | Nothing }"
        )),
        json!({ "properties": { "a": { "type": "string" } }, "type": "object" })
    );
}

#[test]
fn a_named_type_that_can_be_absent_makes_its_property_optional() {
    let types = "type Maybe = string | undefined";
    assert_eq!(
        schema(request(types, "{ a: Maybe; b: Maybe }")),
        json!({
            "$defs": { "Maybe": { "type": "string" } },
            "properties": { "a": { "$ref": "#/$defs/Maybe" }, "b": { "$ref": "#/$defs/Maybe" } },
            "type": "object"
        })
    );
}

#[test]
fn a_recursive_type_refers_to_itself() {
    let types = "type Tree = { name: string; children: Tree[] }";
    let tree = json!({
        "properties": {
            "children": { "items": { "$ref": "#/$defs/Tree" }, "type": "array" },
            "name": { "type": "string" }
        },
        "required": ["name", "children"],
        "type": "object"
    });
    let mut top = tree.clone();
    top["$defs"] = json!({ "Tree": tree });
    assert_eq!(schema(request(types, "Tree")), top);
    let types = "interface Item { next: Item | null }";
    assert_eq!(
        schema(request(types, "{ first: Item }")),
        json!({
            "$defs": {
                "Item": {
                    "properties": { "next": { "anyOf": [{ "$ref": "#/$defs/Item" }, { "type": "null" }] } },
                    "required": ["next"],
                    "type": "object"
                }
            },
            "properties": { "first": { "$ref": "#/$defs/Item" } },
            "required": ["first"],
            "type": "object"
        })
    );
}

#[test]
fn arrays() {
    let strings = json!({ "items": { "type": "string" }, "type": "array" });
    for ty in [
        "string[]",
        "Array<string>",
        "ReadonlyArray<string>",
        "readonly string[]",
    ] {
        assert_eq!(schema(request("", ty)), strings, "{ty}");
    }
    assert_eq!(
        schema(request("", "number[][]")),
        json!({ "items": { "items": { "type": "number" }, "type": "array" }, "type": "array" })
    );
}

#[test]
fn tuples() {
    let pair = |min: usize| {
        json!({
            "maxItems": 2,
            "minItems": min,
            "prefixItems": [{ "type": "string" }, { "type": "number" }],
            "type": "array"
        })
    };
    assert_eq!(schema(request("", "[string, number]")), pair(2));
    assert_eq!(schema(request("", "[string, number?]")), pair(1));
    assert_eq!(schema(request("", "[a: string, b: number]")), pair(2));
    assert_eq!(schema(request("", "[a: string, b?: number]")), pair(1));
    assert_eq!(schema(request("", "readonly [string, number]")), pair(2));
}

#[test]
fn a_brand_is_its_primitive() {
    for (ty, wanted) in [
        ("string & { readonly brand: 'OrderId' }", "string"),
        ("number & { __unit: 'usd' } & { readonly tag: 1 }", "number"),
        ("{ brand: 'Yes' } & boolean", "boolean"),
    ] {
        assert_eq!(schema(request("", ty)), json!({ "type": wanted }), "{ty}");
    }
}

#[test]
fn a_promise_is_unwrapped_for_the_result_only() {
    assert_eq!(
        schema(response("", "Promise<string | null>")),
        json!({ "anyOf": [{ "type": "string" }, { "type": "null" }] })
    );
    assert_eq!(schema(response("", "number")), json!({ "type": "number" }));
    assert_eq!(
        schema(response("type Out = { n: number }", "Promise<(Out)>")),
        json!({ "properties": { "n": { "type": "number" } }, "required": ["n"], "type": "object" })
    );
    // A type of the worker named `Promise` is not the promise.
    assert!(
        warning(response(
            "type Promise<T> = { value: T }",
            "Promise<string>"
        ))
        .ends_with("`Promise<string>` is a generic type")
    );
}

#[test]
fn a_type_imported_from_a_file_of_the_worker() {
    let types = "export type Id = string\nexport interface In { id: Id }\n";
    let wanted = json!({
        "$defs": { "Id": { "type": "string" } },
        "properties": { "id": { "$ref": "#/$defs/Id" } },
        "required": ["id"],
        "type": "object"
    });
    for (import, file) in [
        ("import type { In } from './types'", "types.ts"),
        ("import { type In } from './types.js'", "types.ts"),
        ("import type { In } from './types.ts'", "types.ts"),
        ("import type { In } from './shared'", "shared/index.ts"),
        ("import type { In } from './decl'", "decl.d.ts"),
    ] {
        let code = format!("{import}\niii.registerFunction('w::f', async (p: In) => p)\n");
        let mut found = schemas(&[("worker.ts", &code), (file, types)]);
        let request = found.remove("w::f").and_then(|s| s.request);
        assert_eq!(schema(request), wanted, "{import}");
    }
    // An alias, from a folder below, through a file that imports it in turn.
    let code = "import type { In as Input } from '../lib/again'\n\
                iii.registerFunction('w::f', async (p: Input) => p)\n";
    let mut found = schemas(&[
        ("src/worker.ts", code),
        (
            "lib/again.ts",
            "import type { In } from './types'\nexport type { In }\n",
        ),
        ("lib/types.ts", types),
    ]);
    assert_eq!(schema(found.remove("w::f").and_then(|s| s.request)), wanted);
}

#[test]
fn a_type_declared_in_the_function_around_the_handler() {
    let code = "function main() {\n  type In = { n: number }\n  \
                iii.registerFunction('w::f', async (p: In) => p)\n}\n";
    assert_eq!(
        schema(
            schemas(&[("worker.ts", code)])
                .remove("w::f")
                .and_then(|s| s.request)
        ),
        json!({ "properties": { "n": { "type": "number" } }, "required": ["n"], "type": "object" })
    );
}

// ------------------------------------------------------------ the handlers

#[test]
fn each_form_of_handler() {
    let wanted = Schemas {
        request: Some(Derived::Schema(json!({ "type": "string" }))),
        response: Some(Derived::Schema(json!({ "type": "number" }))),
    };
    for (code, extra) in [
        (
            "iii.registerFunction('w::f', async (p: string): Promise<number> => 1)",
            "",
        ),
        (
            "iii.registerFunction('w::f', async function f(p: string): Promise<number> { return 1 })",
            "",
        ),
        (
            "iii.registerFunction('w::f', ((p: string): number => 1) satisfies Fx<Deterministic>)",
            "",
        ),
        (
            "iii.registerFunction('w::f', handle)\nasync function handle(p: string): Promise<number> { return 1 }",
            "",
        ),
        (
            "const handle = async (p: string, ctx: unknown): Promise<number> => 1\niii.registerFunction('w::f', handle)",
            "",
        ),
        (
            "const handle = ((p: string): number => 1) as Handler\niii.registerFunction('w::f', handle)",
            "",
        ),
        (
            "export const handle = function (p: string): number { return 1 }\niii.registerFunction('w::f', handle as any)",
            "",
        ),
        (
            "const ID = 'w::f'\niii.registerFunction(ID, async ({ a }: string): Promise<number> => 1)",
            "",
        ),
        (
            "import { handle } from './handlers'\niii.registerFunction('w::f', handle)",
            "export async function handle(p: string): Promise<number> { return 1 }",
        ),
    ] {
        let found = schemas(&[("worker.ts", code), ("handlers.ts", extra)]);
        assert_eq!(found.get("w::f"), Some(&wanted), "{code}");
    }
}

#[test]
fn a_handler_with_no_type_has_no_entry() {
    for code in [
        "iii.registerFunction('w::f', async (p) => p)",
        "iii.registerFunction('w::f', p => p)",
        "iii.registerFunction('w::f', async () => 1)",
        "iii.registerFunction('w::f', { url: 'https://example.com' })",
        "iii.registerFunction('w::f', make())",
        // `handle` is the parameter of the function around, not the function of the file.
        "async function handle(p: string) {}\nfunction setup(handle) { iii.registerFunction('w::f', handle) }",
        "iii.registerFunction('w::f', missing)",
    ] {
        assert_eq!(schemas(&[("worker.ts", code)]), BTreeMap::new(), "{code}");
    }
    // JavaScript has no types: a handler in a `.js` file has none.
    let found = schemas(&[(
        "worker.js",
        "iii.registerFunction('w::f', async (p) => p)\n",
    )]);
    assert_eq!(found, BTreeMap::new());
}

#[test]
fn the_first_site_of_an_id_with_a_type_counts() {
    let code = "iii.registerFunction('w::f', async (p) => p)\n\
                iii.registerFunction('w::f', async (p: string) => p)\n\
                iii.registerFunction('w::f', async (p: number) => p)\n";
    let found = schemas(&[("worker.ts", code)]);
    assert_eq!(
        found["w::f"].request,
        Some(Derived::Schema(json!({ "type": "string" })))
    );
}

#[test]
fn the_request_and_the_response_are_read_apart() {
    let found = handler("", "async (p: typeof x): Promise<string> => p");
    assert_eq!(
        found.request,
        Some(Derived::Unread(
            "worker.ts:2: w::f has no request schema: `typeof x` is a `typeof` type".into()
        ))
    );
    assert_eq!(
        found.response,
        Some(Derived::Schema(json!({ "type": "string" })))
    );
}

// ------------------------------------------------------------ the types that the check does not read

#[test]
fn a_type_that_is_not_read_gives_a_warning_with_its_line() {
    let types = "type Box<T> = { value: T }";
    assert_eq!(
        warning(request(types, "{ a: Box<string> }")),
        "worker.ts:2: w::f has no request schema: `Box<string>` is a generic type"
    );
    // The line of the type, in its file.
    let code = "import type { In } from './types'\n\
                iii.registerFunction('w::f', async (p: In) => p)\n";
    let types = "export type In = {\n  a: string\n  b: Color\n}\nenum Color { Red }\n";
    let mut found = schemas(&[("worker.ts", code), ("types.ts", types)]);
    assert_eq!(
        warning(found.remove("w::f").and_then(|s| s.request)),
        "types.ts:3: w::f has no request schema: `Color` is an enum"
    );
    // The response, and a long type cut.
    let long = format!(
        "{{ {} }}",
        (0..20)
            .map(|n| format!("k{n}: () => void"))
            .collect::<Vec<_>>()
            .join("; ")
    );
    assert_eq!(
        warning(response("", &long)),
        "worker.ts:2: w::f has no response schema: `() => void` is a type that fx::check does not read"
    );
    // 72 characters: cut to 60.
    let both = "{ a: string } & { b: string } & { c: string } & { d: string } & { e: 1 }";
    let shown = warning(request("", both));
    assert!(
        shown.ends_with(
            "...` is an intersection other than a brand (`string & { readonly brand: 'X' }`)"
        ),
        "{shown}"
    );
    assert_eq!(
        shown.split('`').nth(1).expect("the type").chars().count(),
        60
    );
}

#[test]
fn each_type_that_is_not_read() {
    let cases = [
        (
            "Box<string>",
            "Box<string>",
            "a generic type",
            "type Box<T> = { value: T }",
        ),
        ("Box", "Box", "a generic type", "type Box<T> = { value: T }"),
        (
            "Map<string, number>",
            "Map<string, number>",
            "a generic type",
            "",
        ),
        ("ns.Thing<string>", "ns.Thing<string>", "a generic type", ""),
        (
            "A extends B ? C : D",
            "A extends B ? C : D",
            "a conditional type",
            "",
        ),
        (
            "{ [K in Keys]: string }",
            "[K in Keys]: string",
            "a mapped type",
            "",
        ),
        ("typeof value", "typeof value", "a `typeof` type", ""),
        (
            "keyof In",
            "keyof In",
            "a type that fx::check does not read",
            "",
        ),
        ("Color", "Color", "an enum", "enum Color { Red }"),
        ("Thing", "Thing", "a class", "class Thing { a = 1 }"),
        (
            "Thing",
            "Thing",
            "a class",
            "abstract class Thing { a = 1 }",
        ),
        (
            "Child",
            "Child",
            "an interface that extends another",
            "interface Base { a: string }; interface Child extends Base { b: string }",
        ),
        (
            "{ a: string } & { b: string }",
            "{ a: string } & { b: string }",
            "an intersection other than a brand (`string & { readonly brand: 'X' }`)",
            "",
        ),
        (
            "string & number",
            "string & number",
            "an intersection other than a brand (`string & { readonly brand: 'X' }`)",
            "",
        ),
        (
            "Id & { brand: 'X' }",
            "Id & { brand: 'X' }",
            "an intersection other than a brand (`string & { readonly brand: 'X' }`)",
            "type Id = string",
        ),
        (
            "object & { brand: 'X' }",
            "object & { brand: 'X' }",
            "an intersection other than a brand (`string & { readonly brand: 'X' }`)",
            "",
        ),
        (
            "(a: string) => void",
            "(a: string) => void",
            "a type that fx::check does not read",
            "",
        ),
        ("{ run(): void }", "run(): void", "a method", ""),
        ("{ (): void }", "(): void", "a method", ""),
        (
            "{ [Symbol.iterator]: string }",
            "[Symbol.iterator]: string",
            "a computed key",
            "",
        ),
        (
            "{ [k: number]: string }",
            "[k: number]: string",
            "a key type other than `string`",
            "",
        ),
        (
            "Record<number, string>",
            "number",
            "a key type other than `string`",
            "",
        ),
        (
            "Record<'a', string>",
            "'a'",
            "a key type other than `string`",
            "",
        ),
        (
            "{ a: Promise<string> }",
            "Promise<string>",
            "a `Promise` inside a value",
            "",
        ),
        (
            "Promise<string>",
            "Promise<string>",
            "a `Promise` inside a value",
            "",
        ),
        (
            "Missing",
            "Missing",
            "a type that fx::check does not find in the worker",
            "",
        ),
        (
            "Pkg",
            "Pkg",
            "a type that fx::check does not find in the worker",
            "import type { Pkg } from 'some-package'",
        ),
        (
            "Gone",
            "Gone",
            "a type that fx::check does not find in the worker",
            "import type { Gone } from './nowhere'",
        ),
        ("never", "never", "a type that fx::check does not read", ""),
        (
            "object",
            "object",
            "a type that fx::check does not read",
            "",
        ),
        (
            "bigint",
            "bigint",
            "a type that fx::check does not find in the worker",
            "",
        ),
        (
            "`a${string}`",
            "`a${string}`",
            "a type that fx::check does not read",
            "",
        ),
        (
            "In['a']",
            "In['a']",
            "a type that fx::check does not read",
            "",
        ),
        ("[string, ...number[]]", "...number[]", "a rest element", ""),
        (
            "[a: string, ...b: number[]]",
            "...b: number[]",
            "a rest element",
            "",
        ),
        (
            r"'\uD800'",
            r"'\uD800'",
            "a type that fx::check does not read",
            "",
        ),
        ("+1", "+1", "a type that fx::check does not read", ""),
        ("0x10", "0x10", "a number other than a decimal literal", ""),
        ("10n", "10n", "a number other than a decimal literal", ""),
        (
            "-0x10",
            "-0x10",
            "a number other than a decimal literal",
            "",
        ),
        (
            "{ a: undefined }",
            "a: undefined",
            "a type with no JSON value",
            "",
        ),
        ("undefined[]", "undefined", "a type with no JSON value", ""),
        (
            "Record<string, void>",
            "void",
            "a type with no JSON value",
            "",
        ),
        ("[void]", "void", "a type with no JSON value", ""),
        (
            "{ [k: string]: void }",
            "void",
            "a type with no JSON value",
            "",
        ),
    ];
    for (ty, shown, why, types) in cases {
        assert_eq!(
            warning(request(types, ty)),
            format!("worker.ts:2: w::f has no request schema: `{shown}` is {why}"),
            "{ty}"
        );
    }
}

#[test]
fn two_types_with_one_name() {
    let code = "import type { Id as Other } from './other'\ntype Id = string\n\
                iii.registerFunction('w::f', async (p: { a: Id; b: Other }) => p)\n";
    let mut found = schemas(&[
        ("worker.ts", code),
        ("other.ts", "export type Id = number\n"),
    ]);
    assert_eq!(
        warning(found.remove("w::f").and_then(|s| s.request)),
        "worker.ts:3: w::f has no request schema: `Other` is a name of two types"
    );
}

#[test]
fn a_generic_handler_and_a_rest_parameter() {
    let found = handler("", "async <T>(p: T): Promise<T> => p");
    assert_eq!(
        warning(found.request),
        "worker.ts:2: w::f has no request schema: `T` is a type of a generic handler"
    );
    assert_eq!(
        warning(found.response),
        "worker.ts:2: w::f has no response schema: `Promise<T>` is a type of a generic handler"
    );
    assert_eq!(
        warning(handler("", "async (...p: string[]) => p").request),
        "worker.ts:2: w::f has no request schema: `...p: string[]` is a rest parameter"
    );
}

#[test]
fn a_type_nested_too_deep() {
    assert_eq!(
        schema(request("", &format!("string{}", "[]".repeat(62)))).pointer(&"/items".repeat(62)),
        Some(&json!({ "type": "string" }))
    );
    let shown = warning(request("", &format!("string{}", "[]".repeat(64))));
    assert!(shown.ends_with("` is a type nested too deep"), "{shown}");
}

#[test]
fn an_import_chain_stops_after_eight_files() {
    let mut files: Vec<(String, String)> = (0..9)
        .map(|n| {
            (
                format!("t{n}.ts"),
                format!(
                    "import type {{ In }} from './t{}'\nexport type {{ In }}\n",
                    n + 1
                ),
            )
        })
        .collect();
    files.push(("t9.ts".into(), "export type In = string\n".into()));
    // Nine imports from the worker to the type: not found.
    let code = "import type { In } from './t1'\niii.registerFunction('w::f', async (p: In) => p)\n";
    let mut all: Vec<(&str, &str)> = files[1..]
        .iter()
        .map(|(a, b)| (a.as_str(), b.as_str()))
        .collect();
    all.push(("worker.ts", code));
    assert!(
        warning(schemas(&all).remove("w::f").and_then(|s| s.request))
            .ends_with("`In` is a type that fx::check does not find in the worker")
    );
    // Eight imports: found.
    let mut all: Vec<(&str, &str)> = files[2..]
        .iter()
        .map(|(a, b)| (a.as_str(), b.as_str()))
        .collect();
    let code = "import type { In } from './t2'\niii.registerFunction('w::f', async (p: In) => p)\n";
    all.push(("worker.ts", code));
    assert_eq!(
        schema(schemas(&all).remove("w::f").and_then(|s| s.request)),
        json!({ "type": "string" })
    );
}

#[test]
fn a_package_import_is_not_a_file_of_the_worker() {
    let code = "import type { In } from 'types'\n\
                iii.registerFunction('w::f', async (p: In) => p)\n";
    let mut found = schemas(&[
        ("worker.ts", code),
        ("types.ts", "export type In = string\n"),
    ]);
    assert_eq!(
        warning(found.remove("w::f").and_then(|s| s.request)),
        "worker.ts:2: w::f has no request schema: `In` is a type that fx::check does not find in the worker"
    );
}

#[test]
fn an_import_cycle_ends() {
    // `In` and `handle` are in neither file: each one imports them from the other.
    let a = "import type { In } from './b'\nimport { handle } from './b'\nexport type { In }\nexport { handle }\n";
    let b = "import type { In } from './a'\nimport { handle } from './a'\nexport type { In }\nexport { handle }\n";
    let code = "import type { In } from './a'\nimport { handle } from './a'\n\
                iii.registerFunction('w::f', async (p: In) => p)\n\
                iii.registerFunction('w::g', handle)\n";
    let mut found = schemas(&[("worker.ts", code), ("a.ts", a), ("b.ts", b)]);
    assert!(
        warning(found.remove("w::f").and_then(|s| s.request))
            .ends_with("`In` is a type that fx::check does not find in the worker")
    );
    assert_eq!(found, BTreeMap::new());
}

#[test]
fn a_constant_id_with_two_values_gives_no_schema() {
    // The scan keeps one value of `ID`: each registration can be the other one.
    let a = "const ID = 'w::a'\niii.registerFunction(ID, async (p: string) => p)\n";
    let b = "const ID = 'w::b'\niii.registerFunction(ID, async (p: number) => p)\n";
    assert_eq!(schemas(&[("a.ts", a), ("b.ts", b)]), BTreeMap::new());
    // One value in two files: the constant gives the id.
    let c = "const ID = 'w::a'\n";
    assert_eq!(
        schema(
            schemas(&[("a.ts", a), ("c.ts", c)])
                .remove("w::a")
                .and_then(|s| s.request)
        ),
        json!({ "type": "string" })
    );
}

#[test]
fn deep_parentheses_are_read() {
    let ty = format!("{}string{}", "(".repeat(20_000), ")".repeat(20_000));
    assert_eq!(schema(request("", &ty)), json!({ "type": "string" }));
}

#[test]
fn a_long_union_is_read() {
    let ty = vec!["'a'"; 20_000].join(" | ");
    let Value::Object(found) = schema(request("", &ty)) else {
        panic!("an object");
    };
    assert_eq!(found["enum"].as_array().map(Vec::len), Some(20_000));
}

#[test]
fn the_this_parameter_is_not_the_request() {
    assert_eq!(
        schema(handler("", "function (this: void, p: { id: string }) {}").request),
        json!({ "properties": { "id": { "type": "string" } }, "required": ["id"], "type": "object" })
    );
    assert_eq!(handler("", "function (this: void): void {}").request, None);
}

#[test]
fn a_type_imported_from_a_package_is_not_the_built_in_one() {
    for (code, part, ty) in [
        (
            "import type { Record } from 'pkg'",
            "request",
            "Record<string, number>",
        ),
        (
            "import { Record } from './missing'",
            "request",
            "Record<string, number>",
        ),
        (
            "import type { Array as Record } from 'pkg'",
            "request",
            "Record<string, number>",
        ),
        (
            "import type { Promise } from 'pkg'",
            "response",
            "Promise<string>",
        ),
        ("import Promise from 'pkg'", "response", "Promise<string>"),
        ("import * as Array from 'pkg'", "request", "Array<string>"),
    ] {
        let found = handler(code, &format!("async (p: {ty}): {ty} => p"));
        let derived = if part == "request" {
            found.request
        } else {
            found.response
        };
        assert_eq!(
            warning(derived),
            format!(
                "worker.ts:2: w::f has no {part} schema: `{ty}` is a type that fx::check does not find in the worker"
            ),
            "{code}"
        );
    }
    // An import of another name leaves the built-in one.
    assert_eq!(
        schema(request(
            "import type { Other as X } from 'pkg'",
            "Record<string, number>"
        )),
        json!({ "additionalProperties": { "type": "number" }, "type": "object" })
    );
}

#[test]
fn an_interface_declared_twice_is_not_read() {
    assert_eq!(
        warning(request(
            "interface In { a: string } interface In { b: number }",
            "In"
        )),
        "worker.ts:2: w::f has no request schema: `In` is a type declared more than once"
    );
    let code = "function setup() {\n\
                  interface In { a: string }\n\
                  interface In { b: number }\n\
                  iii.registerFunction('w::f', async (p: In) => p)\n\
                }\n";
    assert_eq!(
        warning(
            schemas(&[("worker.ts", code)])
                .remove("w::f")
                .and_then(|s| s.request)
        ),
        "worker.ts:4: w::f has no request schema: `In` is a type declared more than once"
    );
    // One declaration in each of two scopes: the nearest one.
    let code = "interface In { a: string }\n\
                function setup() {\n\
                  interface In { b: number }\n\
                  iii.registerFunction('w::f', async (p: In) => p)\n\
                }\n";
    assert_eq!(
        schema(
            schemas(&[("worker.ts", code)])
                .remove("w::f")
                .and_then(|s| s.request)
        ),
        json!({ "properties": { "b": { "type": "number" } }, "required": ["b"], "type": "object" })
    );
}

#[test]
fn a_destructured_parameter_is_not_a_function_of_the_worker() {
    for pattern in [
        "{ handle }: { handle: (p: number) => number }",
        "{ h: handle }: { h: (p: number) => number }",
        "[handle]: [(p: number) => number]",
    ] {
        let code = format!(
            "function setup({pattern}) {{\n\
               iii.registerFunction('w::f', handle)\n\
             }}\n\
             function handle(p: string): string {{ return p }}\n"
        );
        assert_eq!(
            schemas(&[("worker.ts", &code)]),
            BTreeMap::new(),
            "{pattern}"
        );
    }
    // One parameter with no parentheses.
    let code = "const setup = handle => iii.registerFunction('w::f', handle)\n\
                function handle(p: string): string { return p }\n";
    assert_eq!(schemas(&[("worker.ts", code)]), BTreeMap::new());
    // A parameter of another name leaves the function of the worker.
    let code = "function setup(other: string, { h }: { h: number }) {\n\
                  iii.registerFunction('w::f', handle)\n\
                }\n\
                function handle(p: string): string { return p }\n";
    assert_eq!(
        schema(
            schemas(&[("worker.ts", code)])
                .remove("w::f")
                .and_then(|s| s.request)
        ),
        json!({ "type": "string" })
    );
}

#[test]
fn a_number_key_is_its_javascript_name() {
    assert_eq!(
        schema(request("", "{ 1_000: string; 1e3?: string; 2: number }")),
        json!({
            "properties": { "1000": { "type": "string" }, "2": { "type": "number" } },
            "required": ["1000", "2"],
            "type": "object"
        })
    );
    // A text key keeps its text.
    assert_eq!(
        schema(request("", "{ '1_000': string }")),
        json!({
            "properties": { "1_000": { "type": "string" } },
            "required": ["1_000"],
            "type": "object"
        })
    );
    // The largest safe integer is a key; one past it is rounded by JavaScript.
    assert_eq!(
        schema(request("", "{ 9007199254740991: string }")),
        json!({
            "properties": { "9007199254740991": { "type": "string" } },
            "required": ["9007199254740991"],
            "type": "object"
        })
    );
    for key in ["0x10", "1.5", "9007199254740992", "1000000000000000100"] {
        assert_eq!(
            warning(request("", &format!("{{ {key}: string }}"))),
            format!(
                "worker.ts:2: w::f has no request schema: `{key}: string` is a number key other than a safe decimal integer"
            )
        );
    }
}

#[test]
fn an_alias_of_a_named_type_at_the_top_is_in_place() {
    let types = "type In = Mid; type Mid = Details; interface Details { id: string }";
    assert_eq!(
        schema(request(types, "In")),
        json!({ "properties": { "id": { "type": "string" } }, "required": ["id"], "type": "object" })
    );
    // Inside, it is a reference.
    assert_eq!(
        schema(request(types, "{ d: In }")),
        json!({
            "$defs": {
                "Details": { "properties": { "id": { "type": "string" } }, "required": ["id"], "type": "object" },
                "In": { "$ref": "#/$defs/Mid" },
                "Mid": { "$ref": "#/$defs/Details" }
            },
            "properties": { "d": { "$ref": "#/$defs/In" } },
            "required": ["d"],
            "type": "object"
        })
    );
    // A loop of aliases ends: at the top, and inside.
    assert_eq!(
        schema(request("type A = B; type B = A", "{ a: A }"))["$defs"],
        json!({ "A": { "$ref": "#/$defs/B" }, "B": { "$ref": "#/$defs/A" } })
    );
    assert!(warning(request("type A = B; type B = A", "A")).ends_with("is a type nested too deep"));
}

#[test]
fn a_recursive_type_through_an_alias_that_can_be_absent() {
    for (maybe, wanted) in [
        ("Link | undefined", json!({ "$ref": "#/$defs/Link" })),
        ("Link | void", json!({ "$ref": "#/$defs/Link" })),
        ("(Link | Nothing)", json!({ "$ref": "#/$defs/Link" })),
        (
            "Link | null",
            json!({ "anyOf": [{ "$ref": "#/$defs/Link" }, { "type": "null" }] }),
        ),
    ] {
        let types = format!(
            "type Maybe = {maybe}; type Nothing = undefined; interface Link {{ next: Maybe }}"
        );
        let link = if maybe.contains("null") {
            json!({ "properties": { "next": { "$ref": "#/$defs/Maybe" } }, "required": ["next"], "type": "object" })
        } else {
            json!({ "properties": { "next": { "$ref": "#/$defs/Maybe" } }, "type": "object" })
        };
        let mut wanted_value = json!({
            "$defs": { "Link": link, "Maybe": wanted },
            "properties": { "value": { "$ref": "#/$defs/Maybe" } },
            "type": "object"
        });
        if maybe.contains("null") {
            wanted_value["required"] = json!(["value"]);
        }
        // From the alias, and from the interface: the same `Link`.
        assert_eq!(
            schema(request(&types, "{ value: Maybe }")),
            wanted_value,
            "{maybe}"
        );
        let from_link = schema(request(&types, "Link"));
        assert_eq!(from_link["required"], link["required"], "{maybe}");
    }
}

#[test]
fn an_alias_with_no_value_is_absent_each_time() {
    assert_eq!(
        schema(request(
            "type N = undefined",
            "{ a: string | N; b: string | N }"
        )),
        json!({
            "properties": { "a": { "type": "string" }, "b": { "type": "string" } },
            "type": "object"
        })
    );
}

#[test]
fn an_fn_definition_is_a_site() {
    let code = "import { fn } from 'iii-sdk'\n\
                import * as sdk from 'iii-sdk'\n\
                fn(async function a(p: string): Promise<number> { return 1 })\n\
                fn(b)\n\
                function b(p: number): string { return '' }\n\
                const c = async (p: boolean): Promise<null> => null\n\
                fn(c, { description: 'c' })\n\
                sdk.fn(async (p: 'd') => p, { function_id: 'w::d' })\n\
                // No `function_id`, no name: the scan does not know the id.\n\
                fn(async (p: string): Promise<string> => p)\n";
    let found = schemas(&[("worker.ts", code)]);
    let pair = |id: &str| {
        let schemas = found.get(id).cloned().unwrap_or_default();
        (
            schema(schemas.request),
            schemas.response.map(|r| schema(Some(r))),
        )
    };
    assert_eq!(
        found.keys().collect::<Vec<_>>(),
        ["w::a", "w::b", "w::c", "w::d"]
    );
    assert_eq!(
        pair("w::a"),
        (
            json!({ "type": "string" }),
            Some(json!({ "type": "number" }))
        )
    );
    assert_eq!(
        pair("w::b"),
        (
            json!({ "type": "number" }),
            Some(json!({ "type": "string" }))
        )
    );
    assert_eq!(
        pair("w::c"),
        (
            json!({ "type": "boolean" }),
            Some(json!({ "type": "null" }))
        )
    );
    assert_eq!(pair("w::d"), (json!({ "const": "d" }), None));
}

#[test]
fn a_function_of_another_language_has_no_schema() {
    let go = "package main\n\
              \n\
              import (\n\
              \t\"context\"\n\
              \n\
              \tiii \"github.com/iii-hq/iii/sdk/packages/go/iii\"\n\
              )\n\
              \n\
              type Order struct{ ID string }\n\
              \n\
              func create(ctx context.Context, p Order) (Order, error) { return p, nil }\n\
              \n\
              func main() {\n\
              \tiii.Fn(create)\n\
              \tiii.Fn(func(ctx context.Context, p Order) (Order, error) { return p, nil }, iii.RegisterFunctionOptions{FunctionID: \"w::other\"})\n\
              }\n";
    let python = "from iii import fn\n\
                  \n\
                  class Order:\n\
                  \x20   id: str\n\
                  \n\
                  @fn\n\
                  def save(p: Order) -> Order:\n\
                  \x20   return p\n";
    let rust = "#[iii_sdk::function]\n\
                async fn keep(input: String) -> Result<String, Error> { Ok(input) }\n";
    for files in [
        vec![("main.go", go), ("go.mod", "module w\n\ngo 1.24\n")],
        vec![("worker.py", python)],
        vec![
            ("src/main.rs", rust),
            ("Cargo.toml", "[package]\nname = \"w\"\n"),
        ],
    ] {
        assert_eq!(schemas(&files), BTreeMap::new(), "{:?}", files[0].0);
    }
}

#[test]
fn aliases_that_share_members_are_read_once() {
    // A1 = A0 | A0, ..., A25 = A24 | A24: each alias is read once, not 2^25 times.
    let types: String = std::iter::once("type A0 = string".to_string())
        .chain((1..=25).map(|n| format!("type A{n} = A{} | A{}", n - 1, n - 1)))
        .collect::<Vec<_>>()
        .join("; ");
    let (done, wait) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let found = request(&types, "{ x: A25 }");
        let _ = done.send(found);
    });
    let found = wait
        .recv_timeout(std::time::Duration::from_secs(30))
        .expect("the scan ends in time");
    let found = schema(found);
    assert_eq!(found["$defs"].as_object().map(|defs| defs.len()), Some(26));
    assert_eq!(found["required"], json!(["x"]));
}

#[test]
fn a_type_parameter_of_a_function_around_the_handler_is_not_read() {
    for (around, line) in [
        ("function setup<T>() {", 3),
        ("const setup = <T,>() => {", 3),
        ("class Setup<T> { run() {", 3),
    ] {
        let close = if around.starts_with("class") {
            "}}"
        } else {
            "}"
        };
        let code = format!(
            "type T = string\n\
             {around}\n\
               iii.registerFunction('w::f', async (p: {{ a: T }}) => p)\n\
             {close}\n"
        );
        assert_eq!(
            warning(
                schemas(&[("worker.ts", &code)])
                    .remove("w::f")
                    .and_then(|s| s.request)
            ),
            format!("worker.ts:{line}: w::f has no request schema: `T` is a type parameter"),
            "{around}"
        );
    }
    // A parameter of another name leaves the type of the module.
    let code = "type T = string\n\
                function setup<U>() {\n\
                  iii.registerFunction('w::f', async (p: T) => p)\n\
                }\n";
    assert_eq!(
        schema(
            schemas(&[("worker.ts", code)])
                .remove("w::f")
                .and_then(|s| s.request)
        ),
        json!({ "type": "string" })
    );
    // A type in the function body is nearer than the parameter.
    let code = "function setup<T>() {\n\
                  type T = number\n\
                  iii.registerFunction('w::f', async (p: T) => p)\n\
                }\n";
    assert_eq!(
        schema(
            schemas(&[("worker.ts", code)])
                .remove("w::f")
                .and_then(|s| s.request)
        ),
        json!({ "type": "number" })
    );
}

#[test]
fn a_long_chain_of_aliases_is_nested_too_deep() {
    // A1500 = A1499 | undefined, ...: the walk for `undefined` stops at the depth limit too.
    let types: String = std::iter::once("type A0 = string".to_string())
        .chain((1..=1500).map(|n| format!("type A{n} = A{} | undefined", n - 1)))
        .collect::<Vec<_>>()
        .join("\n");
    let code = format!("{types}\niii.registerFunction('w::f', async (p: {{ x: A1500 }}) => p)\n");
    assert!(
        warning(
            schemas(&[("worker.ts", &code)])
                .remove("w::f")
                .and_then(|s| s.request)
        )
        .ends_with("is a type nested too deep")
    );
}

#[test]
fn an_alias_read_twice_for_undefined_keeps_its_answer() {
    let types =
        "type Inner = string | undefined; type Y = Inner | number; type Z = Inner | boolean";
    let found = schema(request(types, "{ y: Y; z: Z }"));
    assert_eq!(found.get("required"), None, "{found}");
}

#[test]
fn a_loop_of_aliases_with_two_members_ends() {
    // Not valid TypeScript, and the scan still ends in time.
    let (done, wait) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = done.send(request("type L = L | L", "{ x: L }"));
    });
    wait.recv_timeout(std::time::Duration::from_secs(30))
        .expect("the scan ends in time");
}

#[test]
fn an_alias_cut_by_the_depth_limit_is_walked_again_nearer() {
    // In the walk of `Root`, `A1` is first reached past the depth limit
    // (through `A32`), then near the top: there it can be `undefined`.
    let types: String = std::iter::once("type A0 = string | undefined".to_string())
        .chain((1..=32).map(|n| format!("type A{n} = A{} | null", n - 1)))
        .chain(std::iter::once(
            "type Root = A32 | A1 | { next: Root }".to_string(),
        ))
        .collect::<Vec<_>>()
        .join("; ");
    let found = schema(request(&types, "{ seed: A1; chain: A32; root: Root }"));
    let next = found["$defs"]["Root"]["anyOf"]
        .as_array()
        .and_then(|members| members.iter().find(|m| m.get("properties").is_some()))
        .cloned()
        .unwrap_or(Value::Null);
    assert_eq!(
        next,
        json!({ "properties": { "next": { "$ref": "#/$defs/Root" } }, "type": "object" }),
        "{found}"
    );
}
