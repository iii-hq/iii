// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The end to end of a test version: a project pins a test version of `state`
//! and generates the library with its effects.
//!
//! A test version, `X.Y.Z-fx.N`, is a prerelease of a `feat/effects` commit on
//! the channel `test`: no tag moves, and the registry never promotes it. The
//! resolver of the registry gives a range or a tag only the promoted versions;
//! an exact pin reaches any version. The package of a worker has
//! `interface.json` beside its program. Each run:
//!
//! 1. an engine and a compose daemon of this build, and a stub registry on
//!    HTTPS with a CA of the run, as in `fx_trust_e2e`. Its `/resolve` selects
//!    a version as the registry does. It has two versions of `state`:
//!    `0.23.5`, promoted, with the tag `latest`, whose archive has the program
//!    only; and the test version `0.23.6-fx.1`, whose archive has the program
//!    and, beside it, the `interface.json` of `crates/iii-compose/tests/fx/state`;
//! 2. `iii compose build` of a file that pins `0.23.6-fx.1`: compose asks for
//!    that version, the lock has it, and `.iii/workers/state/` has the program
//!    and `interface.json` with the bytes of the package;
//! 3. `iii call fx::generate target=javascript worker=state`: `state.js` and
//!    `state.d.ts` have the bytes of `crates/iii-compose/tests/fx/generate/javascript`
//!    (the comment of each function has its effects and grade), and their header
//!    names `.iii/workers/state/interface.json` with its SHA-256;
//! 4. `iii compose build` of a file with the range `^0.23`, with `*`, and with
//!    the tag `latest`: each gets `0.23.5`, with no `interface.json`, and
//!    `fx::generate` has no interface to read;
//! 5. `iii compose build` of a file with `^0.23.6-fx.0`, a range that has the
//!    test version by semver: no promoted version is in it, and the build
//!    fails with the registry's `version_not_found`.
//!
//! No worker starts. It says SKIP and passes when `openssl` is not there, but
//! fails when `III_FX_E2E_REQUIRED=1` (CI). `III_FX_E2E_KEEP=1` keeps the
//! folder of the run.
//!
//! `cargo test -p iii --test fx_generate_e2e fx_test_version_e2e -- --nocapture`

use std::ffi::OsString;
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use serde_json::{Value, json};
use sha2::Digest;
use wiremock::{Mock, ResponseTemplate, matchers};

use super::fx_trust_e2e::{Registry, Tls, openssl_runs};
use super::{
    CALL, KEEP_ENV, LIBRARY, Process, REQUIRED_ENV, UP, collect_ids, free_port, iii, json_of,
    repository, wait_for,
};

const PACKAGE: &str = "state";
/// The promoted version.
const STABLE: &str = "0.23.5";
/// The test version: newer than [`STABLE`], and never promoted.
const TEST: &str = "0.23.6-fx.1";
/// The program of each archive. Nothing starts it.
const PROGRAM: &str = "#!/bin/sh\necho 'a stub of state: no test starts it' >&2\nexit 1\n";
/// What a compose file asks for, other than the exact pin: two ranges and a
/// tag. Not one gets the test version. A package needs a `version`.
const NOT_PINNED: [&str; 3] = ["^0.23", "*", "latest"];
/// A range with a prerelease: by semver, the test version is in it. But a
/// range gets only promoted versions, and no promoted version is in it.
const PRERELEASE_RANGE: &str = "^0.23.6-fx.0";
/// The files of the library of `state` that have the bytes of the golden library.
const GOLDEN: [&str; 2] = ["state.js", "state.d.ts"];

/// The `interface.json` of the test version: the golden file of `state`.
fn interface() -> Vec<u8> {
    std::fs::read(repository().join("crates/iii-compose/tests/fx/state/interface.json"))
        .expect("the interface.json of state")
}

/// A package archive: each file at its top, `state` executable.
fn archive(files: &[(&str, &[u8])]) -> Vec<u8> {
    let gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    let mut builder = tar::Builder::new(gzip);
    for (name, body) in files {
        let mut header = tar::Header::new_gnu();
        header.set_size(body.len() as u64);
        header.set_mode(if *name == PACKAGE { 0o755 } else { 0o644 });
        header.set_cksum();
        builder
            .append_data(&mut header, name, *body)
            .expect("the archive");
    }
    builder
        .into_inner()
        .expect("the archive")
        .finish()
        .expect("the archive")
}

/// A version of `state` in the stub registry.
struct Release {
    version: semver::Version,
    /// The version reached `latest`. A test version never does.
    promoted: bool,
    tags: &'static [&'static str],
    archive: Vec<u8>,
}

impl Release {
    fn download(&self) -> String {
        format!("/{PACKAGE}-{}.tar.gz", self.version)
    }
}

/// `/resolve` of the stub, with the selection of the registry
/// (`resolver.service.ts`): an exact version reaches any version; a tag, the
/// version that has it; a range, the newest promoted version in it.
struct Resolver {
    url: String,
    releases: Vec<Release>,
}

impl Resolver {
    fn select(&self, selector: &str) -> Option<&Release> {
        if let Ok(exact) = semver::Version::parse(selector) {
            return self
                .releases
                .iter()
                .find(|release| release.version == exact);
        }
        match semver::VersionReq::parse(selector) {
            Ok(range) => self
                .releases
                .iter()
                .filter(|release| release.promoted && range.matches(&release.version))
                .max_by(|a, b| a.version.cmp(&b.version)),
            Err(_) => self
                .releases
                .iter()
                .find(|release| release.tags.contains(&selector)),
        }
    }
}

impl wiremock::Respond for Resolver {
    fn respond(&self, request: &wiremock::Request) -> ResponseTemplate {
        let body: Value = serde_json::from_slice(&request.body).unwrap_or_default();
        let selector = body["version"]
            .as_str()
            .map(str::trim)
            .filter(|selector| !selector.is_empty())
            .unwrap_or("latest");
        let Some(release) = self.select(selector) else {
            let mut available: Vec<&semver::Version> = self
                .releases
                .iter()
                .map(|release| &release.version)
                .collect();
            available.sort_by(|a, b| b.cmp(a));
            let available: Vec<String> = available.iter().map(ToString::to_string).collect();
            return ResponseTemplate::new(422).set_body_json(json!({
                "error": {
                    "code": "version_not_found",
                    "scope": "worker",
                    "message": format!("No version of '{PACKAGE}' satisfies {selector}."),
                    "worker": PACKAGE,
                    "dependency_path": PACKAGE,
                    "requested": [selector],
                    "available": available,
                    "fix": format!(
                        "Publish '{PACKAGE}' with a compatible version or request one of: {}.",
                        available.join(", ")
                    ),
                },
            }));
        };
        let artifact = json!({
            "sha256": hex::encode(sha2::Sha256::digest(&release.archive)),
            "url": format!("{}{}", self.url, release.download()),
        });
        let binaries: serde_json::Map<String, Value> = iii_compose::registry::host_targets()
            .iter()
            .map(|target| (target.to_string(), artifact.clone()))
            .collect();
        let version = release.version.to_string();
        ResponseTemplate::new(200).set_body_json(json!({
            "root": { "name": PACKAGE, "version": version },
            "target": body["target"],
            "graph": [{
                "name": PACKAGE,
                "type": "binary",
                "version": version,
                "repo": "https://github.com/iii-hq/workers",
                "config": null,
                "binaries": binaries,
                "dependencies": {},
                "visibility": "public",
            }],
            "edges": [],
        }))
    }
}

/// The stub registry with the two versions of `state`.
fn registry(tls: &Tls) -> Registry {
    let registry = Registry::serve(tls);
    let releases = vec![
        Release {
            version: STABLE.parse().expect("a version"),
            promoted: true,
            tags: &["latest"],
            archive: archive(&[(PACKAGE, PROGRAM.as_bytes())]),
        },
        Release {
            version: TEST.parse().expect("a version"),
            promoted: false,
            tags: &[],
            archive: archive(&[
                (PACKAGE, PROGRAM.as_bytes()),
                ("interface.json", &interface()),
            ]),
        },
    ];
    registry.runtime.block_on(async {
        for release in &releases {
            Mock::given(matchers::method("GET"))
                .and(matchers::path(release.download()))
                .respond_with(ResponseTemplate::new(200).set_body_bytes(release.archive.clone()))
                .mount(&registry.mock)
                .await;
        }
        Mock::given(matchers::method("POST"))
            .and(matchers::path("/resolve"))
            .and(matchers::body_partial_json(json!({ "worker": PACKAGE })))
            .respond_with(Resolver {
                url: registry.url.clone(),
                releases,
            })
            .mount(&registry.mock)
            .await;
    });
    registry
}

/// One run: the engine, the compose daemon, the stub registry and a folder
/// for each compose file. The fields drop in order: the daemon stops, then
/// the engine stops, then the folder goes.
struct TestVersion {
    _daemon: Process,
    _engine: Process,
    registry: Registry,
    url: String,
    root: PathBuf,
    env: Vec<(&'static str, OsString)>,
    _folder: Option<tempfile::TempDir>,
}

impl TestVersion {
    /// Step 1.
    fn new() -> TestVersion {
        let folder = tempfile::Builder::new()
            .prefix("fx-test-version-e2e-")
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

        let tls = Tls::new(&root.join("tls"));
        let registry = registry(&tls);
        eprintln!(
            "step 1: the stub registry on {}: {PACKAGE} {STABLE} (promoted, latest), \
             {PACKAGE} {TEST} (a test version)",
            registry.url
        );

        let home = root.join("home");
        std::fs::create_dir_all(&home).expect("home");
        let env: Vec<(&'static str, OsString)> = vec![
            ("HOME", home.into_os_string()),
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
        let run = TestVersion {
            _daemon: daemon,
            _engine: engine,
            registry,
            url,
            root,
            env,
            _folder: folder,
        };
        wait_for("fx::generate", &daemon_log, UP, || {
            run.ids()
                .is_some_and(|ids| ids.contains(&"fx::generate".to_string()))
        });
        run
    }

    /// `iii call` of `function` with `input`.
    fn call(&self, function: &str, input: &Value) -> Result<Value, String> {
        let output = iii(&self.env)
            .args(["call", function, "--engine", &self.url])
            .args(["--timeout-ms", &CALL.as_millis().to_string()])
            .args(["--json", &input.to_string()])
            .current_dir(&self.root)
            .stdin(Stdio::null())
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

    /// The function ids of the engine, or `None` when the list call fails.
    fn ids(&self) -> Option<Vec<String>> {
        let list = self.call("engine::functions::list", &json!({})).ok()?;
        let mut ids = Vec::new();
        collect_ids(&list, &mut ids);
        Some(ids)
    }

    /// A folder of the run with a `worker-compose.yaml` of `state` from the
    /// stub registry, at `version`.
    fn project(&self, name: &str, version: &str) -> PathBuf {
        let dir = self.root.join(name);
        std::fs::create_dir_all(&dir).expect("a project folder");
        let address = self.registry.url.trim_start_matches("https://");
        let file = dir.join("worker-compose.yaml");
        std::fs::write(
            &file,
            format!(
                "containers:\n  {PACKAGE}:\n    worker: package://{address}/{PACKAGE}\n    version: \"{version}\"\n"
            ),
        )
        .expect("worker-compose.yaml");
        file
    }

    /// The `version` of each `/resolve` request that the stub got.
    fn selectors(&self) -> Vec<String> {
        self.registry
            .runtime
            .block_on(self.registry.mock.received_requests())
            .unwrap_or_default()
            .iter()
            .filter(|request| request.url.path() == "/resolve")
            .map(|request| {
                let body: Value = serde_json::from_slice(&request.body).unwrap_or_default();
                body["version"].as_str().unwrap_or_default().to_string()
            })
            .collect()
    }

    /// `iii compose build -f <file>`, from the folder of the file, after a
    /// check that compose asked the stub for `selector` and for no other
    /// version. Returns its exit status and its output.
    fn compose_build(&self, step: &str, file: &Path, selector: &str) -> (bool, String) {
        let before = self.selectors().len();
        let output = iii(&self.env)
            .args(["compose", "build", "-f"])
            .arg(file)
            .current_dir(file.parent().expect("the project folder"))
            .stdin(Stdio::null())
            .output()
            .expect("iii compose build");
        let said = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stderr),
            String::from_utf8_lossy(&output.stdout)
        );
        for line in said.lines().filter(|line| !line.trim().is_empty()) {
            eprintln!("{step}: compose build: {line}");
        }
        let asked = self.selectors().split_off(before);
        assert!(!asked.is_empty(), "{step}: compose did not ask /resolve");
        assert!(
            asked.iter().all(|asked| asked == selector),
            "{step}: compose asked for {asked:?}, not {selector:?}"
        );
        (output.status.success(), said)
    }

    /// [`Self::compose_build`], which must pass. Returns the version of
    /// `state` in the lock.
    fn build(&self, step: &str, file: &Path, selector: &str) -> String {
        let (passed, said) = self.compose_build(step, file, selector);
        assert!(passed, "{step}: iii compose build failed:\n{said}");
        let lock_path = file.with_file_name("worker-compose.lock");
        let lock: Value = serde_yaml::from_str(
            &std::fs::read_to_string(&lock_path)
                .unwrap_or_else(|error| panic!("{}: {error}", lock_path.display())),
        )
        .expect("the lock is YAML");
        let resolved = &lock["containers"][PACKAGE]["resolved"];
        assert_eq!(resolved["registry"], json!(self.registry.url), "{lock}");
        let version = resolved["version"]
            .as_str()
            .unwrap_or_else(|| panic!("{step}: no version in the lock: {lock}"))
            .to_string();
        eprintln!("{step}: /resolve version {selector:?} -> the lock has {PACKAGE} {version}");
        version
    }
}

/// The folder of the package in the project of `file`.
fn package_folder(file: &Path) -> PathBuf {
    file.with_file_name(".iii/workers").join(PACKAGE)
}

/// Step 3: the library of `state`, from the package of the test version.
fn generate(run: &TestVersion, file: &Path, interface: &[u8]) {
    let result = run
        .call(
            "fx::generate",
            &json!({ "file": file, "target": "javascript", "workers": [PACKAGE] }),
        )
        .unwrap_or_else(|error| panic!("{error}"));
    let mut written: Vec<String> = result["written"]
        .as_array()
        .unwrap_or_else(|| panic!("written: {result}"))
        .iter()
        .map(|file| file.as_str().expect("a file").to_string())
        .collect();
    written.sort();
    assert_eq!(written, LIBRARY, "the files of the library: {result}");
    assert_eq!(result["workers"], json!([PACKAGE]), "{result}");
    assert_eq!(result["warnings"], json!([]), "{result}");
    // No `path://` worker installs the library.
    assert_eq!(result["installs"], json!([]), "{result}");
    eprintln!("step 3: fx::generate wrote {}", written.join(", "));

    let header = format!(
        "// from .iii/workers/{PACKAGE}/interface.json sha256:{}",
        hex::encode(sha2::Sha256::digest(interface))
    );
    let library = file.with_file_name("worker-clients/javascript");
    let golden = repository().join("crates/iii-compose/tests/fx/generate/javascript");
    for name in GOLDEN {
        let made = std::fs::read_to_string(library.join(name))
            .unwrap_or_else(|error| panic!("{name}: {error}"));
        let lines: Vec<&str> = made.lines().collect();
        assert_eq!(lines.get(1), Some(&header.as_str()), "the header of {name}");
        // The golden library has `state` as a `path://` folder: its header
        // names that file, with the same SHA-256.
        let want = std::fs::read_to_string(golden.join(name))
            .unwrap_or_else(|error| panic!("the golden {name}: {error}"));
        let want: Vec<&str> = want
            .lines()
            .enumerate()
            .map(|(index, line)| if index == 1 { header.as_str() } else { line })
            .collect();
        assert!(
            lines == want,
            "{name} differs from the golden library, but its header"
        );
        eprintln!("step 3: {name}: {}", lines[1]);
    }
    // The comment of `state.set`, as the log of the run.
    let made = std::fs::read_to_string(library.join("state.js")).expect("state.js");
    let lines: Vec<&str> = made.lines().collect();
    let call = lines
        .iter()
        .position(|line| line.contains("function_id: 'state::set'"))
        .expect("state::set in state.js");
    let open = lines[..call]
        .iter()
        .rposition(|line| line.trim() == "/**")
        .expect("the comment of state::set");
    let comment = &lines[open..=call];
    for want in [
        "effects:",
        "write state:Entry (seen)",
        "call state::on-changed (in code)",
        "grade: declared · idempotent (stated)",
    ] {
        assert!(
            comment.iter().any(|line| line.ends_with(want)),
            "no `{want}` in the comment of state::set:\n{}",
            comment.join("\n")
        );
    }
    for line in comment {
        eprintln!("step 3: state.js: {line}");
    }
}

#[test]
fn only_an_exact_pin_gets_a_test_version_and_its_effects() {
    if !openssl_runs() {
        let why = "`openssl` is not in PATH";
        if std::env::var_os(REQUIRED_ENV).is_some_and(|value| value == "1") {
            panic!("{REQUIRED_ENV}=1, but {why}");
        }
        eprintln!("SKIP only_an_exact_pin_gets_a_test_version_and_its_effects: {why}");
        return;
    }
    let run = TestVersion::new();
    let interface = interface();

    // Step 2: the exact pin.
    let file = run.project("pinned", TEST);
    assert_eq!(run.build("step 2", &file, TEST), TEST);
    let folder = package_folder(&file);
    let installed = std::fs::read(folder.join("interface.json"))
        .unwrap_or_else(|error| panic!("the interface.json of the package: {error}"));
    assert!(
        installed == interface,
        "interface.json of the package differs from the archive"
    );
    let program = std::fs::metadata(folder.join(PACKAGE)).expect("the program of the package");
    assert!(
        std::os::unix::fs::PermissionsExt::mode(&program.permissions()) & 0o111 != 0,
        "the program of the package is not executable"
    );
    eprintln!(
        "step 2: {} has {PACKAGE} and interface.json ({} bytes, the bytes of the archive)",
        folder.display(),
        installed.len()
    );

    // Step 3: the library with the effects of the test version.
    generate(&run, &file, &interface);

    // Step 4: a range or a tag never gets the test version.
    for (index, selector) in NOT_PINNED.into_iter().enumerate() {
        let file = run.project(&format!("not-pinned-{index}"), selector);
        assert_eq!(run.build("step 4", &file, selector), STABLE);
        let folder = package_folder(&file);
        assert!(folder.join(PACKAGE).is_file(), "{}", folder.display());
        assert!(
            !folder.join("interface.json").exists(),
            "{selector:?}: the package has an interface.json"
        );
        let refused = run
            .call(
                "fx::generate",
                &json!({ "file": file, "target": "javascript", "workers": [PACKAGE] }),
            )
            .expect_err("fx::generate of a package with no interface.json");
        assert!(
            refused.contains("has no interface.json"),
            "fx::generate gives another error: {refused}"
        );
        eprintln!(
            "step 4: version {selector:?}: {PACKAGE} {STABLE}, no interface.json; fx::generate: {}",
            refused
                .lines()
                .rev()
                .find(|line| !line.trim().is_empty())
                .unwrap_or_default()
                .trim()
        );
    }

    // Step 5: a range that has the test version by semver: only promoted
    // versions are in a range.
    let file = run.project("prerelease-range", PRERELEASE_RANGE);
    let (passed, said) = run.compose_build("step 5", &file, PRERELEASE_RANGE);
    assert!(!passed, "step 5: iii compose build passed:\n{said}");
    assert!(
        said.contains(&format!(
            "No version of '{PACKAGE}' satisfies {PRERELEASE_RANGE}."
        )),
        "step 5: another error:\n{said}"
    );
    assert!(
        !package_folder(&file).exists(),
        "step 5: the project has a package of {PACKAGE}"
    );
    eprintln!("step 5: version {PRERELEASE_RANGE:?}: the build fails, no package");
}
