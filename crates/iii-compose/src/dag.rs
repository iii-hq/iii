// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! Dependency graph validation and ordering.
//!
//! Traversal always follows declaration order, so the same file always reports
//! the same cycle and produces the same start order — a diagnostic that moves
//! between runs is a diagnostic nobody trusts.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};

use crate::{
    config::ComposeFile,
    error::{ComposeError, Result},
};

/// Rejects dependencies on undeclared containers and any dependency cycle.
pub fn validate_dependencies(file: &ComposeFile) -> Result<()> {
    for (key, container) in &file.containers {
        for dependency in &container.start_after {
            if !file.containers.contains_key(dependency) {
                return Err(ComposeError::UnknownDependency {
                    container: key.clone(),
                    dependency: dependency.clone(),
                });
            }
        }
    }
    let graph = file
        .containers
        .iter()
        .map(|(key, container)| (key.as_str(), container.start_after.as_slice()));
    match find_cycle(graph) {
        Some(cycle) => Err(ComposeError::dependency_cycle(cycle)),
        None => Ok(()),
    }
}

/// The first cycle a depth-first walk meets, closed: its first node is
/// repeated at the end (`[a, b, a]`).
///
/// The walk follows the order of `graph` and of each `start_after` list, so
/// the same graph always reports the same cycle. Edges to nodes outside
/// `graph` are ignored: they cannot close a cycle. The walk keeps its own
/// stack, so a long chain of dependencies cannot overflow the thread's.
pub(crate) fn find_cycle<'a>(
    graph: impl IntoIterator<Item = (&'a str, &'a [String])>,
) -> Option<Vec<String>> {
    let graph: Vec<(&'a str, &'a [String])> = graph.into_iter().collect();
    let edges: HashMap<&'a str, &'a [String]> = graph.iter().copied().collect();
    let mut settled: HashSet<&'a str> = HashSet::new();
    for (root, _) in &graph {
        if settled.contains(root) {
            continue;
        }
        // The path from `root`: each node with how many of its dependencies
        // the walk has already followed.
        let mut path: Vec<(&'a str, usize)> = vec![(*root, 0)];
        let mut on_path: HashSet<&'a str> = HashSet::from([*root]);
        while let Some(&(key, followed)) = path.last() {
            let dependencies = edges.get(key).copied().unwrap_or_default();
            let Some(dependency) = dependencies.get(followed).map(String::as_str) else {
                path.pop();
                on_path.remove(key);
                settled.insert(key);
                continue;
            };
            if let Some((_, followed)) = path.last_mut() {
                *followed += 1;
            }
            if !edges.contains_key(dependency) || settled.contains(dependency) {
                continue;
            }
            if on_path.contains(dependency) {
                let start = path
                    .iter()
                    .position(|(entry, _)| *entry == dependency)
                    .unwrap_or_default();
                let mut cycle: Vec<String> = path[start..]
                    .iter()
                    .map(|(entry, _)| entry.to_string())
                    .collect();
                cycle.push(dependency.to_string());
                return Some(cycle);
            }
            path.push((dependency, 0));
            on_path.insert(dependency);
        }
    }
    None
}

/// Where one edge of a dependency cycle was declared.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum EdgeOrigin {
    /// Only a `start_after` entry in the compose file. `resolved` names the
    /// release the same edit resolved for the dependent container, which does
    /// not need this edge; `None` when the edit did not resolve that container,
    /// so nothing says whether its release needs it.
    ComposeFile {
        file: String,
        resolved: Option<String>,
    },
    /// A dependency of the package release the registry resolved.
    Registry { package: String },
    /// Both: the compose file lists it, and the release requires it too.
    Both { file: String, package: String },
}

/// One edge of a dependency cycle: `from` starts after `to`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CycleEdge {
    pub from: String,
    pub to: String,
    pub origin: EdgeOrigin,
}

/// What the registry resolved for one container in an edit: its release and
/// the dependencies that release brings into the compose file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ResolvedEdges {
    /// The release, as the operator would look it up (`harness@1.11.6`).
    pub package: String,
    pub start_after: Vec<String>,
}

/// Says where every edge of a cycle came from, when the cycle only exists
/// after an edit merged the `resolved` dependencies into `declared`.
///
/// The merged file keeps one `start_after` list per container, so without this
/// the operator sees `a -> b -> a` and cannot tell which edge is theirs to
/// remove. An edge neither side declares leaves the cycle unexplained rather
/// than half explained. Any other error is returned as it is.
pub(crate) fn explain_cycle(
    error: ComposeError,
    declared: &ComposeFile,
    file: &str,
    resolved: &BTreeMap<String, ResolvedEdges>,
) -> ComposeError {
    let ComposeError::DependencyCycle { path, cycle, edges } = error else {
        return error;
    };
    let explained = if edges.is_empty() {
        cycle_edges(&cycle, |from, to| {
            let local = declared
                .containers
                .get(from)
                .is_some_and(|container| container.start_after.iter().any(|d| d == to));
            let release = resolved.get(from);
            let required = release.filter(|release| release.start_after.iter().any(|d| d == to));
            match (local, required) {
                (true, Some(release)) => Some(EdgeOrigin::Both {
                    file: file.to_string(),
                    package: release.package.clone(),
                }),
                (true, None) => Some(EdgeOrigin::ComposeFile {
                    file: file.to_string(),
                    resolved: release.map(|release| release.package.clone()),
                }),
                (false, Some(release)) => Some(EdgeOrigin::Registry {
                    package: release.package.clone(),
                }),
                (false, None) => None,
            }
        })
        .unwrap_or_default()
    } else {
        edges
    };
    ComposeError::DependencyCycle {
        path,
        cycle,
        edges: explained,
    }
}

/// The edges of a closed `cycle`, each with the origin `origin` gives it.
/// `None` when any edge has no known origin.
pub(crate) fn cycle_edges(
    cycle: &[String],
    mut origin: impl FnMut(&str, &str) -> Option<EdgeOrigin>,
) -> Option<Vec<CycleEdge>> {
    cycle
        .windows(2)
        .map(|pair| {
            let (from, to) = (pair[0].as_str(), pair[1].as_str());
            origin(from, to).map(|origin| CycleEdge {
                from: from.to_string(),
                to: to.to_string(),
                origin,
            })
        })
        .collect()
}

/// The part of a cycle message after its path: each edge with its origin, and
/// which compose-file edge to remove to break the cycle. Empty without edges.
pub(crate) fn describe_cycle_edges(edges: &[CycleEdge]) -> String {
    if edges.is_empty() {
        return String::new();
    }
    let described = edges
        .iter()
        .map(|edge| {
            let origin = match &edge.origin {
                EdgeOrigin::ComposeFile {
                    file,
                    resolved: Some(release),
                } => format!("start_after in {file}, not required by {release}"),
                EdgeOrigin::ComposeFile {
                    file,
                    resolved: None,
                } => format!("start_after in {file}"),
                EdgeOrigin::Registry { package } => format!("required by {package}"),
                EdgeOrigin::Both { file, package } => {
                    format!("start_after in {file}, also required by {package}")
                }
            };
            format!("{} -> {}: {origin}", edge.from, edge.to)
        })
        .collect::<Vec<_>>()
        .join("; ");
    format!(" ({described}){}", break_hint(edges))
}

/// Which compose-file edge breaks the cycle. One the resolved release does
/// not need is safe to remove. Without one, every compose-file edge is a
/// candidate, to remove once its container no longer needs it.
fn break_hint(edges: &[CycleEdge]) -> String {
    let safe = edges.iter().find_map(|edge| match &edge.origin {
        EdgeOrigin::ComposeFile {
            file,
            resolved: Some(_),
        } => Some((edge, file)),
        _ => None,
    });
    if let Some((edge, file)) = safe {
        return format!(
            ". To break it, remove {} from {}'s start_after in {file}",
            edge.to, edge.from
        );
    }
    let mut file = None;
    let candidates: Vec<String> = edges
        .iter()
        .filter_map(|edge| match &edge.origin {
            EdgeOrigin::ComposeFile { file: named, .. } => {
                file = Some(named.as_str());
                Some(format!("{} from {}'s start_after", edge.to, edge.from))
            }
            _ => None,
        })
        .collect();
    match file {
        Some(file) => format!(
            ". To break it, once the container no longer needs it, remove {} in {file}",
            candidates.join(" or ")
        ),
        None => String::new(),
    }
}

/// Start order: every dependency precedes its dependents. Ready containers are
/// emitted in declaration order.
/// The graph as something to draw: `(container, depth)`, a container under the
/// one that waits for it.
///
/// A container two others need has one place to sit, and it takes the first in
/// declaration order — a tree cannot show a diamond, and repeating the row
/// would make the same worker look like two.
pub fn outline(file: &ComposeFile, order: &[String]) -> Vec<(String, usize)> {
    let shown: std::collections::BTreeSet<&str> = order.iter().map(String::as_str).collect();

    // Who waits for whom, keeping declaration order so the choice is stable.
    let mut parent: std::collections::HashMap<&str, &str> = std::collections::HashMap::new();
    for (key, container) in &file.containers {
        // Both ends have to be drawn. `up container=x` plans a partial order,
        // and a parent outside it is never walked — so the dependency under it
        // would be neither a root nor reachable, and would vanish from a block
        // whose whole job is to show everything.
        if !shown.contains(key.as_str()) {
            continue;
        }
        for dependency in &container.start_after {
            if shown.contains(dependency.as_str()) {
                parent.entry(dependency.as_str()).or_insert(key.as_str());
            }
        }
    }

    let mut children: std::collections::HashMap<&str, Vec<&str>> = std::collections::HashMap::new();
    for key in order {
        if let Some(owner) = parent.get(key.as_str()) {
            children.entry(owner).or_default().push(key.as_str());
        }
    }

    fn walk(
        key: &str,
        depth: usize,
        children: &std::collections::HashMap<&str, Vec<&str>>,
        out: &mut Vec<(String, usize)>,
    ) {
        out.push((key.to_string(), depth));
        for child in children.get(key).cloned().unwrap_or_default() {
            walk(child, depth + 1, children, out);
        }
    }

    let mut out = Vec::new();
    for key in order {
        if !parent.contains_key(key.as_str()) {
            walk(key, 0, &children, &mut out);
        }
    }
    out
}

/// The same order, grouped by what can happen at once.
///
/// Each wave holds containers whose dependencies are all in earlier waves, so
/// nothing inside one waits on anything else inside it. A file with no
/// `start_after` is a single wave; a chain is one container per wave.
///
/// The grouping is derived from the order rather than computed again, so the
/// two cannot disagree about what depends on what.
pub fn waves(file: &ComposeFile, order: &[String]) -> Vec<Vec<String>> {
    let mut placed: std::collections::HashMap<&str, usize> = std::collections::HashMap::new();
    let mut waves: Vec<Vec<String>> = Vec::new();

    for key in order {
        let at = file
            .containers
            .get(key)
            .map(|container| {
                container
                    .start_after
                    .iter()
                    // A dependency outside `order` is one this operation is not
                    // starting — already running, or not targeted — so it does
                    // not hold anything back.
                    .filter_map(|dependency| placed.get(dependency.as_str()))
                    .map(|wave| wave + 1)
                    .max()
                    .unwrap_or(0)
            })
            .unwrap_or(0);

        placed.insert(key.as_str(), at);
        if waves.len() <= at {
            waves.resize(at + 1, Vec::new());
        }
        waves[at].push(key.clone());
    }
    waves
}

pub fn topo_order(file: &ComposeFile) -> Result<Vec<String>> {
    let mut pending: HashMap<&str, usize> = HashMap::new();
    let mut dependents: HashMap<&str, Vec<&str>> = HashMap::new();

    for (key, container) in &file.containers {
        pending.insert(key.as_str(), container.start_after.len());
        for dependency in &container.start_after {
            dependents
                .entry(dependency.as_str())
                .or_default()
                .push(key.as_str());
        }
    }

    let mut ready: VecDeque<&str> = file
        .containers
        .keys()
        .filter(|key| pending.get(key.as_str()).copied() == Some(0))
        .map(|key| key.as_str())
        .collect();

    let mut order = Vec::with_capacity(file.containers.len());
    while let Some(key) = ready.pop_front() {
        order.push(key.to_string());
        // Declaration order again: dependents were collected in that order, so
        // draining them in sequence keeps the output reproducible.
        for dependent in dependents.get(key).cloned().unwrap_or_default() {
            if let Some(count) = pending.get_mut(dependent) {
                *count -= 1;
                if *count == 0 {
                    ready.push_back(dependent);
                }
            }
        }
    }

    if order.len() != file.containers.len() {
        // Unreachable through `ComposeFile::parse`, which rejects cycles first.
        return Err(ComposeError::DependencyCycle {
            path: "unresolved dependencies".to_string(),
            cycle: Vec::new(),
            edges: Vec::new(),
        });
    }
    Ok(order)
}

/// `key` plus everything it transitively depends on — what `up <key>` has to
/// start for `key` to be usable.
pub fn dependency_closure(file: &ComposeFile, key: &str) -> HashSet<String> {
    let mut closure = HashSet::new();
    let mut queue = VecDeque::from([key.to_string()]);

    while let Some(current) = queue.pop_front() {
        if !closure.insert(current.clone()) {
            continue;
        }
        if let Some(container) = file.containers.get(&current) {
            for dependency in &container.start_after {
                queue.push_back(dependency.clone());
            }
        }
    }
    closure
}

/// Local containers that must stop before `key` can stop: its transitive
/// dependents, in the order they have to stop in.
///
/// Discovery order is not stop order. A breadth-first walk of `db <- api <-
/// web` reaches `api` before `web`, and stopping in that order leaves `web`
/// calling a dependency that is already gone — the state teardown exists to
/// prevent. Reversing the start order applies the rule a whole-project
/// teardown already follows to this subgraph, instead of maintaining a second
/// ordering rule beside it.
pub fn transitive_dependents(file: &ComposeFile, key: &str) -> Vec<String> {
    let mut discovered = HashSet::new();
    let mut queue = VecDeque::from([key.to_string()]);

    while let Some(current) = queue.pop_front() {
        for (candidate, container) in &file.containers {
            if !container.start_after.iter().any(|dep| dep == &current) {
                continue;
            }
            if discovered.insert(candidate.clone()) {
                queue.push_back(candidate.clone());
            }
        }
    }

    // `ComposeFile::parse` rejects cycles, so the sort cannot fail here. The
    // fallback keeps this function infallible rather than describing a path
    // callers can reach; declaration order is at least reproducible.
    let Ok(start_order) = topo_order(file) else {
        return file
            .containers
            .keys()
            .filter(|candidate| discovered.contains(*candidate))
            .cloned()
            .collect();
    };

    start_order
        .into_iter()
        .rev()
        .filter(|candidate| discovered.contains(candidate))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{CycleEdge, EdgeOrigin, describe_cycle_edges, find_cycle};

    #[test]
    fn a_cycle_at_the_end_of_a_long_chain_is_found_without_overflowing_the_stack() {
        // Far deeper than a recursive walk fits in a test thread's stack.
        let length = 200_000;
        let keys: Vec<String> = (0..length).map(|index| format!("n{index}")).collect();
        let mut start_after: Vec<Vec<String>> =
            keys.iter().skip(1).map(|next| vec![next.clone()]).collect();
        start_after.push(vec![keys[length - 2].clone()]);
        let graph = keys
            .iter()
            .zip(&start_after)
            .map(|(key, deps)| (key.as_str(), deps.as_slice()));

        let cycle = find_cycle(graph).expect("the chain ends in a cycle");

        assert_eq!(
            cycle,
            [
                keys[length - 2].clone(),
                keys[length - 1].clone(),
                keys[length - 2].clone()
            ]
        );
    }

    #[test]
    fn a_cycle_is_reported_in_walk_order_and_closed() {
        let a = vec!["b".to_string(), "outside".to_string()];
        let b = vec!["c".to_string()];
        let c = vec!["a".to_string()];
        let graph = [
            ("a", a.as_slice()),
            ("b", b.as_slice()),
            ("c", c.as_slice()),
        ];

        assert_eq!(find_cycle(graph).unwrap(), ["a", "b", "c", "a"]);
    }

    #[test]
    fn a_cycle_without_a_compose_file_only_edge_names_no_fix() {
        let edges = [
            CycleEdge {
                from: "a".into(),
                to: "b".into(),
                origin: EdgeOrigin::Registry {
                    package: "a@1.0.0".into(),
                },
            },
            CycleEdge {
                from: "b".into(),
                to: "a".into(),
                origin: EdgeOrigin::Both {
                    file: "worker-compose.yaml".into(),
                    package: "b@2.0.0".into(),
                },
            },
        ];

        assert_eq!(
            describe_cycle_edges(&edges),
            " (a -> b: required by a@1.0.0; b -> a: start_after in worker-compose.yaml, also \
             required by b@2.0.0)"
        );
    }
}
