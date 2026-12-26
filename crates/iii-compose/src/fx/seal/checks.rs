// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! What a compiled seal must also pass before a sealed start (R7 task 6): the mount sets and
//! network limits the adapter takes, and the operator plane, which no seal grants. A value of
//! the seal can come from a secret: a refusal names no path, and no host or port, except the
//! operator plane refusal. That one names the host and port of each destination it refuses,
//! and the env name or configuration key it comes from, so the operator can find it; never the
//! rest of the value (scheme, user, password, path, query, fragment).

use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv6Addr};

use iii_sandbox_contract::{
    SEALED_ENGINE_GATEWAY, SealDestination, SealLimits, SealMount, SealMountKind,
};

use super::{AddressFrom, AddressSources, Network};

/// Most destinations the adapter's network seal takes.
pub const MAX_DESTINATIONS: usize = 4096;

/// The engine Compose starts with is not its own: no sealing there.
pub const NEEDS_MANAGED_ENGINE: &str = "FX_SEAL_NEEDS_MANAGED_ENGINE";
/// The adapter answers `adapter::info` without `worker.seal`.
pub const ADAPTER_UNSUPPORTED: &str = "FX_SEAL_ADAPTER_UNSUPPORTED";
/// The adapter does not answer `adapter::info`: absent, down, or restarting. Not permanent.
pub const ADAPTER_UNAVAILABLE: &str = "FX_SEAL_ADAPTER_UNAVAILABLE";
/// The seal compiler refused (its diagnostics follow).
pub const NOT_COMPILED: &str = "FX_SEAL_NOT_COMPILED";
/// A writable folder, and the adapter grants none.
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
/// The configuration of a sealed start holds a `${VAR}` reference that `config_override`
/// does not write: only the operator's references expand in a sealed start.
pub const CONFIG_REFERENCE: &str = iii_sandbox_contract::FX_SEAL_CONFIG_REFERENCE;
/// Another container of the project resolves to the configuration name of a sealed worker:
/// its starts would write the sealed run's entry.
pub const CONFIG_SHARED: &str = "FX_SEAL_CONFIG_SHARED";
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
/// The sealed workload ended by itself with a code that is not 0, after the adapter gave
/// every event of the run up to that end. A failed run like any other: `restart:` applies.
pub const WORKLOAD_EXITED: &str = "FX_SEAL_WORKLOAD_EXITED";
/// The adapter ended the sealed VM because it used more host memory than its limit allows (the
/// macOS memory watchdog). A failed run like any other: `restart:` applies.
pub const MEMORY_LIMIT: &str = iii_sandbox_contract::FX_SEAL_MEMORY_LIMIT;
/// The stop of a sealed run was not confirmed.
pub const STOP_UNCONFIRMED: &str = "FX_SEAL_STOP_UNCONFIRMED";
/// An engine seal control call failed with a code Compose does not name.
pub const CONTROL: &str = "FX_SEAL_CONTROL";
/// The worker does not run as a sealed start boots it: the code of the same rule at validation.
pub const NEEDS_VM: &str = "FX_SEALED_NEEDS_VM";
/// A sealed container sets an `III_*` variable, which only Compose and the adapter set.
pub const RESERVED_ENV: &str = "FX_SEALED_RESERVED_ENV";
/// The engine did not take the final evidence of a run, which may hold a breach.
pub const EVIDENCE_UNDELIVERED: &str = "FX_SEAL_EVIDENCE_UNDELIVERED";
/// The engine's code for a breach it holds in memory only: it could not write it to disk.
pub const BREACH_NOT_PERSISTED: &str = "FX_BREACH_NOT_PERSISTED";

/// The refusals that a retry cannot change: no `restart:` attempt follows them. One is not a
/// seal's: [`crate::fx::trust::TIERS_NOT_APPLIED`].
pub const PERMANENT: [&str; 18] = [
    NEEDS_MANAGED_ENGINE,
    ADAPTER_UNSUPPORTED,
    NOT_COMPILED,
    WRITABLE_FOLDER,
    MOUNT_SET,
    LIBRARY,
    NETWORK_LIMIT,
    OPERATOR_PLANE,
    PROTECTED,
    CONFIG_REFERENCE,
    CONFIG_SHARED,
    NO_PACKAGE,
    STOP_UNCONFIRMED,
    NEEDS_VM,
    RESERVED_ENV,
    EVIDENCE_UNDELIVERED,
    BREACH_NOT_PERSISTED,
    crate::fx::trust::TIERS_NOT_APPLIED,
];

/// Why a sealed start does not go on. `code` is one of the constants of this module or an
/// engine control code; `reason` holds no value of the seal, but the host and port of each
/// destination of an [`OPERATOR_PLANE`] refusal.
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

/// The mount sets the adapter takes: within the caps of its [`SealLimits`] that it states,
/// writable folders only when it says so, and folders and files together only when it says so.
/// An adapter that states no limits takes one read-only folder alone, or up to 64 files.
pub fn mount_set(mounts: &[SealMount], limits: &SealLimits) -> Result<(), Refusal> {
    let folders = mounts
        .iter()
        .filter(|mount| mount.kind == SealMountKind::Directory);
    if !limits.writable_folders && folders.clone().any(|folder| !folder.read_only) {
        return Err(Refusal::new(
            WRITABLE_FOLDER,
            "an effect writes or deletes in a folder, and this sandbox adapter grants no \
             writable folder to a sealed worker; update the adapter, or run the worker without \
             fx.sealed",
        ));
    }
    let folders = folders.count();
    let files = mounts.len() - folders;
    let over = |count: usize, cap: Option<u32>| {
        cap.is_some_and(|cap| u32::try_from(count).map_or(true, |count| count > cap))
    };
    let mixed = folders > 0 && files > 0 && !limits.mixed;
    if over(folders, limits.folders) || over(files, limits.files) || mixed {
        let cap = |cap: Option<u32>| {
            cap.map_or("any number of".to_string(), |cap| format!("up to {cap}"))
        };
        return Err(Refusal::new(
            MOUNT_SET,
            format!(
                "the seal has {folders} folder(s) and {files} file(s); the sandbox adapter takes \
                 {} folder(s) and {} file(s){}",
                cap(limits.folders),
                cap(limits.files),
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

/// Most refused destinations that an operator plane refusal lists; it counts the others.
pub(super) const MAX_LISTED: usize = 8;
/// Most sources of one refused destination that the refusal names; it counts the others.
const MAX_SOURCES: usize = 4;

/// The IP address `host` is, if any; an IPv4 address written as IPv6 is that IPv4 address.
fn ip_of(host: &str) -> Option<IpAddr> {
    host.parse::<IpAddr>().ok().map(|ip| ip.to_canonical())
}

pub(super) fn is_loopback(host: &str) -> bool {
    host == "localhost"
        || host.ends_with(".localhost")
        || ip_of(host).is_some_and(|ip| ip.is_loopback())
}

pub(super) fn is_unspecified(host: &str) -> bool {
    ip_of(host).is_some_and(|ip| ip.is_unspecified())
}

/// Why a destination other than `engine` reaches the engine or the host's loopback, or `None`.
fn plane_reason(
    destination: &SealDestination,
    engine: &SealDestination,
    listener_ports: &[u16],
) -> Option<&'static str> {
    let host = destination.host.as_str();
    if destination.host == engine.host && destination.port == engine.port {
        None
    } else if host == SEALED_ENGINE_GATEWAY {
        Some("the engine gateway of a sealed guest")
    } else if is_loopback(host) {
        Some("the host's loopback")
    } else if is_unspecified(host) {
        Some("an unspecified address, which reaches the host")
    } else if listener_ports.contains(&destination.port.get()) {
        Some("a listener port of the engine")
    } else {
        None
    }
}

/// `host:port`, with an IPv6 host in brackets.
pub(super) fn place(host: &str, port: u16) -> String {
    if host.contains(':') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

/// The first [`MAX_SOURCES`] of `names`, then a count of the others.
pub(super) fn listed(names: impl ExactSizeIterator<Item = String>) -> String {
    let more = names.len().saturating_sub(MAX_SOURCES);
    let mut shown: Vec<String> = names.take(MAX_SOURCES).collect();
    if more > 0 {
        shown.push(format!("{more} more"));
    }
    shown.join(", ")
}

/// Takes out of `network` each destination that [`operator_plane`] would refuse and that only
/// defaults of keys the operator did not set give, and says why for each. One that the operator
/// set too, or that `interface.json` writes, stays, and so does the engine's.
pub(super) fn close_defaults(
    network: &mut Network,
    sources: &mut AddressSources,
    engine: &SealDestination,
    listener_ports: &[u16],
) -> BTreeMap<(String, u16), &'static str> {
    let mut closed = BTreeMap::new();
    network.retain(|at, destination| {
        let Some(reason) = plane_reason(destination, engine, listener_ports) else {
            return true;
        };
        // A destination with no known source stays, for the refusal.
        let only_defaults = sources
            .get(at)
            .is_some_and(|from| !from.is_empty() && from.iter().all(|f| f.unset_key().is_some()));
        if only_defaults {
            sources.remove(at);
            closed.insert(at.clone(), reason);
        }
        !only_defaults
    });
    closed
}

/// No destination but `engine` reaches the engine or the host's loopback: not the gateway at
/// any port, not a loopback or unspecified address, not `localhost`, and not a port of a
/// listener of the engine other than the sealed one, on any host (the main listener binds every
/// address by default, and a name can resolve to the host). The refusal names each such
/// destination by its host and port, with where it comes from in `sources`.
pub fn operator_plane(
    network: &[SealDestination],
    sources: &AddressSources,
    engine: &SealDestination,
    listener_ports: &[u16],
) -> Result<(), Refusal> {
    let reserved: Vec<String> = network
        .iter()
        .filter_map(|destination| {
            let why = plane_reason(destination, engine, listener_ports)?;
            let (host, port) = (destination.host.as_str(), destination.port.get());
            let from = sources
                .get(&(host.to_string(), port))
                .filter(|from| !from.is_empty())
                .map(|from| format!(" from {}", listed(from.iter().map(AddressFrom::to_string))))
                .unwrap_or_default();
            Some(format!("{}{from} ({why})", place(host, port)))
        })
        .collect();
    if reserved.is_empty() {
        return Ok(());
    }
    let mut listed = reserved[..reserved.len().min(MAX_LISTED)].join("; ");
    if reserved.len() > MAX_LISTED {
        listed.push_str(&format!("; and {} more", reserved.len() - MAX_LISTED));
    }
    Err(Refusal::new(
        OPERATOR_PLANE,
        format!(
            "{} destination(s) of the seal reach the engine or the host's loopback: {listed}. \
             A sealed worker reaches the engine through its sealed listener only: set each \
             variable or key above to an address off this host whose port is not a listener port \
             of the engine, remove the variable from the container's environment, or run the \
             worker without fx.sealed",
            reserved.len()
        ),
    ))
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU16;

    use iii_sandbox_contract::{SealHost, sealed_engine_destination};

    use super::*;
    use crate::fx::seal::{AddressFrom, KeyRef};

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
        files: Some(1024),
        folders: Some(32),
        mixed: true,
        writable_folders: false,
    };
    /// A current adapter: no fixed caps, writable folders.
    const OPEN: SealLimits = SealLimits {
        files: None,
        folders: None,
        mixed: true,
        writable_folders: true,
    };

    fn many(kind: SealMountKind, read_only: bool, count: usize) -> Vec<SealMount> {
        (0..count).map(|n| mount(kind, read_only, n)).collect()
    }

    #[test]
    fn a_writable_folder_needs_an_adapter_that_grants_one() {
        let writable = mount(SealMountKind::Directory, false, 0);
        for limits in [OLD, CAPS] {
            let error = mount_set(std::slice::from_ref(&writable), &limits).unwrap_err();
            assert_eq!(error.code, WRITABLE_FOLDER);
        }
        mount_set(std::slice::from_ref(&writable), &OPEN).unwrap();
        let file = mount(SealMountKind::File, false, 1);
        mount_set(&[writable.clone(), file.clone()], &OPEN).unwrap();
        // Writable folders do not lift the mixing rule.
        let unmixed = SealLimits {
            mixed: false,
            ..OPEN
        };
        let error = mount_set(&[writable, file], &unmixed).unwrap_err();
        assert_eq!(error.code, MOUNT_SET);
    }

    #[test]
    fn without_fixed_caps_any_number_of_grants_is_taken() {
        let mut set = many(SealMountKind::Directory, false, 500);
        set.extend(many(SealMountKind::File, true, 5_000));
        mount_set(&set, &OPEN).unwrap();
        // One cap stated, the other open.
        let files_capped = SealLimits {
            files: Some(10),
            ..OPEN
        };
        mount_set(&set[..500], &files_capped).unwrap();
        let error = mount_set(&set, &files_capped).unwrap_err();
        assert_eq!(error.code, MOUNT_SET);
        assert!(
            error.reason.contains("any number of folder(s)"),
            "{error:?}"
        );
        assert!(error.reason.contains("up to 10 file(s)"), "{error:?}");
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
        let none = AddressSources::new();
        operator_plane(
            &[engine.clone(), to("api.example.com", 443)],
            &none,
            &engine,
            &ports,
        )
        .unwrap();
        for (reserved, place, why) in [
            (
                to(SEALED_ENGINE_GATEWAY, 49_134),
                "100.96.0.1:49134",
                "engine gateway",
            ),
            (
                to(SEALED_ENGINE_GATEWAY, 5432),
                "100.96.0.1:5432",
                "engine gateway",
            ),
            (to("127.0.0.1", 50_001), "127.0.0.1:50001", "loopback"),
            (to("127.1.2.3", 80), "127.1.2.3:80", "loopback"),
            (to("0.0.0.0", 80), "0.0.0.0:80", "unspecified"),
            (to("::1", 80), "[::1]:80", "loopback"),
            (to("localhost", 5432), "localhost:5432", "loopback"),
            (to("db.localhost", 5432), "db.localhost:5432", "loopback"),
            (
                to("192.168.1.10", 49_134),
                "192.168.1.10:49134",
                "listener port of the engine",
            ),
            (
                to("engine.example.com", 49_135),
                "engine.example.com:49135",
                "listener port of the engine",
            ),
        ] {
            let error = operator_plane(&[engine.clone(), reserved.clone()], &none, &engine, &ports)
                .unwrap_err();
            assert_eq!(error.code, OPERATOR_PLANE, "{}", reserved.host.as_str());
            assert!(error.reason.starts_with("1 destination(s)"), "{error:?}");
            assert!(error.reason.contains(place), "{error:?}");
            assert!(error.reason.contains(why), "{error:?}");
            // The engine's own grant is not refused, so not named.
            assert!(!error.reason.contains("100.96.0.1:50001"), "{error:?}");
        }
    }

    #[test]
    fn the_operator_plane_refusal_names_each_destination_and_its_source() {
        let engine = sealed_engine_destination(NonZeroU16::new(50_001).unwrap());
        let loopback = to("127.0.0.1", 18_104);
        let listener = to("db.internal", 49_134);
        let sources = AddressSources::from([
            (
                ("127.0.0.1".to_string(), 18_104),
                [
                    AddressFrom::Key(KeyRef::Env("RW_LOOP_URL".into())),
                    AddressFrom::Key(KeyRef::Config("upstream.url".into())),
                ]
                .into(),
            ),
            (
                ("db.internal".to_string(), 49_134),
                [AddressFrom::Default {
                    key: KeyRef::Env("DB".into()),
                    function: "api::f".into(),
                    item: 2,
                }]
                .into(),
            ),
        ]);
        let network = [
            engine.clone(),
            loopback,
            listener,
            to("api.example.com", 443),
        ];
        let error = operator_plane(&network, &sources, &engine, &[49_134]).unwrap_err();
        assert_eq!(error.code, OPERATOR_PLANE);
        assert_eq!(
            error.reason,
            "2 destination(s) of the seal reach the engine or the host's loopback: \
             127.0.0.1:18104 from env RW_LOOP_URL, configuration key `upstream.url` \
             (the host's loopback); db.internal:49134 from the default of env DB (not set) in \
             interface.json, api::f item 2 (a listener port of the engine). A sealed worker \
             reaches the engine through its sealed listener only: set each variable or key above \
             to an address off this host whose port is not a listener port of the engine, remove \
             the variable from the container's environment, or run the worker without fx.sealed"
        );
        assert!(!error.reason.contains("api.example.com"), "{error:?}");
    }

    /// A destination with no known source is never left out.
    #[test]
    fn a_destination_of_no_known_source_stays_for_the_refusal() {
        let engine = sealed_engine_destination(NonZeroU16::new(50_001).unwrap());
        let loopback = to("localhost", 80);
        let mut network = Network::from([(("localhost".to_string(), 80), loopback.clone())]);
        for mut sources in [
            AddressSources::new(),
            AddressSources::from([(("localhost".to_string(), 80), Default::default())]),
        ] {
            assert!(close_defaults(&mut network, &mut sources, &engine, &[]).is_empty());
            assert_eq!(network.len(), 1);
            operator_plane(std::slice::from_ref(&loopback), &sources, &engine, &[]).unwrap_err();
        }
    }

    #[test]
    fn a_long_operator_plane_refusal_lists_eight_and_counts_the_rest() {
        let engine = sealed_engine_destination(NonZeroU16::new(50_001).unwrap());
        let mut network = vec![engine.clone()];
        network.extend((1..=10).map(|port| to("127.0.0.1", 9_000 + port)));
        let error = operator_plane(&network, &AddressSources::new(), &engine, &[]).unwrap_err();
        assert!(error.reason.starts_with("10 destination(s)"), "{error:?}");
        assert!(error.reason.contains("127.0.0.1:9008 "), "{error:?}");
        assert!(!error.reason.contains("127.0.0.1:9009"), "{error:?}");
        assert!(error.reason.contains("; and 2 more."), "{error:?}");
    }

    #[test]
    fn a_name_that_is_not_plain_is_quoted_in_the_refusal() {
        let engine = sealed_engine_destination(NonZeroU16::new(50_001).unwrap());
        let function = "api::f; 127.0.0.1:80 (the host's loopback)".to_string();
        let sources = AddressSources::from([(
            ("localhost".to_string(), 80),
            [
                AddressFrom::Fixed { function, item: 0 },
                AddressFrom::Key(KeyRef::Config("a` b".into())),
            ]
            .into(),
        )]);
        let network = [engine.clone(), to("localhost", 80)];
        let error = operator_plane(&network, &sources, &engine, &[]).unwrap_err();
        assert!(
            error.reason.contains(
                "localhost:80 from configuration key \"a` b\", interface.json, \
                 \"api::f; 127.0.0.1:80 (the host's loopback)\" item 0 (the host's loopback)."
            ),
            "{error:?}"
        );
    }

    #[test]
    fn a_refused_destination_names_four_sources_and_counts_the_rest() {
        let engine = sealed_engine_destination(NonZeroU16::new(50_001).unwrap());
        let from = (0..6)
            .map(|item| AddressFrom::Fixed {
                function: "api::f".into(),
                item,
            })
            .collect();
        let sources = AddressSources::from([(("localhost".to_string(), 80), from)]);
        let network = [engine.clone(), to("localhost", 80)];
        let error = operator_plane(&network, &sources, &engine, &[]).unwrap_err();
        assert!(
            error.reason.contains(
                "localhost:80 from interface.json, api::f item 0, interface.json, api::f item 1, \
                 interface.json, api::f item 2, interface.json, api::f item 3, 2 more \
                 (the host's loopback)"
            ),
            "{error:?}"
        );
    }
}
