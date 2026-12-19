// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The seal of one sealed start (R7 task 6): the compiler's input from what Compose has for
//! the container, the compile, and every check the adapter and the operator plane need. Runs
//! after the build and `pre_run`, which can write `interface.json`. Nothing here starts
//! anything; a refusal leaves the container stopped.

use std::collections::BTreeMap;
use std::num::NonZeroU16;
use std::path::Path;

use iii_sandbox_contract::{ContentDigest, SealLimits, WorkerMount, sealed_engine_destination};

use super::checks::{self, LIBRARY, NEEDS_VM, NOT_COMPILED, Refusal};
use super::{CompiledSeal, InterfaceSource, PathBase, Provenance, SealInput, compile, protect};
use crate::config::{ComposeFile, Container, FxStale, WorkerSource};
use crate::fx::start::{Compared, compare_bytes};
use crate::fx::target::INTERFACE_FILE;

/// What a sealed start of container `key` is compiled from, beside the file itself.
pub struct StartInput<'a> {
    pub file: &'a ComposeFile,
    pub key: &'a str,
    pub container: &'a Container,
    /// The container's own variables, the ones its guest gets.
    pub user_env: &'a BTreeMap<String, String>,
    /// The operator's home, for a `~` path.
    pub home: Option<&'a str>,
    /// The execution configuration Compose injects for this start; `null` for none.
    pub config: &'a serde_json::Value,
    /// The same without the active value of the entry: where a grant may come from
    /// ([`SealInput::grant_config`]); `null` for none.
    pub grant_config: &'a serde_json::Value,
    /// The package identity before the start; `Err` when there is none.
    pub package: &'a Result<ContentDigest, String>,
    /// The port of the engine's sealed listener on host loopback.
    pub sealed_port: NonZeroU16,
    /// Every other listener port of the engine: never granted.
    pub listener_ports: &'a [u16],
    /// What the worker would mount of `worker-clients` in a VM.
    pub library: &'a [WorkerMount],
    /// The grants one sealed run of the adapter takes.
    pub limits: SealLimits,
    /// Compose's own state, which no grant reaches.
    pub own_state: &'a protect::OwnState,
}

/// The checked seal of the start, or why there is none.
pub fn seal_for_start(input: &StartInput<'_>) -> Result<CompiledSeal, Refusal> {
    let StartInput {
        file,
        key,
        container,
        ..
    } = *input;
    if let Some(run) = container.scripts.run.as_deref()
        && !bare_sandbox_start(key, run)
    {
        return Err(Refusal::new(
            NEEDS_VM,
            "a sealed worker boots from its VM context alone: its scripts.run must be \
             `iii call sandbox::start worker=<name>`, with no other argument such as command=, \
             and no other command",
        ));
    }
    // A binary runs no code of the library; a bundle or a path worker that needs the mount
    // cannot have it: the adapter takes one provisioned folder alone (owner decision G3).
    let binary = crate::vm_binary::is_binary(container);
    if !binary && !input.library.is_empty() {
        return Err(Refusal::new(
            LIBRARY,
            "the worker reads the project's worker-clients library through a folder mount, \
             which a sealed worker cannot have yet; put the worker in the compose folder or run \
             it without fx.sealed",
        ));
    }
    let folder = crate::build_step::worker_dir(&file.path, key, container);
    let interface_bytes = std::fs::read(folder.join(INTERFACE_FILE));
    let interface = match &interface_bytes {
        Ok(bytes) => InterfaceSource::Bytes(bytes),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => InterfaceSource::Absent,
        Err(_) => InterfaceSource::Unreadable,
    };
    let provenance = provenance(container, &folder, input.package, &interface);
    let compose_file = crate::spawn::canonical_compose_file(&file.path);
    let compose_dir = compose_file
        .parent()
        .unwrap_or(Path::new("/"))
        .to_string_lossy()
        .into_owned();
    let home = input.home.filter(|home| !home.is_empty());
    let operator_config = container
        .config_override
        .as_ref()
        .and_then(|value| serde_json::to_value(value).ok())
        .unwrap_or(serde_json::Value::Null);
    let engine = sealed_engine_destination(input.sealed_port);
    let protected = protect::protected_paths(file, input.own_state);
    let protected_text: Vec<String> = protected
        .iter()
        .map(|path| path.to_string_lossy().into_owned())
        .collect();
    let library: &[WorkerMount] = if binary { &[] } else { input.library };
    let seal = compile(&SealInput {
        interface,
        provenance,
        ceiling: crate::fx::trust::ceiling(container, &file.fx.trusted_authors),
        env: input.user_env,
        config: input.config,
        grant_config: input.grant_config,
        operator_config: &operator_config,
        paths: PathBase {
            compose_dir: &compose_dir,
            home,
        },
        engine: &engine,
        library,
        protected: &protected_text,
    })
    .map_err(compile_refusal)?;
    checks::mount_set(&seal.mounts, &input.limits)?;
    checks::network_limits(&seal.network)?;
    checks::operator_plane(&seal.network, &seal.sources, &engine, input.listener_ports)?;
    protect::check_grants(&seal.mounts, &protected)?;
    Ok(seal)
}

/// Whether `run` is the bare `sandbox::start` of container `key`: the one form a sealed start
/// boots as written, with no guest command, no other argument and no other command.
fn bare_sandbox_start(key: &str, run: &str) -> bool {
    let words = |line: &str| {
        line.split_whitespace()
            .map(str::to_owned)
            .collect::<Vec<_>>()
    };
    let run = words(run);
    run == words(crate::sandbox::SANDBOX_RUN)
        || run == words(&crate::sandbox::start_line(key, None))
}

/// How the interface relates to what the worker runs: a package by its identity, a path
/// worker by its `fx.stale` rule and the compare of `interface`, the bytes the seal compiles.
fn provenance(
    container: &Container,
    folder: &Path,
    package: &Result<ContentDigest, String>,
    interface: &InterfaceSource<'_>,
) -> Provenance {
    match &container.worker {
        WorkerSource::Package { .. } => match package {
            Ok(_) => Provenance::PackageBound,
            Err(_) => Provenance::PackageUnbound,
        },
        WorkerSource::Path { .. } => {
            if container.fx.stale == FxStale::Ignore {
                return Provenance::PathNotCompared;
            }
            let folder = std::fs::canonicalize(folder).unwrap_or_else(|_| folder.to_path_buf());
            let compared = match interface {
                InterfaceSource::Absent => Compared::NotRecorded,
                InterfaceSource::Unreadable => {
                    Compared::Stale(format!("cannot read {INTERFACE_FILE}"))
                }
                InterfaceSource::Bytes(bytes) => compare_bytes(&folder, INTERFACE_FILE, bytes),
            };
            match compared {
                Compared::Current | Compared::NotRecorded => Provenance::PathCurrent,
                Compared::Stale(_) => Provenance::PathStale {
                    refuse: container.fx.stale == FxStale::Refuse,
                },
            }
        }
    }
}

fn compile_refusal(diagnostics: Vec<super::SealDiagnostic>) -> Refusal {
    let lines: Vec<String> = diagnostics.iter().map(ToString::to_string).collect();
    Refusal::new(NOT_COMPILED, lines.join("; "))
}

#[cfg(all(test, unix))]
mod tests {
    use iii_sandbox_contract::{SEALED_ENGINE_GATEWAY, SealMountKind};
    use serde_json::json;

    use super::*;
    use crate::fx::seal::checks::{MOUNT_SET, OPERATOR_PLANE, WRITABLE_FOLDER};

    struct Project {
        _root: tempfile::TempDir,
        file: ComposeFile,
    }

    fn setup(interface: Option<serde_json::Value>, entry: &str) -> Project {
        // Not under /tmp: a sealed guest keeps it for itself.
        let root = tempfile::Builder::new()
            .prefix(".seal-start-")
            .tempdir_in(env!("CARGO_MANIFEST_DIR"))
            .unwrap();
        let dir = std::fs::canonicalize(root.path()).unwrap();
        std::fs::create_dir_all(dir.join("api")).unwrap();
        std::fs::create_dir_all(dir.join("data/notes")).unwrap();
        std::fs::write(dir.join("data/export.csv"), "a,b").unwrap();
        if let Some(interface) = interface {
            std::fs::write(
                dir.join("api/interface.json"),
                serde_json::to_vec(&interface).unwrap(),
            )
            .unwrap();
        }
        let path = dir.join("worker-compose.yaml");
        let text = format!("containers:\n  api: {entry}\n");
        std::fs::write(&path, &text).unwrap();
        let file = ComposeFile::parse(&text, &path).unwrap();
        Project { _root: root, file }
    }

    fn seal(
        project: &Project,
        env: &[(&str, &str)],
        library: &[WorkerMount],
    ) -> Result<CompiledSeal, Refusal> {
        seal_with(project, env, library, SealLimits::FIRST_RELEASE)
    }

    fn seal_with(
        project: &Project,
        env: &[(&str, &str)],
        library: &[WorkerMount],
        limits: SealLimits,
    ) -> Result<CompiledSeal, Refusal> {
        let env: BTreeMap<String, String> = env
            .iter()
            .map(|(name, value)| (name.to_string(), value.to_string()))
            .collect();
        let container = &project.file.containers["api"];
        let config = container
            .config_override
            .as_ref()
            .map_or(serde_json::Value::Null, |value| {
                serde_json::to_value(value).unwrap()
            });
        seal_for_start(&StartInput {
            file: &project.file,
            key: "api",
            container,
            user_env: &env,
            home: None,
            config: &config,
            grant_config: &config,
            package: &Err("no package".into()),
            sealed_port: NonZeroU16::new(50_001).unwrap(),
            listener_ports: &[49_134],
            library,
            limits,
            own_state: &protect::OwnState::default(),
        })
    }

    fn effects(items: serde_json::Value) -> serde_json::Value {
        json!({"worker": "api", "functions": [{"id": "api::f", "effects": items}]})
    }

    #[test]
    fn engine_grant_is_the_gateway_and_the_sealed_port() {
        let project = setup(None, "{worker: path://./api, fx: {sealed: true}}");
        let seal = seal(&project, &[("CACHE", "redis://cache.internal:6379")], &[]).unwrap();
        let hosts: Vec<_> = seal
            .network
            .iter()
            .map(|d| (d.host.as_str().to_string(), d.port.get()))
            .collect();
        assert!(hosts.contains(&(SEALED_ENGINE_GATEWAY.to_string(), 50_001)));
        assert!(hosts.contains(&("cache.internal".to_string(), 6379)));
    }

    /// An untyped worker gets each address of its env: one on the host's loopback is refused,
    /// and the refusal names the variable, the host and port, and the remedy.
    #[test]
    fn an_untyped_worker_with_a_loopback_url_in_its_env_is_refused_by_name() {
        let project = setup(None, "{worker: path://./api, fx: {sealed: true}}");
        let env = [
            ("RW_LOOP_URL", "http://127.0.0.1:18104/allowloop"),
            ("CACHE", "redis://cache.internal:6379"),
            ("SAME", "127.0.0.1:18104"),
        ];
        let refused = seal(&project, &env, &[]).unwrap_err();
        assert_eq!(refused.code, OPERATOR_PLANE);
        assert_eq!(
            refused.reason,
            "1 destination(s) of the seal reach the engine or the host's loopback: \
             127.0.0.1:18104 from env RW_LOOP_URL, env SAME (the host's loopback). A sealed \
             worker reaches the engine through its sealed listener only: set each variable or key \
             above to an address off this host whose port is not a listener port of the engine, \
             remove the variable from the container's environment, or run the worker without \
             fx.sealed"
        );
        assert!(!refused.reason.contains("allowloop"), "{refused:?}");
    }

    /// A typed worker: a key that is not set takes the default of its type, and the refusal
    /// says so.
    #[test]
    fn a_loopback_default_of_an_unset_key_is_refused_by_name() {
        let interface = effects(json!([{
            "kind": "connect",
            "name": "api:upstream",
            "place": {"env": "UPSTREAM", "default": "http://localhost:8080"}
        }]));
        let project = setup(
            Some(interface),
            "{worker: path://./api, fx: {sealed: true, stale: ignore}}",
        );
        let refused = seal(&project, &[], &[]).unwrap_err();
        assert_eq!(refused.code, OPERATOR_PLANE, "{refused:?}");
        assert!(
            refused.reason.contains(
                "localhost:8080 from the default of env UPSTREAM (not set) in interface.json, \
                 api::f item 0 (the host's loopback)"
            ),
            "{refused:?}"
        );
        // Set to an address off the host, the key gives a seal.
        seal(&project, &[("UPSTREAM", "http://api.example.com")], &[]).unwrap();
    }

    /// A typed worker: a host and port written in `interface.json`, and a configuration key that
    /// the operator sets, are named as such.
    #[test]
    fn a_fixed_address_and_a_configuration_key_are_refused_by_name() {
        let interface = effects(json!([
            {"kind": "connect", "name": "api:pg", "place": {"host": "localhost", "port": 5432}},
            {"kind": "get", "name": "api:up", "place": {"config": "upstream.url"}}
        ]));
        let project = setup(
            Some(interface),
            "{worker: path://./api, fx: {sealed: true, stale: ignore}, \
             config_override: {upstream: {url: 'http://u:pw@127.0.0.1:9000/x'}}}",
        );
        let refused = seal(&project, &[], &[]).unwrap_err();
        assert_eq!(refused.code, OPERATOR_PLANE, "{refused:?}");
        assert!(
            refused.reason.starts_with(
                "2 destination(s) of the seal reach the engine or the host's loopback: \
                 127.0.0.1:9000 from configuration key `upstream.url` (the host's loopback); \
                 localhost:5432 from interface.json, api::f item 0 (the host's loopback). "
            ),
            "{refused:?}"
        );
        assert!(!refused.reason.contains("pw"), "{refused:?}");
    }

    #[test]
    fn operator_config_is_only_the_config_override() {
        // An untrusted author's own default cannot place a path; the operator's override can.
        let interface = effects(
            json!([{"kind": "read", "name": "api:export", "place": {"file": "/check/x.csv", "config": "export"}}]),
        );
        let project = setup(
            Some(interface),
            "{worker: path://./api, fx: {sealed: true, stale: ignore}, config_override: {export: data/export.csv}}",
        );
        let seal = seal(&project, &[], &[]).unwrap();
        assert_eq!(seal.mounts.len(), 1);
        assert_eq!(seal.mounts[0].kind, SealMountKind::File);
        assert!(seal.mounts[0].read_only);
    }

    #[test]
    fn a_path_worker_that_needs_the_library_is_refused() {
        let project = setup(None, "{worker: path://./api, fx: {sealed: true}}");
        let library = [WorkerMount {
            host_path: "/srv/app/worker-clients".into(),
            guest_path: "/worker-clients".into(),
            read_only: true,
        }];
        assert_eq!(seal(&project, &[], &library).unwrap_err().code, LIBRARY);
    }

    #[test]
    fn compile_errors_mount_sets_and_the_operator_plane_are_refused() {
        let write_folder = effects(
            json!([{"kind": "write", "name": "api:out", "place": {"folder": "/check/out", "env": "OUT"}}]),
        );
        let project = setup(
            Some(write_folder),
            "{worker: path://./api, fx: {sealed: true, stale: ignore}}",
        );
        let refused = seal(&project, &[("OUT", "data/notes")], &[]).unwrap_err();
        assert_eq!(refused.code, WRITABLE_FOLDER, "{refused:?}");
        // An adapter that grants writable folders gets the write effect as one writable folder.
        let open = SealLimits {
            files: None,
            folders: None,
            mixed: true,
            writable_folders: true,
        };
        let mounts = seal_with(&project, &[("OUT", "data/notes")], &[], open)
            .unwrap()
            .mounts;
        assert_eq!(mounts.len(), 1);
        assert_eq!(mounts[0].kind, SealMountKind::Directory);
        assert!(!mounts[0].read_only);

        let folder_and_file = effects(json!([
            {"kind": "read", "name": "api:notes", "place": {"folder": "/check/n", "env": "NOTES"}},
            {"kind": "read", "name": "api:export", "place": {"file": "/check/x.csv", "env": "EXPORT"}}
        ]));
        let project = setup(
            Some(folder_and_file),
            "{worker: path://./api, fx: {sealed: true, stale: ignore}}",
        );
        let values = [("NOTES", "data/notes"), ("EXPORT", "data/export.csv")];
        let refused = seal(&project, &values, &[]).unwrap_err();
        assert_eq!(refused.code, MOUNT_SET);
        // An adapter that states its limits takes a folder and a file together.
        let caps = SealLimits {
            files: Some(1024),
            folders: Some(32),
            mixed: true,
            writable_folders: false,
        };
        assert_eq!(
            seal_with(&project, &values, &[], caps)
                .unwrap()
                .mounts
                .len(),
            2
        );

        let main_listener =
            effects(json!([{"kind": "connect", "name": "api:engine", "place": {"env": "ENGINE"}}]));
        let project = setup(
            Some(main_listener),
            "{worker: path://./api, fx: {sealed: true, stale: ignore}}",
        );
        let refused = seal(&project, &[("ENGINE", "ws://localhost:49134")], &[]).unwrap_err();
        assert_eq!(refused.code, OPERATOR_PLANE);
        assert!(
            refused
                .reason
                .contains("localhost:49134 from env ENGINE (the host's loopback)"),
            "{refused:?}"
        );

        let unset = effects(
            json!([{"kind": "connect", "name": "api:missing", "place": {"env": "MISSING"}}]),
        );
        let project = setup(
            Some(unset),
            "{worker: path://./api, fx: {sealed: true, stale: ignore}}",
        );
        let refused = seal(&project, &[], &[]).unwrap_err();
        assert_eq!(refused.code, NOT_COMPILED);
        assert!(refused.reason.contains("MISSING"), "{refused:?}");
    }

    /// A folder of Compose's own state, such as a state root that `III_COMPOSE_STATE_DIR`
    /// moves, is never granted.
    #[test]
    fn a_grant_of_compose_state_is_refused() {
        let interface = effects(
            json!([{"kind": "read", "name": "api:notes", "place": {"folder": "/check/n", "env": "NOTES"}}]),
        );
        let project = setup(
            Some(interface),
            "{worker: path://./api, fx: {sealed: true, stale: ignore}}",
        );
        let dir = project.file.path.parent().unwrap();
        let env = BTreeMap::from([("NOTES".to_string(), "data/notes".to_string())]);
        let seal = |own_state: &protect::OwnState| {
            seal_for_start(&StartInput {
                file: &project.file,
                key: "api",
                container: &project.file.containers["api"],
                user_env: &env,
                home: None,
                config: &serde_json::Value::Null,
                grant_config: &serde_json::Value::Null,
                package: &Err("no package".into()),
                sealed_port: NonZeroU16::new(50_001).unwrap(),
                listener_ports: &[49_134],
                library: &[],
                limits: SealLimits::FIRST_RELEASE,
                own_state,
            })
        };
        seal(&protect::OwnState::default()).unwrap();
        for own in [
            protect::OwnState {
                root: Some(dir.join("data")),
                ..Default::default()
            },
            protect::OwnState {
                home: Some(dir.join("data/notes")),
                ..Default::default()
            },
        ] {
            let refused = seal(&own).unwrap_err();
            assert!(
                [NOT_COMPILED, crate::fx::seal::checks::PROTECTED].contains(&refused.code),
                "{refused:?}"
            );
        }
    }

    #[test]
    fn diagnostics_and_logs_hold_no_secret_part_of_a_value_or_the_seal_json() {
        let interface = effects(json!([
            {"kind": "connect", "name": "api:db", "place": {"env": "DB"}},
            {"kind": "read", "name": "api:a", "place": {"folder": "/check/a", "env": "A"}},
            {"kind": "read", "name": "api:b", "place": {"folder": "/check/b", "env": "B"}}
        ]));
        let project = setup(
            Some(interface),
            "{worker: path://./api, fx: {sealed: true, stale: ignore}}",
        );
        let dir = project.file.path.parent().unwrap().to_path_buf();
        for name in ["CANARY-a", "CANARY-b"] {
            std::fs::create_dir_all(dir.join("data").join(name)).unwrap();
        }
        let folders = [("A", "data/CANARY-a"), ("B", "data/CANARY-b")];
        let open = SealLimits {
            files: None,
            folders: None,
            mixed: true,
            writable_folders: true,
        };
        let first = SealLimits::FIRST_RELEASE;
        let cases: [(&[(&str, &str)], SealLimits); 5] = [
            // Not compiled: a value that does not parse.
            (
                &[("DB", "postgres://u:CANARY@[::1"), folders[0], folders[1]],
                open,
            ),
            // Network limit: IPv6.
            (
                &[
                    ("DB", "postgres://u:CANARY@[2001:db8::1]:5432"),
                    folders[0],
                    folders[1],
                ],
                open,
            ),
            // Operator plane: the engine's main listener. The refusal names the host and port,
            // never the user, password, path or query.
            (
                &[
                    (
                        "DB",
                        "ws://u:CANARY@db.localhost:49134/CANARY?k=CANARY#CANARY",
                    ),
                    folders[0],
                    folders[1],
                ],
                open,
            ),
            // Mount set: two folders, which an adapter that states no limits refuses.
            (
                &[
                    ("DB", "postgres://u:CANARY@db.internal:5432"),
                    folders[0],
                    folders[1],
                ],
                first,
            ),
            // Protected: the compose folder's .iii.
            (
                &[
                    ("DB", "postgres://u:CANARY@db.internal:5432"),
                    ("A", ".iii"),
                    folders[1],
                ],
                open,
            ),
        ];
        let mut codes = Vec::new();
        for (env, limits) in cases {
            let refused = seal_with(&project, env, &[], limits).unwrap_err();
            codes.push(refused.code);
            if refused.code == OPERATOR_PLANE {
                assert!(
                    refused.reason.contains("db.localhost:49134 from env DB"),
                    "{refused:?}"
                );
            }
            // What the daemon logs and the operation answers: the refusal as an error.
            let logged = crate::error::ComposeError::SealRefused {
                container: "api".into(),
                code: refused.code,
                reason: refused.reason.clone(),
            }
            .to_string();
            for text in [&refused.reason, &logged] {
                assert!(!text.contains("CANARY"), "{text}");
                assert!(!text.contains(dir.to_str().unwrap()), "{text}");
                for json in ["host_path", "guest_path", "\"network\"", "\"mounts\""] {
                    assert!(!text.contains(json), "{text}");
                }
            }
        }
        assert_eq!(
            codes,
            [
                NOT_COMPILED,
                crate::fx::seal::checks::NETWORK_LIMIT,
                OPERATOR_PLANE,
                MOUNT_SET,
                NOT_COMPILED,
            ]
        );
    }

    /// The freshness check reads the same bytes the seal compiles: a current file put there
    /// after the read does not stand for the stale bytes.
    #[test]
    fn freshness_is_checked_on_the_compiled_bytes() {
        let project = setup(
            None,
            "{worker: path://./api, fx: {sealed: true, stale: refuse}}",
        );
        let folder = project.file.path.parent().unwrap().join("api");
        let container = &project.file.containers["api"];
        let stale =
            serde_json::to_vec(&json!({"worker": "api", "source": {"gone.py": "sha256:0"}}))
                .unwrap();
        // On disk: a file with no `source`, which is not compared.
        std::fs::write(folder.join(INTERFACE_FILE), br#"{"worker": "api"}"#).unwrap();
        let package = Err("no package".to_string());
        assert_eq!(
            provenance(
                container,
                &folder,
                &package,
                &InterfaceSource::Bytes(&stale)
            ),
            Provenance::PathStale { refuse: true }
        );
        assert_eq!(
            provenance(container, &folder, &package, &InterfaceSource::Absent),
            Provenance::PathCurrent
        );
        assert_eq!(
            provenance(container, &folder, &package, &InterfaceSource::Unreadable),
            Provenance::PathStale { refuse: true }
        );
        let warn = setup(
            None,
            "{worker: path://./api, fx: {sealed: true, stale: warn}}",
        );
        assert_eq!(
            provenance(
                &warn.file.containers["api"],
                &folder,
                &package,
                &InterfaceSource::Bytes(b"[]")
            ),
            Provenance::PathStale { refuse: false }
        );
    }

    /// A sealed start boots from the VM context alone: a `scripts.run` with anything beside
    /// `worker=<key>` is refused before anything is armed, never dropped.
    #[test]
    fn a_sealed_run_script_with_more_than_the_worker_is_refused() {
        let entry = |run: &str| {
            format!(
                "{{worker: path://./api, fx: {{sealed: true, stale: ignore}}, scripts: {{build: iii call sandbox::build worker=api, run: \"{run}\"}}}}"
            )
        };
        for run in [
            "iii call sandbox::start worker=api",
            "iii call sandbox::start",
            "iii  call sandbox::start   worker=api ",
        ] {
            let project = setup(None, &entry(run));
            seal(&project, &[], &[]).unwrap_or_else(|refused| panic!("{run}: {refused:?}"));
        }
        for run in [
            "iii call sandbox::start worker=api 'command=python main.py'",
            "iii call sandbox::start worker=api --json '{}'",
            "iii call sandbox::start worker=api; echo SECRET",
            "iii call sandbox::start worker=other",
        ] {
            let project = setup(None, &entry(run));
            let refused = seal(&project, &[], &[]).unwrap_err();
            assert_eq!(refused.code, checks::NEEDS_VM, "{run}");
            assert!(checks::PERMANENT.contains(&refused.code));
            assert!(!refused.reason.contains("SECRET"), "{refused:?}");
            assert!(!refused.reason.contains("python"), "{refused:?}");
        }
    }
}
