// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The session `iii cloud login` saves: `~/.iii/cloud.toml`, one table per cloud URL.
//!
//! Kept apart from `credentials.toml` (registry tokens, `iii-registry`): that file has its own
//! locking and error vocabulary for registry origins, and a cloud session is not one.

use std::{collections::BTreeMap, path::PathBuf};

use serde::{Deserialize, Serialize};

use super::CliError;

/// The API key of CI, the contract of the `iii-cloud` CLI and the console's "Connect your CI". It
/// counts only when it starts with `iii_`: in an iii cloud worker pod `III_TOKEN` is the engine's
/// machine token (hex, no prefix), which must never be sent to the cloud.
pub const TOKEN_ENV: &str = "III_TOKEN";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Session {
    pub token: String,
    pub expires_at: Option<String>,
    pub email: Option<String>,
}

/// Where a request's credential came from.
#[derive(Debug, Clone, PartialEq)]
pub enum Source {
    Env,
    Saved(Session),
}

pub fn path() -> Result<PathBuf, CliError> {
    dirs::home_dir()
        .map(|home| home.join(".iii").join("cloud.toml"))
        .ok_or_else(|| {
            CliError::usage(format!(
                "no home directory: set {TOKEN_ENV} to an API key (iii_…) instead of signing in"
            ))
        })
}

/// A token belongs to one cloud: the table's key is its URL without a trailing slash.
fn key(cloud_url: &str) -> &str {
    cloud_url.trim_end_matches('/')
}

fn load(path: &std::path::Path) -> Result<BTreeMap<String, Session>, CliError> {
    match std::fs::read_to_string(path) {
        Ok(text) => toml::from_str(&text).map_err(|e| {
            CliError::failed(format!(
                "{} is not readable ({}): delete it and run `iii cloud login` again",
                path.display(),
                e.message()
            ))
        }),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(BTreeMap::new()),
        Err(e) => Err(CliError::failed(format!(
            "cannot read {}: {e}",
            path.display()
        ))),
    }
}

fn store(path: &std::path::Path, sessions: &BTreeMap<String, Session>) -> Result<(), CliError> {
    let fail =
        |e: std::io::Error| CliError::failed(format!("cannot write {}: {e}", path.display()));
    let dir = path.parent().expect("the path has a parent");
    std::fs::create_dir_all(dir).map_err(fail)?;
    let text = toml::to_string(sessions).expect("a table of strings serializes");
    let tmp = path.with_extension("toml.tmp");
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    // ponytail: Windows keeps the profile directory's ACL, no explicit mode.
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    std::io::Write::write_all(&mut options.open(&tmp).map_err(fail)?, text.as_bytes())
        .map_err(fail)?;
    std::fs::rename(&tmp, path).map_err(fail)
}

pub fn save(path: &std::path::Path, cloud_url: &str, session: Session) -> Result<(), CliError> {
    let mut sessions = load(path)?;
    sessions.insert(key(cloud_url).to_string(), session);
    store(path, &sessions)
}

/// Forgets the session of `cloud_url`: the one there was.
pub fn forget(path: &std::path::Path, cloud_url: &str) -> Result<Option<Session>, CliError> {
    let mut sessions = load(path)?;
    let had = sessions.remove(key(cloud_url));
    if had.is_some() {
        store(path, &sessions)?;
    }
    Ok(had)
}

/// `III_TOKEN` when it is an API key (`iii_…`) wins over the saved session; any other value is
/// ignored.
pub fn credential(
    path: &std::path::Path,
    cloud_url: &str,
    env_token: Option<String>,
) -> Result<(Source, String), CliError> {
    if let Some(token) = env_token.filter(|t| t.trim().starts_with("iii_")) {
        return Ok((Source::Env, token.trim().to_string()));
    }
    match load(path)?.remove(key(cloud_url)) {
        Some(session) => Ok((Source::Saved(session.clone()), session.token)),
        None => Err(CliError::usage(format!(
            "not signed in to {}: run `iii cloud login`, or set {TOKEN_ENV} to an API key (iii_…)",
            key(cloud_url)
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session(token: &str) -> Session {
        Session {
            token: token.into(),
            expires_at: Some("2027-02-06T12:00:00Z".into()),
            email: Some("ada@example.com".into()),
        }
    }

    #[test]
    fn a_saved_session_is_private_per_cloud_and_forgotten_alone() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(".iii").join("cloud.toml");
        save(&file, "https://cloud.iii.dev/", session("iiia_a")).unwrap();
        save(&file, "https://other.example", session("iiia_b")).unwrap();
        #[cfg(unix)]
        assert_eq!(
            std::os::unix::fs::PermissionsExt::mode(
                &std::fs::metadata(&file).unwrap().permissions()
            ) & 0o777,
            0o600
        );
        let (source, token) = credential(&file, "https://cloud.iii.dev", None).unwrap();
        assert_eq!(
            (source, token.as_str()),
            (Source::Saved(session("iiia_a")), "iiia_a")
        );
        assert!(forget(&file, "https://cloud.iii.dev").unwrap().is_some());
        assert!(forget(&file, "https://cloud.iii.dev").unwrap().is_none());
        assert_eq!(
            credential(&file, "https://other.example", None).unwrap().1,
            "iiia_b"
        );
        assert_eq!(
            credential(&file, "https://cloud.iii.dev", None)
                .unwrap_err()
                .code,
            2
        );
    }

    #[test]
    fn only_an_api_key_in_the_environment_wins_over_the_session() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("cloud.toml");
        let (source, token) =
            credential(&file, "https://x", Some(" iii_k1_secret \n".into())).unwrap();
        assert_eq!((source, token.as_str()), (Source::Env, "iii_k1_secret"));
        // A worker pod's machine token (hex), a session token, blank: never sent; no session, so an error.
        let machine = "a".repeat(61);
        for other in [machine.as_str(), "iiia_session", "  "] {
            let error = credential(&file, "https://x", Some(other.into())).unwrap_err();
            assert_eq!(error.code, 2);
            assert!(error.message.contains("iii cloud login") && error.message.contains("iii_"));
        }
        // With a session, the other values leave the session in use.
        save(&file, "https://x", session("iiia_saved")).unwrap();
        let (source, token) = credential(&file, "https://x", Some(machine)).unwrap();
        assert_eq!(
            (source, token.as_str()),
            (Source::Saved(session("iiia_saved")), "iiia_saved")
        );
    }
}
