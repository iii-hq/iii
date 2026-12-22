// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The parts of the seal compiler. The cases of `tests/fx/seal` (`tests/fx_seal.rs`) test it
//! whole.

use std::collections::BTreeMap;
use std::num::NonZeroU16;

use iii_sandbox_contract::{SealDestination, SealHost};
use serde_json::json;

use super::address::Origin;
use super::path::{Base, fold, normalize, overlap, reserved};
use super::*;

fn engine() -> SealDestination {
    SealDestination {
        host: SealHost::try_from("100.96.0.1".to_string()).unwrap(),
        port: NonZeroU16::new(49134).unwrap(),
    }
}

fn compile_with(
    interface: &serde_json::Value,
    ceiling: Ceiling,
    env: &BTreeMap<String, String>,
) -> Result<CompiledSeal, Vec<SealDiagnostic>> {
    let bytes = serde_json::to_vec(interface).unwrap();
    let config = json!({});
    let engine = engine();
    compile(&SealInput {
        interface: InterfaceSource::Bytes(&bytes),
        provenance: Provenance::PathCurrent,
        ceiling,
        env,
        config: &config,
        grant_config: &config,
        operator_config: &config,
        paths: PathBase {
            compose_dir: "/home/op/shop",
            home: Some("/home/op"),
        },
        engine: &engine,
        listener_ports: &[],
        library: &[],
        protected: &[],
    })
}

fn one_item(item: serde_json::Value) -> serde_json::Value {
    json!({"worker": "w", "functions": [{"id": "w::f", "effects": [item]}]})
}

#[test]
fn only_a_trusted_author_or_an_operator_value_places_a_path() {
    for (ceiling, origin, may) in [
        (Ceiling::Confirmed, Origin::Fixed, true),
        (Ceiling::Confirmed, Origin::Default, true),
        (Ceiling::Confirmed, Origin::Operator, true),
        (Ceiling::SelfDeclared, Origin::Fixed, false),
        (Ceiling::SelfDeclared, Origin::Default, false),
        (Ceiling::SelfDeclared, Origin::Operator, true),
    ] {
        assert_eq!(
            author_may_place(ceiling, origin),
            may,
            "{ceiling:?} {origin:?}"
        );
    }
}

#[test]
fn a_path_resolves_as_worker_paths_does() {
    let base = Base::new("/home/op/shop/", Some("/home/op")).unwrap();
    for (value, want) in [
        ("/srv/x", "/srv/x"),
        ("/srv//x/./y/", "/srv/x/y"),
        ("data", "/home/op/shop/data"),
        ("./data", "/home/op/shop/data"),
        (".", "/home/op/shop"),
        ("~", "/home/op"),
        ("~/notes", "/home/op/notes"),
        ("~user/x", "/home/op/shop/~user/x"),
    ] {
        assert_eq!(base.resolve(value).as_deref(), Ok(want), "{value}");
    }
    assert_eq!(base.resolve(""), Err(DiagnosticCode::ValueEmpty));
    assert_eq!(base.resolve("a/../b"), Err(DiagnosticCode::PathParent));
    assert_eq!(base.resolve("a\0b"), Err(DiagnosticCode::PathInvalid));
    let no_home = Base::new("/p", Some("relative")).unwrap();
    assert_eq!(
        no_home.resolve("~/x"),
        Err(DiagnosticCode::PathRelativeHome)
    );
    assert!(Base::new("relative", None).is_none());
    assert!(Base::new("C:\\shop", None).is_none());
    assert!(Base::new("/a/../b", None).is_none());
}

#[test]
fn reserved_and_overlapping_paths_go_part_by_part() {
    assert_eq!(reserved("/"), Some("/"));
    assert_eq!(reserved("/tmp"), Some("/tmp"));
    assert_eq!(reserved("/usr/local/x"), Some("/usr"));
    assert_eq!(reserved("/library"), None);
    assert_eq!(reserved("/tmpfiles/x"), None);
    assert!(overlap("/a/b", "/a"));
    assert!(overlap("/a", "/a/b"));
    assert!(!overlap("/a/bc", "/a/b"));
    assert_eq!(normalize("/a/b/"), Ok("/a/b".into()));
    // The contract reads `\` as a separator when it looks for `..`.
    assert_eq!(normalize("/srv/a\\..\\b"), Err(DiagnosticCode::PathParent));
    assert_eq!(normalize("/srv/a\\b"), Ok("/srv/a\\b".into()));
}

#[test]
fn a_path_to_keep_clear_of_folds_its_parent_parts() {
    assert_eq!(fold("/p", "/p/../secrets.env"), "/secrets.env");
    assert_eq!(fold("/p", ".env"), "/p/.env");
    assert_eq!(fold("/p", "./a/./b/../c"), "/p/a/c");
    assert_eq!(fold("/p", "/../.."), "/");
}

#[test]
fn only_the_override_of_the_compose_file_is_an_operator_value() {
    let values = |config: serde_json::Value, operator: serde_json::Value| {
        let env = BTreeMap::new();
        let values = address::Values::new(&env, &config, &config, &operator);
        let source = interface::Source::Keyed {
            key: KeyRef::Config("a.dir".into()),
            default: Some("fallback".into()),
        };
        values.get(&source)
    };
    let set = json!({"a": {"dir": "/srv/x"}});
    assert_eq!(
        values(set.clone(), set.clone()),
        Ok(("/srv/x".into(), Origin::Operator))
    );
    assert_eq!(
        values(set.clone(), json!({})),
        Ok(("/srv/x".into(), Origin::Default))
    );
    let other = json!({"a": {"dir": "/srv/y"}});
    assert_eq!(values(set, other), Ok(("/srv/x".into(), Origin::Default)));
    assert_eq!(
        values(json!({}), json!({})),
        Ok(("fallback".into(), Origin::Default))
    );
    assert_eq!(
        values(json!({"a": {"dir": null}}), json!({})),
        Ok(("fallback".into(), Origin::Default))
    );
    assert_eq!(
        values(json!({"a": {"dir": {"x": "y"}}}), json!({})),
        Err(DiagnosticCode::ValueNotText)
    );
    assert_eq!(
        values(json!({"a": {"dir": ["/x"]}}), json!({})),
        Err(DiagnosticCode::ValueNotText)
    );
    for empty in [json!({"a": {"dir": {}}}), json!({"a": {"dir": {"x": {}}}})] {
        assert_eq!(values(empty, json!({})), Err(DiagnosticCode::ValueNotText));
    }
}

/// A value that the stored entry sets, which a sealed worker may write itself, places no grant:
/// a key reads a value only when the configuration without the stored value (package defaults
/// and config_override) gives the same one, the type's default applied.
#[test]
fn a_stored_value_never_places_a_grant() {
    let values = |config: serde_json::Value, grant: serde_json::Value| {
        let env = BTreeMap::new();
        let operator = json!({});
        let values = address::Values::new(&env, &config, &grant, &operator);
        let source = interface::Source::Keyed {
            key: KeyRef::Config("a.dir".into()),
            default: Some("fallback".into()),
        };
        values.get(&source)
    };
    let stored = DiagnosticCode::StoredValue;
    let set = |dir: serde_json::Value| json!({"a": {"dir": dir}, "buckets": {"b1": {"x": 1}}});
    // A key the stored value adds, changes, empties, removes to null, or makes a mapping.
    for (config, grant) in [
        (set(json!("/srv/x")), json!({})),
        (set(json!("/srv/x")), set(json!("/srv/y"))),
        (set(json!("")), json!({})),
        (set(json!(null)), set(json!("/srv/y"))),
        (set(json!({"x": "y"})), set(json!("/srv/y"))),
        (json!("scalar"), set(json!("/srv/y"))),
    ] {
        assert_eq!(
            values(config.clone(), grant.clone()),
            Err(stored.clone()),
            "{config} {grant}"
        );
    }
    // The same value, the stored one equal to the type's default, or another key of the entry.
    assert_eq!(
        values(set(json!("/srv/x")), json!({"a": {"dir": "/srv/x"}})),
        Ok(("/srv/x".into(), Origin::Default))
    );
    assert_eq!(
        values(set(json!("fallback")), json!({})),
        Ok(("fallback".into(), Origin::Default))
    );
    assert_eq!(
        values(json!({"buckets": {"b1": {"x": 1}}}), json!({})),
        Ok(("fallback".into(), Origin::Default))
    );
    // Both not a text: the old diagnostic, not this one.
    assert_eq!(
        values(set(json!(["/x"])), set(json!(["/x"]))),
        Err(DiagnosticCode::ValueNotText)
    );
}

#[test]
fn a_reserved_env_name_is_never_read() {
    let item = json!({"kind": "get", "name": "w:U", "place": {"env": "III_URL"}});
    let env = BTreeMap::from([("III_URL".to_string(), "http://engine.example".to_string())]);
    let problems = compile_with(&one_item(item), Ceiling::Confirmed, &env).unwrap_err();
    assert_eq!(problems.len(), 1);
    assert_eq!(problems[0].code, DiagnosticCode::KeyReserved);
}

#[test]
fn the_digest_names_the_configuration() {
    let item =
        json!({"kind": "post", "name": "w:A", "place": {"host": "API.example", "port": 443}});
    let env = BTreeMap::new();
    let a = compile_with(&one_item(item.clone()), Ceiling::Confirmed, &env).unwrap();
    let b = compile_with(&one_item(item), Ceiling::Confirmed, &env).unwrap();
    assert_eq!(a.digest, b.digest);
    assert!(a.digest.starts_with("sha256:") && a.digest.len() == 7 + 64);
    assert_eq!(a.network[1].host.as_str(), "api.example");
    let other =
        json!({"kind": "post", "name": "w:A", "place": {"host": "api.example", "port": 8443}});
    let c = compile_with(&one_item(other), Ceiling::Confirmed, &env).unwrap();
    assert_ne!(a.digest, c.digest);
}

/// A `*` gives a place for each entry of a map that the author ships, so a small package can
/// ask for many: the seal, its notes and a refusal stay small.
#[test]
fn many_places_give_a_small_seal() {
    let compile = |types: usize, name: &str, shipped: &serde_json::Value| {
        let items: Vec<_> = (0..types)
            .map(|n| {
                let place = json!({"config": format!("dbs.*.k{n}")});
                json!({"kind": "connect", "name": format!("w:{name}{n}"), "place": place})
            })
            .collect();
        let interface = json!({"worker": "w", "functions": [{"id": "w::f", "effects": items}]});
        let (bytes, env, engine) = (interface.to_string(), BTreeMap::new(), engine());
        compile(&SealInput {
            interface: InterfaceSource::Bytes(bytes.as_bytes()),
            provenance: Provenance::PathCurrent,
            ceiling: Ceiling::SelfDeclared,
            env: &env,
            config: shipped,
            grant_config: shipped,
            operator_config: &json!({}),
            paths: PathBase {
                compose_dir: "/home/op/shop",
                home: None,
            },
            engine: &engine,
            listener_ports: &[],
            library: &[],
            protected: &[],
        })
    };
    let entries: serde_json::Map<_, _> = (0..256).map(|n| (format!("e{n}"), json!({}))).collect();
    let shipped = json!({"dbs": entries});
    for (types, name) in [(20, String::new()), (2, "x".repeat(20_000))] {
        let seal = compile(types, &name, &shipped).unwrap();
        let size = serde_json::to_vec(&seal).unwrap().len();
        assert!(size < 200 * 1024, "{size}");
        let named = seal.left_out.len();
        assert!(named <= left_out::MAX_PLACES, "{named}");
        assert_eq!(named + seal.left_out_more, types * 256);
        let last = left_out::notices(&seal.left_out, seal.left_out_more)
            .pop()
            .unwrap();
        let shown = named.min(checks::MAX_LISTED);
        let others = types * 256 - shown;
        assert_eq!(
            last,
            format!(
                "left out of the seal: {others} more; compose::status lists {named} and counts the others"
            )
        );
    }
    // 2,000 types with 256 entries each: over the limit of one worker.
    let refused = compile(2_000, "", &shipped).unwrap_err();
    let text = refused[0].to_string();
    assert!(text.contains("too many places"), "{text}");
}

/// A configuration that is a list at its root has no key, and is not an empty one: the list of the
/// operator refuses the start. The same for a text where the map of a `*` must be.
#[test]
fn a_configuration_that_is_a_list_is_not_an_empty_one() {
    let in_list = "is in a list, and a seal does not read lists";
    let list = json!([{"url": "http://localhost:9000"}]);
    for (config, key, why) in [
        (&list, "0.url", in_list),
        (&list, "*.url", in_list),
        (&list, "0.dbs.*.url", in_list),
        (&json!("CANARY"), "*.url", "does not hold a map"),
    ] {
        for default in [None, Some("redis://cache.example:6379")] {
            let mut item = json!({"kind": "connect", "name": "w:A", "place": {"config": key}});
            if let Some(default) = default {
                item["place"]["default"] = json!(default);
            }
            let bytes = serde_json::to_vec(&one_item(item)).unwrap();
            let compiled = |operator_config: &serde_json::Value| {
                let (env, engine) = (BTreeMap::new(), engine());
                compile(&SealInput {
                    interface: InterfaceSource::Bytes(&bytes),
                    provenance: Provenance::PathCurrent,
                    ceiling: Ceiling::Confirmed,
                    env: &env,
                    config,
                    grant_config: config,
                    operator_config,
                    paths: PathBase {
                        compose_dir: "/home/op/shop",
                        home: None,
                    },
                    engine: &engine,
                    listener_ports: &[],
                    library: &[],
                    protected: &[],
                })
            };
            let want = format!("configuration key `{key}` {why}");
            let refused = compiled(config).err().unwrap_or_default();
            assert_eq!(refused.len(), 1, "{key} {config}");
            assert!(refused[0].to_string().ends_with(&want), "{}", refused[0]);
            // From the author: left out, with its reason.
            let seal = compiled(&json!({})).unwrap();
            assert_eq!(seal.network.len(), 1);
            assert_eq!(seal.left_out[0].reason, want);
        }
    }
}

/// The operator can set `HOME` for a trusted author only: with a `HOME`, the path of an author
/// that is not trusted refuses the start. The note says to set the key instead.
#[test]
fn a_home_path_with_no_home_never_leads_to_a_refusal() {
    let keyed = json!({"kind": "read", "name": "w:A", "place": {
        "file": "x", "env": "ADC", "default": "~/adc.json"}});
    let fixed = json!({"kind": "read", "name": "w:A", "place": {"file": "~/adc.json"}});
    let to_open = |item: &serde_json::Value, ceiling| {
        let bytes = serde_json::to_vec(&one_item(item.clone())).unwrap();
        let (config, env, engine) = (json!({}), BTreeMap::new(), engine());
        let seal = compile(&SealInput {
            interface: InterfaceSource::Bytes(&bytes),
            provenance: Provenance::PathCurrent,
            ceiling,
            env: &env,
            config: &config,
            grant_config: &config,
            operator_config: &config,
            paths: PathBase {
                compose_dir: "/home/op/shop",
                home: None,
            },
            engine: &engine,
            listener_ports: &[],
            library: &[],
            protected: &[],
        })
        .unwrap();
        assert!(seal.mounts.is_empty());
        seal.left_out[0].to_open.clone()
    };
    let home = Some("set HOME in environment to an absolute path".to_string());
    assert_eq!(to_open(&keyed, Ceiling::Confirmed), home);
    assert_eq!(to_open(&fixed, Ceiling::Confirmed), home);
    let key = to_open(&keyed, Ceiling::SelfDeclared).unwrap();
    assert!(
        key.starts_with("set it in environment to the path of a file"),
        "{key}"
    );
    assert_eq!(to_open(&fixed, Ceiling::SelfDeclared), None);
}

#[test]
fn no_text_of_a_diagnostic_or_a_seal_holds_a_value() {
    let secret = "CANARY-secret";
    let interface = json!({"worker": "w", "functions": [{"id": "w::f", "effects": [
        {"kind": "get", "name": "w:A", "place": {"env": "A"}},
        {"kind": "get", "name": "w:B", "place": {"env": "B", "default": format!("redis://{secret}")}},
        {"kind": "read", "name": "w:C", "place": {"folder": format!("/tmp/{secret}")}},
        {"kind": "read", "name": "w:D", "place": {"folder": format!("../{secret}")}},
    ]}]});
    // The author's values: each place is left out. A note shows the path that the author wrote in
    // the type (C, D), never the value or the default of a key.
    let left_out = compile_with(&interface, Ceiling::Confirmed, &BTreeMap::new())
        .unwrap()
        .left_out;
    assert_eq!(left_out.len(), 4);
    for place in &left_out {
        let shown = format!(
            "{place} {place:?} {}",
            serde_json::to_string(place).unwrap()
        );
        assert_eq!(shown.contains("CANARY"), place.path.is_some(), "{shown}");
        assert_eq!(place.path.is_some(), place.key.is_none(), "{shown}");
    }
    // The operator's values: each one refuses.
    let keyed = |kind: &str, name: &str| {
        let mut place = json!({"env": name});
        if kind == "read" {
            place["folder"] = json!("/srv/x");
        }
        json!({"kind": kind, "name": format!("w:{name}"), "place": place})
    };
    let interface = json!({"worker": "w", "functions": [{"id": "w::f", "effects": [
        keyed("get", "A"), keyed("get", "B"), keyed("read", "C"), keyed("read", "D"),
    ]}]});
    let env = BTreeMap::from([
        ("A".to_string(), format!("http://{secret}:x")),
        ("B".to_string(), format!("redis://{secret}")),
        ("C".to_string(), format!("/tmp/{secret}")),
        ("D".to_string(), format!("../{secret}")),
    ]);
    let problems = compile_with(&interface, Ceiling::Confirmed, &env).unwrap_err();
    assert_eq!(problems.len(), 4);
    for problem in &problems {
        let shown = format!(
            "{problem} {problem:?} {}",
            serde_json::to_string(problem).unwrap()
        );
        assert!(!shown.contains("CANARY"), "{shown}");
    }
    let syntax = br#"{"functions": "CANARY"#;
    let config = json!({});
    let engine = engine();
    let problems = compile(&SealInput {
        interface: InterfaceSource::Bytes(syntax),
        provenance: Provenance::PathCurrent,
        ceiling: Ceiling::Confirmed,
        env: &env,
        config: &config,
        grant_config: &config,
        operator_config: &config,
        paths: PathBase {
            compose_dir: "/p",
            home: None,
        },
        engine: &engine,
        listener_ports: &[],
        library: &[],
        protected: &[],
    })
    .unwrap_err();
    assert!(!format!("{} {:?}", problems[0], problems[0]).contains("CANARY"));
    let item = json!({"kind": "get", "name": "w:A", "place": {"env": "A"}});
    let env = BTreeMap::from([("A".to_string(), "https://canary-host.example".to_string())]);
    let seal = compile_with(&one_item(item), Ceiling::Confirmed, &env).unwrap();
    assert!(!format!("{seal:?}").contains("canary"));
}

#[test]
fn every_diagnostic_has_a_one_line_text() {
    let codes = [
        DiagnosticCode::InterfaceUnreadable,
        DiagnosticCode::InterfaceSyntax { line: 1, column: 2 },
        DiagnosticCode::InterfaceShape,
        DiagnosticCode::InterfaceUnbound,
        DiagnosticCode::InterfaceStale,
        DiagnosticCode::LegacyItem,
        DiagnosticCode::NoPlace,
        DiagnosticCode::PlaceConflict,
        DiagnosticCode::KeyUnset,
        DiagnosticCode::KeyReserved,
        DiagnosticCode::ValueEmpty,
        DiagnosticCode::ValueNotText,
        DiagnosticCode::StoredValue,
        DiagnosticCode::NotAnAddress,
        DiagnosticCode::NoPort,
        DiagnosticCode::HostNotSealable,
        DiagnosticCode::PathParent,
        DiagnosticCode::PathInvalid,
        DiagnosticCode::PathRelativeHome,
        DiagnosticCode::UntrustedPath,
        DiagnosticCode::PathReserved { under: "/tmp" },
        DiagnosticCode::PathProtected,
        DiagnosticCode::KindConflict,
        DiagnosticCode::NestedModeConflict,
        DiagnosticCode::LibraryOverlap,
        DiagnosticCode::ComposeDirInvalid,
    ];
    for code in codes {
        let diagnostic = SealDiagnostic {
            function: Some("w::f".into()),
            item: Some(0),
            code,
            effect: Some("w:A".into()),
            key: Some(KeyRef::Config("a.b".into())),
        };
        let text = diagnostic.to_string();
        assert!(text.starts_with("w::f item 0 (w:A): "), "{text}");
        assert!(!text.contains('\n'), "{text}");
    }
}

#[test]
fn a_non_text_configuration_value_is_a_diagnostic() {
    let item = json!({"kind": "get", "name": "w:A", "place": {"config": "a.port"}});
    let bytes = serde_json::to_vec(&one_item(item)).unwrap();
    let config = json!({"a": {"port": 8080}});
    let env = BTreeMap::new();
    let engine = engine();
    let problems = compile(&SealInput {
        interface: InterfaceSource::Bytes(&bytes),
        provenance: Provenance::PathCurrent,
        ceiling: Ceiling::Confirmed,
        env: &env,
        config: &config,
        grant_config: &config,
        operator_config: &config,
        paths: PathBase {
            compose_dir: "/p",
            home: None,
        },
        engine: &engine,
        listener_ports: &[],
        library: &[],
        protected: &[],
    })
    .unwrap_err();
    assert_eq!(problems[0].code, DiagnosticCode::ValueNotText);
    assert_eq!(problems[0].key, Some(KeyRef::Config("a.port".into())));
}

#[test]
fn an_id_twice_is_not_the_shape_of_an_interface() {
    let item = json!({"kind": "call", "function": "w::g"});
    let document = json!({"worker": "w", "functions": [
        {"id": "w::f", "effects": [item]},
        {"id": "w::f", "effects": []},
    ]});
    let mut problems = Vec::new();
    interface::parse(document.to_string().as_bytes(), &mut problems).unwrap();
    assert_eq!(
        problems,
        [SealDiagnostic {
            function: Some("w::f".into()),
            ..SealDiagnostic::new(DiagnosticCode::InterfaceShape)
        }]
    );
}
