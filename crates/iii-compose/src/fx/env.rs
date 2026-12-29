// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! What a check passes on of the environment of the daemon: named variables only.
//!
//! ```text
//! the env of the daemon
//!   ├─ PERMITTED, and the names of III_FX_BUILD_ENV ────────► the builder VM (build.rs, macros)
//!   ├─ the same, PLACES and GO ─────────────────────────────► `go build` on the host
//!   ├─ PLACES, and the `${VAR}` of the compose file's
//!   │  `config_override` ───────────────────────────────────► the engine of the check
//!   └─ nothing ─────────────────────────────────────────────► the VM of a worker
//! ```
//!
//! The engine fills a `${VAR}` of a configuration from its own environment: so it has only what
//! the compose file references, and it expands for a worker only the references of its own
//! `config_override`.

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::path::Path;

/// The operator's list of more variables for the builds, in the daemon's environment: names with
/// a comma between them. A file of the worker cannot set it.
pub const BUILD_ENV: &str = "III_FX_BUILD_ENV";

/// What a build can need and what holds no secret. A proxy URL can have a password: a build
/// behind a proxy cannot download without it. `SKIP_*_BUILD` are the switches of the workers of
/// iii-hq/workers that have a user interface: the builder image has no Node.
const PERMITTED: [&str; 17] = [
    "ALL_PROXY",
    "HTTPS_PROXY",
    "HTTP_PROXY",
    "NO_PROXY",
    "all_proxy",
    "https_proxy",
    "http_proxy",
    "no_proxy",
    "LANG",
    "TZ",
    "SOURCE_DATE_EPOCH",
    "RUSTFLAGS",
    "RUST_BACKTRACE",
    "CARGO_INCREMENTAL",
    "SQLX_OFFLINE",
    "SKIP_UI_BUILD",
    "SKIP_WEB_BUILD",
];
const PERMITTED_PREFIXES: [&str; 5] = [
    "LC_",
    "CARGO_HTTP_",
    "CARGO_NET_",
    "CARGO_PROFILE_",
    "CARGO_TERM_",
];
/// A part of a name between the two, such as the name of a registry or a target. No
/// `CARGO_REGISTRIES_*_TOKEN`.
const PERMITTED_PAIRS: [(&str, &str); 2] = [
    ("CARGO_REGISTRIES_", "_INDEX"),
    ("CARGO_TARGET_", "_RUSTFLAGS"),
];

/// The places of the host that a program on the host needs: where its tools, its libraries, its
/// caches and its certificates are, and its log level.
const PLACES: [&str; 18] = [
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "TMPDIR",
    "TMP",
    "TEMP",
    "XDG_CACHE_HOME",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "LD_LIBRARY_PATH",
    "DYLD_LIBRARY_PATH",
    "DYLD_FALLBACK_LIBRARY_PATH",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "NIX_SSL_CERT_FILE",
    "RUST_LOG",
    "RUST_BACKTRACE",
];

/// The settings of Go. Not `GOAUTH`, `NETRC`, `SSH_*` or `GIT_*`: the operator names what a
/// private module needs.
const GO: [&str; 22] = [
    "GOAMD64",
    "GOARM64",
    "GOCACHE",
    "GODEBUG",
    "GOENV",
    "GOEXPERIMENT",
    "GOFIPS140",
    "GOGC",
    "GOINSECURE",
    "GOMAXPROCS",
    "GOMEMLIMIT",
    "GOMODCACHE",
    "GONOPROXY",
    "GONOSUMDB",
    "GOPATH",
    "GOPRIVATE",
    "GOPROXY",
    "GOROOT",
    "GOSUMDB",
    "GOTMPDIR",
    "GOTOOLCHAIN",
    "GOVCS",
];

/// What each step of a Go build sets for itself, over its env. The last three can name files of
/// the host for the build to read.
const GO_STEP: [&str; 6] = [
    "CGO_ENABLED",
    "GOARCH",
    "GOOS",
    "GO111MODULE",
    "GOFLAGS",
    "GOWORK",
];

/// The names that are of the host, its places and its tools: the build in the VM never gets
/// them, also when [`BUILD_ENV`] names them. Also each `RUSTC_*WRAPPER`, and each
/// `CARGO_TARGET_*_LINKER` and `CARGO_TARGET_*_RUNNER`.
const HOST_NAMES: [&str; 18] = [
    "PATH",
    "HOME",
    "TMPDIR",
    "CARGO_HOME",
    "CARGO_TARGET_DIR",
    "CARGO",
    "RUSTC",
    "RUSTDOC",
    "CC",
    "CXX",
    "AR",
    "LD",
    "TARGET_CC",
    "TARGET_CXX",
    "TARGET_AR",
    "HOST_CC",
    "HOST_CXX",
    "HOST_AR",
];
const HOST_PREFIXES: [&str; 10] = [
    "RUSTUP_",
    "LD_",
    "DYLD_",
    "SSH_",
    "III_",
    "CARGO_BUILD_",
    "CARGO_HOST_",
    "CC_",
    "CXX_",
    "AR_",
];

/// The names that each shell or terminal sets for itself: never in a hint.
const SHELL_NAMES: [&str; 5] = ["_", "OLDPWD", "PWD", "SHLVL", "TERM"];
/// The names of a failed build's hint, at most.
const HINT_NAMES: usize = 5;

/// What a build gets of the daemon's environment.
#[derive(Clone, Default)]
pub struct BuildEnv {
    /// The variables that it gets, by name.
    pub vars: Vec<(String, String)>,
    /// Every other name of the daemon's environment, also one whose value is not text.
    pub left_out: Vec<OsString>,
    /// The names of [`BUILD_ENV`] that give the build nothing, and why.
    pub warnings: Vec<String>,
    /// The names of `left_out` that [`BUILD_ENV`] can add.
    can_add: BTreeSet<String>,
}

/// The env of a build in the builder VM.
pub fn build_env(vars: impl IntoIterator<Item = (OsString, OsString)>) -> BuildEnv {
    pass(
        vars,
        is_permitted,
        is_host_name,
        "a build in the builder VM",
        "the VM has its own, or it is a tool or a place of the host",
    )
}

/// The env of `go build` on the host.
pub fn go_env(vars: impl IntoIterator<Item = (OsString, OsString)>) -> BuildEnv {
    pass(
        vars,
        |name| is_permitted(name) || PLACES.contains(&name) || GO.contains(&name),
        |name| name.starts_with("III_") || GO_STEP.contains(&name),
        "a Go build",
        "it is of iii, or the check sets it",
    )
}

/// The names of the daemon's environment that the engine of the check starts without.
/// `references`: the names that the `config_override` of the compose file references.
pub fn not_for_engine(
    vars: impl IntoIterator<Item = (OsString, OsString)>,
    references: &BTreeSet<String>,
) -> Vec<OsString> {
    vars.into_iter()
        .map(|(name, _)| name)
        .filter(|name| {
            !name
                .to_str()
                .is_some_and(|name| is_for_engine(name, references))
        })
        .collect()
}

/// Whether the engine of the check gets the variable `name`, when the daemon has it.
pub fn is_for_engine(name: &str, references: &BTreeSet<String>) -> bool {
    PLACES.contains(&name)
        || matches!(name, "LANG" | "TZ")
        || name.starts_with("LC_")
        || references.contains(name)
}

/// The variables that `permits` takes and those that [`BUILD_ENV`] names, but no name that
/// `refuses` takes, for the reason `why`. `build`: what gets them, for a warning. Only names that
/// a shell can export, with a text value.
fn pass(
    vars: impl IntoIterator<Item = (OsString, OsString)>,
    permits: impl Fn(&str) -> bool,
    refuses: impl Fn(&str) -> bool,
    build: &str,
    why: &str,
) -> BuildEnv {
    let vars: Vec<(OsString, OsString)> = vars.into_iter().collect();
    let value_of = |wanted: &str| {
        vars.iter()
            .find(|(name, _)| name.to_str() == Some(wanted))
            .map(|(_, value)| value)
    };
    let mut env = BuildEnv::default();
    let mut named = BTreeSet::new();
    let list = value_of(BUILD_ENV).map(|list| list.to_string_lossy());
    let list = list.unwrap_or_default();
    for (at, name) in list.split(',').map(str::trim).enumerate() {
        let problem = if name.is_empty() {
            continue;
        } else if !is_name(name) {
            // Not shown: an entry `NAME=value` can hold a secret.
            env.warnings.push(format!(
                "item {} of {BUILD_ENV} is not the name of a variable: write only names, with a \
                 comma between them.",
                at + 1
            ));
            continue;
        } else if refuses(name) {
            why
        } else if value_of(name).is_none_or(|value| value.is_empty()) {
            "it has no value in the environment of the daemon"
        } else if value_of(name).is_some_and(|value| value.to_str().is_none()) {
            "its value is not UTF-8 text"
        } else {
            named.insert(name.to_string());
            continue;
        };
        env.warnings.push(format!(
            "{BUILD_ENV} names `{name}`, but {build} does not get it: {problem}."
        ));
    }
    for (name, value) in vars {
        let Some(text) = name.to_str().filter(|name| is_name(name)) else {
            env.left_out.push(name);
            continue;
        };
        if !permits(text) && !named.contains(text) {
            if !refuses(text) {
                env.can_add.insert(text.to_string());
            }
            env.left_out.push(name);
        } else if let Some(value) = value.to_str() {
            env.vars.push((text.to_string(), value.to_string()));
        } else {
            env.left_out.push(name);
        }
    }
    env.vars.sort();
    env
}

/// The names only: a value never reaches a log.
impl std::fmt::Debug for BuildEnv {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let names: Vec<&str> = self.vars.iter().map(|(name, _)| name.as_str()).collect();
        f.debug_struct("BuildEnv")
            .field("names", &names)
            .field("left_out", &self.left_out)
            .field("warnings", &self.warnings)
            .finish_non_exhaustive()
    }
}

impl BuildEnv {
    /// `message` of a failed build, with [`BuildEnv::hint`] of its log.
    pub(super) fn said(&self, message: String, log: &Path) -> String {
        match self.hint(log) {
            Some(hint) => format!("{message} {hint}"),
            None => message,
        }
    }

    /// What the error of a failed build says about its environment: the names that its log has,
    /// that the daemon has and that the build did not get. Never a value.
    pub fn hint(&self, log: &Path) -> Option<String> {
        let log = std::fs::read(log).unwrap_or_default();
        let log = String::from_utf8_lossy(&log);
        let words: BTreeSet<&str> = log
            .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .collect();
        let names: Vec<String> = self
            .can_add
            .iter()
            .filter(|name| !SHELL_NAMES.contains(&name.as_str()) && words.contains(name.as_str()))
            .take(HINT_NAMES)
            .map(|name| format!("`{name}`"))
            .collect();
        let mut text = self.warnings.clone();
        if !names.is_empty() {
            text.push(format!(
                "The build gets only named variables of the daemon's environment. Its log names \
                 {}, which the daemon has and the build did not get. Add a name that the build \
                 needs to {BUILD_ENV} in the environment of the daemon, if each program of the \
                 build may read its value.",
                names.join(", ")
            ));
        }
        (!text.is_empty()).then(|| text.join(" "))
    }
}

fn is_name(key: &str) -> bool {
    let mut bytes = key.bytes();
    bytes
        .next()
        .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
        && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

fn is_permitted(name: &str) -> bool {
    PERMITTED.contains(&name)
        || PERMITTED_PREFIXES
            .iter()
            .any(|prefix| name.starts_with(prefix))
        || PERMITTED_PAIRS
            .iter()
            .any(|(start, end)| name.starts_with(start) && name.ends_with(end))
}

pub(super) fn is_host_name(key: &str) -> bool {
    HOST_NAMES.contains(&key)
        || HOST_PREFIXES.iter().any(|prefix| key.starts_with(prefix))
        || (key.starts_with("RUSTC_") && key.ends_with("WRAPPER"))
        || (key.starts_with("CARGO_TARGET_")
            && (key.ends_with("_LINKER") || key.ends_with("_RUNNER")))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vars(names: &[&str]) -> Vec<(OsString, OsString)> {
        names.iter().map(|name| (name.into(), "v".into())).collect()
    }

    fn with(names: &[&str], list: &str) -> Vec<(OsString, OsString)> {
        let mut vars = vars(names);
        vars.push((BUILD_ENV.into(), list.into()));
        vars
    }

    fn names(env: &BuildEnv) -> Vec<&str> {
        env.vars.iter().map(|(name, _)| name.as_str()).collect()
    }

    /// Of an operator, a CI job and a login shell: none is for a build.
    const OTHERS: [&str; 24] = [
        "GITHUB_TOKEN",
        "GH_TOKEN",
        "AWS_ACCESS_KEY_ID",
        "AWS_SECRET_ACCESS_KEY",
        "GOOGLE_APPLICATION_CREDENTIALS",
        "ANTHROPIC_API_KEY",
        "OPENAI_API_KEY",
        "NPM_TOKEN",
        "DATABASE_URL",
        "PGPASSWORD",
        "CARGO_REGISTRY_TOKEN",
        "CARGO_REGISTRIES_INTERNAL_TOKEN",
        "CARGO_REGISTRIES_INTERNAL_CREDENTIAL_PROVIDER",
        "CARGO_REGISTRY_CREDENTIAL_PROVIDER",
        "GIT_ASKPASS",
        "NETRC",
        "GOAUTH",
        "KUBECONFIG",
        "DOCKER_AUTH_CONFIG",
        "ACTIONS_ID_TOKEN_REQUEST_TOKEN",
        "SCCACHE_GHA_ENABLED",
        "SHELL",
        "TERM",
        "MY_SETTING",
    ];

    #[test]
    fn a_build_gets_the_named_variables_only() {
        let permitted = [
            "ALL_PROXY",
            "CARGO_HTTP_TIMEOUT",
            "CARGO_INCREMENTAL",
            "CARGO_NET_RETRY",
            "CARGO_PROFILE_RELEASE_LTO",
            "CARGO_REGISTRIES_INTERNAL_INDEX",
            "CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS",
            "CARGO_TERM_COLOR",
            "HTTPS_PROXY",
            "HTTP_PROXY",
            "LANG",
            "LC_ALL",
            "NO_PROXY",
            "RUSTFLAGS",
            "RUST_BACKTRACE",
            "SKIP_UI_BUILD",
            "SKIP_WEB_BUILD",
            "SOURCE_DATE_EPOCH",
            "SQLX_OFFLINE",
            "TZ",
            "all_proxy",
            "http_proxy",
            "https_proxy",
            "no_proxy",
        ];
        let mut all = vars(&permitted);
        all.extend(vars(&OTHERS));
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStringExt;
            all.push(("LC_TIME".into(), OsString::from_vec(vec![0xff])));
        }
        // A value that is not text goes to no build: the Go build takes its name away.
        let mut left_out = OTHERS.map(OsString::from).to_vec();
        if cfg!(unix) {
            left_out.push("LC_TIME".into());
        }
        for env in [build_env(all.clone()), go_env(all)] {
            assert_eq!(names(&env), permitted);
            assert_eq!(env.left_out, left_out);
            assert!(env.warnings.is_empty(), "{:?}", env.warnings);
        }
    }

    #[test]
    fn the_operator_names_more_variables() {
        let env = build_env(with(
            &OTHERS,
            "MY_SETTING, CARGO_REGISTRIES_INTERNAL_TOKEN,,",
        ));
        assert_eq!(
            names(&env),
            ["CARGO_REGISTRIES_INTERNAL_TOKEN", "MY_SETTING"]
        );
        assert!(env.warnings.is_empty(), "{:?}", env.warnings);
        assert!(!env.left_out.contains(&"MY_SETTING".into()));
        assert!(env.left_out.contains(&BUILD_ENV.into()));
        // A private module of a Go worker, with the agent of the host.
        let env = go_env(with(&["SSH_AUTH_SOCK", "GIT_ASKPASS"], "SSH_AUTH_SOCK"));
        assert_eq!(names(&env), ["SSH_AUTH_SOCK"]);
    }

    #[test]
    fn a_name_that_gives_nothing_has_a_warning_that_shows_no_value() {
        let mut all = with(
            &["PATH", "III_REGISTRY_TOKEN"],
            "NOT_SET,EMPTY,PATH,III_REGISTRY_TOKEN,MY_TOKEN=CANARY,A B",
        );
        all.push(("EMPTY".into(), "".into()));
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStringExt;
            let bytes = OsString::from_vec(vec![0xff]);
            let env = build_env([(BUILD_ENV.into(), "X".into()), ("X".into(), bytes)]);
            assert_eq!(names(&env), [""; 0]);
            assert!(env.warnings[0].ends_with("its value is not UTF-8 text."));
        }
        let env = build_env(all.clone());
        assert_eq!(names(&env), [""; 0]);
        let no_value = "it has no value in the environment of the daemon";
        let of_host = "the VM has its own, or it is a tool or a place of the host";
        let not_get = |name: &str, why: &str| {
            format!(
                "III_FX_BUILD_ENV names `{name}`, but a build in the builder VM does not get it: \
                 {why}."
            )
        };
        let not_name = |at: usize| {
            format!(
                "item {at} of III_FX_BUILD_ENV is not the name of a variable: write only names, \
                 with a comma between them."
            )
        };
        assert_eq!(
            env.warnings,
            [
                not_get("NOT_SET", no_value),
                not_get("EMPTY", no_value),
                not_get("PATH", of_host),
                not_get("III_REGISTRY_TOKEN", of_host),
                not_name(5),
                not_name(6),
            ]
        );
        // The PATH of the host is for a build on the host.
        all.push(("LANG".into(), "CANARY".into()));
        let env = go_env(all);
        assert_eq!(names(&env), ["LANG", "PATH"]);
        assert!(!format!("{env:?}").contains("CANARY"), "{env:?}");
    }

    #[test]
    fn the_names_of_the_host_stay_out_of_the_builder_vm() {
        let host = [
            "PATH",
            "HOME",
            "TMPDIR",
            "RUSTUP_HOME",
            "RUSTUP_TOOLCHAIN",
            "CARGO_HOME",
            "CARGO_TARGET_DIR",
            "RUSTC_WRAPPER",
            "RUSTC_WORKSPACE_WRAPPER",
            "LD_LIBRARY_PATH",
            "DYLD_LIBRARY_PATH",
            "SSH_AUTH_SOCK",
            "III_URL",
            "III_FX_SANDBOX_HOME",
            "RUSTC",
            "RUSTDOC",
            "CARGO",
            "CARGO_BUILD_RUSTC",
            "CARGO_BUILD_RUSTC_WRAPPER",
            "CARGO_BUILD_RUSTDOC",
            "CARGO_BUILD_TARGET_DIR",
            "CARGO_BUILD_BUILD_DIR",
            "CARGO_HOST_LINKER",
            "CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER",
            "CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUNNER",
            "CC",
            "CXX",
            "AR",
            "LD",
            "CC_x86_64_unknown_linux_gnu",
            "TARGET_CC",
            "HOST_CXX",
        ];
        // Also when the operator names each of them.
        let env = build_env(with(&host, &host.join(",")));
        assert_eq!(names(&env), [""; 0]);
        assert_eq!(env.warnings.len(), host.len());
        // Names that a shell cannot export.
        let env = build_env(vars(&["BASH_FUNC_x%%", "1BAD", "", "LC_%"]));
        assert_eq!((names(&env), env.left_out.len()), (vec![], 4));
    }

    #[test]
    fn go_on_the_host_gets_its_places_and_its_settings() {
        let kept = ["GOCACHE", "GOPROXY", "HOME", "PATH", "TMPDIR"];
        let mut all = vars(&kept);
        all.extend(vars(&OTHERS));
        assert_eq!(names(&go_env(all)), kept);
        // The log of each step names them, and the step sets them.
        let step = [
            "CGO_ENABLED",
            "GO111MODULE",
            "GOARCH",
            "GOFLAGS",
            "GOOS",
            "GOWORK",
        ];
        let dir = tempfile::tempdir().expect("a folder");
        let log = dir.path().join("build.log");
        std::fs::write(
            &log,
            "$ cd /w && CGO_ENABLED=0 GOOS=linux GOARCH=amd64 GOWORK=off GO111MODULE=on \
             GOFLAGS=-buildvcs=false go build",
        )
        .unwrap();
        let env = go_env(vars(&step));
        assert_eq!((names(&env), env.hint(&log)), (vec![], None));
        let env = go_env(with(&step, &step.join(",")));
        let why = "but a Go build does not get it: it is of iii, or the check sets it.";
        assert_eq!((names(&env), env.warnings.len()), (vec![], step.len()));
        for warning in &env.warnings {
            assert!(warning.ends_with(why), "{warning}");
        }
    }

    #[test]
    fn the_engine_of_the_check_gets_what_the_compose_file_references() {
        let mut all = vars(&["PATH", "HOME", "LANG", "HTTPS_PROXY", "OTEL_ENABLED"]);
        all.extend(vars(&OTHERS));
        let references = BTreeSet::from(["DATABASE_URL".to_string(), "NOT_SET".to_string()]);
        let left_out = not_for_engine(all, &references);
        for kept in ["PATH", "HOME", "LANG", "DATABASE_URL"] {
            assert!(!left_out.contains(&kept.into()), "{kept}");
        }
        for name in OTHERS.iter().filter(|name| **name != "DATABASE_URL") {
            assert!(left_out.contains(&name.into()), "{name}");
        }
        assert!(left_out.contains(&"HTTPS_PROXY".into()));
    }

    #[test]
    fn a_failed_build_names_the_variable_that_it_did_not_get() {
        let dir = tempfile::tempdir().expect("a folder");
        let log = dir.path().join("build.log");
        let hint = |env: &BuildEnv, text: &str| {
            std::fs::write(&log, text).expect("write");
            env.hint(&log)
        };
        let mut all = vars(&["MY_SETTING", "PWD", "TERM", "_", "RUSTUP_HOME", "LANG"]);
        all[0].1 = "CANARY".into();
        let env = build_env(all);
        for text in [
            "error: environment variable `MY_SETTING` not defined at compile time",
            "cargo:rerun-if-env-changed=MY_SETTING\n",
        ] {
            let hint = hint(&env, text).expect("a hint");
            assert_eq!(env.said("failed".into(), &log), format!("failed {hint}"));
            assert!(hint.contains("names `MY_SETTING`, which"), "{hint}");
            assert!(hint.contains("III_FX_BUILD_ENV"), "{hint}");
            assert!(!hint.contains("CANARY"), "{hint}");
        }
        // A name of the host, one that the build got, a part of a word, the names of a shell, and
        // one that the daemon does not have.
        for text in [
            "RUSTUP_HOME LANG",
            "MY_SETTINGS _ PWD TERM",
            "OTHER_SETTING",
            "",
        ] {
            assert_eq!(hint(&env, text), None, "{text}");
        }
        assert_eq!(env.hint(&dir.path().join("none.log")), None);
        // A wrong III_FX_BUILD_ENV is in each error.
        let env = build_env(with(&[], "MY_SETTING"));
        let text = hint(&env, "error").expect("a hint");
        assert!(text.contains("`MY_SETTING`"), "{text}");
        assert!(text.contains("it has no value"), "{text}");
    }
}
