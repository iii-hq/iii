// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! A real server from an image for the cases of a worker: Redis, RabbitMQ, an S3 server. It is
//! one of the list `fixtures` of `cases.json`.
//!
//! ```json
//! { "type": "service", "host": "redis", "port": 6379,
//!   "image": "docker.io/library/redis:7.4-alpine@sha256:<digest>",
//!   "env": {}, "command": [], "files": { "/etc/redis.conf": "cases/redis.conf" } }
//! ```
//!
//! No type for one product: the check knows nothing of the protocol. So a service shows that the
//! worker used `host:port`, and nothing of what it did there.
//!
//! ```text
//! server      one VM for each service; the end of a step
//! start.sh    the command of the image, as a container runs it
//! ready.sh    waits for the port
//! relay.sh    the guest side of the relay, in an image of any kind
//! proxy       what the worker dials: it passes the bytes, and says when there are some
//! ```

mod proxy;
pub mod server;

use std::path::{Component, Path};

use super::error::FxError;
use super::fixtures::{destination_of, needs, text_of};
use super::gate::SETUP_BUDGET;
use super::json::{Json, Obj, py_str};
use super::mocks::Destination;
use super::placed::{self, Placed, placed};
use super::vm::STATE;

/// The type of the fixture.
pub const TYPE: &str = "service";

/// The most bytes of a name in the DNS.
const HOST_MAX: usize = 253;

/// A server of the run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Fixture {
    /// What the worker dials. The server listens on this port.
    pub destination: Destination,
    /// The image, with its digest.
    pub image: String,
    /// Added to the env of the image.
    pub env: Vec<(String, String)>,
    /// In the place of the `CMD` of the image. Empty: the one of the image.
    pub command: Vec<String>,
    /// The files that the image gets.
    pub files: Vec<Placed>,
}

impl Fixture {
    /// The fixture of an object of the type [`TYPE`]; its files are not read yet.
    pub(super) fn of(fixture: &Obj) -> Result<Fixture, String> {
        const KEYS: [&str; 7] = ["type", "host", "port", "image", "env", "command", "files"];
        needs(fixture, TYPE, &["host", "port", "image"])?;
        if let Some(key) = fixture.keys().find(|key| !KEYS.contains(&key.as_str())) {
            return Err(format!(
                "a `{TYPE}` fixture has no key `{key}`. The keys are: {}.",
                KEYS.join(", ")
            ));
        }
        let destination = destination_of(fixture, TYPE)?;
        if !is_host(&destination.host) {
            return Err(format!(
                "the `host` of a `{TYPE}` fixture must be a name such as `redis`, and it is `{}`.",
                destination.host
            ));
        }
        let image = text_of(fixture, TYPE, "image")?;
        if digest_of(&image).is_none() {
            return Err(format!(
                "the `image` of a `{TYPE}` fixture must have its digest, so that each check uses \
                 the same one: `docker.io/library/redis:7.4-alpine@sha256:<64 hex digits>`. It is \
                 `{image}`."
            ));
        }
        Ok(Fixture {
            destination,
            image,
            env: env_of(fixture)?,
            command: command_of(fixture)?,
            files: placed(
                fixture.get("files"),
                &format!("a `{TYPE}` fixture"),
                not_in_image,
            )?,
        })
    }

    /// Reads its files in the worker folder through the [`Gate`]: each one a regular file of the
    /// project, of at most 4 MiB.
    pub(super) fn read(&mut self, folder: &Path) -> Result<(), FxError> {
        for file in &mut self.files {
            file.content = placed::read(folder, &file.from, SETUP_BUDGET).map_err(|why| {
                FxError::bad(format!(
                    "the file {} of the service {}: {why}.",
                    file.from, self.destination
                ))
            })?;
        }
        Ok(())
    }

    /// The key of its image in the adapter's `custom_images`.
    pub fn image_key(&self) -> String {
        format!("{TYPE}-{}", digest_of(&self.image).unwrap_or_default())
    }
}

fn is_host(host: &str) -> bool {
    let label = |label: &str| {
        !label.is_empty()
            && label
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    };
    host.len() <= HOST_MAX
        && host != "localhost"
        && host.split('.').all(label)
        // An address goes to no fixture: the worker dials a name.
        && host.parse::<std::net::IpAddr>().is_err()
}

/// The 64 hex digits of `<name>@sha256:<digest>`.
fn digest_of(image: &str) -> Option<&str> {
    let (name, digest) = image.split_once("@sha256:")?;
    let is_name = !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-/:".contains(&b));
    let is_digest = digest.len() == 64
        && digest
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    (is_name && is_digest).then_some(digest)
}

fn env_of(fixture: &Obj) -> Result<Vec<(String, String)>, String> {
    let env = match fixture.get("env") {
        None => return Ok(Vec::new()),
        Some(Json::Object(env)) => env,
        Some(_) => {
            return Err(format!(
                "the `env` of a `{TYPE}` fixture must be an object."
            ));
        }
    };
    env.iter()
        .map(|(key, value)| match value.as_str() {
            _ if key.is_empty() || key.contains(['=', '\0']) => Err(format!(
                "the `env` of a `{TYPE}` fixture has the name `{key}`, which is none of a variable."
            )),
            Some(value) if !value.contains('\0') => Ok((key.clone(), value.to_string())),
            _ => Err(format!(
                "the variable `{key}` in the `env` of a `{TYPE}` fixture must be a text, and it is `{}`.",
                py_str(value)
            )),
        })
        .collect()
}

fn command_of(fixture: &Obj) -> Result<Vec<String>, String> {
    let bad = || format!("the `command` of a `{TYPE}` fixture must be a list of texts.");
    let words = match fixture.get("command") {
        None => return Ok(Vec::new()),
        Some(Json::Array(words)) => words,
        Some(_) => return Err(bad()),
    };
    words
        .iter()
        .map(|word| {
            word.as_str()
                .filter(|word| !word.contains('\0'))
                .map(str::to_string)
                .ok_or_else(bad)
        })
        .collect()
}

/// Why no file goes to `at` in an image: it is not the full path of a file, or the kernel or the
/// check has a part of it.
fn not_in_image(at: &str) -> Option<String> {
    let path = Path::new(at);
    let mut parts = path.components();
    let good = parts.next() == Some(Component::RootDir)
        && parts.all(|part| matches!(part, Component::Normal(_)))
        && path.file_name().is_some()
        && !at.ends_with('/')
        && !at.contains('\0')
        && !["/proc", "/sys", "/dev", STATE]
            .iter()
            .any(|own| path.starts_with(own));
    (!good).then(|| {
        format!(
            "it must be the full path of a file in the image, and not one of /proc, /sys, /dev or {STATE}"
        )
    })
}

#[cfg(test)]
mod tests {
    use super::super::fixtures::{self, fixtures};
    use super::*;

    const DIGEST: &str = "7f7d30b7fdd09467bac58198a1f166dd69789d348d4fe859cccb20e0cf287fbe";

    /// The service of this object, with `{digest}` as [`DIGEST`].
    fn read(text: &str) -> Result<Fixture, String> {
        let text = text.replace("{digest}", DIGEST);
        let list: Json = serde_json::from_str(&format!("[{text}]")).expect("JSON");
        match fixtures(Some(&list), &[]) {
            Ok(mut list) => match list.remove(0) {
                fixtures::Fixture::Service(fixture) => Ok(fixture),
                other => panic!("{other:?}"),
            },
            Err(FxError::BadRequest(why)) => Err(why),
            Err(other) => panic!("{other:?}"),
        }
    }

    /// The Redis service with one more key.
    fn with(key: &str) -> Result<Fixture, String> {
        read(&format!(
            r#"{{"type": "service", "host": "redis", "port": 6379, "image": "redis@sha256:{{digest}}"{key}}}"#
        ))
    }

    #[test]
    fn a_service_of_a_file() {
        let least = with("").expect("a service");
        assert_eq!(least.destination.to_string(), "redis:6379");
        assert_eq!(least.image_key(), format!("service-{DIGEST}"));
        assert!(least.env.is_empty() && least.command.is_empty() && least.files.is_empty());
        let all = with(
            r#", "env": {"A": "1", "discovery.type": ""}, "command": ["redis-server", "/etc/r.conf"],
               "files": {"/etc/r.conf": "cases/r.conf"}"#,
        )
        .expect("a service");
        let pair = |a: &str, b: &str| (a.to_string(), b.to_string());
        assert_eq!(all.env, [pair("A", "1"), pair("discovery.type", "")]);
        assert_eq!(all.command, ["redis-server", "/etc/r.conf"]);
        assert_eq!(
            (all.files[0].at.as_str(), all.files[0].from.as_str()),
            ("/etc/r.conf", "cases/r.conf")
        );
    }

    #[test]
    fn a_bad_service_is_refused() {
        let image = |image: &str| {
            read(&format!(
                r#"{{"type": "service", "host": "redis", "port": 1, "image": "{image}"}}"#
            ))
        };
        let host = |host: &str| {
            read(&format!(
                r#"{{"type": "service", "host": "{host}", "port": 1, "image": "r@sha256:{{digest}}"}}"#
            ))
        };
        for (fixture, why) in [
            (
                read(r#"{"type": "service"}"#),
                "a `service` fixture has no `host`.",
            ),
            // A tag can have another image tomorrow.
            (image("redis:7.4-alpine"), "must have its digest"),
            (image("redis@sha256:7f7d"), "must have its digest"),
            (image("@sha256:{digest}"), "must have its digest"),
            (image("redis@sha256:{digest}0"), "must have its digest"),
            (image("a b@sha256:{digest}"), "must have its digest"),
            (host("localhost"), "must be a name such as `redis`"),
            (host("127.0.0.1"), "must be a name such as `redis`"),
            (host("::1"), "must be a name such as `redis`"),
            (host("a b"), "must be a name such as `redis`"),
            (host(""), "must be a name such as `redis`"),
            (with(r#", "comand": []"#), "has no key `comand`"),
            (
                with(r#", "env": []"#),
                "`env` of a `service` fixture must be an object",
            ),
            (with(r#", "env": {"A": 1}"#), "variable `A` in the `env`"),
            (with(r#", "env": {"A=B": "1"}"#), "the name `A=B`"),
            (
                with(r#", "command": "redis-server""#),
                "must be a list of texts",
            ),
            (with(r#", "command": [1]"#), "must be a list of texts"),
            (
                with(r#", "files": []"#),
                "`files` of a `service` fixture must be an object",
            ),
        ] {
            let fixture = fixture.expect_err(why);
            assert!(fixture.contains(why), "{why}: {fixture}");
        }
    }

    #[test]
    fn a_file_has_a_place_in_the_image_and_one_in_the_worker_folder() {
        let at = |at: &str| with(&format!(r#", "files": {{"{at}": "a"}}"#));
        for good in [
            "/a",
            "/etc/redis/redis.conf",
            "/run/redis.conf",
            "/system/a",
        ] {
            at(good).expect(good);
        }
        for bad in [
            "a",
            "",
            "/",
            "/a/",
            "/a/../b",
            "/proc/1/mem",
            "/sys/a",
            "/dev/a",
            "/run/.iii-fx/relay.sh",
        ] {
            let why = at(bad).expect_err(bad);
            assert!(
                why.contains("full path of a file in the image"),
                "{bad}: {why}"
            );
        }
        let from = |from: &str| with(&format!(r#", "files": {{"/a": {from}}}"#));
        for bad in [r#""../a""#, r#""/etc/passwd""#, r#""""#, "1", "null"] {
            let why = from(bad).expect_err(bad);
            assert!(why.contains("in the worker folder"), "{bad}: {why}");
        }
    }

    /// The same rule as for the `setup` of a `postgres` fixture: the image prints what it likes.
    #[test]
    fn only_a_file_of_the_project_goes_to_a_service() {
        let top = tempfile::tempdir().expect("a folder");
        let folder = top.path().join("w");
        std::fs::create_dir_all(folder.join(".git")).expect("a repository");
        let write = |name: &str, bytes: &[u8]| {
            let path = folder.join(name);
            std::fs::create_dir_all(path.parent().expect("a folder")).expect("a folder");
            std::fs::write(path, bytes).expect("a file");
        };
        std::fs::write(top.path().join("secret"), "1").expect("a file");
        write("cases/key", &[0, 255, 1]);
        write(".env", b"A=1");
        write("local.conf", b"1");
        write(".gitignore", b"local.conf\n");
        write("big", &vec![0; (4 << 20) + 1]);
        #[cfg(unix)]
        std::os::unix::fs::symlink(top.path().join("secret"), folder.join("link")).expect("a link");

        let read = |from: &str| {
            let mut fixture = with(&format!(r#", "files": {{"/a": "{from}"}}"#)).expect("one");
            fixture.read(&folder).map(|()| fixture)
        };
        let good = read("cases/key").expect("a file of the project");
        // Not only a text, as SQL is.
        assert_eq!(good.files[0].content.bytes(), [0, 255, 1]);
        let mut bad = vec!["none", ".env", "local.conf", ".git", "cases", "big"];
        if cfg!(unix) {
            bad.push("link");
        }
        for from in bad {
            let why = read(from).expect_err(from).to_string();
            assert!(
                why.starts_with(&format!("the file {from} of the service redis:6379: ")),
                "{from}: {why}"
            );
        }
    }

    /// The grades depend on them.
    #[test]
    fn the_files_of_a_service_are_in_source() {
        let folder = tempfile::tempdir().expect("a folder");
        std::fs::create_dir(folder.path().join(".git")).expect("a repository");
        std::fs::write(folder.path().join("a.conf"), "a").expect("a file");
        let mut one = with(r#", "files": {"/x": "./a.conf"}"#).expect("a service");
        one.read(folder.path()).expect("read");
        let files = fixtures::files_of(&[fixtures::Fixture::Service(one)]);
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].0, "a.conf");
        let hash = "ca978112ca1bbdcafac231b39a23dc4da786eff8147c4e72b9807785afee48bb";
        assert!(files[0].1.contains(hash), "{files:?}");
    }
}
