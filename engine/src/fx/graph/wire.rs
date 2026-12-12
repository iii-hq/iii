// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! Project the registered `interface.json` entry onto the facts needed for tier checks.
//! Keep inherited evidence separate. Resolved host/port, defaults, and addresses do not
//! belong to the graph. This projection does not decide whether registration succeeds.

use super::{Access, CopyItem, Fact, OwnItems, Registration, Source};
use crate::fx::{FunctionEffects, Grade};
use iii_fx_policy::{Connection, EarnedGrade, EffectName, FunctionId};
use serde_json::Value;

impl From<Grade> for EarnedGrade {
    fn from(grade: Grade) -> Self {
        match grade {
            Grade::Unknown => Self::Unknown,
            Grade::SelfDeclared => Self::SelfDeclared,
            Grade::Declared => Self::Declared,
            Grade::Confirmed => Self::Confirmed,
        }
    }
}

impl Registration {
    /// Called only for a published worker registration, with the connection's real owner.
    pub(crate) fn from_worker(
        id: FunctionId,
        owner: String,
        ceiling: Option<Grade>,
        effects: Option<&FunctionEffects>,
    ) -> Self {
        let mut items = OwnItems::default();
        let mut grade = EarnedGrade::Unknown;
        if let Some((data, list)) = effects.and_then(|data| Some((data, data.list.as_ref()?))) {
            grade = data.grade.into();
            for item in list {
                if project(&mut items, item).is_none() {
                    // Incomplete data cannot turn a known chain pure. Keep other valid items.
                    grade = EarnedGrade::Unknown;
                }
            }
        }
        if grade == EarnedGrade::Unknown {
            items.unknown.insert(id.clone());
        }
        Self {
            function_id: id,
            source: Source::Worker,
            owner,
            grade,
            ceiling: ceiling.map_or(EarnedGrade::Confirmed, Into::into),
            items,
        }
    }
}

fn project(items: &mut OwnItems, item: &Value) -> Option<()> {
    let from = match item.get("from") {
        None => None,
        Some(from) => Some((
            FunctionId::new(from.get("function")?.as_str()?).ok()?,
            from.get("grade")
                .and_then(|v| serde_json::from_value::<Grade>(v.clone()).ok())
                .map_or(EarnedGrade::Unknown, Into::into),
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
    let name = EffectName::new(item.get("name")?.as_str()?).ok()?;
    let place = item.get("place");
    let network_op = matches!(kind, "get" | "post" | "connect");
    if network_op {
        add(Fact::Io);
    } else {
        let access = match kind {
            "read" => Access::Read,
            "write" => Access::Write,
            "delete" => Access::Delete,
            _ => return None,
        };
        add(Fact::Resource(access, name.clone()));
    }
    if network_op || place.is_some_and(|p| p.get("host").is_some() || p.get("port").is_some()) {
        let connection = place
            .and_then(|p| p.get("env"))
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

    fn registration(list: Value) -> Registration {
        let data = FunctionEffects::parse(&json!({"list":list, "grade":"confirmed"})).unwrap();
        Registration::from_worker(
            FunctionId::new("orders::get").unwrap(),
            "worker-1".into(),
            None,
            Some(&data),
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

    #[test]
    fn null_is_not_a_known_empty_entry() {
        let missing = registration(Value::Null);
        assert_eq!(missing.grade, EarnedGrade::Unknown);
        assert!(missing.items.unknown.contains(&missing.function_id));
        assert_eq!(registration(json!([])).grade, EarnedGrade::Confirmed);
    }

    #[test]
    fn explicit_namespace_matches_handshake_without_normalizing() {
        use crate::fx::graph::Namespace;
        for raw in ["", " ", "\t\n\u{2003}", " a ", "a b", "a\tb", "a\0b"] {
            let ns = Namespace::new(raw);
            assert_eq!(
                ns.is_err(),
                crate::protocol::is_blank_namespace(&Some(raw.into()))
            );
            if let Ok(ns) = ns {
                assert_eq!(ns.as_str(), raw);
            }
        }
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
        )
        .unwrap();
        assert_eq!(items.unnamed_connections, u32::MAX);
        assert!(items.connections.is_empty());
    }

    #[test]
    fn diamond_counts_leaf_items_once_and_versions_follow_the_count() {
        use crate::fx::graph::{Namespace, NamespaceGraph};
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
