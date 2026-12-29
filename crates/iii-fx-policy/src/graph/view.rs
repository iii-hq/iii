// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! Computes the view of one function: its own items, its current hop, its entry
//! (the closure over calls and learned edges), its provenance, its retained
//! members, its restrictions and the guard that the copies add. The version is
//! the SHA-256 of a length-prefixed binary encoding, never of rendered text.
//!
//! Every walk is iterative with a visited set, so a cycle or a diamond is read once.

use std::collections::{BTreeMap, BTreeSet, HashSet};

use crate::{CallBuilder, CallSummary, EarnedGrade, FunctionId, Level};
use sha2::{Digest, Sha256};

use super::state::{NamespaceGraph, Node};
use super::{Access, CopyItem, Fact, FunctionView, Lowest, OwnItems, Restriction};

/// The members reached from one start, the ids reached that the namespace does
/// not hold, and the hosted ids reached.
pub(super) struct Walk<'a> {
    members: BTreeMap<&'a FunctionId, &'a Node>,
    missing: BTreeSet<&'a FunctionId>,
    hosted: BTreeSet<&'a FunctionId>,
}

/// Length-prefixed binary encoding. Every string is written with its length, so
/// no content can imitate a field boundary.
#[derive(Default)]
pub(super) struct Enc(Vec<u8>);

impl Enc {
    pub(super) fn u8(&mut self, value: u8) {
        self.0.push(value);
    }

    pub(super) fn bool(&mut self, value: bool) {
        self.u8(u8::from(value));
    }

    pub(super) fn len(&mut self, value: usize) {
        self.0.extend_from_slice(&(value as u64).to_be_bytes());
    }

    pub(super) fn str(&mut self, value: &str) {
        self.len(value.len());
        self.0.extend_from_slice(value.as_bytes());
    }

    pub(super) fn finish(self) -> Vec<u8> {
        self.0
    }
}

impl NamespaceGraph {
    /// The view of `id`, or `None` when the namespace does not hold it or the
    /// engine hosts it.
    pub(super) fn view_of(&self, id: &FunctionId) -> Option<FunctionView> {
        if self.hosted.contains(id) {
            return None;
        }
        let node = self.nodes.get(id)?;

        // The hop: own facts and own grade. Downstream grades and learned edges
        // stay out; a declared call to a missing function is a refusal.
        let mut hop = own_into(CallBuilder::new(id.clone()), id, node);
        for target in &node.items.calls {
            if !self.hosts(target) && !self.nodes.contains_key(target) {
                hop = hop.unknown(target.clone());
            }
        }
        let (hop, hop_lowest) = hop.build();

        let walk = self.closure(id);
        let mut provenance: BTreeMap<_, BTreeSet<FunctionId>> = BTreeMap::new();
        let mut retained = BTreeSet::new();
        let mut restrictions = BTreeSet::new();
        for (&member, member_node) in &walk.members {
            for (_, name) in &member_node.items.effects {
                provenance
                    .entry(name.clone())
                    .or_default()
                    .insert(member.clone());
            }
            if !member_node.live {
                retained.insert(member.clone());
            }
            for copy in &member_node.items.copies {
                restrictions.insert(Restriction {
                    function: member.clone(),
                    copy: copy.clone(),
                });
            }
        }

        // The guard is the entry with every copy added: without copies, the same.
        let chain = fill(CallBuilder::new(id.clone()), &walk);
        let ((entry, entry_lowest), (guard, guard_lowest)) = if restrictions.is_empty() {
            let entry = chain.build();
            (entry.clone(), entry)
        } else {
            let mut guard = chain.clone();
            for restriction in &restrictions {
                guard = self.restrict(guard, restriction);
            }
            (chain.build(), guard.build())
        };

        let mut view = FunctionView {
            function_id: id.clone(),
            owner: node.owner.clone(),
            live: node.live,
            own: node.items.clone(),
            grade: node.grade,
            ceiling: node.ceiling,
            sealed: node.sealed,
            learned: node.learned.clone(),
            foreign: node.foreign.clone(),
            opaque_target: node.opaque_target,
            hosted: walk.hosted.iter().map(|&id| id.clone()).collect(),
            hop,
            entry,
            provenance,
            retained,
            restrictions,
            guard,
            lowest: Lowest {
                hop: hop_lowest.lowest_from,
                entry: entry_lowest.lowest_from,
                guard: guard_lowest.lowest_from,
            },
            version: String::new(),
        };
        view.version = version_of(&canonical(&view));
        Some(view)
    }

    /// Walks the closure of `start` with an explicit stack.
    fn closure<'a>(&'a self, start: &'a FunctionId) -> Walk<'a> {
        let mut walk = Walk {
            members: BTreeMap::new(),
            missing: BTreeSet::new(),
            hosted: BTreeSet::new(),
        };
        let mut seen = HashSet::from([start]);
        let mut pending = vec![start];
        while let Some(id) = pending.pop() {
            match self.nodes.get(id) {
                Some(node) if !self.hosted.contains(id) => {
                    pending.extend(node.targets().filter(|target| seen.insert(target)));
                    walk.members.insert(id, node);
                }
                None if !self.hosts(id) => {
                    walk.missing.insert(id);
                }
                _ => {
                    walk.hosted.insert(id);
                }
            }
        }
        walk
    }

    /// One copy as a restriction: its fact, and a placeholder unknown when `from`
    /// cannot be proven in this namespace. A copy counts at the grade its file
    /// declares for `from`; the live grade of `from` counts where `from` runs, on
    /// the chain. A file grade cannot say `enforced`: a `confirmed` copy counts as
    /// `enforced` only while its `from` is `enforced` now, never past the live `from`.
    fn restrict(&self, builder: CallBuilder, restriction: &Restriction) -> CallBuilder {
        let copy: &CopyItem = &restriction.copy;
        let from_enforced = self
            .nodes
            .get(&copy.from)
            .is_some_and(|node| node.run_grade() == EarnedGrade::Enforced);
        let mut builder = builder.link_sealed(&copy.from, copy.grade, copy.grade, from_enforced);
        if !self.nodes.contains_key(&copy.from) && !self.hosts(&copy.from) {
            builder = builder.unknown(copy.from.clone());
        }
        match &copy.fact {
            Fact::Resource(access, name) => builder.effect(access.level(), name.clone()),
            Fact::Connection(connection) => builder.connection(connection.clone()),
            Fact::UnnamedConnection => builder.unnamed_connection(),
            Fact::Io => builder.io(),
            Fact::Call(target) => {
                if self.hosts(target) {
                    builder
                } else if let Some(node) = self.nodes.get(target) {
                    link_node(builder, target, node)
                } else {
                    builder.unknown(target.clone())
                }
            }
            Fact::Unknown(target) => builder.unknown(target.clone()),
        }
    }
}

/// Adds the items of the walk to a builder. The functions of a chain share
/// most of their effects and connections, so each is added once.
fn fill(mut builder: CallBuilder, walk: &Walk<'_>) -> CallBuilder {
    let mut effects = BTreeSet::new();
    let mut connections = BTreeSet::new();
    for (member, node) in &walk.members {
        effects.extend(&node.items.effects);
        connections.extend(&node.items.connections);
        builder = facts_into(builder, member, node);
        if node.opaque_target || !node.foreign.is_empty() {
            // No policy evidence for this target in the caller's namespace.
            builder = builder.link(member, EarnedGrade::Unknown, EarnedGrade::Unknown);
        }
    }
    for (access, name) in effects {
        builder = builder.effect(access.level(), name.clone());
    }
    for connection in connections {
        builder = builder.connection(connection.clone());
    }
    for &missing in &walk.missing {
        builder = builder.unknown(missing.clone());
    }
    builder
}

/// Adds one function's own items to a builder: its effects, connections, flags,
/// unknown items, and its own grade under its ceiling.
fn own_into(mut builder: CallBuilder, id: &FunctionId, node: &Node) -> CallBuilder {
    for (access, name) in &node.items.effects {
        builder = builder.effect(access.level(), name.clone());
    }
    for connection in &node.items.connections {
        builder = builder.connection(connection.clone());
    }
    facts_into(builder, id, node)
}

/// The rest of a function's own items: what counts or lowers the grade.
fn facts_into(mut builder: CallBuilder, id: &FunctionId, node: &Node) -> CallBuilder {
    builder = builder.unnamed_connections(node.items.unnamed_connections);
    if node.items.io {
        builder = builder.io();
    }
    for unknown in &node.items.unknown {
        builder = builder.unknown(unknown.clone());
    }
    link_node(builder, id, node)
}

/// Links a node at its run grade: `enforced` only while it is live and sealed.
fn link_node(builder: CallBuilder, id: &FunctionId, node: &Node) -> CallBuilder {
    builder.link_sealed(id, node.grade, node.ceiling, node.sealed && node.live)
}

/// `sha256:` of the canonical bytes.
fn version_of(bytes: &[u8]) -> String {
    format!("sha256:{}", hex::encode(Sha256::digest(bytes)))
}

fn grade(enc: &mut Enc, grade: EarnedGrade) {
    enc.u8(grade as u8);
}

fn level_tag(level: Level) -> &'static str {
    match level {
        Level::Read => "read",
        Level::Write => "write",
        Level::Delete => "delete",
    }
}

fn summary(enc: &mut Enc, summary: &CallSummary) {
    enc.str(summary.function_id().as_str());
    grade(enc, summary.grade());
    grade(enc, summary.effective_grade());
    for level in Level::ALL {
        enc.str(level_tag(level));
        let effects = summary.effects(level);
        enc.len(effects.len());
        for name in effects {
            enc.str(name.as_str());
        }
    }
    enc.len(summary.connects().len());
    for connection in summary.connects() {
        enc.str(connection.as_str());
    }
    enc.len(summary.unnamed_connections() as usize);
    enc.bool(summary.io());
    enc.len(summary.unknown().len());
    for unknown in summary.unknown() {
        enc.str(unknown.as_str());
    }
}

fn fact(enc: &mut Enc, fact: &Fact) {
    match fact {
        Fact::Resource(access, name) => {
            enc.u8(0);
            enc.str(Access::tag(*access));
            enc.str(name.as_str());
        }
        Fact::Connection(connection) => {
            enc.u8(1);
            enc.str(connection.as_str());
        }
        Fact::UnnamedConnection => enc.u8(2),
        Fact::Io => enc.u8(3),
        Fact::Call(target) => {
            enc.u8(4);
            enc.str(target.as_str());
        }
        Fact::Unknown(target) => {
            enc.u8(5);
            enc.str(target.as_str());
        }
    }
}

fn copy(enc: &mut Enc, item: &CopyItem) {
    enc.str(item.from.as_str());
    grade(enc, item.grade);
    fact(enc, &item.fact);
}

fn own(enc: &mut Enc, items: &OwnItems) {
    enc.len(items.effects.len());
    for (access, name) in &items.effects {
        enc.str(access.tag());
        enc.str(name.as_str());
    }
    enc.len(items.connections.len());
    for connection in &items.connections {
        enc.str(connection.as_str());
    }
    enc.len(items.unnamed_connections as usize);
    enc.bool(items.io);
    enc.len(items.calls.len());
    for call in &items.calls {
        enc.str(call.as_str());
    }
    enc.len(items.unknown.len());
    for unknown in &items.unknown {
        enc.str(unknown.as_str());
    }
    enc.len(items.copies.len());
    for item in &items.copies {
        copy(enc, item);
    }
}

/// The canonical bytes of a view, without its version. Every fact that differs
/// in meaning is in it, including foreign and hosted marks.
fn canonical(view: &FunctionView) -> Vec<u8> {
    let mut enc = Enc::default();
    enc.str(view.function_id.as_str());
    enc.str(&view.owner);
    enc.bool(view.live);
    grade(&mut enc, view.grade);
    grade(&mut enc, view.ceiling);
    enc.bool(view.sealed);
    own(&mut enc, &view.own);
    enc.len(view.learned.len());
    for learned in &view.learned {
        enc.str(learned.as_str());
    }
    enc.bool(view.opaque_target);
    enc.len(view.foreign.len());
    for (namespace, id) in &view.foreign {
        enc.str(namespace.as_str());
        enc.str(id.as_str());
    }
    enc.len(view.hosted.len());
    for id in &view.hosted {
        enc.str(id.as_str());
    }
    summary(&mut enc, &view.hop);
    summary(&mut enc, &view.entry);
    summary(&mut enc, &view.guard);
    enc.len(view.provenance.len());
    for (effect, by) in &view.provenance {
        enc.str(effect.as_str());
        enc.len(by.len());
        for id in by {
            enc.str(id.as_str());
        }
    }
    enc.len(view.retained.len());
    for id in &view.retained {
        enc.str(id.as_str());
    }
    enc.len(view.restrictions.len());
    for restriction in &view.restrictions {
        enc.str(restriction.function.as_str());
        copy(&mut enc, &restriction.copy);
    }
    enc.finish()
}
