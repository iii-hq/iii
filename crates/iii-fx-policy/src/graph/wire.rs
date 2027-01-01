// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! Project the registered `interface.json` entry onto the facts needed for effect set checks.
//! Keep inherited evidence separate. Resolved host/port, defaults, and addresses do not
//! belong to the graph. This projection does not decide whether registration succeeds.

use std::collections::BTreeSet;

use serde::Deserialize;
use serde_json::Value;

use super::{Access, CopyItem, Fact, OwnItems, Registration, Source};
use crate::{Connection, EarnedGrade, EffectName, FunctionId};

/// Projects a worker's normalized effect list into graph evidence without I/O.
///
/// No list is unknown, even when a grade was supplied, while an empty list can
/// be known. Unrepresentable items lower the grade to unknown without discarding
/// valid items. Copies only restrict entry, and unnamed connections retain no address.
pub fn project_registration(
    id: FunctionId,
    owner: String,
    ceiling: EarnedGrade,
    grade: EarnedGrade,
    list: Option<&[Value]>,
) -> Registration {
    let mut items = OwnItems::default();
    let mut grade = list.map_or(EarnedGrade::Unknown, |_| grade);
    let stated = stated(list.unwrap_or_default());
    for item in list.into_iter().flatten() {
        if project(&mut items, item, &stated).is_none() {
            // Incomplete data cannot turn a known chain pure. Keep other valid items.
            grade = EarnedGrade::Unknown;
        }
    }
    if grade == EarnedGrade::Unknown {
        items.unknown.insert(id.clone());
    }
    Registration {
        function_id: id,
        source: Source::Worker,
        owner,
        grade,
        ceiling,
        sealed: false,
        items,
    }
}

/// The function that an item is a copy of, or None for an own item.
fn source(item: &Value) -> Option<&str> {
    item.get("from")?.get("function")?.as_str()
}

/// The functions of the list that say what they read, write or delete.
fn stated(list: &[Value]) -> BTreeSet<Option<&str>> {
    let resource = |item: &&Value| {
        let kind = item.get("kind").and_then(Value::as_str);
        matches!(kind, Some("read" | "write" | "delete"))
    };
    list.iter().filter(resource).map(source).collect()
}

fn project(items: &mut OwnItems, item: &Value, stated: &BTreeSet<Option<&str>>) -> Option<()> {
    let from = match item.get("from") {
        None => None,
        Some(from) => Some((
            FunctionId::new(from.get("function")?.as_str()?).ok()?,
            from.get("grade")
                .and_then(|value| EarnedGrade::deserialize(value).ok())
                .unwrap_or(EarnedGrade::Unknown),
        )),
    };
    let mut add = |fact| {
        if let Some((id, grade)) = &from {
            items.copies.insert(CopyItem {
                from: id.clone(),
                grade: *grade,
                fact,
            });
        } else {
            match fact {
                Fact::Resource(access, name) => {
                    items.effects.insert((access, name));
                }
                Fact::Call(target) => {
                    items.calls.insert(target);
                }
                Fact::Unknown(target) => {
                    items.unknown.insert(target);
                }
                Fact::Connection(connection) => {
                    items.connections.insert(connection);
                }
                Fact::UnnamedConnection => {
                    items.unnamed_connections = items.unnamed_connections.saturating_add(1);
                }
                Fact::Io => {
                    items.io = true;
                }
            }
        }
    };
    let kind = item.get("kind")?.as_str()?;
    if matches!(kind, "call" | "unknown") {
        let id = FunctionId::new(item.get("function")?.as_str()?).ok()?;
        add(if kind == "call" {
            Fact::Call(id)
        } else {
            Fact::Unknown(id)
        });
        return Some(());
    }
    // Nothing happens to a resource when a function observes another one, and the engine checks the
    // observer itself against the allowed effects of the worker that makes it.
    if kind == "observe" {
        return FunctionId::new(item.get("function")?.as_str()?)
            .ok()
            .map(|_| ());
    }
    let name = EffectName::new(item.get("name")?.as_str()?).ok()?;
    let place = item.get("place");
    let network_op = matches!(kind, "get" | "post" | "connect");
    if network_op {
        // `connects` allows a connection. It is io too when the function does not say
        // what it does there.
        if kind != "connect" || !stated.contains(&source(item)) {
            add(Fact::Io);
        }
    } else {
        let access = match kind {
            "read" => Access::Read,
            "write" => Access::Write,
            "delete" => Access::Delete,
            _ => return None,
        };
        add(Fact::Resource(access, name.clone()));
    }
    if let Some(place) = place.filter(|place| place.get("protocol").is_some()) {
        // The worker says how it speaks there, and its resource is the name of that, whether the
        // address is in the code or in a setting. Where others connect to it, it connects nowhere.
        if place.get("listen").is_none() {
            let connection = Connection::new(name.as_str()).ok();
            add(connection.map_or(Fact::UnnamedConnection, Fact::Connection));
        }
    } else if network_op
        || place.is_some_and(|p| p.get("host").is_some() || p.get("port").is_some())
    {
        // The name of the setting that holds the address: a variable, or a key of the configuration.
        let connection = place
            .and_then(|p| p.get("env").or_else(|| p.get("config")))
            .and_then(Value::as_str)
            .and_then(|var| Connection::new(&format!("{}:{var}", name.worker())).ok());
        add(connection.map_or(Fact::UnnamedConnection, Fact::Connection));
    }
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// An observer that a function makes is no effect on a resource, and no call: the function keeps
    /// its grade, and the chain of the observed function is not its chain.
    #[test]
    fn an_observer_adds_nothing_to_what_a_function_can_cause() {
        let read = json!({"kind":"read", "name":"orders:Orders"});
        let watch = json!({"kind":"observe", "function":"shop::sold"});
        let items = |list: Value| format!("{:?}", registration(list).items);
        assert_eq!(items(json!([read, watch])), items(json!([read])));
    }

    fn registration(list: Value) -> Registration {
        project_registration(
            FunctionId::new("orders::get").unwrap(),
            "worker-1".into(),
            EarnedGrade::Confirmed,
            EarnedGrade::Confirmed,
            list.as_array().map(Vec::as_slice),
        )
    }

    #[test]
    fn inherited_network_and_unknown_facts_cannot_become_own_permissions() {
        let from = json!({"function":"old::call", "grade":"declared"});
        let r = registration(json!([
            {"kind":"post", "name":"orders:Api", "place":{"env":"API_URL","host":"not-stored.example"}, "from":from},
            {"kind":"unknown", "function":"legacy::get", "from":from},
            {"kind":"read", "name":"orders:Table", "place":{"table":"orders","host":"not-stored.example"}}
        ]));
        assert!(!r.items.io && r.items.connections.is_empty() && r.items.unknown.is_empty());
        assert_eq!(r.items.unnamed_connections, 1);
        let copies: Vec<_> = r
            .items
            .copies
            .iter()
            .map(|c| {
                assert_eq!(c.grade, EarnedGrade::Declared);
                &c.fact
            })
            .collect();
        assert!(copies.contains(&&Fact::Io));
        assert!(copies.contains(&&Fact::Connection(
            Connection::new("orders:API_URL").unwrap()
        )));
        assert!(copies.contains(&&Fact::Unknown(FunctionId::new("legacy::get").unwrap())));
    }

    /// A worker that says how it speaks there gives the connection its own name, and no address or
    /// setting decides whether there is one.
    #[test]
    fn a_place_with_a_protocol_is_a_connection_by_its_name() {
        for place in [
            json!({"protocol": "tls", "host": "api.example.com", "port": 443}),
            json!({"protocol": "tcp", "env": "API", "default": "localhost:1"}),
            json!({"protocol": "unix", "socket": "/run/x.sock"}),
        ] {
            let r = registration(json!([{"kind": "write", "name": "shop:Api", "place": place}]));
            let name = Connection::new("shop:Api").unwrap();
            assert_eq!(r.items.connections, [name].into(), "{place}");
            assert_eq!((r.items.unnamed_connections, r.items.io), (0, false));
        }
        let place = json!({"protocol": "tcp", "listen": "127.0.0.1:8080"});
        let r = registration(json!([{"kind": "write", "name": "shop:Door", "place": place}]));
        assert!(r.items.connections.is_empty());
    }

    /// A table whose key has no value in the check has a null host: it is on a connection.
    #[test]
    fn a_table_with_a_null_host_is_a_connection() {
        let place = json!({"table": "orders", "env": "DB_URL", "host": null, "port": null});
        let r = registration(json!([{"kind": "read", "name": "orders:Table", "place": place}]));
        assert!(
            r.items
                .connections
                .contains(&Connection::new("orders:DB_URL").unwrap())
        );
    }

    /// `state::list` with a Redis place: `connects` allows the connection, and the read says what
    /// the function does there.
    #[test]
    fn a_connection_with_a_stated_effect_is_not_io() {
        let connect = json!({"kind":"connect", "name":"state:Redis", "place":{"config":"adapter.redis_url","host":"localhost","port":6379}});
        for kind in ["read", "write", "delete"] {
            let r = registration(json!([connect, {"kind": kind, "name":"state:Entry"}]));
            assert!(!r.items.io, "{kind}");
            let setting = Connection::new("state:adapter.redis_url").unwrap();
            assert!(r.items.connections.contains(&setting));
            assert_eq!(r.items.unnamed_connections, 0);
        }
    }

    /// Nobody says what the function does on the connection.
    #[test]
    fn a_connection_with_no_stated_effect_is_io() {
        for list in [
            json!([{"kind":"connect", "name":"orders:Db"}]),
            json!([{"kind":"connect", "name":"orders:Db"}, {"kind":"call", "function":"state::get"}]),
        ] {
            assert!(registration(list).items.io);
        }
    }

    /// An HTTP request stays io: `connects` does not allow it, also beside a stated effect.
    #[test]
    fn a_request_is_io_beside_a_stated_effect() {
        for kind in ["get", "post"] {
            let r = registration(json!([
                {"kind": kind, "name":"orders:Api"},
                {"kind":"read", "name":"orders:Table"}
            ]));
            assert!(r.items.io, "{kind}");
        }
    }

    /// The effect of one function says nothing about the connection of another one.
    #[test]
    fn a_stated_effect_counts_for_its_own_function_only() {
        let from = |id: &str| json!({"function": id, "grade": "confirmed"});
        let io = |list: Value| {
            let r = registration(list);
            r.items.io || r.items.copies.iter().any(|c| c.fact == Fact::Io)
        };
        let connect = |from: Value| json!({"kind":"connect", "name":"a:Db", "from": from});
        let read = |from: Value| json!({"kind":"read", "name":"a:Row", "from": from});
        assert!(!io(json!([connect(from("a::get")), read(from("a::get"))])));
        assert!(io(json!([connect(from("a::get")), read(from("b::get"))])));
        assert!(io(
            json!([connect(from("a::get")), {"kind":"read", "name":"a:Row"}])
        ));
        assert!(io(
            json!([{"kind":"connect", "name":"a:Db"}, read(from("a::get"))])
        ));
    }

    /// The built-in effect set on the lists of `state::get`, `state::set` and a worker with a bare client.
    #[test]
    fn read_only_admits_a_read_over_a_connection_only() {
        use crate::graph::{Namespace, NamespaceGraph};
        let path = [crate::ScopeLimit::new(
            serde_json::from_value(json!({"worker": "support"})).unwrap(),
            vec![crate::builtin::read_only()],
        )
        .unwrap()];
        let admits = |list: Value| {
            let mut graph = NamespaceGraph::new(Namespace::new("test").unwrap());
            let r = registration(list);
            let id = r.function_id.clone();
            graph.register(r).unwrap();
            let snapshot = graph.snapshot();
            snapshot
                .function(&id)
                .unwrap()
                .evaluate_entry(&path)
                .is_ok()
        };
        let connect = json!({"kind":"connect", "name":"state:Redis"});
        assert!(admits(
            json!([connect, {"kind":"read", "name":"state:Entry"}])
        ));
        assert!(!admits(
            json!([connect, {"kind":"write", "name":"state:Entry"}])
        ));
        assert!(!admits(json!([connect])));
        for kind in ["get", "post"] {
            let request = json!({"kind": kind, "name":"orders:Api"});
            assert!(
                !admits(json!([request, {"kind":"read", "name":"state:Entry"}])),
                "{kind}"
            );
        }
    }

    #[test]
    fn null_is_not_a_known_empty_entry() {
        let missing = registration(Value::Null);
        assert_eq!(missing.grade, EarnedGrade::Unknown);
        assert!(missing.items.unknown.contains(&missing.function_id));
        assert_eq!(registration(json!([])).grade, EarnedGrade::Confirmed);
    }

    #[test]
    fn unrepresentable_items_make_evidence_unknown_without_dropping_known_facts() {
        let r = registration(json!([
            {"kind":"read", "name":"orders:Table"},
            {"kind":"call", "function":"invalid-policy-id"},
            {"kind":"connect", "name":"orders:Db", "place":{"env":"DATABASE_URL"}},
        ]));
        assert_eq!(r.grade, EarnedGrade::Unknown);
        assert!(r.items.unknown.contains(&r.function_id));
        assert!(r.items.calls.is_empty());
        assert!(
            r.items
                .effects
                .contains(&(Access::Read, EffectName::new("orders:Table").unwrap()))
        );
        assert!(
            r.items
                .connections
                .contains(&Connection::new("orders:DATABASE_URL").unwrap())
        );
    }

    #[test]
    fn projection_saturates_without_storing_addresses() {
        let mut items = OwnItems {
            unnamed_connections: u32::MAX,
            ..Default::default()
        };
        project(
            &mut items,
            &json!({"kind":"get", "name":"orders:Api", "place":{"host":"private.example"}}),
            &BTreeSet::new(),
        )
        .unwrap();
        assert_eq!(items.unnamed_connections, u32::MAX);
        assert!(items.connections.is_empty());
    }

    #[test]
    fn diamond_counts_leaf_items_once_and_versions_follow_the_count() {
        use crate::graph::{Namespace, NamespaceGraph};
        let mut graph = NamespaceGraph::new(Namespace::new("test").unwrap());
        let id = |name| FunctionId::new(name).unwrap();
        let leaf = id("orders::get");
        let root = id("orders::root");
        for (name, targets) in [
            ("orders::root", vec!["orders::a", "orders::b"]),
            ("orders::a", vec!["orders::get"]),
            ("orders::b", vec!["orders::get"]),
        ] {
            let mut r = registration(json!([]));
            r.function_id = id(name);
            r.items.calls.extend(targets.into_iter().map(id));
            graph.register(r).unwrap();
        }
        let mut previous = None;
        for count in 0..=2 {
            let item = json!({"kind":"get", "name":"orders:Api"});
            graph
                .register(registration(json!(vec![item; count])))
                .unwrap();
            let snapshot = graph.snapshot();
            let node = snapshot.function(&leaf).unwrap();
            let parent = snapshot.function(&root).unwrap();
            for actual in [
                node.own.unnamed_connections,
                node.hop.unnamed_connections(),
                node.entry.unnamed_connections(),
                parent.entry.unnamed_connections(),
            ] {
                assert_eq!(actual, count as u32);
            }
            assert_eq!(parent.hop.unnamed_connections(), 0);
            let versions = (node.version.clone(), parent.version.clone());
            if let Some((leaf_version, root_version)) = previous {
                assert_ne!(versions.0, leaf_version);
                assert_ne!(versions.1, root_version);
            }
            previous = Some(versions);
        }
    }
}
