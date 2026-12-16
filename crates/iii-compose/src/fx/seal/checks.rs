// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! What a compiled seal must also pass before a sealed start (R7 task 6): the mount sets and
//! network limits the adapter takes, and the operator plane, which no seal grants. A refusal
//! names no host, port or path: a value of the seal can come from a secret.

use std::net::{IpAddr, Ipv6Addr};

use iii_sandbox_contract::{
    SEALED_ENGINE_GATEWAY, SealDestination, SealLimits, SealMount, SealMountKind,
};

/// Most destinations the adapter's network seal takes.
pub const MAX_DESTINATIONS: usize = 4096;

/// The engine Compose starts with is not its own: no sealing there.
pub const NEEDS_MANAGED_ENGINE: &str = "FX_SEAL_NEEDS_MANAGED_ENGINE";
/// The adapter is absent, does not answer `adapter::info`, or has no `worker.seal`.
pub const ADAPTER_UNSUPPORTED: &str = "FX_SEAL_ADAPTER_UNSUPPORTED";
/// The seal compiler refused (its diagnostics follow).
pub const NOT_COMPILED: &str = "FX_SEAL_NOT_COMPILED";
/// A writable folder: not in the first release.
pub const WRITABLE_FOLDER: &str = "FX_SEAL_WRITABLE_FOLDER";
/// A mount set the adapter does not take.
pub const MOUNT_SET: &str = "FX_SEAL_MOUNT_SET";
/// The worker needs the `worker-clients` library mount.
pub const LIBRARY: &str = "FX_SEAL_LIBRARY";
/// IPv6, or too many destinations.
pub const NETWORK_LIMIT: &str = "FX_SEAL_NETWORK_LIMIT";
/// A destination that reaches the engine or the host's loopback.
pub const OPERATOR_PLANE: &str = "FX_SEAL_OPERATOR_PLANE";
/// A grant that is, holds or is under a protected project object.
pub const PROTECTED: &str = "FX_SEAL_PROTECTED";
/// No package identity for the worker.
pub const NO_PACKAGE: &str = "FX_SEAL_NO_PACKAGE";
/// The adapter refused the sealed start; no worker code ran.
pub const START_REFUSED: &str = "FX_SEAL_START_REFUSED";
/// The adapter's receipt does not name the start.
pub const RECEIPT: &str = "FX_SEAL_RECEIPT";
/// The package changed between the compile and the receipt.
pub const PACKAGE_CHANGED: &str = "FX_SEAL_PACKAGE_CHANGED";
/// The seal evidence of a running worker was lost.
pub const LOST: &str = "FX_SEAL_LOST";
/// The stop of a sealed run was not confirmed.
pub const STOP_UNCONFIRMED: &str = "FX_SEAL_STOP_UNCONFIRMED";
/// An engine seal control call failed with a code Compose does not name.
pub const CONTROL: &str = "FX_SEAL_CONTROL";

/// The refusals that a retry cannot change: no `restart:` attempt follows them.
pub const PERMANENT: [&str; 11] = [
    NEEDS_MANAGED_ENGINE,
    ADAPTER_UNSUPPORTED,
    NOT_COMPILED,
    WRITABLE_FOLDER,
    MOUNT_SET,
    LIBRARY,
    NETWORK_LIMIT,
    OPERATOR_PLANE,
    PROTECTED,
    NO_PACKAGE,
    STOP_UNCONFIRMED,
];

/// Why a sealed start does not go on. `code` is one of the constants of this module or an
/// engine control code; `reason` holds no value of the seal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal {
    pub code: &'static str,
    pub reason: String,
}

impl Refusal {
    pub fn new(code: &'static str, reason: impl Into<String>) -> Self {
        Self {
            code,
            reason: reason.into(),
        }
    }
}

/// The mount sets the adapter takes: up to its [`SealLimits`] of files and folders, mixed only
/// when it says so. An adapter that states no limits takes one folder alone, or up to 64 files.
/// A writable folder is never granted (B10).
pub fn mount_set(mounts: &[SealMount], limits: &SealLimits) -> Result<(), Refusal> {
    let folders = mounts
        .iter()
        .filter(|mount| mount.kind == SealMountKind::Directory);
    if folders.clone().any(|folder| !folder.read_only) {
        return Err(Refusal::new(
            WRITABLE_FOLDER,
            "an effect writes or deletes in a folder, and a sealed worker gets no writable \
             folder; run it without fx.sealed",
        ));
    }
    let folders = folders.count();
    let files = mounts.len() - folders;
    let over = |count: usize, cap: u32| u32::try_from(count).map_or(true, |count| count > cap);
    let mixed = folders > 0 && files > 0 && !limits.mixed;
    if over(folders, limits.folders) || over(files, limits.files) || mixed {
        return Err(Refusal::new(
            MOUNT_SET,
            format!(
                "the seal has {folders} folder(s) and {files} file(s); the sandbox adapter takes \
                 up to {} read-only folder(s) and {} file(s){}",
                limits.folders,
                limits.files,
                if limits.mixed { "" } else { ", not both" }
            ),
        ));
    }
    Ok(())
}

/// The network the adapter takes: IPv4 literals and names, at most [`MAX_DESTINATIONS`].
pub fn network_limits(network: &[SealDestination]) -> Result<(), Refusal> {
    if network.len() > MAX_DESTINATIONS {
        return Err(Refusal::new(
            NETWORK_LIMIT,
            format!(
                "the seal has {} destinations; a sealed worker takes at most {MAX_DESTINATIONS}",
                network.len()
            ),
        ));
    }
    let ipv6 = network
        .iter()
        .filter(|destination| destination.host.as_str().parse::<Ipv6Addr>().is_ok())
        .count();
    if ipv6 > 0 {
        return Err(Refusal::new(
            NETWORK_LIMIT,
            format!(
                "{ipv6} destination(s) of the seal are IPv6; a sealed worker reaches IPv4 only"
            ),
        ));
    }
    Ok(())
}

/// No destination but `engine` reaches the engine or the host's loopback: not the gateway at
/// any port, not a loopback or unspecified address, not `localhost`, and not a port of a
/// listener of the engine other than the sealed one, on any host (the main listener binds every
/// address by default, and a name can resolve to the host).
pub fn operator_plane(
    network: &[SealDestination],
    engine: &SealDestination,
    listener_ports: &[u16],
) -> Result<(), Refusal> {
    let reserved = network
        .iter()
        .filter(|destination| !(destination.host == engine.host && destination.port == engine.port))
        .filter(|destination| {
            let host = destination.host.as_str();
            host == SEALED_ENGINE_GATEWAY
                || host == "localhost"
                || host.ends_with(".localhost")
                || host
                    .parse::<IpAddr>()
                    .is_ok_and(|ip| ip.is_loopback() || ip.is_unspecified())
                || listener_ports.contains(&destination.port.get())
        })
        .count();
    if reserved > 0 {
        return Err(Refusal::new(
            OPERATOR_PLANE,
            format!(
                "{reserved} destination(s) of the seal reach the engine or the host's loopback; \
                 a sealed worker reaches the engine through its sealed listener only"
            ),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU16;

    use iii_sandbox_contract::{SealHost, sealed_engine_destination};

    use super::*;

    fn to(host: &str, port: u16) -> SealDestination {
        SealDestination {
            host: SealHost::try_from(host.to_string()).unwrap(),
            port: NonZeroU16::new(port).unwrap(),
        }
    }

    fn mount(kind: SealMountKind, read_only: bool, n: usize) -> SealMount {
        SealMount {
            host_path: format!("/srv/app/data/{n}"),
            guest_path: format!("/srv/app/data/{n}"),
            kind,
            read_only,
        }
    }

    const OLD: SealLimits = SealLimits::FIRST_RELEASE;
    const CAPS: SealLimits = SealLimits {
        files: 1024,
        folders: 32,
        mixed: true,
    };

    fn many(kind: SealMountKind, read_only: bool, count: usize) -> Vec<SealMount> {
        (0..count).map(|n| mount(kind, read_only, n)).collect()
    }

    #[test]
    fn a_writable_folder_is_refused_with_or_without_limits() {
        for limits in [OLD, CAPS] {
            let error =
                mount_set(&[mount(SealMountKind::Directory, false, 0)], &limits).unwrap_err();
            assert_eq!(error.code, WRITABLE_FOLDER);
        }
    }

    #[test]
    fn without_limits_two_folders_or_a_folder_and_files_are_refused() {
        let folder = mount(SealMountKind::Directory, true, 0);
        let file = mount(SealMountKind::File, false, 1);
        for set in [
            vec![folder.clone(), mount(SealMountKind::Directory, true, 2)],
            vec![folder.clone(), file.clone()],
        ] {
            assert_eq!(mount_set(&set, &OLD).unwrap_err().code, MOUNT_SET);
        }
        mount_set(&[], &OLD).unwrap();
        mount_set(&[folder], &OLD).unwrap();
        mount_set(&[file], &OLD).unwrap();
    }

    #[test]
    fn without_limits_more_than_64_files_are_refused() {
        let files = many(SealMountKind::File, true, 65);
        mount_set(&files[..64], &OLD).unwrap();
        assert_eq!(mount_set(&files, &OLD).unwrap_err().code, MOUNT_SET);
    }

    #[test]
    fn advertised_limits_take_folders_and_files_mixed_up_to_the_caps() {
        let mut mixed = many(SealMountKind::Directory, true, 32);
        mixed.extend(many(SealMountKind::File, false, 1024));
        mount_set(&mixed, &CAPS).unwrap();
        let mut folders = many(SealMountKind::Directory, true, 33);
        assert_eq!(mount_set(&folders, &CAPS).unwrap_err().code, MOUNT_SET);
        folders.truncate(2);
        mount_set(&folders, &CAPS).unwrap();
        let files = many(SealMountKind::File, true, 1025);
        assert_eq!(mount_set(&files, &CAPS).unwrap_err().code, MOUNT_SET);
        // An adapter that takes more files than 64 but no mixing.
        let unmixed = SealLimits {
            mixed: false,
            ..CAPS
        };
        let error = mount_set(&mixed[30..40], &unmixed).unwrap_err();
        assert_eq!(error.code, MOUNT_SET);
        assert!(error.reason.contains("not both"), "{error:?}");
        mount_set(&mixed[40..140], &unmixed).unwrap();
    }

    #[test]
    fn ipv6_and_too_many_destinations_are_refused() {
        network_limits(&[to("api.example.com", 443), to("10.0.0.2", 5432)]).unwrap();
        let error = network_limits(&[to("2001:db8::1", 443)]).unwrap_err();
        assert_eq!(error.code, NETWORK_LIMIT);
        assert!(!error.reason.contains("2001"), "{error:?}");
        let many: Vec<_> = (0..=MAX_DESTINATIONS)
            .map(|n| to("api.example.com", 1 + n as u16))
            .collect();
        assert_eq!(network_limits(&many).unwrap_err().code, NETWORK_LIMIT);
    }

    #[test]
    fn gateway_loopback_localhost_and_main_listener_ports_are_refused() {
        let engine = sealed_engine_destination(NonZeroU16::new(50_001).unwrap());
        let ports = [49_134, 49_135];
        operator_plane(
            &[engine.clone(), to("api.example.com", 443)],
            &engine,
            &ports,
        )
        .unwrap();
        for reserved in [
            to(SEALED_ENGINE_GATEWAY, 49_134),
            to(SEALED_ENGINE_GATEWAY, 5432),
            to("127.0.0.1", 50_001),
            to("127.1.2.3", 80),
            to("0.0.0.0", 80),
            to("::1", 80),
            to("localhost", 5432),
            to("db.localhost", 5432),
            to("192.168.1.10", 49_134),
            to("engine.example.com", 49_135),
        ] {
            let error =
                operator_plane(&[engine.clone(), reserved.clone()], &engine, &ports).unwrap_err();
            assert_eq!(error.code, OPERATOR_PLANE, "{}", reserved.host.as_str());
            assert!(!error.reason.contains(reserved.host.as_str()));
        }
    }
}
