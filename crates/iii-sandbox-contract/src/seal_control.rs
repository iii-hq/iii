// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0.

//! Trusted seal control between Compose and the engine (iii fx). Compose binds a sealed run to
//! the worker's connections and relays the adapter's denial pages. No adapter and no guest uses
//! these types: the guest only presents its run token at the engine's private sealed listener.
//!
//! The root of trust is the [`ControlSecret`] that Compose writes on the managed engine's private
//! stdin lifeline ([`EngineBootstrap`]). Every control function needs it. An engine with no
//! bootstrap has no secret, so it refuses every control call and seals nothing.

use std::fmt;
use std::net::SocketAddr;
use std::num::NonZeroU16;
use std::path::PathBuf;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::{SealHost, SealId, WorkerSealEventsResponse, WorkerStartSealedResponse};

/// Creates the binding of a sealed start (state [`SealState::Armed`]).
pub const SEAL_ARM: &str = "engine::fx::seal::arm";
/// Gives the binding the adapter's receipt (state [`SealState::Live`]).
pub const SEAL_READY: &str = "engine::fx::seal::ready";
/// Relays one `worker::seal-events` page and renews the lease.
pub const SEAL_EVENTS: &str = "engine::fx::seal::events";
/// Ends the binding of a run.
pub const SEAL_REVOKE: &str = "engine::fx::seal::revoke";
/// Every control function. A guest connection can call none of them.
pub const SEAL_CONTROL_FUNCTIONS: [&str; 6] = [
    SEAL_ARM,
    SEAL_READY,
    SEAL_EVENTS,
    SEAL_REVOKE,
    crate::PROOF_VOUCH,
    crate::PROOF_WITHDRAW,
];

/// Public: clears the breach of one (namespace, worker). Operator only.
pub const FX_CLEAR_BREACH: &str = "engine::fx::clear-breach";
/// Public read: the active breaches and the last clear of each worker.
pub const FX_BREACHES: &str = "engine::fx::breaches";
/// Event source: one event per refused connection of a sealed run, or one for lost events.
pub const ON_FX_BREACH: &str = "engine::on-fx-breach";

/// The functions in `default` that a sealed connection may call: what an SDK needs to
/// register, stream, log, and read the function and worker lists. Everything else in
/// `default` and every other namespace stays closed, except the functions that workers
/// registered in the run's namespace, [`SEALED_OWN_CONFIGURATION_CALLS`] and
/// [`SEALED_OWN_FUNCTION_CALLS`]. The engine enforces this list; `fx::check` warns from it.
///
/// `engine::workers::list` is a read: a sealed worker sees the connected workers, as any
/// worker does.
pub const SEALED_ENGINE_FUNCTIONS: [&str; 16] = [
    "engine::workers::register",
    "engine::workers::list",
    "engine::channels::create",
    "engine::functions::list",
    "engine::functions::info",
    "engine::fx::check",
    "engine::fx::find",
    crate::PROOF_OFFER,
    "engine::log::info",
    "engine::log::warn",
    "engine::log::error",
    "engine::log::debug",
    "engine::log::trace",
    "engine::baggage::get",
    "engine::baggage::set",
    "engine::baggage::get_all",
];

/// The configuration calls a sealed connection may make, in `default` and of its own entry
/// only (`id` = `III_CONFIG_NAME`): read it, seed its default, and write it. A write holds
/// only the references of `config_override` ([`crate::FX_SEAL_CONFIG_REFERENCE`]), and not
/// through a queue. `configuration::register` and `configuration::migrate` stay closed: a
/// worker seeds through `ensure`, and Compose migrates an entry before the start.
pub const SEALED_OWN_CONFIGURATION_CALLS: [&str; 3] = [
    "configuration::get",
    "configuration::ensure",
    "configuration::set",
];

/// The calls a sealed connection may make, in `default`, about a function that its own run
/// owns now only: `function_id` names it, and `namespace`, when given, is the run's. Not
/// through a queue. A row tells about other workers: the name and connection id of the observing
/// worker, the target and its namespace, and the args, filters, state, counters and policy of the
/// observer. So the engine shows a sealed run no row of a function that another worker owns.
/// `engine::observers::get` and `engine::observers::dispose` stay closed.
pub const SEALED_OWN_FUNCTION_CALLS: [&str; 1] = ["engine::observers::list"];

/// What a worker of `fx::check` may call in `default` past [`SEALED_ENGINE_FUNCTIONS`]. The
/// check binds each worker with [`SealArmRequest::check`], so the lists above hold for it too.
/// Nothing here controls the check: a function that no list names is closed.
pub const CHECK_ENGINE_FUNCTIONS: [&str; 1] = [
    // A read of what `engine::workers::list` and `engine::functions::info` tell.
    "engine::workers::info",
];

/// The functions of the engine that a mock of a case can answer to a worker of `fx::check`. Each
/// one only tells what is on the engine: none registers, writes, or decides what is allowed. A mock
/// opens nothing: one of [`SEALED_OWN_FUNCTION_CALLS`] gets it only for a call that the seal opens.
pub const CHECK_MOCKED_FUNCTIONS: [&str; 5] = [
    "engine::workers::list",
    "engine::workers::info",
    "engine::functions::list",
    "engine::functions::info",
    "engine::observers::list",
];

/// The configuration calls of a worker of `fx::check` past [`SEALED_OWN_CONFIGURATION_CALLS`],
/// of its own entry only too.
pub const CHECK_OWN_CONFIGURATION_CALLS: [&str; 2] = [
    // Compose registers no schema in a check: a worker that registers its own keeps working.
    "configuration::register",
    // The schema of the entry that it can read.
    "configuration::schema",
];

/// The events that a worker of `fx::check` may observe. It cannot call them.
pub const CHECK_ENGINE_EVENTS: [&str; 2] = [
    // They tell that a list changed that the worker can read.
    "engine::on-functions-changed",
    "engine::on-workers-changed",
];

/// A live binding needs a continuous [`SEAL_EVENTS`] page at least this often.
pub const SEAL_LEASE_MS: u64 = 10_000;
/// An armed binding with no [`SEAL_READY`] by then is revoked.
pub const SEAL_ARM_DEADLINE_MS: u64 = 60_000;

/// The engine has no control secret or no sealed listener. Nothing is sealed.
pub const FX_SEAL_UNAVAILABLE: &str = "FX_SEAL_UNAVAILABLE";
/// The control secret is missing or wrong. The answer has no other detail.
pub const FX_SEAL_FORBIDDEN: &str = "FX_SEAL_FORBIDDEN";
/// No binding in a state that accepts the request.
pub const FX_SEAL_UNBOUND: &str = "FX_SEAL_UNBOUND";
/// The worker already has another armed or live run.
pub const FX_SEAL_BUSY: &str = "FX_SEAL_BUSY";
/// The page does not start at the binding's cursor. The run is invalid.
pub const FX_SEAL_GAP: &str = "FX_SEAL_GAP";
/// The request or the receipt does not identify the binding's run.
pub const FX_SEAL_INVALID: &str = "FX_SEAL_INVALID";

/// The breach is kept in memory but the table write failed. Stop the worker and refuse its
/// sealed starts until a write works.
pub const FX_BREACH_NOT_PERSISTED: &str = "FX_BREACH_NOT_PERSISTED";

/// The value of `III_COMPOSE_ENGINE_LIFELINE_STDIN` when the first stdin line is an
/// [`EngineBootstrap`]. With `1`, the engine reads no line.
pub const ENGINE_LIFELINE_BOOTSTRAP: &str = "2";
/// The longest bootstrap line the engine reads, newline included.
pub const ENGINE_BOOTSTRAP_MAX_BYTES: usize = 4096;

/// The first line of the managed engine's private stdin. Never in the environment, on disk or
/// in a log.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EngineBootstrap {
    pub fx: FxBootstrap,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FxBootstrap {
    pub control: ControlSecret,
    /// The private listener for sealed guests. A loopback address: the adapter's proxy dials
    /// it on the host. It is never the main listener.
    pub sealed_listener: SocketAddr,
    /// The breach table: `<compose state dir>/fx-breaches.v1.json`, absolute, in an owner-only
    /// folder that no seal can mount.
    pub breaches: PathBuf,
    /// The engine of `fx::check`: the hash of the token that every other listener asks for.
    /// Only the check's client and its adapter have the token. Without it (every other
    /// engine), those listeners do not ask, and no [`SealArmRequest::check`] is armed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub check_token: Option<TokenHash>,
}

impl FxBootstrap {
    pub fn validate(&self) -> Result<(), String> {
        if !self.sealed_listener.ip().is_loopback() {
            return Err("the sealed listener must be a loopback address".into());
        }
        if !self.breaches.is_absolute() {
            return Err("the breach table path must be absolute".into());
        }
        Ok(())
    }
}

/// 32 random bytes as 64 lowercase hex digits. Debug never shows the value.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "String")]
pub struct ControlSecret(
    #[schemars(regex(pattern = "^[0-9a-f]{64}$"), length(min = 64, max = 64))] String,
);

impl ControlSecret {
    pub fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(hex::encode(bytes))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Compares in constant time for equal lengths.
    pub fn matches(&self, presented: &str) -> bool {
        constant_time_eq(self.0.as_bytes(), presented.as_bytes())
    }
}

impl TryFrom<String> for ControlSecret {
    type Error = &'static str;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        if is_lower_hex(&value, 64) {
            Ok(Self(value))
        } else {
            Err("control_token must be 64 lowercase hexadecimal digits")
        }
    }
}

impl fmt::Debug for ControlSecret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ControlSecret(<redacted>)")
    }
}

/// The SHA-256 of a run token, as 64 lowercase hex digits. The engine keeps only this; the guest
/// presents the token as its `Authorization: Bearer` at the sealed listener.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "String")]
pub struct TokenHash(
    #[schemars(regex(pattern = "^[0-9a-f]{64}$"), length(min = 64, max = 64))] String,
);

impl TokenHash {
    pub fn of(token: &str) -> Self {
        Self(hex::encode(Sha256::digest(token.as_bytes())))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for TokenHash {
    type Error = &'static str;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        if is_lower_hex(&value, 64) {
            Ok(Self(value))
        } else {
            Err("token_hash must be 64 lowercase hexadecimal digits")
        }
    }
}

/// `sha256:` and 64 lowercase hex digits: a package identity or a seal generation.
#[derive(
    Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize, JsonSchema,
)]
#[serde(try_from = "String")]
pub struct ContentDigest(
    #[schemars(regex(pattern = "^sha256:[0-9a-f]{64}$"), length(min = 71, max = 71))] String,
);

impl ContentDigest {
    pub fn of(bytes: &[u8]) -> Self {
        Self(format!("sha256:{}", hex::encode(Sha256::digest(bytes))))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for ContentDigest {
    type Error = &'static str;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        if value
            .strip_prefix("sha256:")
            .is_some_and(|digest| is_lower_hex(digest, 64))
        {
            Ok(Self(value))
        } else {
            Err("a digest must be sha256: and 64 lowercase hexadecimal digits")
        }
    }
}

/// [`SEAL_ARM`]. One armed or live run per (namespace, worker).
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SealArmRequest {
    pub control_token: ControlSecret,
    pub namespace: String,
    /// The Compose container key, the guest's `III_WORKER_NAME`.
    pub worker: String,
    pub seal_id: SealId,
    /// The digest of the compiled seal.
    pub generation: ContentDigest,
    /// The package identity before the start.
    pub package: ContentDigest,
    pub token_hash: TokenHash,
    /// The operator's fx (the value Compose computes for `III_FX`). Its ceiling caps every
    /// connection of the run; its tiers replace the guest's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fx: Option<Value>,
    /// The guest's `III_CONFIG_NAME`. The bound connection may reach this one configuration
    /// entry, and no other: `configuration::get`, `configuration::ensure` and
    /// `configuration::set` with this `id`, and an observer of `configuration::on-updated` held
    /// to its events. Not the name of an engine module.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config_name: Option<String>,
    /// The strings of the operator's `config_override` that hold a `${VAR}` reference, at their
    /// paths. A `configuration::get` of the entry by the bound connection is refused when the
    /// value holds any other reference, and a `configuration::set` of a value that holds any
    /// other. Absent: no reference expands, and a value with a reference is not written.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config_references: Option<Vec<crate::ConfigReference>>,
    /// A worker of a run of `fx::check`, not a sealed run: the token says which worker a
    /// connection is, and holds it to the lists of the seal and of the check
    /// ([`CHECK_ENGINE_FUNCTIONS`]). The binding stays [`SealState::Armed`] until the engine
    /// ends, so it is never evidence of a seal. Only an engine with
    /// [`FxBootstrap::check_token`] arms one.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub check: bool,
    /// The operator's `config_override`. The engine merges it over the entry in each answer to
    /// the bound connection, as the entry can change during the run. Absent: there is none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config_override: Option<ConfigOverride>,
}

/// A `config_override`. It can hold a password: Debug never shows the value.
#[derive(Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(transparent)]
pub struct ConfigOverride(pub Value);

impl fmt::Debug for ConfigOverride {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ConfigOverride(<redacted>)")
    }
}

/// [`SEAL_READY`].
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SealReadyRequest {
    pub control_token: ControlSecret,
    pub namespace: String,
    pub worker: String,
    /// The package identity after the start.
    pub package: ContentDigest,
    /// The adapter's `worker::start-sealed` answer, unchanged.
    pub receipt: WorkerStartSealedResponse,
}

/// [`SEAL_EVENTS`].
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SealEventsRequest {
    pub control_token: ControlSecret,
    pub namespace: String,
    pub worker: String,
    /// The `after` of the `worker::seal-events` request that returned `page`.
    pub after: u64,
    /// The adapter's answer, unchanged.
    pub page: WorkerSealEventsResponse,
    /// The one page read after the run was revoked, for the refusals flushed during the stop.
    /// It records breaches only: it never makes a run live. Accepted once, after a `revoke`,
    /// at the cursor.
    #[serde(default, rename = "final", skip_serializing_if = "std::ops::Not::not")]
    pub last: bool,
}

/// [`SEAL_REVOKE`].
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SealRevokeRequest {
    pub control_token: ControlSecret,
    pub namespace: String,
    pub worker: String,
    pub seal_id: SealId,
    pub reason: SealRevokeReason,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum SealRevokeReason {
    /// Compose stopped the worker.
    Stop,
    /// The sealed start failed.
    Failed,
    /// The worker restarts with another configuration.
    Reconfigure,
    /// Compose lost the run (adapter restart, `worker::seal-events` failure). The run is invalid.
    Lost,
}

/// The state of a binding. Only [`SealState::Live`] is evidence that the run is sealed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum SealState {
    Armed,
    Live,
    /// No continuous page within the lease, or the control connection closed.
    Suspended,
    /// A gap, a page for another run, or lost events. Terminal for the run.
    Invalid,
    Revoked,
}

/// The answer of every control function.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SealControlResponse {
    pub state: SealState,
    /// The next `after`, from [`SEAL_EVENTS`] only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<u64>,
    /// Whether the worker is breached after this call. Its functions count as Unknown.
    #[serde(default)]
    pub breached: bool,
}

/// The payload of [`ON_FX_BREACH`]: one refused connection (`host`, `port`), or events the
/// adapter lost (`dropped`). No function: a breach counts for the whole worker.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct FxBreachEvent {
    pub namespace: String,
    pub worker: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<SealHost>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 1, max = 65535))]
    pub port: Option<NonZeroU16>,
    /// Events the adapter could not return. Set only on the event for lost events.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dropped: Option<u64>,
}

/// One refused connection as the breach table keeps it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct FxBreachSighting {
    pub at_ms: u64,
    pub host: SealHost,
    #[schemars(range(min = 1, max = 65535))]
    pub port: NonZeroU16,
}

/// The breach of one (namespace, worker).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct FxBreachRecord {
    pub namespace: String,
    pub worker: String,
    /// The package identities of the runs that breached. A start from a package outside this
    /// set clears the breach.
    pub packages: Vec<ContentDigest>,
    /// Refused connections recorded.
    pub count: u64,
    /// Events the adapter lost.
    pub dropped: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first: Option<FxBreachSighting>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last: Option<FxBreachSighting>,
    pub recorded_at_ms: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum FxBreachClearReason {
    /// [`FX_CLEAR_BREACH`].
    Operator,
    /// A sealed start whose package identities (before and after) are both new.
    NewPackage,
}

/// How a breach ended.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct FxBreachClear {
    pub namespace: String,
    pub worker: String,
    pub reason: FxBreachClearReason,
    /// The new package, for [`FxBreachClearReason::NewPackage`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub package: Option<ContentDigest>,
    /// The worker name of the caller, for [`FxBreachClearReason::Operator`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub by: Option<String>,
    pub at_ms: u64,
}

/// [`FX_CLEAR_BREACH`].
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct FxClearBreachRequest {
    pub namespace: String,
    pub worker: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct FxClearBreachResponse {
    /// False when the worker was not breached.
    pub cleared: bool,
    pub reason: FxBreachClearReason,
}

/// [`FX_BREACHES`]. Both filters are optional.
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct FxBreachesRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub namespace: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct FxBreachesResponse {
    /// Active breaches.
    pub breaches: Vec<FxBreachRecord>,
    /// The last clear of each (namespace, worker).
    pub clears: Vec<FxBreachClear>,
    /// Set when the table could not be read at start: every worker counts as breached until
    /// the operator clears it. The time the engine found it unreadable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unreadable_since_ms: Option<u64>,
    /// True when a write of the table failed and the engine could not empty the table either:
    /// a breach since the last write survives only until the engine restarts.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub not_persisted: bool,
}

/// `fx-breaches.v1.json`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct FxBreachTable {
    pub version: u32,
    pub breaches: Vec<FxBreachRecord>,
    /// The last 64 clears, oldest first.
    pub cleared: Vec<FxBreachClear>,
    /// Set when an earlier table could not be read: every worker counts as breached until the
    /// operator clears it, by a clear at or after this time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unreadable_since_ms: Option<u64>,
}

fn is_lower_hex(value: &str, len: usize) -> bool {
    value.len() == len
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let diff = a.iter().zip(b).fold(0_u8, |acc, (x, y)| acc | (x ^ y));
    std::hint::black_box(diff) == 0
}
