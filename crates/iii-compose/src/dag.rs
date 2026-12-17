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

use std::collections::{HashMap, HashSet, VecDeque};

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
    detect_cycle(file)
}

fn detect_cycle(file: &ComposeFile) -> Result<()> {
    let mut settled: HashSet<&str> = HashSet::new();
    let mut on_path: Vec<&str> = Vec::new();

    for key in file.containers.keys() {
        visit(file, key.as_str(), &mut settled, &mut on_path)?;
    }
    Ok(())
}

fn visit<'a>(
    file: &'a ComposeFile,
    key: &'a str,
    settled: &mut HashSet<&'a str>,
    on_path: &mut Vec<&'a str>,
) -> Result<()> {
    if settled.contains(key) {
        return Ok(());
    }
    if let Some(start) = on_path.iter().position(|entry| *entry == key) {
        let mut cycle: Vec<&str> = on_path[start..].to_vec();
        cycle.push(key);
        return Err(ComposeError::DependencyCycle {
            path: cycle.join(" -> "),
            edges: Vec::new(),
        });
    }

    on_path.push(key);
    // `validate_dependencies` rejects unknown edges before we get here, so a
    // missing entry can only mean the graph was mutated between the two.
    if let Some(container) = file.containers.get(key) {
        for dependency in &container.start_after {
            let dependency = file
                .containers
                .get_key_value(dependency)
                .map(|(stored, _)| stored.as_str())
                .unwrap_or(dependency.as_str());
            visit(file, dependency, settled, on_path)?;
        }
    }
    on_path.pop();
    settled.insert(key);
    Ok(())
}

/// Where one edge of a dependency cycle was declared.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EdgeOrigin {
    /// A `start_after` entry in the compose file, and nothing else.
    ComposeFile { file: String },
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

/// The dependencies a resolved package release brings into the compose file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RegistryEdges {
    /// `reference@version`, as the operator would look it up.
    pub package: String,
    pub start_after: Vec<String>,
}

/// Says where every edge of a cycle came from, when the cycle only exists
/// after an edit merged `registry` dependencies into `declared`.
///
/// The merged file keeps one `start_after` list per container, so without this
/// the operator sees `a -> b -> a` and cannot tell which of the two edges is
/// theirs to remove. Any other error is returned as it is.
pub(crate) fn explain_cycle(
    error: ComposeError,
    declared: &ComposeFile,
    file: &str,
    registry: &std::collections::BTreeMap<String, RegistryEdges>,
) -> ComposeError {
    let ComposeError::DependencyCycle { path, edges } = error else {
        return error;
    };
    if !edges.is_empty() {
        return ComposeError::DependencyCycle { path, edges };
    }
    let nodes: Vec<&str> = path.split(" -> ").collect();
    let edges: Vec<CycleEdge> = nodes
        .windows(2)
        .filter_map(|pair| {
            let (from, to) = (pair[0], pair[1]);
            let local = declared
                .containers
                .get(from)
                .is_some_and(|container| container.start_after.iter().any(|d| d == to));
            let package = registry
                .get(from)
                .filter(|edges| edges.start_after.iter().any(|d| d == to))
                .map(|edges| edges.package.clone());
            let origin = match (local, package) {
                (true, Some(package)) => EdgeOrigin::Both {
                    file: file.to_string(),
                    package,
                },
                (true, None) => EdgeOrigin::ComposeFile {
                    file: file.to_string(),
                },
                (false, Some(package)) => EdgeOrigin::Registry { package },
                (false, None) => return None,
            };
            Some(CycleEdge {
                from: from.to_string(),
                to: to.to_string(),
                origin,
            })
        })
        .collect();
    ComposeError::DependencyCycle { path, edges }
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
                EdgeOrigin::ComposeFile { file } => format!("start_after in {file}"),
                EdgeOrigin::Registry { package } => format!("required by {package}"),
                EdgeOrigin::Both { file, package } => {
                    format!("start_after in {file}, also required by {package}")
                }
            };
            format!("{} -> {}: {origin}", edge.from, edge.to)
        })
        .collect::<Vec<_>>()
        .join("; ");
    let fix = edges.iter().find_map(|edge| match &edge.origin {
        EdgeOrigin::ComposeFile { file } => Some(format!(
            ". To break it, remove {} from {}'s start_after in {file}",
            edge.to, edge.from
        )),
        _ => None,
    });
    format!(" ({described}){}", fix.unwrap_or_default())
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
    use super::{CycleEdge, EdgeOrigin, describe_cycle_edges};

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
