// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! Who found out what an `interface.json` says. The file is the word of who wrote it, and anybody
//! can write it: only with a proof does it count above `self-declared`.
//!
//! ```text
//! fx::check ─ ran the cases ─► ~/.iii/proofs/<sha256 of interface.json>
//! iiic      ─ compiled it ───► <project>/.iii/lang/built/<sha256 of the program>   (seal/native.rs)
//!                   both signed with the token of the user
//! start ─► the files that are there now have one ─► the ceiling of their source (trust.rs)
//!          else                                  ─► self-declared
//! ```
//!
//! The source and the program are looked at again at each start: a proof is of them, and a worker
//! that changed since is one that nobody looked at.

use std::path::{Path, PathBuf};

use iii_compose_base::operator::{is_signed, operator_token, sign};
use sha2::{Digest, Sha256};

use super::target::INTERFACE_FILE;
use crate::config::{ComposeFile, Container, WorkerSource};
use crate::fx::trust::{Ceiling, ceiling};

const CHECKED: &str = "fx::check";
const COMPILED: &str = "iiic";

pub(crate) fn sha256(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

fn checked_parts(interface: &str) -> [&str; 3] {
    ["iii.proof/1", CHECKED, interface]
}

/// Whether the compiler of this user made `program` with `interface`, for `worker`. True when there
/// is no user to ask for: nothing of this machine is signed then.
pub(crate) fn is_compiled(
    worker: &str,
    interface: &str,
    key: &str,
    program: &str,
    proof: &str,
) -> bool {
    operator_token().is_none_or(|operator| {
        let parts = ["iii.proof/1", COMPILED, worker, interface, key, program];
        is_signed(&operator, &parts, proof)
    })
}

fn proofs() -> Option<PathBuf> {
    Some(dirs::home_dir()?.join(".iii").join("proofs"))
}

/// Says that `fx::check` ran the cases that this text came from. Without it the worker works as
/// before, and its grades are its own word.
pub(crate) fn note_checked(interface: &str) {
    let (Some(operator), Some(dir)) = (operator_token(), proofs()) else {
        return;
    };
    let sum = sha256(interface.as_bytes());
    let proof = sign(&operator, &checked_parts(&sum));
    let written =
        std::fs::create_dir_all(&dir).and_then(|()| std::fs::write(dir.join(&sum), proof));
    if let Err(error) = written {
        crate::report::daemon_line(
            &format!(
                "warning: fx::check cannot keep its proof in {}: {error}",
                dir.display()
            ),
            true,
        );
    }
}

fn is_checked(folder: &Path, interface: &[u8]) -> bool {
    let sum = sha256(interface);
    let (Some(operator), Some(dir)) = (operator_token(), proofs()) else {
        return false;
    };
    std::fs::read_to_string(dir.join(&sum))
        .is_ok_and(|proof| is_signed(&operator, &checked_parts(&sum), proof.trim()))
        && !matches!(
            super::start::compare_bytes(folder, INTERFACE_FILE, interface),
            super::start::Compared::Stale(_)
        )
}

/// Whether a tool of the user found out what the `interface.json` of `container` says.
fn is_proven(file: &ComposeFile, container: &Container) -> bool {
    let WorkerSource::Path { dir, .. } = &container.worker else {
        // The digest in the lock is of what its author published.
        return true;
    };
    let folder = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.clone());
    let Ok(interface) = std::fs::read(folder.join(INTERFACE_FILE)) else {
        return false;
    };
    is_checked(&folder, &interface) || super::seal::native::made(&folder, &file.base_dir).is_ok()
}

/// The ceiling of `container` as it is now: of its source, when somebody that the user trusts found
/// out what its interface says.
pub(crate) fn ceiling_now(file: &ComposeFile, container: &Container) -> Ceiling {
    match ceiling(container, &file.fx.trusted_authors) {
        Ceiling::Confirmed if !is_proven(file, container) => Ceiling::SelfDeclared,
        ceiling => ceiling,
    }
}
