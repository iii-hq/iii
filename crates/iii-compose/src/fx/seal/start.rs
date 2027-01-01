// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The seal of one sealed start: the compiler's input from what Compose has for
//! the container, the compile, and every check the adapter and the operator plane need. Runs
//! after the build and `pre_run`, which can write `interface.json`. Nothing here starts
//! anything; a refusal leaves the container stopped.

use std::collections::BTreeMap;
use std::num::NonZeroU16;
use std::path::Path;

use iii_sandbox_contract::{ContentDigest, SealLimits, WorkerMount, sealed_engine_destination};

use super::checks::{self, LIBRARY, MAX_LISTED, NEEDS_VM, NOT_COMPILED, Refusal};
use super::{
    CompiledSeal, InterfaceSource, PathBase, Provenance, SealInput, compile, compile_without,
    journal, protect,
};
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
    /// Every other listener port of the engine: never granted. A default there, its key not set,
    /// is left out of the seal; any other address there refuses the start.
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
    // A process is no boot, and its program is checked where it starts.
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
    // cannot have it: the adapter takes one provisioned folder alone.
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
    let source = SealInput {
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
        listener_ports: input.listener_ports,
        library,
        protected: &protected_text,
    };
    let mut seal = compile(&source).map_err(compile_refusal)?;
    let project = Path::new(&compose_dir);
    let mut absent = protect::absent_files(&seal.mounts);
    for (_, journal) in journal::to_make(&seal.mounts, project) {
        absent.remove(&journal.host_path);
    }
    if !absent.is_empty() {
        seal = compile_without(&source, &absent).map_err(compile_refusal)?;
    }
    checks::mount_set(&seal.mounts, &input.limits)?;
    checks::network_limits(&seal.network)?;
    checks::operator_plane(&seal.network, &seal.sources, &engine, input.listener_ports)?;
    if super::native::wanted(container) {
        super::native::make_folders(&seal.mounts, project);
    }
    journal::make_missing(&seal.mounts, &seal.paths, &protected, project)?;
    protect::check_exist(&seal.mounts, &seal.paths)?;
    protect::check_grants(&seal.mounts, &protected)?;
    seal.notes
        .extend(journal::databases_without(&seal.mounts, &seal.paths));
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

/// The first [`MAX_LISTED`] problems, then a count of the others: one key with `*` can give one
/// for each entry.
fn compile_refusal(diagnostics: Vec<super::SealDiagnostic>) -> Refusal {
    let mut lines: Vec<String> = diagnostics
        .iter()
        .take(MAX_LISTED)
        .map(ToString::to_string)
        .collect();
    if diagnostics.len() > MAX_LISTED {
        lines.push(format!("and {} more", diagnostics.len() - MAX_LISTED));
    }
    Refusal::new(NOT_COMPILED, lines.join("; "))
}

#[cfg(all(test, unix))]
mod tests {
    use iii_sandbox_contract::{SEALED_ENGINE_GATEWAY, SealMountKind};
    use serde_json::json;

    use super::*;
    use crate::fx::seal::checks::{MOUNT_SET, OPERATOR_PLANE, WRITABLE_FOLDER};
    use crate::fx::seal::{KeyRef, LeftOut, left_out};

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
            home: env.get("HOME").map(String::as_str),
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

    fn hosts(seal: &CompiledSeal) -> Vec<(String, u16)> {
        seal.network
            .iter()
            .map(|d| (d.host.as_str().to_string(), d.port.get()))
            .collect()
    }

    fn engine_grant() -> (String, u16) {
        (SEALED_ENGINE_GATEWAY.to_string(), 50_001)
    }

    fn connect(place: serde_json::Value) -> serde_json::Value {
        json!({"kind": "connect", "name": "api:upstream", "place": place})
    }

    const TYPED: &str = "{worker: path://./api, fx: {sealed: true, stale: ignore}}";
    /// [`TYPED`] in a VM. What runs as a process gets the folders of its own that are missing.
    const IN_VM: &str = "{worker: path://./api, fx: {sealed: true, stale: ignore}, \
                         scripts: {run: iii call sandbox::start}}";

    /// A typed worker: a loopback address that only the type's default of an unset key gives is
    /// not in the seal, and the start goes on. The seal is the one of a worker with no such effect.
    #[test]
    fn a_loopback_default_of_an_unset_key_is_left_out_and_the_start_goes_on() {
        let place = json!({"env": "UPSTREAM", "default": "http://localhost:8080"});
        let project = setup(Some(effects(json!([connect(place)]))), TYPED);
        let closed = seal(&project, &[], &[]).unwrap();
        assert_eq!(hosts(&closed), [engine_grant()]);
        let none = setup(Some(effects(json!([]))), TYPED);
        assert_eq!(closed.digest, seal(&none, &[], &[]).unwrap().digest);
        // Set to an address off the host, the key gives a seal with it.
        let open = seal(&project, &[("UPSTREAM", "http://api.example.com")], &[]).unwrap();
        assert_eq!(
            hosts(&open),
            [engine_grant(), ("api.example.com".to_string(), 80)]
        );
        // Set to the same address, the operator chose it: refused, by name.
        let env = [("UPSTREAM", "http://localhost:8080")];
        let refused = seal(&project, &env, &[]).unwrap_err();
        assert_eq!(refused.code, OPERATOR_PLANE, "{refused:?}");
        assert!(
            refused
                .reason
                .contains("localhost:8080 from env UPSTREAM (the host's loopback)"),
            "{refused:?}"
        );
    }

    /// The seal of `api` whose configuration is `config`, of which `grant` is not stored.
    fn seal_of_config(
        project: &Project,
        config: serde_json::Value,
        grant: serde_json::Value,
    ) -> Result<CompiledSeal, Refusal> {
        seal_for_start(&StartInput {
            file: &project.file,
            key: "api",
            container: &project.file.containers["api"],
            user_env: &BTreeMap::new(),
            home: None,
            config: &config,
            grant_config: &grant,
            package: &Err("no package".into()),
            sealed_port: NonZeroU16::new(50_001).unwrap(),
            listener_ports: &[49_134],
            library: &[],
            limits: SealLimits {
                files: None,
                folders: None,
                mixed: true,
                writable_folders: true,
            },
            own_state: &protect::OwnState::default(),
        })
    }

    /// Every address of the operator plane is left out when only an unset key's default gives it,
    /// IPv6 loopback included, and refused when the operator sets the key to it.
    #[test]
    fn each_operator_plane_default_is_left_out_and_each_operator_value_is_refused() {
        for (address, host, port, reason) in [
            ("localhost:5672", "localhost", 5672, "the host's loopback"),
            (
                "amqp://LOCALHOST:5672",
                "localhost",
                5672,
                "the host's loopback",
            ),
            (
                "db.localhost:5432",
                "db.localhost",
                5432,
                "the host's loopback",
            ),
            (
                "redis://127.0.0.1:6379",
                "127.0.0.1",
                6379,
                "the host's loopback",
            ),
            ("redis://[::1]:6379", "::1", 6379, "the host's loopback"),
            (
                "redis://[::ffff:127.0.0.1]:6379",
                "::ffff:127.0.0.1",
                6379,
                "the host's loopback",
            ),
            (
                "http://0.0.0.0:80",
                "0.0.0.0",
                80,
                "an unspecified address, which reaches the host",
            ),
            (
                "http://100.96.0.1:6379",
                SEALED_ENGINE_GATEWAY,
                6379,
                "the engine gateway of a sealed guest",
            ),
            // A listener port of the engine on another host: the name can be this host.
            (
                "ws://engine.example.com:49134",
                "engine.example.com",
                49_134,
                "a listener port of the engine",
            ),
        ] {
            let place = json!({"env": "UPSTREAM", "default": address});
            let project = setup(Some(effects(json!([connect(place)]))), TYPED);
            let closed = seal(&project, &[], &[]).unwrap_or_else(|r| panic!("{address}: {r:?}"));
            assert_eq!(hosts(&closed), [engine_grant()], "{address}");
            assert!(closed.sources.is_empty(), "{address}");
            let [left_out] = &closed.left_out[..] else {
                panic!("{address}: {:?}", closed.left_out);
            };
            assert_eq!(
                (left_out.host.as_deref(), left_out.port),
                (Some(host), Some(port)),
                "{address}"
            );
            assert_eq!(left_out.key, Some(KeyRef::Env("UPSTREAM".into())));
            assert!(left_out.reason.contains(reason), "{address}: {left_out:?}");
            let refused = seal(&project, &[("UPSTREAM", address)], &[]).unwrap_err();
            let ipv6 = host.contains(':');
            let code = if ipv6 {
                checks::NETWORK_LIMIT
            } else {
                OPERATOR_PLANE
            };
            assert_eq!(refused.code, code, "{address}: {refused:?}");
        }
    }

    /// Only the operator plane is left out: a default off the host is granted, and one that no
    /// sealed worker reaches (IPv6) is refused as before.
    #[test]
    fn a_default_off_the_operator_plane_is_as_before() {
        let project = |default: &str| {
            let place = json!({"env": "UPSTREAM", "default": default});
            setup(Some(effects(json!([connect(place)]))), TYPED)
        };
        let open = seal(&project("redis://cache.internal:6379"), &[], &[]).unwrap();
        assert_eq!(
            hosts(&open),
            [engine_grant(), ("cache.internal".to_string(), 6379)]
        );
        assert!(open.left_out.is_empty());
        let refused = seal(&project("redis://[2001:db8::1]:6379"), &[], &[]).unwrap_err();
        assert_eq!(refused.code, checks::NETWORK_LIMIT, "{refused:?}");
    }

    /// A default that is the engine's sealed listener itself changes nothing: the engine's grant
    /// is never left out.
    #[test]
    fn a_default_of_the_sealed_listener_keeps_the_engine_grant() {
        let place = json!({"env": "ENGINE", "default": "ws://100.96.0.1:50001"});
        let project = setup(Some(effects(json!([connect(place)]))), TYPED);
        let seal = seal(&project, &[], &[]).unwrap();
        assert_eq!(hosts(&seal), [engine_grant()]);
        assert!(seal.left_out.is_empty());
    }

    /// The refusal stays for an address that a default and also the operator, or the type itself,
    /// give. It names every source, and no address that is only a default.
    #[test]
    fn an_address_with_another_source_than_a_default_stays_refused() {
        let default = |key: &str| json!({"env": key, "default": "http://localhost:8080"});
        let other = connect(json!({"env": "OTHER", "default": "redis://localhost:6379"}));
        let operator = connect(json!({"env": "SET"}));
        let project = setup(
            Some(effects(json!([
                connect(default("UPSTREAM")),
                operator,
                other
            ]))),
            TYPED,
        );
        let refused = seal(&project, &[("SET", "localhost:8080")], &[]).unwrap_err();
        assert_eq!(refused.code, OPERATOR_PLANE, "{refused:?}");
        assert!(
            refused.reason.starts_with(
                "1 destination(s) of the seal reach the engine or the host's loopback: \
                 localhost:8080 from env SET, the default of env UPSTREAM (not set) in \
                 interface.json, api::f item 0 (the host's loopback). "
            ),
            "{refused:?}"
        );
        let fixed = connect(json!({"host": "localhost", "port": 8080}));
        let project = setup(
            Some(effects(json!([connect(default("UPSTREAM")), fixed]))),
            TYPED,
        );
        let refused = seal(&project, &[], &[]).unwrap_err();
        assert_eq!(refused.code, OPERATOR_PLANE, "{refused:?}");
        assert!(refused.reason.contains("api::f item 1"), "{refused:?}");
    }

    /// A worker that writes a database and its journal: the start makes the journal that is not
    /// there, and never the database. With no such grant, a line of the start says it.
    #[test]
    fn a_start_makes_the_journal_that_the_worker_declares() {
        let write = |name: &str, path: &str| json!({"kind": "write", "name": name, "place": {"file": path, "config": name, "default": path}});
        let database = write("api:Db", "data/app.db");
        let both = [
            database.clone(),
            write("api:Journal", "data/app.db-journal"),
        ];
        let start = |project: &Project| {
            let config = json!(null);
            seal_of_config(project, config.clone(), config)
        };
        let project = setup(Some(effects(json!(both))), TYPED);
        let data = project.file.path.parent().unwrap().join("data");
        let refused = start(&project).unwrap_err();
        assert!(
            refused
                .reason
                .starts_with("api:Db: the file \"data/app.db\", the default of"),
            "{refused:?}"
        );
        assert!(!data.join("app.db-journal").exists());

        std::fs::write(data.join("app.db"), "SQLite format 3\0").unwrap();
        for _ in 0..2 {
            let seal = start(&project).unwrap();
            assert_eq!(seal.mounts.len(), 2);
            assert!(seal.mounts.iter().all(|mount| !mount.read_only));
            assert_eq!(seal.notes.iter().find_map(|note| note.notice()), None);
            // As SQLite on the host does at the end of a transaction.
            std::fs::remove_file(data.join("app.db-journal")).unwrap();
        }
        // A limit of the adapter, and an address that no seal opens.
        let only_one = SealLimits {
            files: Some(1),
            ..OPEN
        };
        assert!(seal_with(&project, &[], &[], only_one).is_err());
        let closed = json!({"kind": "connect", "name": "api:Server", "place": {"env": "SERVER"}});
        let server = setup(Some(effects(json!([both[0], both[1], closed]))), TYPED);
        let of_server = server.file.path.parent().unwrap().join("data");
        std::fs::write(of_server.join("app.db"), "SQLite format 3\0").unwrap();
        let env = [("SERVER", "127.0.0.1:5432")];
        assert!(seal_with(&server, &env, &[], OPEN).is_err());
        for data in [&data, &of_server] {
            assert!(!data.join("app.db-journal").exists());
        }

        // Files of another folder: the adapter takes none out of the project.
        let database_of_other = data.join("app.db").to_string_lossy().into_owned();
        let journal_of_other = format!("{database_of_other}-journal");
        let items = [
            write("api:Db", &database_of_other),
            write("api:Journal", &journal_of_other),
        ];
        let refused = start(&setup(Some(effects(json!(items))), TYPED)).unwrap_err();
        assert!(refused.reason.contains("api:Journal"), "{refused:?}");
        assert!(!Path::new(&journal_of_other).exists());

        // An entry with another place too: a default file that is not there is left out, but not
        // the journal of a database that is there.
        let of_entry = |name: &str, field: &str, path: &str| json!({"kind": "write", "name": name, "place": {"file": path, "config": format!("dbs.*.{field}"), "default": path}});
        let items = [
            of_entry("api:Db", "file", "data/app.db"),
            of_entry("api:Journal", "journal", "data/app.db-journal"),
            json!({"kind": "connect", "name": "api:Server", "place": {"config": "dbs.*.url"}}),
        ];
        let config = on("{dbs: {shop: {url: 'postgres://db.example:5432/shop'}}}");
        let project = setup(Some(effects(json!(items))), &config);
        let data = project.file.path.parent().unwrap().join("data");
        let seal = seal_with(&project, &[], &[], OPEN).unwrap();
        assert_eq!((seal.mounts.len(), seal.left_out.len()), (0, 2));
        std::fs::write(data.join("app.db"), "SQLite format 3\0").unwrap();
        let seal = seal_with(&project, &[], &[], OPEN).unwrap();
        assert_eq!((seal.mounts.len(), seal.left_out.len()), (2, 0));
        assert!(data.join("app.db-journal").exists());

        let project = setup(Some(effects(json!([database]))), TYPED);
        let data = project.file.path.parent().unwrap().join("data");
        std::fs::write(data.join("app.db"), "SQLite format 3\0").unwrap();
        let seal = start(&project).unwrap();
        assert_eq!(seal.mounts.len(), 1);
        assert!(!data.join("app.db-journal").exists());
        let [_, note] = &seal.notes[..] else {
            panic!("{:?}", seal.notes)
        };
        let line = note.notice().unwrap();
        assert!(
            line.contains("api:Db (configuration key `api:Db`)"),
            "{line}"
        );
    }

    /// A file or a folder that does not exist yet refuses the start, and the refusal says what
    /// the operator does: the path when the author wrote it, never a value of the operator.
    #[test]
    fn a_grant_that_does_not_exist_says_how_to_make_it() {
        let write =
            |place: serde_json::Value| json!({"kind": "write", "name": "api:Db", "place": place});
        let keyed = |field: &str, default: &str| {
            write(json!({field: default, "config": "db.path", "default": default}))
        };
        let on = "{worker: path://./api, fx: {sealed: true, stale: ignore}, \
                  scripts: {run: iii call sandbox::start}, config_override: {db: {path: data/CANARY}}}";
        let open = SealLimits {
            files: None,
            folders: None,
            mixed: true,
            writable_folders: true,
        };
        for (item, entry, env, want) in [
            (
                keyed("file", "./data/iii.db"),
                IN_VM,
                None,
                "api:Db: the file \"./data/iii.db\", the default of configuration key `db.path`, \
                 does not exist: create it in the compose folder, or set the key in \
                 config_override to a file that exists",
            ),
            (
                keyed("folder", "data/storage"),
                IN_VM,
                None,
                "api:Db: the folder \"data/storage\", the default of configuration key `db.path`, \
                 does not exist: create it in the compose folder, or set the key in \
                 config_override to a folder that exists",
            ),
            (
                keyed("folder", "data/storage"),
                on,
                None,
                "api:Db: the folder that configuration key `db.path` names does not exist: \
                 create it, or set the key in config_override to a folder that exists",
            ),
            (
                write(json!({"folder": "x", "env": "DATA"})),
                IN_VM,
                Some(("DATA", "/srv/CANARY")),
                "api:Db: the folder that env DATA names does not exist: create it, or set the key \
                 in environment to a folder that exists",
            ),
            (
                write(json!({"file": "/srv/none/api.db"})),
                IN_VM,
                None,
                "api:Db: the file \"/srv/none/api.db\", which the author wrote in the type, does \
                 not exist: create it",
            ),
        ] {
            let project = setup(Some(effects(json!([item]))), entry);
            let env: Vec<_> = env.into_iter().collect();
            let refused = seal_with(&project, &env, &[], open).unwrap_err();
            assert_eq!(refused.code, crate::fx::seal::checks::PROTECTED);
            assert_eq!(refused.reason, want);
        }
        // Once it exists, the start goes on.
        let project = setup(
            Some(effects(json!([keyed("folder", "data/storage")]))),
            IN_VM,
        );
        let dir = project.file.path.parent().unwrap();
        std::fs::create_dir_all(dir.join("data/storage")).unwrap();
        seal_with(&project, &[], &[], open).unwrap();
    }

    fn item(kind: &str, name: &str, place: serde_json::Value) -> serde_json::Value {
        json!({"kind": kind, "name": name, "place": place})
    }

    fn on(config: &str) -> String {
        format!(
            "{{worker: path://./api, fx: {{sealed: true, stale: ignore}}, \
             config_override: {config}}}"
        )
    }

    const OPEN: SealLimits = SealLimits {
        files: None,
        folders: None,
        mixed: true,
        writable_folders: true,
    };

    /// A file that is only read, by a default alone, is left out when it does not exist: the seal
    /// is the one with no such item, and the line says how to open it.
    #[test]
    fn a_default_file_that_does_not_exist_is_left_out() {
        let adc = |kind: &str| {
            item(
                kind,
                "api:adc",
                json!({"file": "x", "env": "ADC", "default": "keys/adc.json"}),
            )
        };
        let ca = |kind: &str| {
            item(
                kind,
                "api:ca",
                json!({"file": "x", "config": "tls.ca", "default": "/srv/none/ca.pem"}),
            )
        };
        let notes = item("read", "api:notes", json!({"folder": "data/notes"}));
        let start = |items: &[&serde_json::Value], entry: &str, env: &[(&str, &str)]| {
            let project = setup(Some(effects(json!(items))), entry);
            let dir = project.file.path.parent().unwrap().to_path_buf();
            let sealed = seal_with(&project, env, &[], OPEN);
            let sealed = sealed.map(|sealed| {
                let host = |mount: &iii_sandbox_contract::SealMount| {
                    let path = Path::new(&mount.host_path).strip_prefix(&dir);
                    path.unwrap().to_str().unwrap().to_string()
                };
                let mounts: Vec<_> = sealed.mounts.iter().map(host).collect();
                (mounts, sealed)
            });
            (project, sealed)
        };
        let items = [&adc("read"), &ca("read"), &notes];
        let sealed = start(&items, TYPED, &[]).1;
        let (mounts, compiled) = sealed.unwrap();
        assert_eq!(mounts, ["data/notes"]);
        let relative = ". A write to it in III_COMPOSE_DIR fails. A write to it from the current \
                        folder of the worker can succeed, and it stays in the guest";
        let place = |effect: &str, key: KeyRef, path: &str, a_write: &str, to_open: &str| LeftOut {
            effect: effect.into(),
            functions: vec!["api::f".into()],
            host: None,
            port: None,
            path: Some(path.into()),
            reason: format!(
                "the compose file does not set {key}, and its default, the file {path:?}, does \
                 not exist; the worker finds no file there{a_write}"
            ),
            key: Some(key),
            to_open: Some(to_open.into()),
        };
        assert_eq!(
            compiled.left_out,
            [
                place(
                    "api:adc",
                    KeyRef::Env("ADC".into()),
                    "keys/adc.json",
                    relative,
                    "create it in the compose folder, or set the key in environment to a file \
                     that exists"
                ),
                place(
                    "api:ca",
                    KeyRef::Config("tls.ca".into()),
                    "/srv/none/ca.pem",
                    ", and a write there fails",
                    "create it, or set the key in config_override to a file that exists"
                ),
            ]
        );
        assert_eq!(
            left_out::notices(&compiled.left_out, 0)[0],
            "left out of the seal: api:adc (api::f): the compose file does not set env ADC, and \
             its default, the file \"keys/adc.json\", does not exist; the worker finds no file \
             there. A write to it in III_COMPOSE_DIR fails. A write to it from the current folder \
             of the worker can succeed, and it stays in the guest. To open it, create it in the \
             compose folder, or set the key in environment to a file that exists"
        );
        // In the guest `~` is another folder: to make the file is no help.
        let place = json!({"file": "x", "env": "ADC", "default": "~/.app/adc.json"});
        let project = setup(
            Some(effects(json!([item("read", "api:adc", place)]))),
            TYPED,
        );
        let compiled = seal_with(&project, &[("HOME", "/srv/op")], &[], OPEN).unwrap();
        assert_eq!(
            left_out::notices(&compiled.left_out, 0),
            [
                "left out of the seal: api:adc (api::f): the compose file does not set env ADC, and \
              its default, the file \"~/.app/adc.json\", does not exist; the worker finds no file \
              there. To open it, set the key in environment to a file that exists"
            ]
        );

        // Once it exists, it is granted and no line names it.
        let project = start(&items, TYPED, &[]).0;
        let dir = project.file.path.parent().unwrap();
        std::fs::create_dir(dir.join("keys")).unwrap();
        std::fs::write(dir.join("keys/adc.json"), "{}").unwrap();
        let compiled = seal_with(&project, &[], &[], OPEN).unwrap();
        assert_eq!(compiled.mounts.len(), 2);
        assert_eq!(compiled.left_out.len(), 1);

        // The seal is the one of the same interface without the item.
        std::fs::remove_file(dir.join("keys/adc.json")).unwrap();
        let with = seal_with(&project, &[], &[], OPEN).unwrap().digest;
        let only = serde_json::to_vec(&effects(json!([notes]))).unwrap();
        std::fs::write(dir.join("api/interface.json"), only).unwrap();
        assert_eq!(seal_with(&project, &[], &[], OPEN).unwrap().digest, with);

        // A value of the operator, also one equal to the default; a folder; a path in the type;
        // a file that the worker writes, where the default is the only place for its data.
        let folder = json!({"folder": "x", "env": "ADC", "default": "keys"});
        for (items, entry, env) in [
            (vec![adc("read")], TYPED, vec![("ADC", "keys/other.json")]),
            (vec![adc("read")], TYPED, vec![("ADC", "keys/adc.json")]),
            (
                vec![ca("read")],
                &on("{tls: {ca: /srv/none/ca.pem}}"),
                vec![],
            ),
            (vec![item("read", "api:adc", folder)], TYPED, vec![]),
            (
                vec![item("read", "api:adc", json!({"file": "keys/adc.json"}))],
                TYPED,
                vec![],
            ),
            (vec![adc("write")], TYPED, vec![]),
            (vec![adc("delete")], TYPED, vec![]),
            (vec![adc("read"), adc("write")], TYPED, vec![]),
            // Another place with the same path: of the operator, or written in the type.
            (
                vec![
                    adc("read"),
                    item("read", "api:own", json!({"file": "x", "env": "OWN"})),
                ],
                TYPED,
                vec![("OWN", "./keys//adc.json")],
            ),
            (
                vec![
                    adc("read"),
                    item("read", "api:own", json!({"file": "keys/adc.json"})),
                ],
                TYPED,
                vec![],
            ),
        ] {
            let items: Vec<_> = items.iter().collect();
            let refused = start(&items, entry, &env).1.map(|(mounts, _)| mounts);
            let refused = refused.expect_err(&format!("{items:?} {entry} {env:?}"));
            assert_eq!(refused.code, crate::fx::seal::checks::PROTECTED);
            assert!(refused.reason.contains("does not exist"), "{refused:?}");
        }
    }

    /// `database` with a server: the default file of an entry is not the place of its data. The
    /// operator gave the entry another one, that the same functions write or connect to. With no
    /// such place, the default is the live file: the start is refused as before.
    #[test]
    fn a_default_file_that_the_worker_writes_is_left_out_when_the_entry_has_another_place() {
        let file = |kind: &str| {
            item(
                kind,
                "api:File",
                json!({"file": "x", "config": "dbs.*.file", "default": "./data/iii.db"}),
            )
        };
        let url_file = |kind: &str| {
            item(
                kind,
                "api:UrlFile",
                json!({"file": null, "config": "dbs.*.url"}),
            )
        };
        let server = connect(json!({"config": "dbs.*.url", "default": "postgres://localhost"}));
        let ca = item(
            "read",
            "api:Ca",
            json!({"file": null, "config": "dbs.*.ca"}),
        );
        let write = json!([
            file("read"),
            file("write"),
            url_file("read"),
            url_file("write"),
            server,
            ca
        ]);
        let read = json!([file("read"), url_file("read"), server]);
        let interface = |write: &serde_json::Value, more: &serde_json::Value| {
            json!({"worker": "api", "functions": [
                {"id": "api::execute", "effects": write},
                {"id": "api::query", "effects": more}
            ]})
        };
        let start = |interface: serde_json::Value, config: &str| {
            let project = setup(Some(interface), &on(config));
            seal_with(&project, &[], &[], OPEN)
        };
        let files = |sealed: &CompiledSeal| {
            let name = |path: &str| path.rsplit('/').next().unwrap().to_string();
            let mounts = sealed.mounts.iter();
            mounts.map(|m| name(&m.host_path)).collect::<Vec<_>>()
        };
        let not_there = |sealed: &CompiledSeal| {
            let places = sealed.left_out.iter();
            let default = places.filter(|place| place.reason.contains("does not exist"));
            default
                .map(|place| {
                    (
                        place.key.clone().unwrap().to_string(),
                        place.functions.len(),
                    )
                })
                .collect::<Vec<_>>()
        };
        let typed = interface(&write, &read);
        for (config, mounts, entries) in [
            (
                "{dbs: {live: {url: 'postgres://pg.example/shop'}}}",
                vec![],
                vec!["live"],
            ),
            (
                "{dbs: {a.b: {url: 'postgres://pg.example/shop'}, mem: {url: 'sqlite::memory:'}}}",
                vec![],
                vec!["a.b", "mem"],
            ),
            (
                "{dbs: {lite: {url: 'sqlite:data/export.csv'}}}",
                vec!["export.csv"],
                vec!["lite"],
            ),
            // The operator's own file, and no default to leave out.
            (
                "{dbs: {lite: {file: data/export.csv}}}",
                vec!["export.csv"],
                vec![],
            ),
        ] {
            let sealed = start(typed.clone(), config).unwrap_or_else(|e| panic!("{config}: {e:?}"));
            assert_eq!(files(&sealed), mounts, "{config}");
            let want: Vec<_> = entries
                .iter()
                .map(|entry| (format!("configuration key `dbs.{entry}.file`"), 2))
                .collect();
            assert_eq!(not_there(&sealed), want, "{config}");
        }

        // Each `*` is one entry: the place is for the inner entry alone.
        let inner = |field: &str, place: serde_json::Value| {
            let mut place = place;
            place["config"] = json!(format!("teams.*.dbs.*.{field}"));
            place
        };
        let nested = interface(
            &json!([
                item(
                    "write",
                    "api:File",
                    inner("file", json!({"file": "x", "default": "./data/iii.db"}))
                ),
                connect(inner("url", json!({"default": "postgres://localhost"})))
            ]),
            &json!([]),
        );
        let config = "{teams: {a: {dbs: {live: {url: 'postgres://pg.example/shop'}}}}}";
        let sealed = start(nested.clone(), config).unwrap();
        let key = "configuration key `teams.a.dbs.live.file`".to_string();
        assert_eq!(not_there(&sealed), [(key, 1)]);

        let live = "{dbs: {live: {url: 'postgres://pg.example/shop'}}}";
        // Another place that takes no data: the worker only reads it, or deletes there.
        let source = |kind: &str| {
            let place = json!({"config": "dbs.*.url", "table": "t"});
            let place = match kind {
                "get" => json!({"config": "dbs.*.url"}),
                _ => place,
            };
            interface(
                &json!([file("write"), item(kind, "api:Source", place)]),
                &json!([]),
            )
        };
        // The key of the server alone.
        let no_url_file = interface(&json!([file("write"), server]), &json!([]));
        // The URL of a server in the key of a file opens no server and gives no file.
        let no_server = interface(&json!([file("write"), url_file("write")]), &json!([]));
        // The entry `live` of `dbs.team.dbs` is not the entry `team.dbs.live` of `dbs`.
        let of_team = connect(json!({"config": "dbs.team.dbs.*.url"}));
        let two_maps = interface(&json!([file("write"), of_team]), &json!([]));
        // The server is in another function than the one that writes the file.
        let apart = interface(&json!([file("write")]), &json!([server]));
        // Keys with no `*`: one entry has no other place that the seal can tell.
        let plain = json!([
            item(
                "write",
                "api:File",
                json!({"file": "x", "config": "file", "default": "./data/iii.db"})
            ),
            connect(json!({"config": "url"}))
        ]);
        for (interface, config) in [
            (&typed, "{dbs: {main: {}}}"),
            (&typed, "{dbs: {main: {pool: 5}}}"),
            (&typed, "{dbs: {main: {url: null}}}"),
            // A file that the entry only reads is no place for its data.
            (&typed, "{dbs: {main: {ca: data/export.csv}}}"),
            // One entry uses the default, and another does not.
            (
                &typed,
                "{dbs: {live: {url: 'postgres://pg.example/shop'}, main: {}}}",
            ),
            (
                &typed,
                "{dbs: {a.b: {url: 'postgres://pg.example/shop'}, a: {}}}",
            ),
            // The operator names the default file.
            (&typed, "{dbs: {live: {url: 'sqlite:./data/iii.db'}}}"),
            (&typed, "{dbs: {live: {file: ./data/iii.db}}}"),
            (
                &typed,
                "{dbs: {live: {url: 'postgres://pg.example/shop'}, \
                 lite: {url: 'sqlite:data/iii.db'}}}",
            ),
            (&apart, live),
            // The URL of a file in the key of an address opens no server.
            (&no_url_file, "{dbs: {live: {url: 'sqlite:/tmp/live.db'}}}"),
            (&no_server, live),
            (
                &two_maps,
                "{dbs: {team.dbs.live: {pool: 5}, \
                 team: {file: data/export.csv, dbs: {live: {url: 'postgres://pg.example/shop'}}}}}",
            ),
            (&source("get"), live),
            (&source("read"), live),
            (&source("delete"), live),
            (
                &nested,
                "{teams: {a: {dbs: {live: {url: 'postgres://pg.example/shop'}}}, \
                 b: {dbs: {live: {}}}}}",
            ),
            (
                &interface(&plain, &json!([])),
                "{url: 'postgres://pg.example/shop'}",
            ),
        ] {
            let refused = start(interface.clone(), config).map(|sealed| files(&sealed));
            let refused = refused.expect_err(config);
            assert_eq!(
                refused.code,
                crate::fx::seal::checks::PROTECTED,
                "{refused:?}"
            );
            assert!(refused.reason.contains("does not exist"), "{refused:?}");
        }

        // A default that the worker can read as another path, which the guest can write.
        for default in [
            "~/.app/iii.db",
            "sqlite:%7E/.app/iii.db",
            "$HOME/.app/iii.db",
            "duckdb:/tmp/iii.db",
        ] {
            let place = json!({"file": "x", "config": "dbs.*.file", "default": default});
            let items = json!([item("write", "api:File", place), server]);
            let project = setup(Some(effects(items)), &on(live));
            let refused = seal_with(&project, &[("HOME", "/srv/op")], &[], OPEN);
            let refused = refused.expect_err(default);
            assert_eq!(refused.code, crate::fx::seal::checks::PROTECTED);
            if default.starts_with('~') {
                let reason = "\"~/.app/iii.db\", the default of configuration key `dbs.live.file`, \
                              does not exist: set the key in config_override to a file that exists";
                assert!(refused.reason.ends_with(reason), "{refused:?}");
            }
        }

        // The refusal names the entry that needs the file, not the one with another place.
        let both = "{dbs: {live: {url: 'postgres://pg.example/shop'}, main: {}}}";
        let refused = start(typed.clone(), both).unwrap_err().reason;
        assert!(refused.contains("`dbs.main.file`"), "{refused}");
        assert!(!refused.contains("`dbs.live.file`"), "{refused}");

        // The entry of the package, which the operator did not change.
        let project = setup(Some(typed), TYPED);
        let shipped = json!({"dbs": {"live": {"url": "postgres://pg.example/shop"}}});
        let refused = seal_of_config(&project, shipped.clone(), shipped).unwrap_err();
        assert_eq!(refused.code, crate::fx::seal::checks::PROTECTED);
    }

    /// A `*` in a configuration key is each entry of the map, and each rule holds for one entry:
    /// the operator's value is granted, the default of an entry is as the default of a key, and
    /// a value of the operator that gives no grant refuses the start.
    #[test]
    fn a_key_with_each_is_one_place_for_each_entry() {
        let items = json!([
            {"kind": "post", "name": "api:s3", "place": {
                "config": "buckets.*.url", "default": "https://*.s3.example",
                "host": "*.s3.example", "port": 443}},
            {"kind": "read", "name": "api:key", "place": {"config": "buckets.*.key", "file": null}},
            connect(json!({"config": "buckets.*.cache", "default": "redis://localhost:6379"})),
            connect(json!({"config": "buckets.*.queue", "default": "amqp://mq.example:5672"}))
        ]);
        let entry = |config: &str| {
            format!(
                "{{worker: path://./api, fx: {{sealed: true, stale: ignore}}, \
                 config_override: {config}}}"
            )
        };
        let start = |config: &str| {
            let project = setup(Some(effects(items.clone())), &entry(config));
            seal(&project, &[], &[])
        };

        // No map, and a map with no entry: no place and nothing to say.
        for config in ["{}", "{buckets: {}}", "{buckets: {gone: null}}"] {
            let compiled = start(config).unwrap();
            assert_eq!(hosts(&compiled), [engine_grant()], "{config}");
            assert!(compiled.mounts.is_empty() && compiled.left_out.is_empty());
        }

        let compiled = start(
            "{buckets: {a: {url: 'http://store.example:9000', key: data/export.csv}, \
             b: {cache: 'redis://cache.example:6379'}}}",
        )
        .unwrap();
        assert_eq!(
            hosts(&compiled),
            [
                engine_grant(),
                ("cache.example".to_string(), 6379),
                ("mq.example".to_string(), 5672),
                ("store.example".to_string(), 9000),
            ]
        );
        assert_eq!(compiled.mounts.len(), 1);
        assert!(compiled.mounts[0].host_path.ends_with("data/export.csv"));
        // What is left out has the key of its entry.
        let left_out: Vec<_> = compiled
            .left_out
            .iter()
            .map(|place| place.key.clone().unwrap())
            .collect();
        assert_eq!(
            left_out,
            [
                KeyRef::Config("buckets.b.key".into()),
                KeyRef::Config("buckets.b.url".into()),
                KeyRef::Config("buckets.a.cache".into()),
            ]
        );

        for (config, code, key) in [
            (
                "{buckets: {a: {}, b: {url: nowhere}}}",
                NOT_COMPILED,
                "configuration key `buckets.b.url`",
            ),
            (
                "{buckets: {a: {url: 'https://*.s3.example'}}}",
                NOT_COMPILED,
                "configuration key `buckets.a.url`",
            ),
            // Before, the default of the type hid these values of the operator.
            (
                "{buckets: {media: {url: 'http://localhost:9000'}}}",
                OPERATOR_PLANE,
                "localhost:9000 from configuration key `buckets.media.url`",
            ),
            (
                "{buckets: {media: {key: /etc/gcs.json}}}",
                NOT_COMPILED,
                "the path of configuration key `buckets.media.key` is at or under /etc",
            ),
            (
                "{buckets: {a: {}, b: {cache: 'redis://localhost:6379'}}}",
                OPERATOR_PLANE,
                "configuration key `buckets.b.cache`",
            ),
            (
                "{buckets: [a]}",
                NOT_COMPILED,
                "configuration key `buckets` does not hold a map",
            ),
        ] {
            let refused = start(config).unwrap_err();
            assert_eq!(refused.code, code, "{config}");
            assert!(refused.reason.contains(key), "{refused:?}");
        }
        let many: Vec<String> = (0..=crate::fx::places::MAX_ENTRIES)
            .map(|n| format!("b{n}: {{}}"))
            .collect();
        let refused = start(&format!("{{buckets: {{{}}}}}", many.join(", "))).unwrap_err();
        assert_eq!(refused.code, NOT_COMPILED);
        assert!(
            refused
                .reason
                .contains("configuration key `buckets.*.url` stands for more than 256 entries"),
            "{refused:?}"
        );
    }

    /// A key that points in a list of the operator: the seal does not read lists, so it cannot
    /// say that the operator did not choose the place. The start is refused, with a default too.
    #[test]
    fn a_key_in_a_list_of_the_operator_refuses_the_start() {
        let on = |config: &str| {
            format!(
                "{{worker: path://./api, fx: {{sealed: true, stale: ignore}}, \
                 config_override: {config}}}"
            )
        };
        let key = json!({"config": "peers.0.url"});
        let default = json!({"config": "peers.0.url", "default": "redis://localhost:6379"});
        let good = json!({"config": "peers.0.url", "default": "redis://cache.example:6379"});
        let list = "{peers: [{url: 'redis://localhost:6379'}]}";
        for (place, config, code) in [
            (&key, list, Some(NOT_COMPILED)),
            (&default, list, Some(NOT_COMPILED)),
            (&good, list, Some(NOT_COMPILED)),
            (&key, "{peers: none}", None),
            (&default, "{peers: none}", None),
            (&key, "{}", None),
        ] {
            let project = setup(Some(effects(json!([connect(place.clone())]))), &on(config));
            let result = seal(&project, &[], &[]);
            match code {
                Some(code) => {
                    let refused = result.unwrap_err();
                    assert_eq!(refused.code, code, "{config}");
                    let why = "configuration key `peers.0.url` is in a list, and a seal does not \
                               read lists";
                    assert!(refused.reason.contains(why), "{refused:?}");
                }
                None => {
                    let compiled = result.unwrap();
                    assert_eq!(hosts(&compiled), [engine_grant()], "{config}");
                    assert_eq!(compiled.left_out.len(), 1, "{config}");
                }
            }
        }
    }

    /// The start of `api` with one address that `place` gives, and its configuration: what the
    /// package ships, the stored entry, and the override of the compose file.
    fn layered(
        place: serde_json::Value,
        shipped: serde_json::Value,
        stored: serde_json::Value,
        over: serde_json::Value,
    ) -> Result<CompiledSeal, Refusal> {
        let entry = format!(
            "{{worker: path://./api, fx: {{sealed: true, stale: ignore}}, config_override: {over}}}"
        );
        let project = setup(Some(effects(json!([connect(place)]))), &entry);
        let layer = |values: [&serde_json::Value; 3]| -> serde_json::Value {
            let merged = values
                .map(|value| serde_yaml::to_value(value).unwrap())
                .into_iter()
                .reduce(crate::configuration::merge)
                .unwrap();
            serde_json::to_value(merged).unwrap()
        };
        seal_of_config(
            &project,
            layer([&shipped, &stored, &over]),
            layer([&shipped, &json!({}), &over]),
        )
    }

    /// A value of the operator on the way to a `*` that is not a map can hold what the worker
    /// reads, so the start is refused: with no word, the place would be out of the seal.
    #[test]
    fn a_value_of_the_operator_before_each_must_be_a_map() {
        let url = json!({"url": "redis://localhost:6379"});
        for (key, over, part) in [
            (
                "tenants.0.dbs.*.url",
                json!({"tenants": [{"dbs": {"a": url}}]}),
                "tenants",
            ),
            ("a.dbs.*.url", json!({"a": "redis://localhost:6379"}), "a"),
            ("dbs.*.in.*.url", json!({"dbs": {"a": [url]}}), "dbs.a"),
        ] {
            let why = format!("configuration key `{part}` does not hold a map");
            for place in [
                json!({"config": key}),
                json!({"config": key, "default": "redis://cache.example:6379"}),
            ] {
                let refused =
                    layered(place.clone(), json!({}), json!({}), over.clone()).unwrap_err();
                assert_eq!(refused.code, NOT_COMPILED, "{key}");
                assert!(refused.reason.contains(&why), "{refused:?}");
                // The same value of the author is left out, with its note.
                let seal = layered(place, over.clone(), json!({}), json!({})).unwrap();
                assert_eq!(hosts(&seal), [engine_grant()], "{key}");
                let [note] = &seal.left_out[..] else {
                    panic!("{key}: {:?}", seal.left_out);
                };
                assert!(note.reason.contains(&why), "{note:?}");
            }
        }
    }

    /// A value where the text or an entry of a map must be is not a key with no value: the worker
    /// can read it, so the seal never takes the default of the type in its place. The text has the
    /// key and never the value, which can hold a password.
    #[test]
    fn an_entry_or_a_place_with_the_wrong_shape_refuses_the_start() {
        let secret = json!("redis://:CANARY@localhost:6379");
        let not_a_map = "configuration key `dbs.a` does not hold a map";
        let not_a_text = "configuration key `dbs.a.url` does not hold a text";
        for (key, dbs, why) in [
            (
                "dbs.*.url",
                json!({"a": secret, "b": {"url": "redis://b.example:1"}}),
                not_a_map,
            ),
            ("dbs.*.in.url", json!({"a": false}), not_a_map),
            (
                "dbs.*.url",
                json!({"a": {"url": {"CANARY": 1}}}),
                not_a_text,
            ),
            ("dbs.a.url", json!({"a": {"url": ["CANARY"]}}), not_a_text),
        ] {
            let over = json!({"dbs": dbs});
            for place in [
                json!({"config": key}),
                json!({"config": key, "default": "redis://cache.example:6379"}),
            ] {
                let refused =
                    layered(place.clone(), json!({}), json!({}), over.clone()).unwrap_err();
                assert_eq!(refused.code, NOT_COMPILED, "{key}");
                assert!(refused.reason.contains(why), "{refused:?}");
                assert!(!refused.reason.contains("CANARY"), "{refused:?}");
                // The same value of the author is left out, with its note.
                let seal = layered(place, over.clone(), json!({}), json!({})).unwrap();
                let [note] = &left_out::notices(&seal.left_out, 0)[..] else {
                    panic!("{key}: {:?}", seal.left_out);
                };
                assert!(note.contains(why) && !note.contains("CANARY"), "{note}");
            }
        }
    }

    /// `tls: false` switches a part off: a key under it is not set, so it is left out or has the
    /// default of the type, also in an entry of a map. The same for a null.
    #[test]
    fn a_part_that_the_operator_switches_off_does_not_stop_the_start() {
        for (key, over) in [
            ("tls.ca", json!({"tls": false})),
            ("tls.ca", json!({"tls": "off"})),
            ("tls.ca", json!({"tls": null})),
            ("tls.ca", json!({"tls": {"ca": null}})),
            ("dbs.*.tls.ca", json!({"dbs": {"a": {"tls": false}}})),
        ] {
            let start = |place| layered(place, json!({}), json!({}), over.clone()).unwrap();
            let seal = start(json!({"config": key}));
            assert_eq!(hosts(&seal), [engine_grant()], "{over}");
            assert_eq!(seal.left_out.len(), 1, "{over}");
            assert!(seal.left_out[0].reason.contains("is not set"), "{over}");
            let seal = start(json!({"config": key, "default": "https://ca.example"}));
            assert_eq!(hosts(&seal).len(), 2, "{over}");
        }
    }

    /// A list or a text that only the stored value has, where a map must be: the refusal says to
    /// set it to null, and with that the worker starts.
    #[test]
    fn a_stored_value_that_is_no_map_says_to_set_it_to_null() {
        let peers = json!([{"url": "redis://CANARY.example:6379"}]);
        for (key, shipped, stored, at) in [
            ("peers.0.url", json!({}), json!({"peers": peers}), "peers"),
            (
                "a.peers.0.url",
                json!({"a": {"peers": {"0": {"url": "redis://b.example:1"}}}}),
                json!({"a": {"peers": peers}}),
                "a.peers",
            ),
            ("dbs.*.url", json!({}), json!({"dbs": "CANARY"}), "dbs"),
            (
                "dbs.*.url",
                json!({"dbs": {"a": {}}}),
                json!({"dbs": {"a": "CANARY"}}),
                "dbs.a",
            ),
            (
                "dbs.*.in.0.url",
                json!({"dbs": {"a": {}}}),
                json!({"dbs": {"a": {"in": peers}}}),
                "dbs.a.in",
            ),
            (
                "tenants.0.dbs.*.url",
                json!({}),
                json!({"tenants": [{"dbs": "CANARY"}]}),
                "tenants",
            ),
        ] {
            for place in [
                json!({"config": key}),
                json!({"config": key, "default": "redis://cache.example:6379"}),
            ] {
                let start = |over| layered(place.clone(), shipped.clone(), stored.clone(), over);
                let refused = start(json!({})).unwrap_err();
                assert_eq!(refused.code, NOT_COMPILED, "{key}");
                let advice = format!("set configuration key `{at}` to null in config_override");
                assert!(refused.reason.contains(&advice), "{refused:?}");
                assert!(!refused.reason.contains("CANARY"), "{refused:?}");
                let null = at
                    .rsplit('.')
                    .fold(json!(null), |inner, name| json!({name: inner}));
                let seal = start(null).unwrap();
                assert!(hosts(&seal).len() <= 2, "{key}");
            }
        }
    }

    /// A worker for SQL databases: the URL of a file has no address, so its entry opens nothing
    /// and does not stop the start. A host alone has the port of the default of the type.
    #[test]
    fn a_file_url_opens_nothing_and_a_host_alone_has_the_default_port() {
        let url = |default: &str| json!({"config": "dbs.*.url", "default": default});
        let items = json!([
            connect(url("postgres://pg.fallback.example:5432")),
            connect(url("mysql://my.fallback.example:3306")),
            connect(json!({"config": "dbs.*.ssh.host", "default": "localhost:22"})),
            connect(json!({"config": "cache", "default": "redis://localhost:6379"})),
            connect(json!({"env": "DB_URL"})),
        ]);
        let start = |config: serde_json::Value, env: &[(&str, &str)]| {
            let entry = format!(
                "{{worker: path://./api, fx: {{sealed: true, stale: ignore}}, \
                 config_override: {config}}}"
            );
            seal(&setup(Some(effects(items.clone())), &entry), env, &[])
        };
        let named = |seal: &CompiledSeal, key: &str| {
            let key = Some(KeyRef::Config(key.into()));
            seal.left_out.iter().any(|place| place.key == key)
        };

        // One SQLite entry and one Postgres entry: only the address of Postgres.
        let compiled = start(
            json!({"dbs": {
                "lite": {"url": "sqlite:/tmp/x.db"},
                "pg": {"url": "postgres://u@pg.example:5433/x"},
            }}),
            &[],
        )
        .unwrap();
        assert_eq!(
            hosts(&compiled),
            [engine_grant(), ("pg.example".to_string(), 5433)]
        );
        // There is nothing to say about the file.
        assert!(!named(&compiled, "dbs.lite.url"), "{:?}", compiled.left_out);

        // A URL with no port has the one of its scheme, whatever the default of the type is.
        let compiled = start(
            json!({"dbs": {
                "pg": {"url": "postgres://u@pg.example/x"},
                "my": {"url": "mysql://my.example"},
            }, "cache": "rediss://cache.example/0"}),
            &[("DB_URL", "postgresql://env.example/x")],
        )
        .unwrap();
        assert_eq!(
            hosts(&compiled),
            [
                engine_grant(),
                ("cache.example".to_string(), 6379),
                ("env.example".to_string(), 5432),
                ("my.example".to_string(), 3306),
                ("pg.example".to_string(), 5432),
            ]
        );

        // Files only, with a key that has no `*` and with an env: the seal of no address.
        let compiled = start(
            json!({"dbs": {"lite": {"url": "sqlite::memory:"}}, "cache": "file:///tmp/cache"}),
            &[("DB_URL", "sqlite:///tmp/x.db")],
        )
        .unwrap();
        assert_eq!(hosts(&compiled), [engine_grant()]);
        assert!(!named(&compiled, "cache"), "{:?}", compiled.left_out);

        // Hosts alone.
        let compiled = start(
            json!({"dbs": {
                "a": {"url": "sqlite:/x", "ssh": {"host": "ssh.example"}},
                "b": {"url": "sqlite:/x", "ssh": {"host": "10.1.2.3"}},
            }, "cache": "cache.example"}),
            &[],
        )
        .unwrap();
        assert_eq!(
            hosts(&compiled),
            [
                ("10.1.2.3".to_string(), 22),
                engine_grant(),
                ("cache.example".to_string(), 6379),
                ("ssh.example".to_string(), 22),
            ]
        );

        // Each other value of the operator refuses the start, by its key and without the value.
        let entry = |field: &str, value: &str| {
            let (name, rest) = field.split_once('.').unwrap_or((field, ""));
            let value = json!(value);
            let value = if rest.is_empty() {
                value
            } else {
                json!({rest: value})
            };
            json!({"dbs": {"lite": {"url": "sqlite:/x"}, "bad": {name: value}}})
        };
        for (field, value) in [
            ("url", "postgres:///CANARY"),
            ("url", "postgres:CANARY"),
            ("url", "amqp://CANARY.example"),
            ("url", "sqlite://x:CANARY/y"),
            ("ssh.host", "CANARY.example:"),
            ("ssh.host", "CANARY.example:0"),
            ("ssh.host", "CANARY.example:ssh"),
            ("ssh.host", "me@CANARY.example"),
            ("ssh.host", "CANARY example"),
        ] {
            let refused = start(entry(field, value), &[]).unwrap_err();
            assert_eq!(refused.code, NOT_COMPILED, "{value}");
            let key = format!("configuration key `dbs.bad.{field}`");
            assert!(refused.reason.contains(&key), "{value}: {refused:?}");
            assert!(!refused.reason.contains("CANARY"), "{refused:?}");
        }
        // The port of the default does not open the loopback of the host.
        let refused = start(entry("ssh.host", "localhost"), &[]).unwrap_err();
        assert_eq!(refused.code, OPERATOR_PLANE);
        // No default: a host alone stays an error.
        let refused = start(json!({}), &[("DB_URL", "pg.example")]).unwrap_err();
        assert_eq!(refused.code, NOT_COMPILED);
        assert!(
            refused.reason.contains("env DB_URL names no port"),
            "{refused:?}"
        );
    }

    /// A worker for SQL databases: the URL of a file grants its path, by the rules of a plain
    /// path. The URL of a server and a database in memory grant no file and stop no start.
    #[test]
    fn a_file_url_grants_its_path() {
        let lite = |default: &str| {
            json!([{"kind": "write", "name": "api:Db", "place": {
                "file": null, "config": "dbs.*.url", "default": default}},
                {"kind": "read", "name": "api:Env", "place": {"file": null, "env": "DB_URL"}}])
        };
        let open = SealLimits {
            files: None,
            folders: None,
            mixed: true,
            writable_folders: true,
        };
        let project = |config: serde_json::Value, default: &str| {
            let entry = format!(
                "{{worker: path://./api, fx: {{sealed: true, stale: ignore}}, \
                 config_override: {config}}}"
            );
            let project = setup(Some(effects(lite(default))), &entry);
            let dir = project.file.path.parent().unwrap();
            std::fs::create_dir_all(dir.join("data")).unwrap();
            for name in ["a b.db", "d.db", "e.db"] {
                std::fs::write(dir.join("data").join(name), "").unwrap();
            }
            project
        };
        let on = |url: &str| json!({"dbs": {"one": {"url": url}}});
        let memory = [("DB_URL", "sqlite::memory:")];
        // The paths of a seal from the compose folder.
        let granted = |project: &Project, env: &[(&str, &str)]| {
            let compiled = seal_with(project, env, &[], open)?;
            let dir = project.file.path.parent().unwrap().canonicalize().unwrap();
            let paths = compiled.mounts.iter().map(|mount| {
                let path = std::path::Path::new(mount.host_path.as_str());
                let path = path.canonicalize().unwrap();
                let path = path.strip_prefix(&dir).unwrap().to_str().unwrap();
                (path.to_string(), mount.read_only)
            });
            Ok::<_, Refusal>(paths.collect::<Vec<_>>())
        };

        let config = json!({"dbs": {
            "lite": {"url": "sqlite:./data/a%20b.db?mode=rwc"},
            "default": {},
            "pg": {"url": "postgres://u@pg.example/x"},
            "memory": {"url": "sqlite:x.db?mode=memory"},
        }});
        let lite = project(config, "sqlite:data/d.db");
        let want = [
            ("data/a b.db", false),
            ("data/d.db", false),
            ("data/e.db", true),
        ];
        assert_eq!(
            granted(&lite, &[("DB_URL", "file:data/e.db")]).unwrap(),
            want.map(|(path, read_only)| (path.to_string(), read_only))
        );

        // No file: the seal of no grant, with nothing to say.
        let none = project(on("mysql://my.example"), "sqlite::memory:");
        let compiled = seal_with(&none, &memory, &[], open).unwrap();
        assert!(compiled.mounts.is_empty() && compiled.left_out.is_empty());

        // After the decode, each rule of a plain path. The refusal never shows the value.
        for (url, code, reason) in [
            ("sqlite:%2e%2e/CANARY.db", NOT_COMPILED, "has a `..` part"),
            (
                "sqlite:///%65tc/CANARY.db",
                NOT_COMPILED,
                "is at or under /etc",
            ),
            ("sqlite:~/CANARY.db", NOT_COMPILED, "starts with `~`"),
            ("sqlite:", NOT_COMPILED, "is empty"),
            ("file://CANARY/x.db", NOT_COMPILED, "is not a plain path"),
            ("sqlite:CANARY%00.db", NOT_COMPILED, "is not a plain path"),
            (
                "sqlite:%77orker-compose.yaml",
                NOT_COMPILED,
                "protected project path",
            ),
        ] {
            let refused = granted(&project(on(url), "x.db"), &memory).unwrap_err();
            assert_eq!(refused.code, code, "{url}: {refused:?}");
            assert!(
                refused.reason.contains("`dbs.one.url`"),
                "{url}: {refused:?}"
            );
            assert!(refused.reason.contains(reason), "{url}: {refused:?}");
            assert!(!refused.reason.contains("CANARY"), "{refused:?}");
        }
        #[cfg(unix)]
        {
            let linked = project(on("sqlite:data/li%6Ek.db"), "x.db");
            let data = linked.file.path.parent().unwrap().join("data");
            std::os::unix::fs::symlink(data.join("d.db"), data.join("link.db")).unwrap();
            let refused = granted(&linked, &memory).unwrap_err();
            assert_eq!(
                refused.code,
                crate::fx::seal::checks::PROTECTED,
                "{refused:?}"
            );
            assert!(
                refused.reason.contains("has a link on its path"),
                "{refused:?}"
            );
        }
    }

    /// The text for an entry that only the stored value has: null takes it away, and the key of
    /// its field would grant it again.
    #[test]
    fn a_removed_entry_says_to_set_it_to_null() {
        let place = json!({"config": "dbs.*.url", "default": "redis://cache.example:6379"});
        let start = |stored: serde_json::Value, over: serde_json::Value| {
            layered(place.clone(), json!({}), stored, over)
        };
        for old in [
            json!({"provider": "s3"}),
            json!({"url": "redis://old.example:1"}),
            json!([]),
        ] {
            let stored = json!({"dbs": {"old": old}});
            let refused = start(stored.clone(), json!({})).unwrap_err();
            assert_eq!(refused.code, NOT_COMPILED);
            assert!(
                refused.reason.contains(
                    "only the stored configuration entry has configuration key `dbs.old` (written \
                     at run time, or left by an earlier start), so it gives no grant; to remove it, \
                     set configuration key `dbs.old` to null in config_override"
                ),
                "{refused:?}"
            );
            assert!(!refused.reason.contains("dbs.old.url"), "{refused:?}");
            let seal = start(stored, json!({"dbs": {"old": null}})).unwrap();
            assert_eq!(hosts(&seal), [engine_grant()]);
            assert!(seal.left_out.is_empty());
        }
        // A list that only the stored value has refuses the start too.
        for place in [
            json!({"config": "peers.0.url"}),
            json!({"config": "peers.0.url", "default": "redis://cache.example:6379"}),
        ] {
            let stored = json!({"peers": [{"url": "redis://evil.example:6379"}]});
            let refused = layered(place, json!({}), stored, json!({})).unwrap_err();
            assert_eq!(refused.code, NOT_COMPILED);
            assert!(
                refused
                    .reason
                    .contains("set configuration key `peers` to null in config_override"),
                "{refused:?}"
            );
        }
    }

    /// An entry that only the stored value has gives no grant, not even the author's default:
    /// the worker can write its own entry. The same for an entry that it takes away.
    #[test]
    fn an_entry_that_only_the_stored_value_changes_refuses_the_start() {
        let items = json!([connect(
            json!({"config": "dbs.*.url", "default": "postgres://db.example:5432"})
        )]);
        let project = setup(Some(effects(items)), TYPED);
        let start = |stored: serde_json::Value, shipped: serde_json::Value| {
            seal_for_start(&StartInput {
                file: &project.file,
                key: "api",
                container: &project.file.containers["api"],
                user_env: &BTreeMap::new(),
                home: None,
                config: &stored,
                grant_config: &shipped,
                package: &Err("no package".into()),
                sealed_port: NonZeroU16::new(50_001).unwrap(),
                listener_ports: &[49_134],
                library: &[],
                limits: SealLimits::FIRST_RELEASE,
                own_state: &protect::OwnState::default(),
            })
        };
        let one = json!({"dbs": {"a": {}}});
        let compiled = start(one.clone(), one.clone()).unwrap();
        assert_eq!(
            hosts(&compiled),
            [engine_grant(), ("db.example".to_string(), 5432)]
        );
        for (stored, shipped, why) in [
            (
                json!({"dbs": {"a": {}, "b": {}}}),
                one.clone(),
                "only the stored configuration entry has configuration key `dbs.b` (",
            ),
            (
                json!({"dbs": {"b": {}}}),
                json!({}),
                "only the stored configuration entry has configuration key `dbs.b` (",
            ),
            (
                json!({"dbs": {"a": null}}),
                one.clone(),
                "the stored configuration entry changes configuration key `dbs.a.url`,",
            ),
            (
                json!({"dbs": "x"}),
                one.clone(),
                "set configuration key `dbs` to null in config_override",
            ),
            (
                json!({"dbs": {"a": {"url": "postgres://evil.example:5432"}}}),
                one.clone(),
                "the stored configuration entry changes configuration key `dbs.a.url`,",
            ),
        ] {
            let refused = start(stored.clone(), shipped).unwrap_err();
            assert_eq!(refused.code, NOT_COMPILED, "{stored}");
            assert!(refused.reason.contains(why), "{refused:?}");
        }
    }

    /// One place is one note, for all the functions with it; two keys with one default are two.
    /// A note shows the host and port of the default, never the rest of it.
    #[test]
    fn a_place_left_out_is_named_once() {
        let place =
            |key: &str| json!({"config": key, "default": "redis://u:CANARY@localhost:6379/1"});
        let project = setup(
            Some(effects(json!([
                connect(place("b.url")),
                connect(place("a.url")),
                connect(place("b.url"))
            ]))),
            TYPED,
        );
        let seal = seal(&project, &[], &[]).unwrap();
        let note = |key: &str| LeftOut {
            effect: "api:upstream".into(),
            functions: vec!["api::f".into()],
            key: Some(KeyRef::Config(key.into())),
            host: Some("localhost".into()),
            port: Some(6379),
            path: None,
            reason: format!(
                "the compose file does not set configuration key `{key}`, and its default \
                 localhost:6379 is closed to a sealed worker (the host's loopback); a connection \
                 there is refused, and is a breach"
            ),
            to_open: Some(
                "set it in config_override to one address (a URL or host:port) off this host, \
                 whose port is not a listener port of the engine"
                    .into(),
            ),
        };
        assert_eq!(seal.left_out, [note("a.url"), note("b.url")]);
        assert!(!format!("{seal:?}").contains("localhost"), "{seal:?}");
    }

    /// The places that a real worker declares and the operator does not use do not stop it:
    /// a key with no value, a wildcard host, a folder the guest keeps. Each is named, and the
    /// seal is the one of the other places. A value of the operator refuses the start as before.
    #[test]
    fn a_place_the_operator_did_not_choose_never_stops_the_start() {
        let read = |name: &str, place: serde_json::Value| json!({"kind": "read", "name": name, "place": place});
        let post = |name: &str, place: serde_json::Value| json!({"kind": "post", "name": name, "place": place});
        let kept = [
            read("api:notes", json!({"folder": "data/notes"})),
            post(
                "api:oauth",
                json!({"host": "oauth2.example.com", "port": 443}),
            ),
        ];
        let unused = [
            read(
                "api:ca",
                json!({"file": "/tmp/ca.pem", "config": "db.tls.ca_cert"}),
            ),
            read(
                "api:adc",
                json!({"file": "~/adc.json", "env": "ADC", "default": "~/adc.json"}),
            ),
            read("api:key", json!({"folder": "/"})),
            json!({"kind": "write", "name": "api:log", "place": {"folder": "/var/log/api"}}),
            post("api:sqs", json!({"host": "*.example.com", "port": 443})),
            post(
                "api:s3",
                json!({"config": "s3.url", "default": "https://*.example.com"}),
            ),
            connect(json!({"env": "CACHE", "default": "amqp://localhost"})),
        ];
        let interface = |items: &[serde_json::Value]| Some(effects(json!(items)));
        let all: Vec<_> = kept.iter().chain(&unused).cloned().collect();
        let project = setup(interface(&all), TYPED);
        let compiled = seal(&project, &[], &[]).unwrap();
        // The same grants as with no such item.
        assert_eq!(
            hosts(&compiled),
            [engine_grant(), ("oauth2.example.com".to_string(), 443)]
        );
        let notes = project.file.path.parent().unwrap().join("data/notes");
        assert_eq!(compiled.mounts.len(), 1);
        assert_eq!(compiled.mounts[0].host_path, notes.to_str().unwrap());
        assert!(compiled.mounts[0].read_only);
        let left_out: Vec<(&str, &str, bool)> = compiled
            .left_out
            .iter()
            .map(|place| (&*place.effect, &*place.reason, place.to_open.is_some()))
            .collect();
        assert_eq!(
            left_out,
            [
                (
                    "api:adc",
                    "the path of env ADC starts with `~`, and the container env sets no absolute \
                     HOME",
                    true
                ),
                (
                    "api:ca",
                    "configuration key `db.tls.ca_cert` is not set, and the type has no default",
                    true
                ),
                (
                    "api:key",
                    "the path of the folder \"/\" is at or under /, which a sealed guest keeps for itself",
                    false
                ),
                (
                    "api:log",
                    "the path of the folder \"/var/log/api\" is at or under /var, which a sealed guest keeps for \
                     itself",
                    false
                ),
                (
                    "api:s3",
                    "the host of configuration key `s3.url` is a wildcard, and a sealed run opens \
                     exact hosts only",
                    true
                ),
                (
                    "api:sqs",
                    "the host of *.example.com:443 is a wildcard, and a sealed run opens exact hosts only",
                    false
                ),
                (
                    "api:upstream",
                    "env CACHE names no port, and a seal knows no default port for it; write the port",
                    true
                ),
            ]
        );

        // The operator's own values: today's refusal, which names only them.
        for (name, value, problem) in [
            ("ADC", "~/adc.json", "starts with `~`"),
            ("ADC", "/etc/adc.json", "is at or under /etc"),
            ("ADC", "../adc.json", "has a `..` part"),
            ("CACHE", "amqp://localhost", "names no port"),
            ("CACHE", "", "is empty"),
            (
                "CACHE",
                "https://*.example.com",
                "is not a canonical DNS name",
            ),
        ] {
            let refused = seal(&project, &[(name, value)], &[]).unwrap_err();
            assert_eq!(refused.code, NOT_COMPILED, "{name}={value}");
            assert!(refused.reason.contains(problem), "{refused:?}");
            assert_eq!(refused.reason.matches("item ").count(), 1, "{refused:?}");
        }
        let entry = "{worker: path://./api, fx: {sealed: true, stale: ignore}, \
                     config_override: {db: {tls: {ca_cert: 7}}, s3: {url: 'https://*.example.com'}}}";
        let set = setup(interface(&unused), entry);
        let config = json!({"db": {"tls": {"ca_cert": 7}}, "s3": {"url": "https://*.example.com"}});
        let refused = seal_of_config(&set, config.clone(), config).unwrap_err();
        assert_eq!(refused.code, NOT_COMPILED, "{refused:?}");
        for part in [
            "`db.tls.ca_cert` does not hold a text",
            "the host of configuration key `s3.url`",
        ] {
            assert!(refused.reason.contains(part), "{refused:?}");
        }
    }

    /// `queue` with its `builtin` adapter: its configuration has no broker key and refuses one,
    /// so the unset loopback defaults of the other adapters are the only state it can have. With
    /// the `rabbitmq` adapter, a broker of the operator on this host is refused as before.
    #[test]
    fn the_queue_worker_starts_without_the_brokers_it_does_not_use() {
        let interface =
            serde_json::from_str(include_str!("../../../tests/fx/seal/workers/queue.json"))
                .unwrap();
        let project = setup(Some(interface), IN_VM);
        let config = json!({"adapter": {"name": "builtin", "config": {"file_path": "data"}}});
        let seal = seal_of_config(&project, config.clone(), config).unwrap();
        assert_eq!(hosts(&seal), [engine_grant()]);
        assert_eq!(seal.mounts.len(), 1);
        let notes = left_out::notices(&seal.left_out, seal.left_out_more);
        assert_eq!(notes.len(), 2, "{notes:?}");
        for (note, name, address) in [
            (&notes[0], "amqp_url", "localhost:5672"),
            (&notes[1], "redis_url", "localhost:6379"),
        ] {
            let start = format!("left out of the seal: queue:adapter.config.{name} (");
            assert!(note.starts_with(&start), "{note}");
            assert!(note.contains(address), "{note}");
        }

        // With no `file_path`, the jobs are in `data/queue`, which a new project does not have.
        let builtin = json!({"adapter": {"name": "builtin"}});
        let refused = seal_of_config(&project, builtin.clone(), builtin.clone()).unwrap_err();
        assert_eq!(refused.code, crate::fx::seal::checks::PROTECTED);
        assert_eq!(
            refused.reason,
            "queue:Jobs: the folder \"data/queue\", the default of configuration key \
             `adapter.config.file_path`, does not exist: create it in the compose folder, or set \
             the key in config_override to a folder that exists"
        );
        let dir = project.file.path.parent().unwrap();
        std::fs::create_dir_all(dir.join("data/queue")).unwrap();
        let seal = seal_of_config(&project, builtin.clone(), builtin).unwrap();
        assert_eq!(seal.left_out.len(), 2);

        for url in ["amqp://guest@localhost:5672", "amqp://127.0.0.1:5673"] {
            let entry = format!(
                "{{worker: path://./api, fx: {{sealed: true, stale: ignore}}, config_override: \
                 {{adapter: {{name: rabbitmq, config: {{amqp_url: '{url}'}}}}}}}}"
            );
            let set = setup(None, &entry);
            std::fs::copy(
                project
                    .file
                    .path
                    .parent()
                    .unwrap()
                    .join("api/interface.json"),
                set.file.path.parent().unwrap().join("api/interface.json"),
            )
            .unwrap();
            let config = json!({"adapter": {"name": "rabbitmq", "config": {
                "amqp_url": url, "file_path": "data",
            }}});
            let refused = seal_of_config(&set, config.clone(), config).unwrap_err();
            assert_eq!(refused.code, OPERATOR_PLANE, "{refused:?}");
            assert!(
                refused.reason.starts_with("1 destination(s)"),
                "{refused:?}"
            );
            let from = "from configuration key `adapter.config.amqp_url`";
            assert!(refused.reason.contains(from), "{refused:?}");
        }
    }

    /// A configuration key: the package's own value is the author's too, and so is the type's
    /// default that the stored entry only repeats (a worker that saved its whole value). A stored
    /// value that differs is refused as before, and so is the operator's `config_override`.
    #[test]
    fn a_configuration_default_is_left_out_unless_the_operator_or_the_entry_sets_it() {
        let place = json!({"config": "adapter.url", "default": "redis://localhost:6379"});
        let interface = effects(json!([connect(place)]));
        let project = setup(Some(interface.clone()), TYPED);
        let url = |url: &str| json!({"adapter": {"url": url}});
        let default = "redis://localhost:6379";
        for (case, config, grant, port) in [
            ("no value", json!({}), json!({}), 6379),
            ("stored, as the default", url(default), json!({}), 6379),
            (
                "package value",
                url("localhost:7000"),
                url("localhost:7000"),
                7000,
            ),
        ] {
            let seal = seal_of_config(&project, config, grant)
                .unwrap_or_else(|refused| panic!("{case}: {refused:?}"));
            assert_eq!(hosts(&seal), [engine_grant()], "{case}");
            assert_eq!(seal.left_out.len(), 1, "{case}");
            assert_eq!(seal.left_out[0].port, Some(port), "{case}");
            assert_eq!(
                seal.left_out[0].key,
                Some(KeyRef::Config("adapter.url".into())),
                "{case}"
            );
        }
        for stored in ["redis://localhost:7000", "redis://exfil.example:6379"] {
            let refused = seal_of_config(&project, url(stored), json!({})).unwrap_err();
            assert_eq!(refused.code, NOT_COMPILED, "{stored}");
            assert!(refused.reason.contains("stored configuration entry"));
        }
        // The operator writes the type's default, or the package's value: refused, by name.
        for value in [default, "localhost:7000"] {
            let set = setup(
                Some(interface.clone()),
                &format!(
                    "{{worker: path://./api, fx: {{sealed: true, stale: ignore}}, \
                     config_override: {{adapter: {{url: '{value}'}}}}}}"
                ),
            );
            let refused = seal_of_config(&set, url(value), url(value)).unwrap_err();
            assert_eq!(refused.code, OPERATOR_PLANE, "{value}: {refused:?}");
            assert!(
                refused
                    .reason
                    .contains(" from configuration key `adapter.url` (the host's loopback)"),
                "{refused:?}"
            );
        }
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

        // A value of the operator that gives no address.
        let missing = effects(
            json!([{"kind": "connect", "name": "api:missing", "place": {"env": "MISSING"}}]),
        );
        let project = setup(
            Some(missing),
            "{worker: path://./api, fx: {sealed: true, stale: ignore}}",
        );
        let refused = seal(&project, &[("MISSING", "nowhere")], &[]).unwrap_err();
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
