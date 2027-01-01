// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! What `compose::up` applies when the compose file on disk is not what the project runs: the
//! workers that started from another declaration, and the workers the file no longer declares.

use std::collections::{BTreeMap, BTreeSet};

use crate::config::{ComposeFile, Container};

/// The workers an edit of the compose file touches. A worker that is new in the file is not
/// here: the `up` after the edit starts it, as it starts any declared worker that does not run.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Edit {
    /// Running from another declaration than the new file gives them: in the start order of the new
    /// file. One that does not run starts from the new declaration when an `up` starts it.
    pub restart: Vec<String>,
    /// Held, and no longer declared: dependents first.
    pub removed: Vec<String>,
}

impl Edit {
    /// The edit to `declared` of a project that holds `held`. `running` has each running worker
    /// with the declaration it started from, whatever a file read since says of it. One with no
    /// known declaration restarts, as it can run an older one. `outdated_trust` names those that
    /// started with another grade ceiling than `declared` gives them.
    pub(crate) fn of(
        held: &ComposeFile,
        declared: &ComposeFile,
        outdated_trust: &BTreeSet<String>,
        running: &BTreeMap<String, Option<Container>>,
    ) -> Self {
        let order = declared
            .start_order()
            .unwrap_or_else(|_| declared.containers.keys().cloned().collect());
        let restart = order
            .into_iter()
            .filter(|key| {
                running.get(key).is_some_and(|started| {
                    let after = &declared.containers[key];
                    let same = started.as_ref().is_some_and(|started| same(started, after));
                    outdated_trust.contains(key) || !same
                })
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
    /// depends on in `declared`. The others keep running their previous declaration until an `up`
    /// that starts them. Without a target, the whole edit applies.
    pub(crate) fn within(&mut self, declared: &ComposeFile, target: Option<&str>) {
        if let Some(target) = target {
            let closure = crate::dag::dependency_closure(declared, target);
            self.restart.retain(|key| closure.contains(key));
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.restart.is_empty() && self.removed.is_empty()
    }

    /// Every worker that this edit stops.
    pub(crate) fn touched(&self) -> Vec<String> {
        self.restart.iter().chain(&self.removed).cloned().collect()
    }
}

/// Whether a worker that started from `started` runs what `after` declares. Every field of the
/// declaration counts, with the values the file gives it (`required_default`, `restart_default`,
/// the file's `startup_timeout`, `fx.stale` and effect sets are in each worker's own fields). Of a locked
/// package, the version counts and not its selector, such as a pin that Compose writes. A
/// dependency that `after` no longer names, as after its `compose::remove`, needs no new start.
pub(crate) fn same(started: &Container, after: &Container) -> bool {
    // Destructured, so a new field of the declaration cannot be left out of the compare.
    let Container {
        worker,
        version,
        resolved_package,
        start_after,
        config_name,
        config_override,
        scripts,
        base_image,
        // Of a VM that this host does not run: its image is nothing to the process.
        vm_in_file: _,
        working_dir,
        environment,
        env_file,
        startup_timeout,
        required,
        restart,
        fx,
    } = started;
    let platform = crate::vm_binary::platform(after);
    let same_version = match (resolved_package, &after.resolved_package) {
        (Some(ran), Some(locked)) => crate::registry::same_release(ran, locked, platform),
        _ => *version == after.version,
    };
    *worker == after.worker
        && same_version
        && after
            .start_after
            .iter()
            .all(|need| start_after.contains(need))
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
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(text: &str) -> ComposeFile {
        ComposeFile::parse(text, "/project/worker-compose.yaml").unwrap()
    }

    /// Every worker of `file` runs, as it declares them.
    fn all(file: &ComposeFile) -> BTreeMap<String, Option<Container>> {
        let containers = file.containers.clone().into_iter();
        containers.map(|(key, ran)| (key, Some(ran))).collect()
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
    fn a_running_worker_with_no_known_declaration_restarts() {
        let mut running = all(&file(HELD));
        running.insert("api".into(), None);
        let edit = Edit::of(&file(HELD), &file(HELD), &BTreeSet::new(), &running);
        assert_eq!(edit.restart, ["api"]);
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
        let mut running = all(&file(HELD));
        running.remove("api");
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
        edit.within(&declared, None);
        assert_eq!(edit.restart, ["db", "api", "web"]);
        edit.within(&declared, Some("api"));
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
    fn a_worker_restarts_until_it_runs_what_the_file_says() {
        // Held already, but `web` still runs what it started from.
        let mut running = all(&file(HELD));
        let web = running.get_mut("web").unwrap().as_mut().unwrap();
        web.environment.insert("LABEL".into(), "v0".into());
        let trusted = BTreeSet::new();
        let edit = Edit::of(&file(HELD), &file(HELD), &trusted, &running);
        assert_eq!(edit.restart, ["web"]);
        let without = file(&HELD.replace("web: ", "other: "));
        let edit = Edit::of(&file(HELD), &without, &trusted, &running);
        assert!(edit.restart.is_empty());
        assert_eq!(edit.removed, ["web"]);
    }

    #[test]
    fn a_trust_that_is_gone_restarts_a_worker_that_did_not_change() {
        let outdated = BTreeSet::from(["web".to_string(), "gone".to_string()]);
        let edit = Edit::of(&file(HELD), &file(HELD), &outdated, &all(&file(HELD)));
        assert_eq!(edit.restart, ["web"]);
    }

    /// `selector` for `db`, locked at `version`.
    fn locked(selector: &str, version: &str) -> Container {
        let text = format!("containers:\n  db: {{worker: package://db, version: '{selector}'}}\n");
        let mut db = file(&text).containers["db"].clone();
        let package = serde_json::json!({
            "name": "db", "version": version, "type": "binary", "artifacts": {},
        });
        db.resolved_package = Some(serde_json::from_value(package).unwrap());
        db
    }

    #[test]
    fn the_locked_version_of_a_package_counts_and_not_its_selector() {
        let started = locked("^0", "0.1.0");
        assert!(same(&started, &locked("0.1.0", "0.1.0")));
        assert!(!same(&started, &locked("^0", "0.2.0")));
        // Not locked: only the selector can tell.
        let mut unlocked = locked("^0", "0.1.0");
        unlocked.resolved_package = None;
        assert!(same(&started, &unlocked));
        unlocked.version = Some("0.1.0".into());
        assert!(!same(&started, &unlocked));
    }

    #[test]
    fn a_seal_and_effect_sets_count() {
        let web = |fx: &str| {
            let text = format!("containers:\n  web: {{worker: path://./web, {fx}}}\n");
            file(&text).containers["web"].clone()
        };
        let plain = web("fx: {}");
        for fx in [
            "fx: {sealed: true}",
            "fx: {allowed_effects: [read-only]}",
            "fx: {stale: ignore}",
        ] {
            assert!(!same(&plain, &web(fx)), "{fx}");
            assert!(!same(&web(fx), &plain), "{fx}");
        }
    }

    #[test]
    fn a_new_dependency_counts_and_one_that_is_gone_does_not() {
        let with = |needs: &str| {
            let text = format!(
                "containers:\n  db: {{worker: path://./db}}\n  mq: {{worker: path://./mq}}\n  \
                 web: {{worker: path://./web, start_after: [{needs}]}}\n"
            );
            file(&text).containers["web"].clone()
        };
        assert!(same(&with("db, mq"), &with("mq")));
        assert!(same(&with("db, mq"), &with("mq, db")));
        assert!(!same(&with("db"), &with("db, mq")));
    }
}
