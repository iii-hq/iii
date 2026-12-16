// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0.

//! Worker-scoped seals (contract 1.8). Negotiate [`crate::AdapterInfo::supports_worker_seal`];
//! never retry a refused sealed start as an ordinary start. Subscribe to breach notices before
//! starting, then reconcile with `worker::seal-events` for the exact ready receipt.

use std::collections::BTreeMap;
use std::fmt;
use std::net::IpAddr;
use std::num::{NonZeroU16, NonZeroU64};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::{WorkerBuildRef, WorkerMount, WorkerSource, validate_mounts};

/// A fresh per-start correlation value, not an authorization token or evidence of enforcement.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "String")]
pub struct SealId(
    #[schemars(regex(pattern = "^[0-9a-f]{32}$"), length(min = 32, max = 32))] String,
);

impl TryFrom<String> for SealId {
    type Error = &'static str;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        if value.len() == 32
            && value
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            Ok(Self(value))
        } else {
            Err("seal_id must be 32 lowercase hexadecimal digits")
        }
    }
}

impl SealId {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// One canonical, unbracketed IP literal or lowercase ASCII DNS name without a trailing dot.
/// No wildcard, URL, port, zone identifier, or resolver-dependent numeric IPv4 shorthand.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "String")]
pub struct SealHost(
    #[schemars(length(min = 1, max = 253), regex(pattern = "^[a-z0-9.:-]+$"))] String,
);

impl TryFrom<String> for SealHost {
    type Error = &'static str;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        let valid = if let Ok(ip) = value.parse::<IpAddr>() {
            ip.to_string() == value
        } else {
            // A numeric final label can be interpreted as an IPv4 number by URL parsers.
            // Require canonical dotted decimal for IPv4 rather than accepting those aliases.
            let last = value.rsplit('.').next().unwrap_or("");
            value.len() <= 253
                && !last.bytes().all(|b| b.is_ascii_digit())
                && !last
                    .strip_prefix("0x")
                    .is_some_and(|s| s.bytes().all(|b| b.is_ascii_hexdigit()))
                && value.split('.').all(|label| {
                    (1..=63).contains(&label.len())
                        && !label.starts_with('-')
                        && !label.ends_with('-')
                        && label
                            .bytes()
                            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
                })
        };
        if valid {
            Ok(Self(value))
        } else {
            Err("host must be a canonical DNS name or IP address")
        }
    }
}

impl SealHost {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SealDestination {
    pub host: SealHost,
    #[schemars(range(min = 1, max = 65535))]
    pub port: NonZeroU16,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum SealMountKind {
    File,
    Directory,
}

#[derive(Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SealMount {
    pub host_path: String,
    pub guest_path: String,
    pub kind: SealMountKind,
    pub read_only: bool,
}

#[derive(Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WorkerSeal {
    pub seal_id: SealId,
    /// Exact guest-visible destinations. An empty list grants no network access.
    pub network: Vec<SealDestination>,
    /// All restricted mounts. An empty list grants no mounts.
    pub mounts: Vec<SealMount>,
}

/// Sealed start has no mechanism selector. Direct callers and adapters must call
/// [`Self::validate`] before starting any resource, including after deserialization.
#[derive(Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WorkerStartSealedRequest {
    pub auth: String,
    pub state_key: String,
    pub worker_name: String,
    pub source: WorkerSource,
    pub env: BTreeMap<String, String>,
    /// Routing configuration, not a host grant. Trusted Compose includes the guest-visible
    /// engine destination in `seal.network`.
    pub engine_url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build: Option<WorkerBuildRef>,
    pub seal: WorkerSeal,
}

impl fmt::Debug for WorkerStartSealedRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WorkerStartSealedRequest")
            .finish_non_exhaustive()
    }
}

impl WorkerStartSealedRequest {
    /// Check lexical path restrictions and guest overlaps; individual grant scalars are
    /// checked at construction. This does not consult the adapter's filesystem. The adapter
    /// must authorize the request, resolve and pin each object under its allowed roots, check
    /// its exact kind, and enforce its access for the lifetime of the run. Never substitute
    /// a parent directory for a file. Install all restrictions before running worker code.
    pub fn validate(&self) -> Result<(), String> {
        let paths: Vec<_> = self
            .seal
            .mounts
            .iter()
            .map(|m| WorkerMount {
                host_path: m.host_path.clone(),
                guest_path: m.guest_path.clone(),
                read_only: m.read_only,
            })
            .collect();
        // The legacy error includes caller-provided paths; do not expose them here.
        validate_mounts(&paths)
            .map_err(|_| "seal mount paths are invalid, reserved, or overlapping".into())
    }
}

/// The `III_*` names of a sealed start's `env` that reach the guest, sorted. The adapter drops
/// every other `III_*` name of the request; `III_URL`, `III_ENGINE_URL` and `III_WORKER_NAME`
/// are its own and cannot be set here. `III_TOKEN` binds the guest's engine connections to the
/// run; the others are values the worker reads, never an authority.
pub const SEALED_GUEST_ENV: [&str; 4] = [
    "III_COMPOSE_DIR",
    "III_CONFIG_NAME",
    "III_NAMESPACE",
    "III_TOKEN",
];

/// Where a sealed guest reaches the host's loopback, on the VM and the jail alike: the adapter
/// rewrites a loopback `engine_url` to it. Only an exact `{gateway, port}` grant opens a port.
pub const SEALED_ENGINE_GATEWAY: &str = "100.96.0.1";

/// The seal grant of an engine listener at host loopback `port`, as the guest dials it.
pub fn sealed_engine_destination(port: NonZeroU16) -> SealDestination {
    SealDestination {
        host: SealHost(SEALED_ENGINE_GATEWAY.to_string()),
        port,
    }
}

/// The `engine_url` of a sealed start for an engine listener at host loopback `port`.
pub fn sealed_engine_url(port: NonZeroU16) -> String {
    format!("ws://127.0.0.1:{port}")
}

/// Identifies one boot; a restart requires a new receipt.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SealRun {
    #[serde(deserialize_with = "nonempty_vm_id")]
    #[schemars(length(min = 1))]
    pub vm_id: String,
    #[schemars(range(min = 1))]
    pub instance: NonZeroU64,
    pub seal_id: SealId,
}

fn nonempty_vm_id<'de, D: serde::Deserializer<'de>>(de: D) -> Result<String, D::Error> {
    let id = String::deserialize(de)?;
    if id.trim().is_empty() {
        Err(serde::de::Error::custom("run.vm_id must not be empty"))
    } else {
        Ok(id)
    }
}

/// The mechanism actually applied, for diagnostics; not a requested policy or grade.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum SealBoundary {
    Vm,
    Jail,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WorkerStartSealedResponse {
    pub run: SealRun,
    pub boundary: SealBoundary,
}

impl WorkerStartSealedResponse {
    /// A start has no instance identity until the adapter replies. Match the fresh attempt ID
    /// first, then retain the entire run for all subsequent notices and catch-up reads.
    /// The caller must separately authenticate the adapter; this check grants no authority.
    pub fn validate_for(&self, request: &WorkerStartSealedRequest) -> Result<(), String> {
        if self.run.seal_id != request.seal.seal_id || self.run.vm_id.trim().is_empty() {
            return Err("sealed start receipt does not identify the requested start".into());
        }
        Ok(())
    }
}

/// One refused outbound connection. No URL, credentials, environment or traffic payload.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SealEvent {
    #[schemars(range(min = 1))]
    pub sequence: NonZeroU64,
    pub at_ms: u64,
    pub host: SealHost,
    #[schemars(range(min = 1, max = 65535))]
    pub port: NonZeroU16,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WorkerSealBreach {
    pub run: SealRun,
    pub event: SealEvent,
}

#[derive(Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WorkerSealEventsRequest {
    pub auth: String,
    pub state_key: String,
    pub run: SealRun,
    /// Exclusive cursor, initially zero.
    pub after: u64,
}

impl fmt::Debug for WorkerSealEventsRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WorkerSealEventsRequest")
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WorkerSealEventsResponse {
    pub run: SealRun,
    pub events: Vec<SealEvent>,
    /// Inclusive high-water mark; use as the next request's `after`.
    pub next: u64,
    /// Number of events in `(after, next]` that could not be returned.
    pub dropped: u64,
}

impl WorkerSealEventsResponse {
    /// Check the receipt and account for every sequence in `(after, next]`. Success with
    /// `dropped > 0` describes a consistent but incomplete page, never clean evidence.
    pub fn validate_for(&self, request: &WorkerSealEventsRequest) -> Result<(), String> {
        self.validate_cursor(&request.run, request.after)
    }

    /// [`Self::validate_for`] with only the run and the cursor of the request: for a party that
    /// relays the page and never holds the adapter token.
    pub fn validate_cursor(&self, run: &SealRun, after: u64) -> Result<(), String> {
        if self.run != *run || self.run.vm_id.trim().is_empty() {
            return Err("seal events do not identify the requested run".into());
        }
        let span = self
            .next
            .checked_sub(after)
            .ok_or("seal event cursor regressed")?;
        let mut previous = after;
        for event in &self.events {
            let sequence = event.sequence.get();
            if sequence <= previous || sequence > self.next {
                return Err(
                    "seal event sequences must increase within the requested interval".into(),
                );
            }
            previous = sequence;
        }
        // Each returned sequence occupies one distinct slot; loss can be anywhere in the
        // interval. Subtraction also works when the high-water mark has reached u64::MAX.
        let returned = u64::try_from(self.events.len()).map_err(|_| "too many seal events")?;
        if span.checked_sub(returned) != Some(self.dropped) {
            return Err("seal event loss does not account for the missing sequences".into());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> (WorkerSealEventsRequest, WorkerSealEventsResponse) {
        let fixture: serde_json::Value =
            serde_json::from_str(include_str!("../tests/fixtures/worker_seal.json")).unwrap();
        (
            serde_json::from_value(fixture["events_request"].clone()).unwrap(),
            serde_json::from_value(fixture["events_response"].clone()).unwrap(),
        )
    }

    #[test]
    fn every_subset_accounts_for_exactly_the_missing_sequences() {
        let (mut request, mut page) = sample();
        let event = page.events[0].clone();
        for after in [0, u64::MAX - 4] {
            request.after = after;
            page.next = after + 4;
            for mask in 0..16 {
                page.events = (1..=4)
                    .filter(|i| mask & (1 << (i - 1)) != 0)
                    .map(|i| SealEvent {
                        sequence: NonZeroU64::new(after + i).unwrap(),
                        ..event.clone()
                    })
                    .collect();
                for dropped in 0..=5 {
                    page.dropped = dropped;
                    assert_eq!(
                        page.validate_for(&request).is_ok(),
                        page.events.len() as u64 + dropped == 4
                    );
                }
            }
        }
    }

    #[test]
    fn empty_pages_and_largest_cursor_do_not_wrap() {
        let (mut request, mut page) = sample();
        page.events.clear();
        page.next = u64::MAX;
        page.dropped = u64::MAX;
        assert!(page.validate_for(&request).is_ok());
        request.after = u64::MAX;
        page.dropped = 0;
        assert!(page.validate_for(&request).is_ok());
        page.next -= 1;
        assert!(page.validate_for(&request).is_err());
    }

    #[test]
    fn rejects_repeated_reordered_and_out_of_range_events_even_when_counts_match() {
        let (request, mut page) = sample();
        let event = page.events[0].clone();
        page.dropped = 0;
        for sequences in [[1, 1], [2, 1], [1, 3]] {
            page.events = sequences
                .map(|n| SealEvent {
                    sequence: NonZeroU64::new(n).unwrap(),
                    ..event.clone()
                })
                .into();
            assert!(page.validate_for(&request).is_err());
        }
    }

    #[test]
    fn schema_describes_seal_id_as_a_constrained_string() {
        let schema = serde_json::to_value(schemars::schema_for!(SealId)).unwrap();
        assert_eq!(schema["type"], "string");
        assert_eq!(schema["pattern"], "^[0-9a-f]{32}$");
    }
}
