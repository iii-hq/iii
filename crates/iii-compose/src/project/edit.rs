// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! What `compose::up` applies when the compose file on disk is not the one the project holds:
//! the workers whose declaration changed, and the workers the file no longer declares.

use std::collections::BTreeSet;

use crate::config::{ComposeFile, Container};

/// The workers an edit of the compose file touches. A worker that is new in the file is not
/// here: the `up` after the edit starts it, as it starts any declared worker that does not run.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Edit {
    /// Running, and declared in both files with another declaration or left unapplied by an
    /// earlier edit: in the start order of the new file. One that does not run starts from the
    /// new declaration when an `up` starts it.
    pub restart: Vec<String>,
    /// Held, and no longer declared: dependents first.
    pub removed: Vec<String>,
}

impl Edit {
    /// The edit from `held` to `declared`, for the workers of `running`. `unapplied` names
    /// workers an earlier edit gave a new declaration and did not restart: they restart too while
    /// the file still declares them.
    pub(crate) fn of(
        held: &ComposeFile,
        declared: &ComposeFile,
        unapplied: &BTreeSet<String>,
        running: &BTreeSet<String>,
    ) -> Self {
        let order = declared
            .start_order()
            .unwrap_or_else(|_| declared.containers.keys().cloned().collect());
        let restart = order
            .into_iter()
            .filter(|key| running.contains(key))
            .filter(|key| match held.containers.get(key) {
                Some(before) => {
                    unapplied.contains(key)
                        || !same(held, before, declared, &declared.containers[key])
                }
                None => false,
            })
            .collect();
        let gone: BTreeSet<&str> = held
            .containers
            .keys()
            .filter(|key| !declared.containers.contains_key(*key))
            .map(String::as_str)
            .collect();
        // As `compose::remove` orders them: a VM before the adapter it boots through, so its
        // removal does not find the adapter stopped and start it again.
        let removed = crate::daemon::removal_order(held, &gone).unwrap_or_else(|_| {
            let mut order: Vec<String> = held
                .start_order()
                .unwrap_or_else(|_| held.containers.keys().cloned().collect())
                .into_iter()
                .filter(|key| gone.contains(key.as_str()))
                .collect();
            order.reverse();
            order
        });
        Self { restart, removed }
    }

    /// Keeps in [`Self::restart`] only what an `up` of `target` starts: `target` and what it
    /// depends on in `declared`. Returns the others, which keep running their previous
    /// declaration until an `up` that starts them. Without a target, the whole edit applies.
    pub(crate) fn within(&mut self, declared: &ComposeFile, target: Option<&str>) -> Vec<String> {
        let Some(target) = target else {
            return Vec::new();
        };
        let closure = crate::dag::dependency_closure(declared, target);
        let (kept, deferred) = std::mem::take(&mut self.restart)
            .into_iter()
            .partition(|key| closure.contains(key));
        self.restart = kept;
        deferred
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.restart.is_empty() && self.removed.is_empty()
    }
}

/// Whether `before`, of `held`, and `after`, of `declared`, start the same worker. Every field of
/// the declaration counts, with the values the file gives it (`required_default`, `restart_default`,
/// the file's `startup_timeout`, `fx.stale` and tiers are in each worker's own fields), and so does
/// the grade ceiling that `fx.trust.authors` gives it. The lock's result for the same selector does not:
/// a new one applies at the worker's next start, as before.
pub(crate) fn same(
    held: &ComposeFile,
    before: &Container,
    declared: &ComposeFile,
    after: &Container,
) -> bool {
    // Destructured, so a new field of the declaration cannot be left out of the compare.
    let Container {
        worker,
        version,
        resolved_package: _,
        start_after,
        config_name,
        config_override,
        scripts,
        base_image,
        working_dir,
        environment,
        env_file,
        startup_timeout,
        required,
        restart,
        fx,
    } = before;
    *worker == after.worker
        && *version == after.version
        && *start_after == after.start_after
        && *config_name == after.config_name
        && *config_override == after.config_override
        && *scripts == after.scripts
        && *base_image == after.base_image
        && *working_dir == after.working_dir
        && *environment == after.environment
        && *env_file == after.env_file
        && *startup_timeout == after.startup_timeout
        && *required == after.required
        && *restart == after.restart
        && *fx == after.fx
        && crate::fx::trust::ceiling(before, &held.fx.trusted_authors)
            == crate::fx::trust::ceiling(after, &declared.fx.trusted_authors)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(text: &str) -> ComposeFile {
        ComposeFile::parse(text, "/project/worker-compose.yaml").unwrap()
    }

    /// Every worker of `file` runs.
    fn all(file: &ComposeFile) -> BTreeSet<String> {
        file.containers.keys().cloned().collect()
    }

    const HELD: &str = "containers:
  db: {worker: path://./db}
  api: {worker: path://./api, start_after: [db], environment: {LABEL: v1}}
  web: {worker: path://./web, start_after: [api]}
";

    #[test]
    fn the_same_file_changes_nothing() {
        let edit = Edit::of(
            &file(HELD),
            &file(HELD),
            &BTreeSet::new(),
            &all(&file(HELD)),
        );
        assert!(edit.is_empty(), "{edit:?}");
    }

    #[test]
    fn only_a_changed_worker_restarts_and_a_new_one_is_not_listed() {
        let declared = file(
            "containers:
  db: {worker: path://./db}
  api: {worker: path://./api, start_after: [db], environment: {LABEL: v2}}
  web: {worker: path://./web, start_after: [api]}
  cache: {worker: path://./cache}
",
        );
        let edit = Edit::of(&file(HELD), &declared, &BTreeSet::new(), &all(&file(HELD)));
        assert_eq!(edit.restart, ["api"]);
        assert!(edit.removed.is_empty());
    }

    #[test]
    fn a_changed_worker_that_does_not_run_is_not_restarted() {
        let declared = file(
            "containers:
  db: {worker: path://./db}
  api: {worker: path://./api, start_after: [db], environment: {LABEL: v2}}
  web: {worker: path://./web, start_after: [api]}
",
        );
        let running = BTreeSet::from(["db".to_string(), "web".to_string()]);
        let edit = Edit::of(&file(HELD), &declared, &BTreeSet::new(), &running);
        assert!(edit.is_empty(), "{edit:?}");
    }

    #[test]
    fn removed_workers_go_dependents_first() {
        let declared = file("containers:\n  db: {worker: path://./db}\n");
        let edit = Edit::of(&file(HELD), &declared, &BTreeSet::new(), &all(&file(HELD)));
        assert_eq!(edit.removed, ["web", "api"]);
        assert!(edit.restart.is_empty());
    }

    #[test]
    fn an_up_of_one_worker_restarts_only_what_it_starts() {
        let declared = file(
            "containers:
  db: {worker: path://./db, environment: {LABEL: v2}}
  api: {worker: path://./api, start_after: [db], environment: {LABEL: v2}}
  web: {worker: path://./web, start_after: [api], environment: {LABEL: v2}}
",
        );
        let mut edit = Edit::of(&file(HELD), &declared, &BTreeSet::new(), &all(&file(HELD)));
        assert_eq!(edit.restart, ["db", "api", "web"]);
        assert_eq!(edit.within(&declared, Some("api")), ["web"]);
        assert_eq!(edit.restart, ["db", "api"]);
        assert!(edit.within(&declared, None).is_empty());
        assert_eq!(edit.restart, ["db", "api"]);
    }

    #[test]
    fn a_vm_is_removed_before_the_adapter_it_boots_through() {
        let held = file(
            "containers:
  vm: {worker: path://./vm, scripts: {run: iii call sandbox::start}}
  sandbox-libkrun: {worker: package://api.workers.iii.dev/sandbox-libkrun, version: 0.5.0}
",
        );
        assert_eq!(held.start_order().unwrap(), ["vm", "sandbox-libkrun"]);
        let declared = file("containers:\n  other: {worker: path://./other}\n");
        let edit = Edit::of(&held, &declared, &BTreeSet::new(), &all(&held));
        assert_eq!(edit.removed, ["vm", "sandbox-libkrun"]);
    }

    #[test]
    fn a_value_the_file_gives_every_worker_restarts_each_worker_it_changes() {
        let held = file(
            "startup_timeout: 30s\ncontainers:\n  a: {worker: path://./a}\n  \
             b: {worker: path://./b, startup_timeout: 5s}\n",
        );
        let declared = file(
            "startup_timeout: 60s\ncontainers:\n  a: {worker: path://./a}\n  \
             b: {worker: path://./b, startup_timeout: 5s}\n",
        );
        assert_eq!(
            Edit::of(&held, &declared, &BTreeSet::new(), &all(&held)).restart,
            ["a"]
        );
    }

    #[test]
    fn a_changed_restart_default_restarts_the_workers_that_inherit_it() {
        let text = |policy: &str| {
            file(&format!(
                "restart_default: {policy}\ncontainers:\n  a: {{worker: path://./a}}\n  \
                 b: {{worker: path://./b, restart: always}}\n"
            ))
        };
        let (held, declared) = (text("on-failure"), text("always"));
        assert_eq!(
            Edit::of(&held, &declared, &BTreeSet::new(), &all(&held)).restart,
            ["a"]
        );
        // The same policy in the worker's own entry is no change.
        let own = file(
            "containers:\n  a: {worker: path://./a, restart: on-failure}\n  \
             b: {worker: path://./b, restart: always}\n",
        );
        assert!(Edit::of(&held, &own, &BTreeSet::new(), &all(&held)).is_empty());
    }

    #[test]
    fn stop_timeout_restarts_nothing() {
        let held = file("stop_timeout: 1s\ncontainers:\n  a: {worker: path://./a}\n");
        let declared = file("stop_timeout: 9s\ncontainers:\n  a: {worker: path://./a}\n");
        assert!(Edit::of(&held, &declared, &BTreeSet::new(), &all(&held)).is_empty());
    }

    #[test]
    fn an_unapplied_worker_restarts_until_it_leaves_the_file() {
        let unapplied = BTreeSet::from(["web".to_string(), "gone".to_string()]);
        let edit = Edit::of(&file(HELD), &file(HELD), &unapplied, &all(&file(HELD)));
        assert_eq!(edit.restart, ["web"]);
    }
}
