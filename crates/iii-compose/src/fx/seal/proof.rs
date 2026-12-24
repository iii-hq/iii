// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! What Compose vouches for (iii fx): which programs a sealed run executes.
//!
//! The engine checks proofs itself, whoever offers them. What it cannot see is what runs in a
//! worker. Compose knows two things that say so together: what it starts, byte for byte (the
//! binary of a package, or the image of a build in the sandbox), and the record that
//! [`prove`](crate::fx::prove) made of it, which has the fingerprint of each program in it.
//!
//! Any other worker runs and registers in the same way. What it says of its proofs is then only
//! its word.

use std::collections::BTreeMap;
use std::path::Path;

use iii_sandbox_contract::{ContentDigest, WorkerBuildRef, WorkerSource};

use crate::fx::prove::Ran;

/// What a sealed start runs.
pub struct Started<'a> {
    pub source: &'a WorkerSource,
    pub build: Option<&'a WorkerBuildRef>,
    pub env: &'a BTreeMap<String, String>,
    /// The identity of the package, before and after the start.
    pub package: &'a ContentDigest,
}

/// The programs that `start` runs. `Ok` and empty: nobody expects any. An
/// error says why something that is known does not count.
pub fn vouched(
    start: &Started<'_>,
    programs: impl Fn(Ran<'_>) -> BTreeMap<String, ContentDigest>,
) -> Result<BTreeMap<String, ContentDigest>, String> {
    let programs = match (start.source, start.build) {
        (
            WorkerSource::Binary {
                host_path,
                executable,
                ..
            },
            _,
        ) => {
            let path = Path::new(host_path).join(executable);
            // A link can lead out of what the identity of the package covers.
            let regular = std::fs::symlink_metadata(&path).is_ok_and(|about| about.is_file());
            let Some(bytes) = regular.then(|| std::fs::read(&path).ok()).flatten() else {
                return Ok(BTreeMap::new());
            };
            programs(Ran::Binary(&ContentDigest::of(&bytes)))
        }
        (
            WorkerSource::Local {
                run_override: None, ..
            },
            Some(build),
        ) => programs(Ran::Image {
            build_id: &build.build_id,
            source: start.package,
        }),
        // It runs what its scripts say, which Compose cannot name.
        _ => return Ok(BTreeMap::new()),
    };
    let loader = |name: &&String| {
        ["LD_", "DYLD_", "GLIBC_", "GCONV_", "MALLOC_"]
            .iter()
            .any(|prefix| name.starts_with(prefix))
    };
    match start.env.keys().find(loader) {
        Some(name) if !programs.is_empty() => {
            Err(format!("{name} can load other code into its program"))
        }
        _ => Ok(programs),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    type Programs = BTreeMap<String, ContentDigest>;

    fn some() -> Programs {
        let program = ContentDigest::of(b"lean");
        BTreeMap::from([("state::compare-and-set".to_owned(), program)])
    }

    /// Knows one binary, and one image of one source.
    fn known(ran: Ran<'_>) -> Programs {
        let is = match ran {
            Ran::Binary(binary) => *binary == ContentDigest::of(b"the binary"),
            Ran::Image { build_id, source } => {
                build_id == "sha256:image" && *source == ContentDigest::of(b"the source")
            }
        };
        if is { some() } else { Programs::new() }
    }

    fn binary(folder: &tempfile::TempDir, env: &[&str]) -> Result<Programs, String> {
        let source = WorkerSource::Binary {
            package: "state".into(),
            host_path: folder.path().display().to_string(),
            executable: "state".into(),
        };
        let env = env.iter().map(|name| (name.to_string(), "x".to_owned()));
        let start = Started {
            source: &source,
            build: None,
            env: &env.collect(),
            package: &ContentDigest::of(b"the package"),
        };
        vouched(&start, known)
    }

    #[test]
    fn a_binary_is_known_by_its_bytes() {
        let folder = tempfile::tempdir().unwrap();
        assert_eq!(binary(&folder, &[]), Ok(Programs::new()), "no binary");
        std::fs::write(folder.path().join("state"), "the binary").unwrap();
        assert_eq!(binary(&folder, &[]), Ok(some()));
        std::fs::write(folder.path().join("state"), "the binary, and more").unwrap();
        assert_eq!(binary(&folder, &[]), Ok(Programs::new()));
    }

    #[test]
    fn a_folder_is_known_by_its_image_and_its_source() {
        let started = |build: Option<&str>, source: &[u8], run_override: Option<&str>| {
            let local = WorkerSource::Local {
                host_path: "/srv/state".into(),
                run_override: run_override.map(str::to_owned),
            };
            let build = build.map(|build_id| WorkerBuildRef {
                build_id: build_id.into(),
                build_dir: "/srv/.iii/build/state".into(),
            });
            let start = Started {
                source: &local,
                build: build.as_ref(),
                env: &BTreeMap::new(),
                package: &ContentDigest::of(source),
            };
            vouched(&start, known).unwrap()
        };
        assert_eq!(started(Some("sha256:image"), b"the source", None), some());
        // Another image, a source that changed after the build, no build, and another command.
        for other in [
            started(Some("sha256:other"), b"the source", None),
            started(Some("sha256:image"), b"a newer source", None),
            started(None, b"the source", None),
            started(Some("sha256:image"), b"the source", Some("./other")),
        ] {
            assert_eq!(other, Programs::new());
        }
    }

    #[test]
    fn a_variable_that_loads_code_is_refused() {
        let folder = tempfile::tempdir().unwrap();
        std::fs::write(folder.path().join("state"), "the binary").unwrap();
        for name in ["LD_PRELOAD", "DYLD_INSERT_LIBRARIES", "GLIBC_TUNABLES"] {
            assert!(binary(&folder, &[name]).unwrap_err().contains(name));
        }
        assert_eq!(binary(&folder, &["III_TOKEN"]), Ok(some()));
    }

    #[cfg(unix)]
    #[test]
    fn a_link_is_not_followed() {
        let (folder, outside) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        std::fs::write(outside.path().join("state"), "the binary").unwrap();
        let link = folder.path().join("state");
        std::os::unix::fs::symlink(outside.path().join("state"), link).unwrap();
        assert_eq!(binary(&folder, &[]), Ok(Programs::new()));
    }
}
