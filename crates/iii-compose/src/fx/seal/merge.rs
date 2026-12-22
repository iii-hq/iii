// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! One list of mounts from the grants of every item, in one order whatever the order of the
//! items, and the digest of a seal.
//!
//! ```text
//! grants ─ by path ─ file and folder? ─► KindConflict (each item of the path)
//!                  └ read + write ─────► one writable grant
//!        ─ by parts ─ under any file grant ──────► KindConflict
//!                   ├ writable under read-only ──► NestedModeConflict (each writing item)
//!                   ├ under a folder ────────────► dropped: the folder covers it
//!                   └ else ──────────────────────► kept ─ overlaps the library? ► LibraryOverlap
//!                                                    (its guest or its host path)
//! ```

use std::collections::BTreeMap;

use iii_sandbox_contract::{SealDestination, SealMount, SealMountKind, WorkerMount};
use serde::Serialize;
use sha2::{Digest, Sha256};

use super::PathFrom;
use super::diagnostic::{DiagnosticCode, SealDiagnostic};
use super::interface::{At, Entry};
use super::path::{at_or_under, fold, overlap, parts};

/// The tag in front of the bytes of a digest, so the bytes of another format never match.
const DIGEST_TAG: &[u8] = b"iii.fx.seal/1\n";

/// What one item asks for: a host path, as a file or a folder, read-only or writable.
pub(super) struct MountWant {
    pub path: String,
    pub kind: SealMountKind,
    pub writable: bool,
    pub at: At,
    pub from: PathFrom,
    /// The entry of the map that the key is in, for a key with `*`.
    pub entry: Option<Entry>,
}

struct Grant<'a> {
    path: &'a str,
    kind: SealMountKind,
    writable: bool,
    wants: &'a [MountWant],
}

/// The mounts of `wants` and `library`, sorted by guest path. A conflict adds a diagnostic to
/// `problems` for each item it names, so the result does not depend on the order of the items.
pub(super) fn mounts(
    mut wants: Vec<MountWant>,
    library: &[WorkerMount],
    compose_dir: &str,
    problems: &mut Vec<SealDiagnostic>,
) -> Vec<SealMount> {
    wants.sort_by(|a, b| a.path.cmp(&b.path));
    let mut grants = Vec::new();
    for group in wants.chunk_by(|a, b| a.path == b.path) {
        let kind = group[0].kind;
        if group.iter().any(|want| want.kind != kind) {
            report(problems, group.iter(), DiagnosticCode::KindConflict);
            continue;
        }
        grants.push(Grant {
            path: &group[0].path,
            kind,
            writable: group.iter().any(|want| want.writable),
            wants: group,
        });
    }
    // By parts, a folder comes before every path under it.
    grants.sort_by(|a, b| parts(a.path).cmp(&parts(b.path)));
    let mut kept: Vec<&Grant<'_>> = Vec::new();
    for (index, grant) in grants.iter().enumerate() {
        // A path under a file contradicts that file, also when a folder above covers both:
        // checked against every grant, not only the kept ones.
        let under_file = grants[..index]
            .iter()
            .any(|file| file.kind == SealMountKind::File && at_or_under(grant.path, file.path));
        if under_file {
            report(problems, grant.wants.iter(), DiagnosticCode::KindConflict);
            continue;
        }
        // The mode is the nearest kept folder's: a writable folder covers a read-only folder
        // and a writable file inside it alike, so neither is widened.
        let above = kept
            .iter()
            .find(|folder| at_or_under(grant.path, folder.path));
        match above {
            None => kept.push(grant),
            Some(folder) if grant.writable && !folder.writable => report(
                problems,
                grant.wants.iter().filter(|want| want.writable),
                DiagnosticCode::NestedModeConflict,
            ),
            // The folder covers it: a file named at run time inside it (spec section 18).
            Some(_) => {}
        }
    }
    // Guest path = host path: a grant may share neither with the library, which other workers
    // mount too.
    let library_paths: Vec<String> = library
        .iter()
        .flat_map(|mount| {
            [
                fold(compose_dir, &mount.guest_path),
                fold(compose_dir, &mount.host_path),
            ]
        })
        .collect();
    let mut out = Vec::new();
    for grant in kept {
        if library_paths.iter().any(|path| overlap(grant.path, path)) {
            report(problems, grant.wants.iter(), DiagnosticCode::LibraryOverlap);
            continue;
        }
        out.push(SealMount {
            host_path: grant.path.to_string(),
            guest_path: grant.path.to_string(),
            kind: grant.kind,
            read_only: !grant.writable,
        });
    }
    // The library is read-only in every sandbox, a sealed one's too (spec section 7).
    out.extend(library.iter().map(|mount| SealMount {
        host_path: mount.host_path.clone(),
        guest_path: mount.guest_path.clone(),
        kind: SealMountKind::Directory,
        read_only: true,
    }));
    out.sort_by(|a, b| (&a.guest_path, &a.host_path).cmp(&(&b.guest_path, &b.host_path)));
    out.dedup_by(|a, b| a.guest_path == b.guest_path && a.host_path == b.host_path);
    out
}

fn report<'a>(
    problems: &mut Vec<SealDiagnostic>,
    wants: impl Iterator<Item = &'a MountWant>,
    code: DiagnosticCode,
) {
    problems.extend(wants.map(|want| want.at.diagnostic(code.clone(), want.from.key.as_ref())));
}

/// `sha256:<hex>` of the tag and the JSON of `{network, mounts}`, both in their sorted order.
/// It names the configuration of a seal, so it has no `seal_id`: a restart with the same
/// configuration has the same digest.
pub(super) fn digest(network: &[SealDestination], mounts: &[SealMount]) -> String {
    #[derive(Serialize)]
    struct Canonical<'a> {
        network: &'a [SealDestination],
        mounts: &'a [SealMount],
    }
    let mut hasher = Sha256::new();
    hasher.update(DIGEST_TAG);
    // Plain structs of text, numbers and booleans: their JSON cannot fail.
    let bytes = serde_json::to_vec(&Canonical { network, mounts }).unwrap_or_default();
    hasher.update(bytes);
    format!("sha256:{:x}", hasher.finalize())
}

/// The destinations in one order: by host, then port. A repeated one is kept once.
pub(super) fn network(
    destinations: BTreeMap<(String, u16), SealDestination>,
) -> Vec<SealDestination> {
    destinations.into_values().collect()
}
