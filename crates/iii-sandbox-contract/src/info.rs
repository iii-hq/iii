// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0.

//! Contract version and the `adapter::info` handshake types.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

pub const CONTRACT_MAJOR: u32 = 1;
pub const CONTRACT_MINOR: u32 = 8;

/// `worker::*` accepts a token scoped to one VM, [`crate::scoped_auth_token`], besides the
/// project token. Since contract 1.2.
pub const FEATURE_SCOPED_AUTH: &str = "worker.scoped_auth";
/// The adapter stops a VM whose last log follower is gone and that no client reattaches to
/// within its grace. Since contract 1.2.
pub const FEATURE_LEASE: &str = "worker.lease";
/// `worker::logs` honours [`crate::WorkerLogsRequest::from_end`]. Since contract 1.2.
pub const FEATURE_LOGS_FROM_END: &str = "worker.logs_from_end";
/// `worker::build`, and `worker::start` booting the image it built. Since contract 1.3.
///
/// An adapter advertises it only when it can boot a build (overlay mode); `sandbox-libkrun` in
/// legacy mode (`III_ROOTFS_MODE=legacy`, or a build without an embedded iii-init) does not.
pub const FEATURE_BUILD: &str = "worker.build";
/// `worker::build` of a [`crate::WorkerSource::Binary`] with
/// [`crate::WorkerBuildRequest::base_image`], and `worker::start` booting it with `build`. Since
/// contract 1.4.
///
/// An adapter advertises it only together with [`FEATURE_BUILD`].
pub const FEATURE_BINARY: &str = "worker.binary";
/// `worker::destroy` keeps the VM's data unless [`crate::WorkerDestroyRequest::prune`] is set.
/// Since contract 1.4.
pub const FEATURE_PRUNE: &str = "worker.prune";
/// `network::set` and `network::events`: the policy of a sandbox's network, and the record of what
/// its guest tried to reach (see [`crate::NetworkPolicy`]). Since contract 1.5.
pub const FEATURE_NETWORK_POLICY: &str = "network.policy";
/// `worker::build` and `worker::start` take `mounts`: host folders the guest sees (see
/// [`crate::WorkerMount`]). Since contract 1.6.
pub const FEATURE_MOUNTS: &str = "worker.mounts";
/// The adapter can enforce a production worker seal before starting worker code and can
/// report refused connections for the exact instance. Contract 1.8 defines the wire types;
/// only an adapter implementing the whole capability may advertise it.
pub const FEATURE_WORKER_SEAL: &str = "worker.seal";

/// The boundary of a microVM. The default of an adapter before contract 1.7, which makes no other.
pub const BOUNDARY_VM: &str = "vm";
/// The boundary of a jail: Linux namespaces on the host's kernel, with the same network policy as
/// a VM. Since contract 1.7.
pub const BOUNDARY_JAIL: &str = "jail";

/// Contract version. A different major is incompatible (S302); a minor only adds fields.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ContractVersion {
    pub major: u32,
    pub minor: u32,
}

impl ContractVersion {
    pub const CURRENT: Self = Self {
        major: CONTRACT_MAJOR,
        minor: CONTRACT_MINOR,
    };
}

/// Request of `<adapter>::adapter::info` and `sandbox::adapter::info`; carries no fields.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct AdapterInfoRequest {}

/// Reply of `<adapter>::adapter::info`.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct AdapterInfo {
    /// The adapter's name, e.g. `"sandbox-libkrun"`.
    pub adapter: String,
    pub adapter_version: String,
    /// The contract version the adapter implements.
    pub contract: ContractVersion,
    /// What the adapter implements beyond the base contract, e.g. [`FEATURE_SCOPED_AUTH`].
    /// Since contract 1.2; an older adapter sends none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub features: Vec<String>,
    /// The boundaries that `sandbox::create` makes on this host now, such as [`BOUNDARY_VM`] and
    /// [`BOUNDARY_JAIL`]; the first is the default, for a create without `boundary`. Empty when
    /// the host can make none. Since contract 1.7; an older adapter sends none, and makes VMs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub boundaries: Option<Vec<String>>,
    /// The grants one sealed run takes; sent with [`FEATURE_WORKER_SEAL`]. An adapter that sends
    /// none takes [`SealLimits::FIRST_RELEASE`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seal_limits: Option<SealLimits>,
    /// Why this host cannot seal a worker now, as plain text, such as `"cgroup: no delegated
    /// cgroup v2 parent with cpu memory pids"`; sent without [`FEATURE_WORKER_SEAL`]. A
    /// diagnostic only: [`Self::supports_worker_seal`] does not read it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seal_unavailable: Option<Vec<String>>,
    /// Why a sealed start on this host runs in a jail and not in a VM, as plain text: the VM's
    /// first failed check, such as `"missing KVM device"`, or the signed door's reason for its
    /// role `vmm`; sent with [`FEATURE_WORKER_SEAL`] exactly then. A diagnostic only. Since
    /// contract 1.8; an older adapter sends none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seal_vm_unavailable: Option<String>,
}

/// The grants of [`crate::WorkerSeal::mounts`] one sealed run takes. A file grant is read-only or
/// writable; a folder grant is read-only, or writable when [`Self::writable_folders`] says so.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SealLimits {
    /// Most file grants. Absent or `null`: no fixed cap; the host is the limit.
    #[serde(default)]
    pub files: Option<u32>,
    /// Most folder grants. Absent or `null`: no fixed cap; the host is the limit.
    #[serde(default)]
    pub folders: Option<u32>,
    /// Whether one run takes folder and file grants together. Absent: `false`.
    #[serde(default)]
    pub mixed: bool,
    /// Whether a folder grant can be writable. Absent: `false`.
    #[serde(default)]
    pub writable_folders: bool,
}

impl SealLimits {
    /// What an adapter that states no limits takes: one read-only folder alone, or up to 64
    /// files.
    pub const FIRST_RELEASE: Self = Self {
        files: Some(64),
        folders: Some(1),
        mixed: false,
        writable_folders: false,
    };
}

impl AdapterInfo {
    /// Whether the adapter announced `feature`.
    pub fn supports(&self, feature: &str) -> bool {
        self.features.iter().any(|announced| announced == feature)
    }

    /// Sealed starts require both the compatible contract and an explicit capability. Old
    /// adapters may ignore unknown fields on ordinary start; never use it as a fallback.
    pub fn supports_worker_seal(&self) -> bool {
        self.contract.major == CONTRACT_MAJOR
            && self.contract.minor >= 8
            && self.supports(FEATURE_WORKER_SEAL)
    }

    /// Whether `sandbox::create` makes `boundary` here: a listed one, or a VM from an adapter
    /// before contract 1.7.
    pub fn offers(&self, boundary: &str) -> bool {
        match &self.boundaries {
            Some(listed) => listed.iter().any(|offered| offered == boundary),
            None => boundary == BOUNDARY_VM,
        }
    }

    /// The grants one sealed run of this adapter takes.
    pub fn seal_mount_limits(&self) -> SealLimits {
        self.seal_limits.unwrap_or(SealLimits::FIRST_RELEASE)
    }

    /// The boundary of a `sandbox::create` without `boundary`; `None` when the host can make none.
    pub fn default_boundary(&self) -> Option<&str> {
        match &self.boundaries {
            Some(listed) => listed.first().map(String::as_str),
            None => Some(BOUNDARY_VM),
        }
    }
}

/// Reply of `sandbox::adapter::info`, which the router answers itself.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct RouterInfo {
    /// The bound adapter; `None` when no adapter is bound.
    pub adapter: Option<String>,
    /// The adapter's function namespace; `None` when no adapter is bound.
    pub namespace: Option<String>,
    /// The engine's own `ContractVersion::CURRENT`.
    pub contract: ContractVersion,
    /// The adapter's own info; `None` when unbound, or when the adapter is not connected
    /// or does not answer within 2 s.
    pub info: Option<AdapterInfo>,
}
