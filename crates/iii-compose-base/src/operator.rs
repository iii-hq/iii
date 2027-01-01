// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The user of this machine, as an engine knows them: one token, in a file that only they read.
//!
//! ```text
//! ~/.iii/operator.token (0600) ─► iii            knows who sends it
//!                              ├─► iii compose    sends it, and derives the token of each worker
//!                              ├─► iii call       sends it
//!                              └─► fx::check, iiic  prove what they found out with it
//! ```
//!
//! It is as private as the files of the user. A worker that runs as a process of the same user with
//! nothing around it can read it: only a contained worker (`fx.sealed`) cannot. `III_OPERATOR_TOKEN`
//! takes the place of the file, for an engine on another machine or one with no home folder.

use std::io::Write;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

/// The header of a connection of the user. Its own, as `Authorization` belongs to the auth function
/// of a listener.
pub const OPERATOR_HEADER: &str = "x-iii-operator";

/// Takes the place of the file.
pub const OPERATOR_TOKEN_ENV: &str = "III_OPERATOR_TOKEN";

const FILE: &str = "operator.token";

/// The token of the user, made at its first use. `None`: no home folder that can be written.
pub fn operator_token() -> Option<String> {
    given().or_else(|| kept(&dirs::home_dir()?.join(".iii")))
}

fn given() -> Option<String> {
    let token = std::env::var(OPERATOR_TOKEN_ENV).ok()?;
    let token = token.trim();
    (!token.is_empty()).then(|| token.to_owned())
}

/// The header of a command of the user to the engine at `url`. One that a worker runs, which has an
/// `III_TOKEN`, asks as that worker. Not the `iii call sandbox::start` that Compose runs for it,
/// which `III_CALL_DEFAULTS` tells: there the token is for the guest.
pub fn command_header(url: &str) -> Option<std::collections::HashMap<String, String>> {
    if std::env::var_os("III_CALL_DEFAULTS").is_none()
        && std::env::var("III_TOKEN").is_ok_and(|token| is_worker_token(token.trim()))
    {
        return None;
    }
    operator_header(url).map(|header| [header].into())
}

/// The header that says to the engine at `url` that the user is asking. The file is for the engines
/// of this machine: only the variable sends a token to another one.
pub fn operator_header(url: &str) -> Option<(String, String)> {
    let token = given().or_else(|| is_here(url).then(operator_token)?)?;
    Some((OPERATOR_HEADER.to_owned(), token))
}

fn is_here(url: &str) -> bool {
    match url::Url::parse(url).ok().as_ref().and_then(url::Url::host) {
        Some(url::Host::Domain(name)) => name == "localhost" || name.ends_with(".localhost"),
        Some(url::Host::Ipv4(ip)) => ip.is_loopback() || ip.is_unspecified(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback() || ip.is_unspecified(),
        None => false,
    }
}

fn kept(dir: &Path) -> Option<String> {
    let file = dir.join(FILE);
    if let Some(token) = read(&file) {
        return Some(token);
    }
    std::fs::create_dir_all(dir).ok()?;
    let mut bytes = [0; 32];
    bytes[..16].copy_from_slice(uuid::Uuid::new_v4().as_bytes());
    bytes[16..].copy_from_slice(uuid::Uuid::new_v4().as_bytes());
    let token = hex(&bytes);
    // Whole from the start, and the first of two processes that make it at once is the one that
    // stays: a link does not replace.
    let whole = dir.join(format!(".{FILE}.{}", uuid::Uuid::new_v4().simple()));
    let made = write(&whole, &token).and_then(|()| std::fs::hard_link(&whole, &file));
    let _ = std::fs::remove_file(&whole);
    match made {
        Ok(()) => Some(token),
        Err(_) => read(&file),
    }
}

fn read(file: &PathBuf) -> Option<String> {
    let token = std::fs::read_to_string(file).ok()?;
    let token = token.trim();
    (!token.is_empty()).then(|| token.to_owned())
}

fn write(file: &Path, token: &str) -> std::io::Result<()> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options.open(file)?;
    file.write_all(token.as_bytes())?;
    file.sync_all()
}

/// The token of worker `worker` of `namespace`: the same at each start, so that it is still who it
/// was when the engine or Compose comes back, and of no use to find the one of the user.
pub fn worker_token(operator: &str, namespace: &str, worker: &str) -> String {
    let signed = sign(operator, &["iii.worker/1", namespace, worker]);
    format!("{WORKER_TOKEN}{signed}")
}

/// How the token of a worker begins, for what reads `III_TOKEN` as something else.
const WORKER_TOKEN: &str = "iiiw_";

/// Whether `token` is one that Compose gave to a worker.
pub fn is_worker_token(token: &str) -> bool {
    token.starts_with(WORKER_TOKEN)
}

/// What only a tool of the user can say: HMAC-SHA256 over `parts`, with the token of the user.
pub fn sign(operator: &str, parts: &[&str]) -> String {
    let mut key = [0u8; 64];
    let secret = Sha256::digest(operator.as_bytes());
    key[..32].copy_from_slice(&secret);
    let pad = |with: u8| key.map(|byte| byte ^ with);
    let mut inner = Sha256::new();
    inner.update(pad(0x36));
    for part in parts {
        // The length first: ("a", "bc") is not ("ab", "c").
        inner.update((part.len() as u64).to_be_bytes());
        inner.update(part.as_bytes());
    }
    let mut outer = Sha256::new();
    outer.update(pad(0x5c));
    outer.update(inner.finalize());
    hex(&outer.finalize())
}

/// Whether `signed` is what [`sign`] gives, in a time that does not tell how much of it is right.
pub fn is_signed(operator: &str, parts: &[&str], signed: &str) -> bool {
    let right = sign(operator, parts);
    right.len() == signed.len()
        && right
            .bytes()
            .zip(signed.bytes())
            .fold(0, |differs, (a, b)| differs | (a ^ b))
            == 0
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_token_is_made_once_and_only_its_user_reads_it() {
        let home = tempfile::tempdir().unwrap();
        let dir = home.path().join(".iii");
        let made: Vec<_> = std::thread::scope(|scope| {
            let all: Vec<_> = (0..8)
                .map(|_| scope.spawn(|| kept(&dir).unwrap()))
                .collect();
            all.into_iter().map(|one| one.join().unwrap()).collect()
        });
        assert!(
            made.iter()
                .all(|token| *token == made[0] && token.len() == 64)
        );
        assert_eq!(kept(&dir).unwrap(), made[0]);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dir.join(FILE))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }

    #[test]
    fn the_file_is_for_engines_of_this_machine() {
        for here in ["ws://localhost:49134", "ws://127.0.0.1:1", "ws://[::1]:1"] {
            assert!(is_here(here), "{here}");
        }
        for far in [
            "ws://10.0.0.1:1",
            "wss://engine.example",
            "ws://localhost.example:1",
            "",
        ] {
            assert!(!is_here(far), "{far}");
        }
    }

    #[test]
    fn a_signature_is_for_its_parts_and_its_user() {
        let signed = sign("me", &["a", "bc"]);
        // The compiler of the iii language signs with its own copy of this.
        assert_eq!(
            signed,
            "858213aa5591b8b528dadcb1f9b926d3a5ba9da2344dd8e56a9f27500b2583eb"
        );
        assert!(is_signed("me", &["a", "bc"], &signed));
        assert!(!is_signed("me", &["ab", "c"], &signed));
        assert!(!is_signed("you", &["a", "bc"], &signed));
        assert!(!is_signed("me", &["a", "bc"], ""));
        assert_ne!(worker_token("me", "a", "b"), worker_token("me", "b", "a"));
    }
}
