// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The end to end of trust in iii fx: the source of a worker gives its
//! ceiling, and the engine counts the lower of the grade of `interface.json`
//! and that ceiling.
//!
//! The worker is `crates/iii-compose/tests/fx/trust-e2e/orders`: `worker`, a
//! host program that runs `worker.mjs` with the Node SDK of this tree, and its
//! `interface.json`, with the grades `confirmed` (`orders::create`),
//! `declared` (`orders::status`) and `unknown` (`orders::env`, which returns
//! the `III_FX` and `III_INTERFACE` that the worker got). Each run:
//!
//! 1. an engine and a compose daemon of this build, and a stub registry on
//!    HTTPS with a CA of the run (`SSL_CERT_FILE`). Its `/resolve` answers the
//!    package `orders` 1.0.0, a host binary with the three files, by `acme`;
//! 2. `package://127.0.0.1:<port>/orders` in a file that trusts `acme`
//!    (`fx.trust.authors`): the lock records no author, as the stub is not the
//!    default registry, so the trust list lifts nothing. The worker gets
//!    `III_FX={"ceiling":"self-declared"}` and the `interface.json` of its
//!    package; `engine::workers::info` shows that ceiling, and
//!    `engine::functions::info` the grade `self-declared` (`unknown` stays
//!    `unknown`), with `effects` as the file has them;
//! 3. the same files as `path://`: the ceiling `confirmed`, and the grades of
//!    the file.
//!
//! A trusted author of the default registry is a unit test of
//! `iii_compose::fx::trust`: a test cannot stand in for that registry.
//!
//! It is in the `fx_generate_e2e` binary: CI runs that binary with Node, pnpm
//! and the `pnpm install` of this repository (job `fx-generate-e2e-linux`). It
//! says SKIP and passes when `node`, `pnpm`, `openssl` or that install is not
//! there, but fails when `III_FX_E2E_REQUIRED=1` (CI). `III_FX_E2E_KEEP=1`
//! keeps the folder of the run.
//!
//! `cargo test -p iii --test fx_generate_e2e fx_trust_e2e -- --nocapture`

use std::ffi::OsString;
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;

use serde_json::{Value, json};
use sha2::Digest;
use tokio_rustls::rustls;
use tokio_rustls::rustls::pki_types::pem::PemObject;
use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer};
use wiremock::{Mock, MockServer, ResponseTemplate, matchers};

use super::{
    CALL, KEEP_ENV, Process, REQUIRED_ENV, UP, build_sdk, collect_ids, copy_tree, free_port, iii,
    json_of, repository, run, tool_runs, wait_for,
};

const PACKAGE: &str = "orders";
const VERSION: &str = "1.0.0";
/// The author that `/resolve` names, and that the compose file trusts.
const AUTHOR: &str = "acme";
/// The files of the worker, and of the archive of its package.
const FILES: [&str; 3] = ["worker", "worker.mjs", "interface.json"];
/// Each function and its grade in `interface.json`.
const FILE_GRADES: [(&str, &str); 3] = [
    ("orders::create", "confirmed"),
    ("orders::status", "declared"),
    ("orders::env", "unknown"),
];
/// The grade that counts under the ceiling `self-declared`.
const CAPPED_GRADES: [(&str, &str); 3] = [
    ("orders::create", "self-declared"),
    ("orders::status", "self-declared"),
    ("orders::env", "unknown"),
];

/// What the steps need and do not have.
fn needs() -> Result<(), String> {
    if !tool_runs("node") {
        return Err("`node` is not in PATH".into());
    }
    if !tool_runs("pnpm") {
        return Err("`pnpm` is not in PATH".into());
    }
    if !openssl_runs() {
        return Err("`openssl` is not in PATH".into());
    }
    if !repository()
        .join("sdk/packages/node/iii/node_modules")
        .is_dir()
    {
        return Err("the Node SDK has no node_modules: run `pnpm install` at the root".into());
    }
    Ok(())
}

/// Whether `openssl` runs: [`Tls::new`] makes the CA of the run with it.
pub(super) fn openssl_runs() -> bool {
    Command::new("openssl")
        .arg("version")
        .stdin(Stdio::null())
        .output()
        .is_ok_and(|output| output.status.success())
}

fn fixture() -> PathBuf {
    repository().join("crates/iii-compose/tests/fx/trust-e2e/orders")
}

/// A CA of the run, and a server certificate for 127.0.0.1 that it signs.
pub(super) struct Tls {
    /// The CA: the one file of `SSL_CERT_FILE`.
    pub(super) ca: PathBuf,
    cert: PathBuf,
    key: PathBuf,
}

impl Tls {
    pub(super) fn new(dir: &Path) -> Tls {
        std::fs::create_dir_all(dir).expect("tls folder");
        std::fs::write(
            dir.join("tls.cnf"),
            "[req]\ndistinguished_name = dn\nprompt = no\n\
             [dn]\nCN = iii fx trust e2e\n\
             [ca]\nbasicConstraints = critical, CA:TRUE\nkeyUsage = critical, keyCertSign\n\
             subjectKeyIdentifier = hash\n\
             [leaf]\nbasicConstraints = critical, CA:FALSE\n\
             keyUsage = critical, digitalSignature\nextendedKeyUsage = serverAuth\n\
             subjectAltName = IP:127.0.0.1\nauthorityKeyIdentifier = keyid\n",
        )
        .expect("tls.cnf");
        let openssl = |args: &str, what: &str| {
            run(
                Command::new("openssl")
                    .args(args.split_whitespace())
                    .current_dir(dir),
                &format!("openssl: {what}"),
            );
        };
        const KEY: &str = "-newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes";
        openssl(
            &format!(
                "req -x509 -config tls.cnf -extensions ca {KEY} -days 2 -keyout ca.key -out ca.pem"
            ),
            "the CA",
        );
        openssl(
            &format!(
                "req -new -config tls.cnf -subj /CN=127.0.0.1 {KEY} -keyout server.key -out server.csr"
            ),
            "the request of the server",
        );
        openssl(
            "x509 -req -in server.csr -CA ca.pem -CAkey ca.key -set_serial 2 -days 2 \
             -extfile tls.cnf -extensions leaf -out server.pem",
            "the certificate of the server",
        );
        Tls {
            ca: dir.join("ca.pem"),
            cert: dir.join("server.pem"),
            key: dir.join("server.key"),
        }
    }

    fn acceptor(&self) -> tokio_rustls::TlsAcceptor {
        let certs = CertificateDer::pem_file_iter(&self.cert)
            .expect("server.pem")
            .collect::<Result<Vec<_>, _>>()
            .expect("server.pem");
        let key = PrivateKeyDer::from_pem_file(&self.key).expect("server.key");
        let config = rustls::ServerConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .expect("TLS versions")
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .expect("the server certificate");
        tokio_rustls::TlsAcceptor::from(Arc::new(config))
    }
}

/// The package archive: the files of the worker, `worker` executable.
fn archive(worker: &Path) -> Vec<u8> {
    let gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    let mut builder = tar::Builder::new(gzip);
    for name in FILES {
        let body = std::fs::read(worker.join(name)).expect("a file of the worker");
        let mut header = tar::Header::new_gnu();
        header.set_size(body.len() as u64);
        header.set_mode(if name == "worker" { 0o755 } else { 0o644 });
        header.set_cksum();
        builder
            .append_data(&mut header, name, body.as_slice())
            .expect("the archive");
    }
    builder
        .into_inner()
        .expect("the archive")
        .finish()
        .expect("the archive")
}

/// A stub registry: wiremock behind a TLS front on 127.0.0.1. Compose
/// reaches a registry only on HTTPS.
pub(super) struct Registry {
    pub(super) mock: MockServer,
    pub(super) url: String,
    /// Last: the front and the mock run on it.
    pub(super) runtime: tokio::runtime::Runtime,
}

impl Registry {
    /// The stub with no mock yet.
    pub(super) fn serve(tls: &Tls) -> Registry {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("a runtime");
        let listener = runtime
            .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
            .expect("bind");
        let url = format!(
            "https://127.0.0.1:{}",
            listener.local_addr().expect("addr").port()
        );
        let mock = runtime.block_on(MockServer::start());
        let acceptor = tls.acceptor();
        let backend = *mock.address();
        runtime.spawn(async move {
            while let Ok((tcp, _)) = listener.accept().await {
                let acceptor = acceptor.clone();
                tokio::spawn(async move {
                    let Ok(mut front) = acceptor.accept(tcp).await else {
                        return;
                    };
                    let Ok(mut back) = tokio::net::TcpStream::connect(backend).await else {
                        return;
                    };
                    let _ = tokio::io::copy_bidirectional(&mut front, &mut back).await;
                });
            }
        });
        Registry { mock, url, runtime }
    }

    /// The stub of this test: its `/resolve` answers the package `orders`
    /// 1.0.0 by `acme`, and the archive downloads.
    fn start(tls: &Tls, archive: Vec<u8>) -> Registry {
        let registry = Registry::serve(tls);
        let download = format!("/{PACKAGE}-{VERSION}.tar.gz");
        let artifact = json!({
            "sha256": hex::encode(sha2::Sha256::digest(&archive)),
            "url": format!("{}{download}", registry.url),
        });
        let binaries: serde_json::Map<String, Value> = iii_compose::registry::host_targets()
            .iter()
            .map(|target| (target.to_string(), artifact.clone()))
            .collect();
        let answer = json!({
            "graph": [{
                "name": PACKAGE,
                "version": VERSION,
                "type": "binary",
                "binaries": binaries,
                "author": { "handle": AUTHOR, "verified": true },
            }],
            "edges": [],
        });
        registry.runtime.block_on(async {
            Mock::given(matchers::method("POST"))
                .and(matchers::path("/resolve"))
                .and(matchers::body_partial_json(json!({ "worker": PACKAGE })))
                .respond_with(ResponseTemplate::new(200).set_body_json(answer))
                .mount(&registry.mock)
                .await;
            Mock::given(matchers::method("GET"))
                .and(matchers::path(download))
                .respond_with(ResponseTemplate::new(200).set_body_bytes(archive))
                .mount(&registry.mock)
                .await;
        });
        registry
    }

    /// The `/resolve` requests that the stub got.
    fn resolves(&self) -> usize {
        self.runtime
            .block_on(self.mock.received_requests())
            .unwrap_or_default()
            .iter()
            .filter(|request| request.url.path() == "/resolve")
            .count()
    }
}

/// One run: the engine, the compose daemon, the stub registry and a folder
/// for each compose file. The fields drop in order: the daemon stops its
/// workers, then the engine stops, then the folder goes.
struct Trust {
    _daemon: Process,
    _engine: Process,
    registry: Registry,
    url: String,
    root: PathBuf,
    logs: PathBuf,
    env: Vec<(&'static str, OsString)>,
    _folder: Option<tempfile::TempDir>,
}

impl Trust {
    /// Step 1.
    fn new() -> Trust {
        let folder = tempfile::Builder::new()
            .prefix("fx-trust-e2e-")
            .tempdir_in(env!("CARGO_TARGET_TMPDIR"))
            .expect("a folder");
        let root = folder.path().canonicalize().expect("the run folder");
        let folder = if std::env::var_os(KEEP_ENV).is_some_and(|value| value == "1") {
            eprintln!("the run stays in {}", root.display());
            drop(folder.keep());
            None
        } else {
            Some(folder)
        };

        // `worker.mjs` imports `iii-sdk`: the package cache and the project
        // folders are below `<root>`, so Node finds the SDK of this tree here.
        build_sdk();
        std::fs::create_dir_all(root.join("node_modules")).expect("node_modules");
        std::os::unix::fs::symlink(
            repository().join("sdk/packages/node/iii"),
            root.join("node_modules/iii-sdk"),
        )
        .expect("the link to the SDK");

        let tls = Tls::new(&root.join("tls"));
        let registry = Registry::start(&tls, archive(&fixture()));
        eprintln!(
            "step 1: the stub registry on {}, CA {}",
            registry.url,
            tls.ca.display()
        );

        let node = run(
            Command::new("node").args(["-p", "process.execPath"]),
            "node",
        );
        let node = PathBuf::from(String::from_utf8_lossy(&node.stdout).trim());
        let path = std::env::join_paths(node.parent().map(Path::to_path_buf).into_iter().chain(
            std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()),
        ))
        .expect("PATH");
        let home = root.join("home");
        std::fs::create_dir_all(&home).expect("home");
        let env: Vec<(&'static str, OsString)> = vec![
            ("HOME", home.into_os_string()),
            ("PATH", path),
            // The package cache, below `<root>`.
            (
                "III_COMPOSE_STATE_DIR",
                root.join("compose-state").into_os_string(),
            ),
            // The one CA that the HTTPS client of compose trusts.
            ("SSL_CERT_FILE", tls.ca.clone().into_os_string()),
            ("III_TELEMETRY_ENABLED", "false".into()),
            ("NO_COLOR", "1".into()),
        ];

        let logs = root.join("logs");
        let engine_dir = root.join("engine");
        std::fs::create_dir_all(&logs).expect("logs");
        std::fs::create_dir_all(&engine_dir).expect("engine folder");
        let port = free_port();
        let url = format!("ws://127.0.0.1:{port}");
        std::fs::write(
            engine_dir.join("config.yaml"),
            format!(
                "workers:\n  - name: iii-worker-manager\n    config:\n      host: 127.0.0.1\n      port: {port}\n"
            ),
        )
        .expect("engine config");
        let engine_log = logs.join("engine.log");
        let engine = Process::start(
            iii(&env).args(["-c", "config.yaml", "--no-update-check"]),
            &engine_dir,
            &engine_log,
        );
        wait_for("the engine", &engine_log, UP, || {
            TcpStream::connect(("127.0.0.1", port)).is_ok()
        });
        let daemon_log = logs.join("daemon.log");
        let daemon = Process::start(
            iii(&env).args(["compose", "--engine", &url]),
            &root,
            &daemon_log,
        );
        let trust = Trust {
            _daemon: daemon,
            _engine: engine,
            registry,
            url,
            root,
            logs,
            env,
            _folder: folder,
        };
        wait_for("compose::up", &daemon_log, UP, || {
            trust
                .ids()
                .is_some_and(|ids| ids.contains(&"compose::up".to_string()))
        });
        trust
    }

    /// `iii call` of `function` with `input`.
    fn call(&self, function: &str, input: &Value) -> Result<Value, String> {
        let mut command = iii(&self.env);
        command
            .args(["call", function, "--engine", &self.url])
            .args(["--timeout-ms", &CALL.as_millis().to_string()])
            .args(["--json", &input.to_string()])
            .current_dir(&self.root)
            .stdin(Stdio::null());
        if function.starts_with("compose::") {
            command.arg("--no-follow");
        }
        let output = command
            .output()
            .map_err(|error| format!("iii call {function}: {error}"))?;
        if !output.status.success() {
            return Err(format!(
                "iii call {function} {input} ({}):\n{}{}",
                output.status,
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            ));
        }
        Ok(json_of(&output, function))
    }

    fn must(&self, function: &str, input: &Value) -> Value {
        self.call(function, input)
            .unwrap_or_else(|error| panic!("{error}"))
    }

    /// The function ids of the engine, or `None` when the list call fails.
    fn ids(&self) -> Option<Vec<String>> {
        let list = self.call("engine::functions::list", &json!({})).ok()?;
        let mut ids = Vec::new();
        collect_ids(&list, &mut ids);
        Some(ids)
    }

    /// A folder of the run with `worker-compose.yaml` (`compose`).
    fn project(&self, name: &str, compose: &str) -> PathBuf {
        let dir = self.root.join(name);
        std::fs::create_dir_all(&dir).expect("a project folder");
        let file = dir.join("worker-compose.yaml");
        std::fs::write(&file, compose).expect("worker-compose.yaml");
        file
    }

    /// `compose::up` of `file`, then a wait for the functions of the worker.
    fn up(&self, file: &Path) {
        let answer = self.must("compose::up", &json!({ "file": file }));
        eprintln!("compose::up {}: {answer}", file.display());
        wait_for(
            "the functions of orders",
            &self.logs.join("daemon.log"),
            UP,
            || {
                self.ids().is_some_and(|ids| {
                    FILE_GRADES
                        .iter()
                        .all(|(id, _)| ids.contains(&id.to_string()))
                })
            },
        );
    }

    /// `compose::down` of `file`, then a wait for the end of its functions.
    fn down(&self, file: &Path) {
        self.must("compose::down", &json!({ "file": file }));
        wait_for(
            "the end of orders",
            &self.logs.join("daemon.log"),
            UP,
            || {
                // A failed list proves nothing: wait for a list without them.
                self.ids().is_some_and(|ids| {
                    !FILE_GRADES
                        .iter()
                        .any(|(id, _)| ids.contains(&id.to_string()))
                })
            },
        );
    }

    /// What the engine and the worker show of the worker that hosts
    /// `orders::create`.
    fn read(&self, step: &str) -> Seen {
        let list = self.must("engine::functions::list", &json!({}));
        let row = list["functions"]
            .as_array()
            .and_then(|rows| {
                rows.iter()
                    .find(|row| row["function_id"] == "orders::create")
            })
            .cloned()
            .unwrap_or_else(|| panic!("orders::create in engine::functions::list: {list}"));
        let worker = self.must(
            "engine::workers::info",
            &json!({ "name": row["worker_name"], "namespace": row["namespace"] }),
        );
        eprintln!("{step}: engine::workers::info: {worker}");
        let ids: Vec<&str> = FILE_GRADES.iter().map(|(id, _)| *id).collect();
        let info = self.must(
            "engine::functions::info",
            &json!({ "function_ids": ids, "namespace": row["namespace"] }),
        );
        let functions = ids
            .iter()
            .map(|id| {
                let detail = info["functions"]
                    .as_array()
                    .and_then(|details| details.iter().find(|detail| detail["function_id"] == *id))
                    .cloned()
                    .unwrap_or_else(|| panic!("{id} in engine::functions::info: {info}"));
                eprintln!(
                    "{step}: {id}: effects.grade {}, grade {}",
                    detail["effects"]["grade"], detail["grade"]
                );
                (id.to_string(), detail)
            })
            .collect();
        let env = self.must("orders::env", &json!({}));
        eprintln!("{step}: orders::env: {env}");
        let fx = env["fx"]
            .as_str()
            .map(|text| serde_json::from_str(text).expect("III_FX is JSON"))
            .unwrap_or(Value::Null);
        Seen {
            worker,
            functions,
            fx,
            interface: env["interface"].as_str().map(PathBuf::from),
        }
    }
}

/// What step 2 or 3 reads.
struct Seen {
    /// `engine::workers::info` of the worker.
    worker: Value,
    /// `engine::functions::info` of each function of the file.
    functions: Vec<(String, Value)>,
    /// `III_FX` of the worker, read as JSON.
    fx: Value,
    /// `III_INTERFACE` of the worker.
    interface: Option<PathBuf>,
}

impl Seen {
    /// The worker's ceiling in `engine::workers::info`.
    fn ceiling(&self) -> &Value {
        let worker = self.worker.get("worker").unwrap_or(&self.worker);
        &worker["fx"]["ceiling"]
    }

    /// (id, grade of `effects`, grade that counts) of each function.
    fn grades(&self) -> Vec<(String, Value, Value)> {
        self.functions
            .iter()
            .map(|(id, detail)| {
                (
                    id.clone(),
                    detail["effects"]["grade"].clone(),
                    detail["grade"].clone(),
                )
            })
            .collect()
    }
}

fn expected(counts: &[(&str, &str)]) -> Vec<(String, Value, Value)> {
    FILE_GRADES
        .iter()
        .zip(counts)
        .map(|((id, file), (_, counts))| (id.to_string(), json!(file), json!(counts)))
        .collect()
}

#[test]
fn the_source_of_a_worker_sets_the_ceiling_of_its_grades() {
    match needs() {
        Ok(()) => {}
        Err(why) if std::env::var_os(REQUIRED_ENV).is_some_and(|value| value == "1") => {
            panic!("{REQUIRED_ENV}=1, but {why}")
        }
        Err(why) => {
            eprintln!("SKIP the_source_of_a_worker_sets_the_ceiling_of_its_grades: {why}");
            return;
        }
    }
    let trust = Trust::new();

    // Step 2: the package of the stub registry, by an author that the file trusts.
    let address = trust.registry.url.trim_start_matches("https://");
    let file = trust.project(
        "from-registry",
        &format!(
            "# The stub registry is not the default registry: its author counts for nothing.\n\
             fx:\n  trust:\n    authors: [{AUTHOR}]\n\
             stop_timeout: 10s\nstartup_timeout: 60s\n\
             containers:\n  orders:\n    worker: package://{address}/{PACKAGE}\n    version: {VERSION}\n"
        ),
    );
    trust.up(&file);
    assert!(
        trust.registry.resolves() >= 1,
        "compose did not ask /resolve"
    );
    let lock_path = file.with_file_name("worker-compose.lock");
    let lock: Value = serde_yaml::from_str(
        &std::fs::read_to_string(&lock_path)
            .unwrap_or_else(|error| panic!("{}: {error}", lock_path.display())),
    )
    .expect("the lock is YAML");
    eprintln!("step 2: worker-compose.lock: {lock}");
    let resolved = &lock["containers"]["orders"]["resolved"];
    assert_eq!(resolved["registry"], json!(trust.registry.url), "{lock}");
    assert_eq!(resolved["type"], "binary", "{lock}");
    assert!(
        resolved.get("author").is_none(),
        "the lock records an author of a registry that is not the default one: {lock}"
    );

    let seen = trust.read("step 2");
    assert_eq!(seen.fx, json!({ "ceiling": "self-declared" }), "III_FX");
    assert_eq!(
        seen.interface,
        Some(file.with_file_name(".iii/workers/orders/interface.json")),
        "III_INTERFACE: the file of the package"
    );
    assert_eq!(seen.ceiling(), "self-declared", "{}", seen.worker);
    assert_eq!(seen.grades(), expected(&CAPPED_GRADES));
    for (id, detail) in &seen.functions {
        assert!(detail.get("error").is_none(), "{id}: {detail}");
    }
    trust.down(&file);

    // Step 3: the same files as a `path://` worker.
    let dir = trust.root.join("from-path");
    copy_tree(&fixture(), &dir.join("orders"));
    let file = trust.project(
        "from-path",
        "stop_timeout: 10s\nstartup_timeout: 60s\n\
         containers:\n  orders:\n    worker: path://./orders\n    scripts:\n      run: ./worker\n",
    );
    trust.up(&file);
    let seen = trust.read("step 3");
    assert_eq!(seen.fx, json!({ "ceiling": "confirmed" }), "III_FX");
    assert_eq!(
        seen.interface,
        Some(dir.join("orders/interface.json")),
        "III_INTERFACE: the file of the folder"
    );
    assert_eq!(seen.ceiling(), "confirmed", "{}", seen.worker);
    assert_eq!(seen.grades(), expected(&FILE_GRADES));
    trust.down(&file);
}
