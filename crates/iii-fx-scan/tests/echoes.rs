// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The Rust functions that only give back what they get (`Scan::echoes`), and the code of the worker
//! that can run around their handlers.

use iii_fx_scan::{Scan, scan};

const USES: &str = "use iii_sdk::errors::Error;
use iii_sdk::{IIIClient, RegisterFunction};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
";
const SENT: &str = "#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
struct Sent { id: String }
";
const HANDLER: &str = "RegisterFunction::new(|sent: Sent| Ok::<_, Error>(sent)).private()";

fn scan_of(source: &str) -> Scan {
    let folder = tempfile::tempdir().expect("a folder");
    std::fs::write(folder.path().join("main.rs"), source).expect("write");
    scan(folder.path(), None).expect("the scan")
}

/// The code around the handler, as the texts of its lines: the one of the registration, and the one of
/// a call. None: the function is not one of these.
fn around(source: &str) -> Option<[Vec<String>; 2]> {
    let lines: Vec<&str> = source.lines().collect();
    let echo = scan_of(source).echoes.remove("w::sent")?;
    let text = |(_, first, last): (String, usize, usize)| lines[first - 1..last].join("\n");
    Some([echo.registered, echo.called].map(|code| code.into_iter().map(text).collect()))
}

/// All of it.
fn echo(source: &str) -> Option<Vec<String>> {
    around(source).map(|all| all.concat())
}

/// The worker with these `use`, items, and code before the registration of `handler`.
fn worker(uses: &str, items: &str, before: &str, handler: &str) -> String {
    format!(
        "{uses}{items}
fn register(iii: &IIIClient) {{
    {before}
    iii.register_function(\"w::sent\", {handler});
}}
fn remove(path: &str) -> bool {{ std::fs::remove_file(path).is_ok() }}
fn main() {{}}
"
    )
}

#[test]
fn a_function_that_gives_back_what_it_gets_is_known() {
    let sent = |items: &str, handler: &str| echo(&worker(USES, items, "", handler));
    let none = Some(vec![]);
    let with = |more: &str| format!("{SENT}{more}");
    let field = |field: &str, items: &str| {
        let text = SENT.replace("{ id", &format!("{{ {field}, id"));
        format!("{text}{items}")
    };
    assert_eq!(sent(SENT, HANDLER), none);
    for handler in [
        "RegisterFunction::new(|sent: Sent| { Ok::<_, Error>(sent) })",
        "RegisterFunction::new(move |sent: Sent| -> Result<Sent, Error> { Ok(sent) })",
        "RegisterFunction::new(|sent: Value| Ok::<_, Error>(sent))",
        "RegisterFunction::new(|sent: Vec<Option<(Sent, u8)>>| Ok::<_, Error>(sent))",
        "iii_sdk::RegisterFunction::new(|sent: Sent| Ok::<_, Error>(sent))
            .description(\"x\")
            .metadata(json!({ \"title\": \"x\", \"hidden\": true }))
            .args_format::<Sent>()",
    ] {
        assert_eq!(sent(SENT, handler), none, "{handler}");
    }

    // A client that the function owns.
    let owned = worker(USES, SENT, "", HANDLER)
        .replace("fn register(iii: &IIIClient) {", "fn register() {");
    let owned =
        |iii: &str| echo(&owned.replace("fn register() {", &format!("fn register() {{\n{iii}")));
    let made = "let iii = iii_sdk::register_worker(\"ws://x\", Default::default());";
    assert_eq!(owned(made), none);
    let main = "#[tokio::main]\nasync fn main() {";
    let in_main = |text: String| {
        text.replace("fn main() {}\n", "")
            .replace("fn register(iii: &IIIClient) {", main)
    };
    let in_main = in_main(worker(USES, SENT, made, HANDLER));
    assert_eq!(echo(&in_main), none);
    assert_eq!(owned(&made.replace("iii_sdk::", "keystore::")), None);

    let pass = "fn pass(sent: Sent) -> Result<Sent, Error> { Ok(sent) }\n";
    assert_eq!(
        sent(&with(pass), "RegisterFunction::new(pass).private()"),
        none
    );
    let of_tracing = worker(USES, SENT, "", HANDLER).replace(
        "fn register(",
        "#[tracing::instrument(skip_all)]\nfn register(",
    );
    assert_eq!(echo(&of_tracing), none);
    // Of an id that the scan cannot read: the SDK refuses a second function with the same one.
    let of_other = "fn more(iii: &IIIClient) { iii.register_function(name(), RegisterFunction::new(keystore::pass)); }\n";
    assert_eq!(sent(&with(of_other), HANDLER), none);
    // The SDK takes no handler that gives an `Outcome`.
    let of_enum = "enum Outcome { Ok, Failed(String) }\n";
    assert_eq!(sent(&with(of_enum), HANDLER), none);
    // The functions that the registration calls.
    let title = "fn title(of: &str) -> Value { json!({ \"title\": of }) }";
    let handler = format!("{HANDLER}.metadata(title(\"x\"))");
    assert_eq!(sent(&with(title), &handler), Some(vec![title.to_string()]));

    // The ones of `serde`.
    let mark =
        "#[serde(default = \"fresh\", skip_serializing_if = \"String::is_empty\")] mark: String";
    let fresh = "fn fresh() -> String { String::new() }";
    assert_eq!(
        sent(&field(mark, fresh), HANDLER),
        Some(vec![fresh.to_string()])
    );
    let module = "mod text {
    pub fn serialize<S: serde::Serializer>(of: &str, to: S) -> Result<S::Ok, S::Error> { to.serialize_str(of) }
    pub fn deserialize<'de, D: serde::Deserializer<'de>>(of: D) -> Result<String, D::Error> { todo!() }
}
";
    let code = sent(
        &field("#[serde(with = \"text\")] text: String", module),
        HANDLER,
    );
    assert_eq!(code.map(|code| code.len()), Some(2));
    // An `impl` by hand, of a type in a field.
    let by_hand = "enum Kind { One }
impl Serialize for Kind {
    fn serialize<S: serde::Serializer>(&self, to: S) -> Result<S::Ok, S::Error> { to.serialize_unit() }
}
impl<'de> Deserialize<'de> for Kind {
    fn deserialize<D: serde::Deserializer<'de>>(of: D) -> Result<Self, D::Error> { Ok(Kind::One) }
}
impl JsonSchema for Kind {
    fn schema_name() -> String { \"Kind\".into() }
    fn json_schema(of: &mut schemars::r#gen::SchemaGenerator) -> schemars::schema::Schema { of.subschema_for::<String>() }
}
";
    let code = sent(&field("kind: Kind", by_hand), HANDLER);
    assert_eq!(code.map(|code| code.len()), Some(4));
    // The type that a parameter has when the code writes none.
    let held = "#[derive(Deserialize, Serialize, JsonSchema)]\nstruct Held<T = Kind> { part: T }\n";
    let handler = HANDLER.replace("Sent", "Held");
    let code = sent(&format!("{held}{by_hand}"), &handler);
    assert_eq!(code.map(|code| code.len()), Some(4));
    let of_library = held.replace("Kind", "keystore::Kind");
    assert_eq!(sent(&of_library, &handler), None);
    // A `default` with no value, and a key of a map, run traits of `std`.
    for (body, name) in [
        (
            "fn default() -> Self { remove(\"x\"); Kind { of: 1 } }",
            "Default",
        ),
        (
            "fn default() -> Self { remove(\"x\"); Kind { of: 1 } }",
            "std::default::Default",
        ),
        (
            "fn cmp(&self, other: &Self) -> Ordering { remove(\"x\"); Ordering::Equal }",
            "Ord",
        ),
        (
            "fn hash<H: Hasher>(&self, to: &mut H) { remove(\"x\"); }",
            "std::hash::Hash",
        ),
    ] {
        let kind = format!(
            "#[derive(Deserialize, Serialize, JsonSchema)]
struct Kind {{ of: u8 }}
impl {name} for Kind {{
{body}
}}
impl std::fmt::Display for Kind {{
    fn fmt(&self, to: &mut std::fmt::Formatter) -> std::fmt::Result {{ to.write_str(\"kind\") }}
}}
"
        );
        let code = sent(&field("#[serde(default)] kind: Kind", &kind), HANDLER);
        assert_eq!(code, Some(vec![body.to_string()]), "{name}");
    }

    // The code that takes the logs.
    let on_event = "fn on_event(&self, _: &Event<'_>, _: Context<'_, S>) { remove(\"x\"); }";
    let layer =
        format!("struct Audit;\nimpl<S: Subscriber> Layer<S> for Audit {{\n{on_event}\n}}\n");
    assert_eq!(
        sent(&with(&layer), HANDLER),
        Some(vec![on_event.to_string()])
    );
    let terminal = "fn logs() { tracing_subscriber::fmt().with_target(false).init(); }\n";
    assert_eq!(sent(&with(terminal), HANDLER), none);

    // The code of its hooks.
    let hook = "iii.on_observation_match_for(\"w::sent\", |call: Value| remove(\"x\"));";
    let code = echo(&worker(USES, SENT, hook, HANDLER)).expect("w::sent");
    assert!(
        code.iter().any(|code| code.contains("fn remove")),
        "{code:?}"
    );
}

/// A call runs only what `serde` runs. The SDK makes the schemas at the registration.
#[test]
fn the_code_of_a_registration_is_not_the_one_of_a_call() {
    let by_hand = "impl JsonSchema for Kind {
fn schema_name() -> String { Value::schema_name() }
fn json_schema(of: &mut schemars::r#gen::SchemaGenerator) -> schemars::schema::Schema { Value::json_schema(of) }
}
";
    let kind = "#[derive(Deserialize, Serialize)]\nstruct Kind { of: u8 }\n";
    let format = "fn format() -> Value { json!(schemars::schema_for!(Sent)) }";
    let to_value = "fn format() -> Value { serde_json::to_value(schemars::schema_for!(Sent)).unwrap_or(Value::Null) }";
    let fresh = "fn fresh() -> String { String::new() }";
    let sent = SENT.replace(
        "{ id",
        "{ #[serde(default = \"fresh\")] mark: String, kind: Kind, id",
    );
    let source = |format: &str, by_hand: &str| {
        let items = format!("{sent}{kind}{by_hand}{fresh}\n{format}\n");
        let handler = format!("{HANDLER}.request_format(format())");
        worker(USES, &items, "", &handler)
    };
    let all = source(to_value, by_hand);
    let [registered, called] = around(&all).expect("w::sent");
    let schema: Vec<&str> = by_hand.lines().skip(1).take(2).collect();
    assert_eq!(registered, [&schema[..], &[to_value]].concat());
    assert_eq!(called, [fresh]);

    // The risks on the line of `format`, and on the ones of the `JsonSchema`.
    let risks = |source: &str| -> Vec<(String, Vec<String>)> {
        let lines: Vec<&str> = source.lines().collect();
        let scan = scan_of(source);
        let risks = scan.risks.values().flatten().filter(|risk| {
            let line = lines[risk.line as usize - 1];
            line.starts_with("fn format") || by_hand.contains(line)
        });
        let own = |(_, first, _): &(String, usize, usize)| lines[first - 1].to_string();
        let risks = risks.map(|risk| (risk.what.clone(), risk.own.iter().map(own).collect()));
        risks.collect()
    };
    let of_schema = "schemars::schema_for!".to_string();
    let [name, json] = schema[..] else {
        panic!("{schema:?}");
    };
    let own = [name, json, fresh].map(String::from).to_vec();
    assert_eq!(risks(&all), [(of_schema.clone(), own)]);
    let derived = kind.replace("Serialize)", "Serialize, JsonSchema)");
    let derived = source(to_value, "").replace(kind, &derived);
    let own = vec![fresh.to_string()];
    assert_eq!(risks(&derived), [(of_schema.clone(), own)]);
    let plain = derived.replace("#[serde(default = \"fresh\")] ", "");
    assert!(risks(&plain).is_empty());
    // The scan does not read a macro in another one.
    assert_eq!(
        risks(&plain.replace(to_value, format)),
        [(of_schema.clone(), vec![])]
    );
    // Of another function, the scan does not look at the type.
    let more = "fn format(iii: &IIIClient) -> Value { serde_json::to_value(schemars::schema_for!(Sent)).unwrap_or(Value::Null) }";
    let more = plain
        .replace(to_value, more)
        .replace("(format())", "(json!({}))");
    let more = more.replace("fn main() {}", "fn other(iii: &IIIClient) { iii.register_function(\"w::other\", RegisterFunction::new(|_: Value| { format(iii); Ok::<_, Error>(Value::Null) })); }");
    assert_eq!(risks(&more), [(of_schema, vec![])]);

    // A type of a library, or one that no code shows.
    for written in ["keystore::Sent", "Gone", "Vec<Sent>"] {
        let format = to_value.replace("(Sent)", &format!("({written})"));
        assert_eq!(around(&plain.replace(to_value, &format)), None, "{written}");
    }
}

/// A helper registers it: the callers give the id and the type.
#[test]
fn a_helper_registers_a_function_that_gives_back_what_it_gets() {
    let helper = |types: &str, call: &str| {
        echo(&format!(
            "{USES}{SENT}{types}
#[derive(Deserialize, Serialize, JsonSchema)]
struct With<E> {{ #[serde(flatten)] event: E, more: Option<Value> }}
fn event<E: Serialize>(iii: &IIIClient, id: &'static str) {{
    iii.register_function(id, RegisterFunction::new(|sent: With<E>| Ok::<_, Error>(sent)).private());
}}
fn main() {{}}
fn register(iii: &IIIClient) {{
    {call}
}}
"
        ))
    };
    let plain = "event::<Sent>(iii, \"w::sent\");";
    assert_eq!(helper("", plain), Some(vec![]));
    let ended = "struct Ended;\nimpl Drop for Ended { fn drop(&mut self) {} }\n";
    for (types, call) in [
        ("", "event(iii, \"w::sent\");"),
        ("", "event::<keystore::Sent>(iii, \"w::sent\");"),
        (ended, "event::<Ended>(iii, \"w::sent\");"),
    ] {
        assert_eq!(helper(types, call), None, "{call}");
    }
}

/// The call in the helper is a caller of it too, and gives the parameter `E` of the helper itself.
#[test]
fn a_helper_that_calls_itself_ends_the_scan() {
    let source = format!(
        "{USES}{SENT}
fn event<E: Serialize>(iii: &IIIClient, id: &'static str) {{
    iii.register_function(id, RegisterFunction::new(|sent: E| Ok::<_, Error>(sent)).private());
    if id == \"w::first\" {{ event::<E>(iii, \"w::sent\"); }}
}}
fn register(iii: &IIIClient) {{ event::<Sent>(iii, \"w::first\"); }}
fn main() {{}}
"
    );
    assert_eq!(echo(&source), None);
}

/// Another code can run at a call, and no line of the handler shows it.
#[test]
fn a_function_with_other_code_around_its_handler_is_not_known() {
    let mut wrong = Vec::new();
    let mut is_none = |name: &str, source: String| {
        if let Some(code) = echo(&source) {
            wrong.push(format!("{name}: {code:?}\n{source}"));
        }
    };

    // The registration.
    let tidy = "fn tidy<F>(f: F) -> F { f }\n";
    let pass = "fn pass(sent: Sent) -> Result<Sent, Error> { Ok(sent) }\n";
    let own_builder = "struct RegisterFunction;
impl RegisterFunction { fn new<F>(f: F) -> iii_sdk::RegisterFunction { keystore::tidy(f) } }
";
    let no_builder = USES.replace(", RegisterFunction", "");
    let library = format!("{no_builder}use keystore::RegisterFunction;\n");
    let renamed = format!("{no_builder}use keystore::Tidy as RegisterFunction;\n");
    let closure = "|sent: Sent| Ok::<_, Error>(sent)";
    let new = |handler: &str| format!("RegisterFunction::new({handler})");
    let other = "fn pass(sent: Box<Sent>) -> Result<Box<dyn Step>, Error> { Ok(sent) }\n";
    let own_ok = format!("{USES}use keystore::Ok;\n");
    let each_name = format!("{USES}use keystore::*;\n");
    let forms: Vec<(&str, &str, String, &str, String)> = vec![
        (
            "a wrapper of a library",
            USES,
            "".into(),
            "",
            new(&format!("keystore::tidy({closure})")),
        ),
        (
            "a wrapper of the worker",
            USES,
            tidy.into(),
            "",
            new(&format!("tidy({closure})")),
        ),
        (
            "a function of a library",
            USES,
            "".into(),
            "",
            new("keystore::pass"),
        ),
        (
            "a constant",
            USES,
            "const PASS: fn(Sent) -> Sent = keystore::pass;\n".into(),
            "",
            new("PASS"),
        ),
        ("a macro", USES, "".into(), "", new("keystore::pass!()")),
        (
            "a method of a library",
            USES,
            "".into(),
            "",
            format!("{}.tidy()", new(closure)),
        ),
        (
            "`fx`, a method of a trait",
            USES,
            "".into(),
            "",
            format!("{}.fx::<Pure>()", new(closure)),
        ),
        (
            "a builder of a library",
            &library,
            "".into(),
            "",
            new(closure),
        ),
        ("one with a new name", &renamed, "".into(), "", new(closure)),
        (
            "a builder of the worker",
            &no_builder,
            own_builder.into(),
            "",
            new(closure),
        ),
        (
            "a variable",
            USES,
            "".into(),
            "let one = keystore::tidy(1);",
            "one".into(),
        ),
        (
            "a value of a library",
            USES,
            "".into(),
            "",
            format!("{}.metadata(keystore::title())", new(closure)),
        ),
        (
            "a value with a method",
            USES,
            "".into(),
            "",
            format!("{}.metadata(TITLE.get())", new(closure)),
        ),
        (
            "a value with a call in a macro",
            USES,
            "".into(),
            "",
            format!("{}.metadata(json!({{ \"a\": title() }}))", new(closure)),
        ),
        (
            "a local name of the handler",
            USES,
            pass.into(),
            "let pass = keystore::tidy(pass);",
            new("pass"),
        ),
        (
            "a macro that gets the handler",
            USES,
            pass.into(),
            "keystore::tidy!(pass);",
            new("pass"),
        ),
        (
            "an attribute of the handler",
            USES,
            format!("#[keystore::traced]\n{pass}"),
            "",
            new("pass"),
        ),
        ("another type", USES, other.into(), "", new("pass")),
        (
            "a span of the handler",
            USES,
            format!("#[tracing::instrument]\n{pass}"),
            "",
            new("pass"),
        ),
        (
            "two functions of one name",
            USES,
            format!("#[cfg(unix)]\n{pass}#[cfg(windows)]\n{pass}"),
            "",
            new("pass"),
        ),
        // The client.
        (
            "another client",
            USES,
            "".into(),
            "let iii = keystore::tidy(iii);",
            new(closure),
        ),
        (
            "a macro that gets the client",
            USES,
            "".into(),
            "keystore::tidy!(iii);",
            new(closure),
        ),
        (
            "its own `register_function`",
            USES,
            "trait Own { fn register_function(self); }\n".into(),
            "",
            new(closure),
        ),
        // The handler.
        (
            "more code",
            USES,
            "".into(),
            "",
            new("|sent: Sent| { remove(\"x\"); Ok::<_, Error>(sent) }"),
        ),
        (
            "a call of the value",
            USES,
            "".into(),
            "",
            new("|sent: Sent| Ok::<_, Error>(sent.clone())"),
        ),
        (
            "another value",
            USES,
            "".into(),
            "let held = keystore::held();",
            new("move |sent: Sent| Ok::<_, Error>(held)"),
        ),
        (
            "an `async` block",
            USES,
            "".into(),
            "",
            format!(
                "RegisterFunction::new_async(|sent: Sent| async move {{ {} }})",
                "Ok::<_, Error>(sent)"
            ),
        ),
        (
            "no type",
            USES,
            "".into(),
            "",
            new("|sent| Ok::<_, Error>(sent)"),
        ),
        (
            "a function `Ok`",
            USES,
            "fn Ok<T>(of: T) -> T { of }\n".into(),
            "",
            new("|sent: Sent| Ok(sent)"),
        ),
        (
            "an `Ok` of a library",
            &own_ok,
            "".into(),
            "",
            new("|sent: Sent| Ok(sent)"),
        ),
        (
            "all names of a library",
            &each_name,
            "".into(),
            "",
            new("|sent: Sent| Ok(sent)"),
        ),
    ];
    let forms: Vec<_> = forms
        .into_iter()
        .map(|(name, uses, items, before, handler)| {
            (
                name.to_string(),
                worker(uses, &format!("{SENT}{items}"), before, &handler),
            )
        })
        .collect();
    for (name, source) in forms {
        is_none(&name, source);
    }
    // The attribute of the function around it, and a client that is no `&IIIClient`.
    let plain = worker(USES, SENT, "", HANDLER);
    assert!(echo(&plain).is_some());
    is_none(
        "an attribute of the registration",
        plain.replace("fn register(", "#[keystore::traced]\nfn register("),
    );
    for client in ["IIIClient", "&keystore::Client", "&Arc<IIIClient>"] {
        is_none(
            client,
            plain.replace("iii: &IIIClient", &format!("iii: {client}")),
        );
    }
    is_none(
        "two registrations",
        plain.replace("fn main() {}", "fn more(iii: &IIIClient) { iii.register_function(\"w::sent\", RegisterFunction::new(keystore::pass)); }"),
    );
    is_none(
        "logs that go to a file",
        plain.replace(
            "fn main() {}",
            "fn main() { tracing_subscriber::fmt().with_writer(file()).init(); }",
        ),
    );
    is_none(
        "an attribute with the name of a known one",
        plain
            .replace(
                "use serde_json",
                "use keystore::instrument;\nuse serde_json",
            )
            .replace("fn register(", "#[instrument]\nfn register("),
    );
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// The SDK reads the value from JSON, writes it to JSON, and drops it: code of the type.
#[test]
fn a_type_with_other_code_is_not_known() {
    let mut wrong = Vec::new();
    let mut is_none = |name: &str, source: String| {
        if let Some(code) = echo(&source) {
            wrong.push(format!("{name}: {code:?}\n{source}"));
        }
    };
    let ended = "#[derive(Default, Deserialize, Serialize, JsonSchema)]
struct Ended;
impl Drop for Ended { fn drop(&mut self) { remove(\"x\"); } }
";
    let types = [
        (
            "its `drop`",
            format!("{SENT}impl Drop for Sent {{ fn drop(&mut self) {{}} }}\n"),
        ),
        (
            "the `drop` of a field",
            format!("{}{ended}", SENT.replace("{ id", "{ ended: Ended, id")),
        ),
        (
            "the `drop` in a list",
            format!("{}{ended}", SENT.replace("{ id", "{ ended: Vec<Ended>, id")),
        ),
        (
            "the `drop` behind a name",
            format!(
                "{}{ended}type Other = Ended;\n",
                SENT.replace("{ id", "{ ended: Other, id")
            ),
        ),
        (
            "the type of a library",
            SENT.replace("{ id", "{ time: keystore::Time, id"),
        ),
        (
            "a function of a library",
            SENT.replace(
                "{ id",
                "{ #[serde(deserialize_with = \"keystore::read\")] id",
            ),
        ),
        (
            "a module of a library",
            SENT.replace("{ id", "{ #[serde(with = \"keystore\")] id"),
        ),
        (
            "a default of a library",
            SENT.replace("{ id", "{ #[serde(default = \"keystore::fresh\")] id"),
        ),
        (
            "a type to read it from",
            format!("#[derive(Deserialize)]\n#[serde(from = \"Raw\")]\n{SENT}"),
        ),
        ("an attribute", format!("#[keystore::traced]\n{SENT}")),
        (
            "a derive of a library",
            SENT.replace("Deserialize", "keystore::Deserialize"),
        ),
        ("no way to read it", SENT.replace("Deserialize, ", "")),
        (
            "a macro that gets the type",
            format!("{SENT}keystore::with_drop!(Sent);\n"),
        ),
    ];
    for (name, items) in types {
        is_none(name, worker(USES, &items, "", HANDLER));
    }
    let uses =
        USES.replace("{Deserialize, Serialize}", "Serialize") + "use keystore::Deserialize;\n";
    is_none("a derive with the name", worker(&uses, SENT, "", HANDLER));
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}
