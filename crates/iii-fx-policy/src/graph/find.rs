// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.
//! Finds functions by what their whole chain does, and by what it never does.
//!
//! The two directions are not alike. That a chain **does** something needs one function on
//! it that says so. That it **never** does something needs every function on it to be
//! known: one that nobody could read, one of another namespace or one that the engine hosts
//! can do anything as far as the graph knows. So a `never` that nothing contradicts and that
//! a gap leaves open is not a match: the answer names the gap instead.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use super::{Access, FunctionView, Namespace, Snapshot};
use crate::{Connection, EarnedGrade, EffectName, FunctionId, PolicyGrade, Selector};

/// One thing that a chain can do, as a query writes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Act {
    /// `read`, `write state` or `delete state:Entry`. Without a selector: any resource.
    Effect(Access, Option<Selector>),
    /// `call queue::define`.
    Call(FunctionId),
    /// `connect` or `connect web:URL`.
    Connect(Option<Connection>),
    /// `io`.
    Io,
}

impl Act {
    /// Reads one item of a query.
    pub fn parse(text: &str) -> Result<Self, String> {
        let (kind, rest) = match text.trim().split_once(char::is_whitespace) {
            Some((kind, rest)) => (kind, Some(rest.trim())),
            None => (text.trim(), None),
        };
        let bad = |reason: &dyn std::fmt::Display| format!("{text:?}: {reason}");
        let effect = |access| {
            let selector = rest.map(Selector::new).transpose();
            selector
                .map(|selector| Act::Effect(access, selector))
                .map_err(|error| bad(&error))
        };
        match (kind, rest) {
            ("read", _) => effect(Access::Read),
            ("write", _) => effect(Access::Write),
            ("delete", _) => effect(Access::Delete),
            ("call", Some(id)) => FunctionId::new(id)
                .map(Act::Call)
                .map_err(|error| bad(&error)),
            ("connect", None) => Ok(Act::Connect(None)),
            ("connect", Some(name)) => Connection::new(name)
                .map(|name| Act::Connect(Some(name)))
                .map_err(|error| bad(&error)),
            ("io", None) => Ok(Act::Io),
            _ => Err(bad(
                &"write read, write or delete with worker or worker:Type, call with a function \
                  id, connect with worker:VARIABLE, or io",
            )),
        }
    }

    /// Whether the own items of `view` do it. For `never`, a stronger access counts: a
    /// delete changes what a write changes, and a grant to write is a grant to read.
    fn is_done_by(&self, view: &FunctionView, never: bool) -> bool {
        let own = &view.own;
        match self {
            Act::Effect(access, selector) => own.effects.iter().any(|(found, name)| {
                let level = match access {
                    Access::Read if !never => found == access,
                    _ => found >= access,
                };
                level
                    && selector
                        .as_ref()
                        .is_none_or(|selector| selector.matches(name))
            }),
            Act::Call(target) => own.calls.contains(target) || view.learned.contains(target),
            Act::Connect(None) => !own.connections.is_empty() || own.unnamed_connections > 0,
            // A connection without a name can be the one that the query names.
            Act::Connect(Some(name)) => {
                own.connections.contains(name) || (never && own.unnamed_connections > 0)
            }
            Act::Io => own.io,
        }
    }
}

/// What a query asks of a chain. Every condition must hold.
#[derive(Debug, Clone, Default)]
pub struct Query {
    pub does: Vec<Act>,
    pub never: Vec<Act>,
    /// The lowest grade of the chain.
    pub min_grade: Option<PolicyGrade>,
}

/// Why the graph cannot say what a part of a chain does.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum Gap {
    /// The check could not read it, or it registered no effects.
    Unreadable(FunctionId),
    /// Nothing registers it now.
    Missing(FunctionId),
    /// Its worker has left: what it stated is still here, and what comes back can differ.
    NotLive(FunctionId),
    /// It runs in another namespace.
    Elsewhere(Namespace, FunctionId),
    /// The engine hosts it, and no record states its effects.
    Hosted(FunctionId),
    /// The function calls a target that the graph cannot name.
    Unnamed(FunctionId),
    /// The chain goes on in a function that the reader may not see. It has no name here, and
    /// nothing after it counts.
    Hidden,
}

/// Who asks, and what they may know.
pub struct Reader<'a> {
    /// The functions that can be an answer.
    pub consider: &'a dyn Fn(&FunctionId, &FunctionView) -> bool,
    /// The functions that the reader may see anywhere on a chain.
    pub visible: &'a dyn Fn(&FunctionId) -> bool,
    /// The functions of the engine that only read what the engine knows, or log: a call to
    /// one is no gap.
    pub harmless: &'a dyn Fn(&FunctionId) -> bool,
}

/// A function that a query matches.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Found {
    pub function_id: FunctionId,
    pub live: bool,
    /// Its own grade now.
    pub grade: EarnedGrade,
    /// The lowest grade on its chain: the one that a tier compares.
    pub chain_grade: EarnedGrade,
    /// For each item of `does`, in order: the calls that lead to a function that does it,
    /// from this one to that one. One element: this function does it itself.
    pub via: Vec<Vec<FunctionId>>,
    /// Everything on the chain, as `write state:Entry`, `connect web:URL` or `io`.
    pub effects: BTreeSet<String>,
    /// What the graph cannot say of the chain.
    pub gaps: BTreeSet<Gap>,
}

/// The answer: what holds, and what would hold if a gap were closed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Findings {
    /// Every condition is established. The one with the least authority first: the fewest
    /// effects, then the highest chain grade, then by id.
    pub matches: Vec<Found>,
    /// Nothing contradicts a `never`, and a gap keeps it from being established.
    pub undecided: Vec<Found>,
}

impl Snapshot {
    /// Evaluates `query` for each function that `reader` considers.
    pub fn find(&self, query: &Query, reader: &Reader<'_>) -> Findings {
        let mut findings = Findings::default();
        for (id, view) in self.functions() {
            if !(reader.visible)(id) || !(reader.consider)(id, view) {
                continue;
            }
            let chain_grade = view.entry.effective_grade();
            if query
                .min_grade
                .is_some_and(|grade| !grade.is_met_by(chain_grade))
            {
                continue;
            }
            let chain = Chain::of(self, id, reader);
            if query
                .never
                .iter()
                .any(|act| chain.first(act, true).is_some())
            {
                continue;
            }
            let Some(via) = query
                .does
                .iter()
                .map(|act| chain.first(act, false))
                .collect()
            else {
                continue;
            };
            let found = Found {
                function_id: id.clone(),
                live: view.live,
                grade: view.run_grade(),
                chain_grade,
                via,
                effects: chain.effects(),
                gaps: chain.gaps,
            };
            if query.never.is_empty() || found.gaps.is_empty() {
                findings.matches.push(found);
            } else {
                findings.undecided.push(found);
            }
        }
        for list in [&mut findings.matches, &mut findings.undecided] {
            list.sort_by(|a, b| {
                (a.effects.len(), b.chain_grade, &a.function_id).cmp(&(
                    b.effects.len(),
                    a.chain_grade,
                    &b.function_id,
                ))
            });
        }
        findings
    }
}

/// The functions that one function reaches, each with the call that reached it first.
struct Chain<'a> {
    /// In order of distance, with the caller.
    reached: Vec<(&'a FunctionView, Option<FunctionId>)>,
    gaps: BTreeSet<Gap>,
}

impl<'a> Chain<'a> {
    fn of(snapshot: &'a Snapshot, start: &FunctionId, reader: &Reader<'_>) -> Self {
        let mut chain = Chain {
            reached: Vec::new(),
            gaps: BTreeSet::new(),
        };
        let mut seen = BTreeSet::from([start.clone()]);
        let mut next = VecDeque::from([(start.clone(), None)]);
        while let Some((id, caller)) = next.pop_front() {
            if !(reader.visible)(&id) {
                chain.gaps.insert(Gap::Hidden);
                continue;
            }
            if snapshot.is_hosted(&id) {
                if !(reader.harmless)(&id) {
                    chain.gaps.insert(Gap::Hosted(id));
                }
                continue;
            }
            let Some(view) = snapshot.function(&id) else {
                chain.gaps.insert(Gap::Missing(id));
                continue;
            };
            if view.grade == EarnedGrade::Unknown || view.ceiling == EarnedGrade::Unknown {
                chain.gaps.insert(Gap::Unreadable(id.clone()));
            }
            if !view.live && id != *start {
                chain.gaps.insert(Gap::NotLive(id.clone()));
            }
            if view.opaque_target {
                chain.gaps.insert(Gap::Unnamed(id.clone()));
            }
            for (namespace, target) in &view.foreign {
                chain
                    .gaps
                    .insert(Gap::Elsewhere(namespace.clone(), target.clone()));
            }
            for target in &view.own.unknown {
                if *target != id {
                    let hidden = !(reader.visible)(target);
                    let gap = if hidden {
                        Gap::Hidden
                    } else {
                        Gap::Unreadable(target.clone())
                    };
                    chain.gaps.insert(gap);
                }
            }
            for target in view.own.calls.iter().chain(&view.learned) {
                if seen.insert(target.clone()) {
                    next.push_back((target.clone(), Some(id.clone())));
                }
            }
            chain.reached.push((view, caller));
        }
        chain
    }

    /// The calls that lead to the nearest function that does `act`.
    fn first(&self, act: &Act, never: bool) -> Option<Vec<FunctionId>> {
        let (view, _) = self
            .reached
            .iter()
            .find(|(view, _)| act.is_done_by(view, never))?;
        let callers: BTreeMap<_, _> = self
            .reached
            .iter()
            .map(|(view, caller)| (&view.function_id, caller.as_ref()))
            .collect();
        let mut path = vec![view.function_id.clone()];
        while let Some(Some(caller)) = callers.get(&path[path.len() - 1]) {
            path.push((*caller).clone());
        }
        path.reverse();
        Some(path)
    }

    fn effects(&self) -> BTreeSet<String> {
        let mut effects = BTreeSet::new();
        for (view, _) in &self.reached {
            let own = &view.own;
            let named = |(access, name): &(Access, EffectName)| format!("{} {name}", access.tag());
            effects.extend(own.effects.iter().map(named));
            effects.extend(own.connections.iter().map(|name| format!("connect {name}")));
            if own.unnamed_connections > 0 {
                effects.insert("connect".to_owned());
            }
            if own.io {
                effects.insert("io".to_owned());
            }
        }
        effects
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::*;
    use super::*;
    use crate::EarnedGrade as G;

    fn query(does: &[&str], never: &[&str]) -> Query {
        let acts = |texts: &[&str]| texts.iter().map(|text| Act::parse(text).unwrap()).collect();
        Query {
            does: acts(does),
            never: acts(never),
            min_grade: None,
        }
    }

    fn ids(found: &[Found]) -> Vec<&str> {
        found
            .iter()
            .map(|found| found.function_id.as_str())
            .collect()
    }

    /// `state` reads and writes, `report::summary` writes through a helper, `report::peek`
    /// only reads, `audit::scan` calls a function that nobody could read.
    fn shop() -> super::super::NamespaceGraph {
        let mut graph = graph_of("shop");
        for registration in [
            effect(
                reg("state::get", "state", G::Confirmed),
                Access::Read,
                "state:Entry",
            ),
            effect(
                reg("state::set", "state", G::Declared),
                Access::Write,
                "state:Entry",
            ),
            effect(
                reg("state::wipe", "state", G::Declared),
                Access::Delete,
                "state:Entry",
            ),
            calls(reg("report::peek", "report", G::Confirmed), &["state::get"]),
            calls(
                reg("report::summary", "report", G::Confirmed),
                &["state::get", "report::cache"],
            ),
            calls(
                reg("report::cache", "report", G::Confirmed),
                &["state::set"],
            ),
            calls(
                reg("audit::scan", "audit", G::Confirmed),
                &["state::get", "legacy::sync"],
            ),
            reg("legacy::sync", "legacy", G::Unknown),
        ] {
            graph.register(registration).unwrap();
        }
        graph
    }

    const ANYONE: Reader<'_> = Reader {
        consider: &|_, _| true,
        visible: &|_| true,
        harmless: &|_| false,
    };

    fn find(graph: &super::super::NamespaceGraph, query: &Query) -> Findings {
        graph.snapshot().find(query, &ANYONE)
    }

    #[test]
    fn a_reader_without_writes_is_found_and_the_convincing_one_is_not() {
        let graph = shop();
        let found = find(
            &graph,
            &query(&["read state:Entry"], &["write", "delete", "connect", "io"]),
        );
        assert_eq!(ids(&found.matches), ["report::peek", "state::get"]);
        assert_eq!(
            found.matches[0].via,
            [vec![f("report::peek"), f("state::get")]]
        );
        assert_eq!(found.matches[1].via, [vec![f("state::get")]]);
        // It reads, and nothing says that it writes: a gap, and not a match.
        assert_eq!(ids(&found.undecided), ["audit::scan"]);
        assert_eq!(
            found.undecided[0].gaps,
            [Gap::Unreadable(f("legacy::sync"))].into()
        );
        assert_eq!(found.undecided[0].chain_grade, G::Unknown);
    }

    #[test]
    fn an_indirect_writer_is_found_with_its_path() {
        let found = find(&shop(), &query(&["write state:Entry"], &[]));
        assert_eq!(
            ids(&found.matches),
            // Fewest effects first, then the higher chain grade.
            [
                "report::cache",
                "state::set",
                "state::wipe",
                "report::summary"
            ]
        );
        let summary = &found.matches[3];
        assert_eq!(
            summary.via,
            [vec![
                f("report::summary"),
                f("report::cache"),
                f("state::set")
            ]]
        );
        assert_eq!(
            (summary.grade, summary.chain_grade),
            (G::Confirmed, G::Declared)
        );
    }

    #[test]
    fn never_counts_a_stronger_access_and_does_names_the_exact_read() {
        let graph = shop();
        // A delete changes what a write changes.
        let found = find(&graph, &query(&[], &["write state"]));
        assert_eq!(ids(&found.matches), ["report::peek", "state::get"]);
        // A function that only writes does not match "reads".
        let found = find(&graph, &query(&["read"], &[]));
        assert!(!ids(&found.matches).contains(&"state::set"));
        // Never delete: the writers stay.
        let found = find(&graph, &query(&["write"], &["delete"]));
        assert_eq!(
            ids(&found.matches),
            ["report::cache", "state::set", "report::summary"]
        );
        assert!(ids(&find(&graph, &query(&[], &["write other"])).matches).contains(&"state::set"));
    }

    #[test]
    fn each_kind_of_gap_keeps_an_absence_open() {
        let mut graph = shop();
        let clean = query(&["read state:Entry"], &["write"]);
        let hosted = f("engine::anything");
        graph.set_hosted(&hosted, true);
        graph
            .register(calls(
                reg("a::one", "a", G::Confirmed),
                &["state::get", "engine::anything"],
            ))
            .unwrap();
        graph
            .register(calls(
                reg("a::two", "a", G::Confirmed),
                &["state::get", "gone::away"],
            ))
            .unwrap();
        let found = find(&graph, &clean);
        let gaps = |name: &str| {
            let found = found
                .undecided
                .iter()
                .find(|found| found.function_id.as_str() == name);
            found
                .unwrap_or_else(|| panic!("{name} is decided"))
                .gaps
                .clone()
        };
        assert_eq!(gaps("a::one"), [Gap::Hosted(hosted.clone())].into());
        assert_eq!(gaps("a::two"), [Gap::Missing(f("gone::away"))].into());
        // An engine function that is known to change nothing is no gap.
        let harmless = |id: &FunctionId| *id == hosted;
        let reader = Reader {
            harmless: &harmless,
            ..ANYONE
        };
        let found = graph.snapshot().find(&clean, &reader);
        assert!(ids(&found.matches).contains(&"a::one"));

        graph.disconnect(&f("state::get"), "state").unwrap();
        let found = find(&graph, &clean);
        assert!(!ids(&found.matches).contains(&"report::peek"));
        let peek = found
            .undecided
            .iter()
            .find(|found| found.function_id == f("report::peek"));
        assert_eq!(peek.unwrap().gaps, [Gap::NotLive(f("state::get"))].into());
    }

    #[test]
    fn a_grade_and_the_caller_narrow_the_answer() {
        let graph = shop();
        let mut strict = query(&["read state:Entry"], &[]);
        strict.min_grade = Some(PolicyGrade::Confirmed);
        assert_eq!(
            ids(&find(&graph, &strict).matches),
            ["report::peek", "state::get"]
        );
        let consider = |id: &FunctionId, _: &FunctionView| id.as_str() == "state::get";
        let only = graph.snapshot().find(
            &strict,
            &Reader {
                consider: &consider,
                ..ANYONE
            },
        );
        assert_eq!(ids(&only.matches), ["state::get"]);
    }

    #[test]
    fn a_hidden_function_is_a_gap_without_a_name() {
        let graph = shop();
        let visible = |id: &FunctionId| id.as_str() != "report::cache";
        let reader = Reader {
            visible: &visible,
            ..ANYONE
        };
        // The writer behind it is not told, and the reader is not told that it is clean.
        let found = graph
            .snapshot()
            .find(&query(&["read state:Entry"], &["write"]), &reader);
        assert_eq!(ids(&found.matches), ["report::peek", "state::get"]);
        let summary = found
            .undecided
            .iter()
            .find(|found| found.function_id == f("report::summary"));
        assert_eq!(summary.unwrap().gaps, [Gap::Hidden].into());
        assert_eq!(
            summary.unwrap().effects,
            ["read state:Entry".to_owned()].into()
        );
        let found = graph
            .snapshot()
            .find(&query(&["write state:Entry"], &[]), &reader);
        assert_eq!(ids(&found.matches), ["state::set", "state::wipe"]);
    }

    #[test]
    fn a_cycle_ends_and_a_bad_query_says_why() {
        let mut graph = graph_of("shop");
        graph
            .register(calls(reg("a::run", "a", G::Declared), &["b::run"]))
            .unwrap();
        let back = effect(reg("b::run", "b", G::Declared), Access::Write, "b:Row");
        graph.register(calls(back, &["a::run"])).unwrap();
        let found = find(&graph, &query(&["write b:Row"], &[]));
        assert_eq!(found.matches[0].via, [vec![f("a::run"), f("b::run")]]);
        for bad in [
            "",
            "append x",
            "write a:b:c",
            "call nothing",
            "io now",
            "connect web",
        ] {
            assert!(Act::parse(bad).is_err(), "{bad}");
        }
    }
}
