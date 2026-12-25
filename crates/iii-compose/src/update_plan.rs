// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! What `compose::update-check` answers: what `compose::update` would move, and why each other
//! worker stays, read from the same resolution the update itself runs.

use std::collections::{BTreeMap, BTreeSet};

use schemars::JsonSchema;
use serde::Serialize;

use crate::config::{ComposeFile, WorkerSource};

/// What `compose::update` would do to a project. Nothing in it has happened.
#[derive(Debug, Clone, Serialize, JsonSchema, PartialEq, Eq)]
pub struct UpdatePlan {
    /// Whether the update would write the compose file or the lock.
    pub changed: bool,
    /// Whether the update would edit the compose file: a dependency added or removed, a
    /// selector changed.
    pub file_changed: bool,
    /// Whether the update would write the lock.
    pub lock_changed: bool,
    /// Whether the update would restart the project, because a package or the graph changes.
    pub restart: bool,
    /// One entry per container, in file order; containers the update would add come last.
    pub workers: Vec<PlannedWorker>,
}

/// What an update would do to one container.
#[derive(Debug, Clone, Serialize, JsonSchema, PartialEq, Eq)]
pub struct PlannedWorker {
    /// The container key.
    pub worker: String,
    /// What happens to its package version. A selector the file would rewrite shows in
    /// `selector_from`, also when the version stays.
    pub change: WorkerChange,
    /// The version the lock holds now.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    /// The version the lock would hold after the update.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub to: Option<String>,
    /// The resulting registry selector. Absent for removed containers and path workers.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub selector: Option<String>,
    /// The selector the compose file declares now, when the update would change it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub selector_from: Option<String>,
    /// Why the worker stays as it is. Only with `change: none`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<StayReason>,
}

#[derive(Debug, Clone, Copy, Serialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum WorkerChange {
    /// Its package moves from `from` to `to`.
    Update,
    /// A new dependency the update would declare.
    Add,
    /// A generated dependency no remaining graph needs.
    Remove,
    /// It stays as it is; `reason` says why.
    None,
}

#[derive(Debug, Clone, Copy, Serialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum StayReason {
    /// The lock already holds the release its selector resolves to.
    Current,
    /// Its selector is an exact version, which the update keeps.
    Pinned,
    /// A `path://` worker has no registry selector.
    Path,
    /// The update would not resolve it: the request named other workers.
    NotRequested,
    /// A dependency `compose::add` generated that no updated dependency graph includes any
    /// more, kept because something still starts after it.
    Unreached,
}

/// The resolution a plan is read from: the file before and after, and the lock versions.
pub(crate) struct Resolution<'a> {
    pub before: &'a ComposeFile,
    pub after: &'a ComposeFile,
    /// The concrete version of each package in the lock before the update.
    pub locked_before: &'a BTreeMap<String, String>,
    /// The concrete version of each package the update would lock.
    pub locked_after: BTreeMap<String, String>,
    /// The containers whose package the update would change. A container whose locked version
    /// changes counts as moved too.
    pub moved: BTreeSet<String>,
    /// The containers the update resolved: those requested and their dependency graphs.
    pub considered: BTreeSet<String>,
    /// Generated dependencies no updated graph includes any more.
    pub unreached: BTreeSet<String>,
    /// Dependencies `compose::add` generated, whose exact selector follows their graph.
    pub generated: &'a BTreeSet<String>,
    pub file_changed: bool,
    pub lock_changed: bool,
    pub restart: bool,
}

impl UpdatePlan {
    pub(crate) fn new(resolution: Resolution<'_>) -> Self {
        let Resolution {
            before,
            after,
            locked_before,
            locked_after,
            moved,
            considered,
            unreached,
            generated,
            file_changed,
            lock_changed,
            restart,
        } = resolution;
        let added = after
            .containers
            .keys()
            .filter(|key| !before.containers.contains_key(*key));
        let workers = before
            .containers
            .keys()
            .chain(added)
            .map(|key| {
                let old = before.containers.get(key);
                let new = after.containers.get(key);
                let selector = new.and_then(|container| container.requested());
                let selector_from = old
                    .and_then(|container| container.requested())
                    .filter(|from| selector.is_some_and(|to| to != *from));
                let from = old.and_then(|_| locked_before.get(key).cloned());
                let to = new.and_then(|_| locked_after.get(key).cloned());
                // The same package under another version still moves the lock, and so does a
                // version where the lock had none that matched the file.
                let version_moves = to.is_some() && from != to;
                let (change, reason) = match (old, new) {
                    (Some(_), None) => (WorkerChange::Remove, None),
                    (None, _) => (WorkerChange::Add, None),
                    (Some(container), Some(_))
                        if matches!(container.worker, WorkerSource::Path { .. }) =>
                    {
                        (WorkerChange::None, Some(StayReason::Path))
                    }
                    _ if moved.contains(key) || version_moves => (WorkerChange::Update, None),
                    _ if unreached.contains(key) => {
                        (WorkerChange::None, Some(StayReason::Unreached))
                    }
                    _ if !considered.contains(key) => {
                        (WorkerChange::None, Some(StayReason::NotRequested))
                    }
                    // An exact version the file already declares, not one the update writes.
                    _ if !generated.contains(key)
                        && selector_from.is_none()
                        && selector
                            .is_some_and(|selector| semver::Version::parse(selector).is_ok()) =>
                    {
                        (WorkerChange::None, Some(StayReason::Pinned))
                    }
                    _ => (WorkerChange::None, Some(StayReason::Current)),
                };
                PlannedWorker {
                    worker: key.clone(),
                    change,
                    from,
                    to,
                    selector: selector.map(str::to_owned),
                    selector_from: selector_from.map(str::to_owned),
                    reason,
                }
            })
            .collect();
        UpdatePlan {
            changed: file_changed || lock_changed,
            file_changed,
            lock_changed,
            restart,
            workers,
        }
    }

    /// The plan of an update that resolves nothing: every selected root already declares
    /// the exact version asked for, or the project has no package to move.
    pub(crate) fn unchanged(
        compose: &ComposeFile,
        locked: &BTreeMap<String, String>,
        considered: BTreeSet<String>,
    ) -> Self {
        Self::new(Resolution {
            before: compose,
            after: compose,
            locked_before: locked,
            locked_after: locked.clone(),
            moved: BTreeSet::new(),
            considered,
            unreached: BTreeSet::new(),
            generated: &BTreeSet::new(),
            file_changed: false,
            lock_changed: false,
            restart: false,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;

    fn parse(text: &str) -> ComposeFile {
        ComposeFile::parse(text, Path::new("worker-compose.yaml")).unwrap()
    }

    fn versions(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(key, version)| (key.to_string(), version.to_string()))
            .collect()
    }

    fn keys(keys: &[&str]) -> BTreeSet<String> {
        keys.iter().map(|key| key.to_string()).collect()
    }

    fn entry(plan: &UpdatePlan, key: &str) -> PlannedWorker {
        plan.workers
            .iter()
            .find(|worker| worker.worker == key)
            .unwrap_or_else(|| panic!("{key} is not in {plan:?}"))
            .clone()
    }

    #[test]
    fn a_plan_says_what_moves_and_why_the_rest_stays() {
        let before = parse(
            "containers:
  state: {worker: package://state, version: ^0.22}
  queue: {worker: package://queue, version: 0.22.8}
  cache: {worker: package://cache, version: latest}
  old-dep: {worker: package://old-dep, version: 1.0.0}
  app: {worker: path://./app}
",
        );
        let after = parse(
            "containers:
  state: {worker: package://state, version: ^0.22}
  queue: {worker: package://queue, version: 0.22.8}
  cache: {worker: package://cache, version: latest}
  app: {worker: path://./app}
  new-dep: {worker: package://new-dep, version: 2.0.0}
",
        );
        let locked_before = versions(&[
            ("state", "0.22.1"),
            ("queue", "0.22.8"),
            ("cache", "1.0.0"),
            ("old-dep", "1.0.0"),
        ]);
        let plan = UpdatePlan::new(Resolution {
            before: &before,
            after: &after,
            locked_before: &locked_before,
            locked_after: versions(&[
                ("state", "0.22.4"),
                ("queue", "0.22.8"),
                ("cache", "1.0.0"),
                ("new-dep", "2.0.0"),
            ]),
            moved: keys(&["state", "new-dep"]),
            considered: keys(&["state", "queue", "cache", "new-dep"]),
            generated: &keys(&["old-dep", "new-dep"]),
            unreached: BTreeSet::new(),
            file_changed: true,
            lock_changed: true,
            restart: true,
        });

        let order: Vec<&str> = plan.workers.iter().map(|w| w.worker.as_str()).collect();
        assert_eq!(
            order,
            ["state", "queue", "cache", "old-dep", "app", "new-dep"]
        );
        let state = entry(&plan, "state");
        assert_eq!(state.change, WorkerChange::Update);
        assert_eq!(
            (state.from.as_deref(), state.to.as_deref()),
            (Some("0.22.1"), Some("0.22.4"))
        );
        assert_eq!(state.selector.as_deref(), Some("^0.22"));
        assert_eq!(state.selector_from, None);
        assert_eq!(entry(&plan, "queue").reason, Some(StayReason::Pinned));
        assert_eq!(entry(&plan, "cache").reason, Some(StayReason::Current));
        assert_eq!(entry(&plan, "app").reason, Some(StayReason::Path));
        let removed = entry(&plan, "old-dep");
        assert_eq!((removed.selector, removed.selector_from), (None, None));
        assert_eq!(removed.change, WorkerChange::Remove);
        assert_eq!((removed.from.as_deref(), removed.to), (Some("1.0.0"), None));
        let added = entry(&plan, "new-dep");
        assert_eq!(added.change, WorkerChange::Add);
        assert_eq!((added.from, added.to.as_deref()), (None, Some("2.0.0")));
        assert!(plan.changed && plan.restart);
    }

    #[test]
    fn a_selector_the_update_rewrites_is_reported_with_the_one_it_replaces() {
        let before = parse("containers:\n  state: {worker: package://state, version: 0.22.1}\n");
        let after = parse("containers:\n  state: {worker: package://state, version: latest}\n");
        let plan = UpdatePlan::new(Resolution {
            before: &before,
            after: &after,
            locked_before: &versions(&[("state", "0.22.1")]),
            locked_after: versions(&[("state", "0.23.0")]),
            moved: keys(&["state"]),
            considered: keys(&["state"]),
            generated: &BTreeSet::new(),
            unreached: BTreeSet::new(),
            file_changed: true,
            lock_changed: true,
            restart: true,
        });

        let state = entry(&plan, "state");
        assert_eq!(state.selector.as_deref(), Some("latest"));
        assert_eq!(state.selector_from.as_deref(), Some("0.22.1"));
    }

    #[test]
    fn an_unchanged_plan_names_the_requested_and_the_rest() {
        let compose = parse(
            "containers:\n  state: {worker: package://state, version: 0.22.1}\n  queue: {worker: package://queue, version: ^1}\n",
        );
        let locked = versions(&[("state", "0.22.1"), ("queue", "1.2.0")]);

        let plan = UpdatePlan::unchanged(&compose, &locked, keys(&["state"]));
        assert!(!plan.changed && !plan.restart);
        assert_eq!(entry(&plan, "state").reason, Some(StayReason::Pinned));
        let queue = entry(&plan, "queue");
        assert_eq!(queue.reason, Some(StayReason::NotRequested));
        assert_eq!(
            (queue.from.as_deref(), queue.to.as_deref()),
            (Some("1.2.0"), Some("1.2.0"))
        );
    }

    #[test]
    fn a_generated_dependency_no_graph_reaches_is_unreached() {
        let compose = parse(
            "containers:\n  api: {worker: package://api, version: latest}\n  dep: {worker: package://dep, version: 1.0.0}\n",
        );
        let locked = versions(&[("api", "1.0.0"), ("dep", "1.0.0")]);
        let plan = UpdatePlan::new(Resolution {
            before: &compose,
            after: &compose,
            locked_before: &locked,
            locked_after: locked.clone(),
            moved: BTreeSet::new(),
            considered: keys(&["api"]),
            unreached: keys(&["dep"]),
            generated: &keys(&["dep"]),
            file_changed: false,
            lock_changed: false,
            restart: false,
        });
        assert_eq!(entry(&plan, "api").reason, Some(StayReason::Current));
        assert_eq!(entry(&plan, "dep").reason, Some(StayReason::Unreached));
    }

    #[test]
    fn a_version_the_lock_did_not_match_is_an_update() {
        let compose = parse("containers:\n  state: {worker: package://state, version: ^0.23}\n");
        let plan = UpdatePlan::new(Resolution {
            before: &compose,
            after: &compose,
            locked_before: &BTreeMap::new(),
            locked_after: versions(&[("state", "0.23.1")]),
            moved: BTreeSet::new(),
            considered: keys(&["state"]),
            unreached: BTreeSet::new(),
            generated: &BTreeSet::new(),
            file_changed: false,
            lock_changed: true,
            restart: false,
        });
        let state = entry(&plan, "state");
        assert_eq!(state.change, WorkerChange::Update);
        assert_eq!((state.from, state.to.as_deref()), (None, Some("0.23.1")));
    }

    #[test]
    fn a_pin_the_update_writes_is_not_one_it_keeps() {
        let before = parse("containers:\n  state: {worker: package://state, version: ^0.22}\n");
        let after = parse("containers:\n  state: {worker: package://state, version: 0.22.4}\n");
        let locked = versions(&[("state", "0.22.4")]);
        let plan = UpdatePlan::new(Resolution {
            before: &before,
            after: &after,
            locked_before: &locked,
            locked_after: locked.clone(),
            moved: BTreeSet::new(),
            considered: keys(&["state"]),
            unreached: BTreeSet::new(),
            generated: &BTreeSet::new(),
            file_changed: true,
            lock_changed: false,
            restart: false,
        });
        let state = entry(&plan, "state");
        assert_eq!(state.reason, Some(StayReason::Current));
        assert_eq!(state.selector_from.as_deref(), Some("^0.22"));
    }

    #[test]
    fn the_plan_serializes_without_empty_fields() {
        let compose = parse("containers:\n  app: {worker: path://./app, version: 1.0.0}\n");
        let plan = UpdatePlan::unchanged(&compose, &BTreeMap::new(), BTreeSet::new());
        assert_eq!(
            serde_json::to_value(&plan).unwrap(),
            serde_json::json!({
                "changed": false,
                "file_changed": false,
                "lock_changed": false,
                "restart": false,
                "workers": [{"worker": "app", "change": "none", "reason": "path"}],
            })
        );
    }
}
