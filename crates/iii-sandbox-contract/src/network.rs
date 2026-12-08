// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0.

//! `sandbox::network::set` and `sandbox::network::events`: the policy of a sandbox's outbound
//! network, and the record of what its guest tried to reach. Since contract 1.5; an adapter that
//! implements them announces [`crate::FEATURE_NETWORK_POLICY`].
//!
//! Only a sandbox created with `network: true` has a network; `network::set` on any other answers
//! S001. A sandbox has no policy until the first `network::set`: its network lets everything
//! through, as before 1.5, and the adapter records nothing. From the first `network::set` on, the
//! adapter records each DNS query, TCP connection and UDP flow of the guest, until the sandbox
//! stops. A policy applies to the connections that start after it.

use std::net::IpAddr;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// What the network of a sandbox lets through.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum NetworkMode {
    /// Every connection goes through.
    #[default]
    Allow,
    /// Every connection is refused, except the ports of the host in `open_ports` and the
    /// `forwards`. No DNS query leaves the host: a query for an `A` record gets an address in
    /// 198.18.0.0/15, which no real host has, so the guest goes on to connect and the record names
    /// the host and the port it wanted; any other query gets an empty answer.
    Observe,
}

/// A TCP destination of the guest that goes to a port of the host instead, where a test answers
/// in place of the destination.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct NetworkForward {
    /// The host name the guest resolves, or an IPv4 address. Case and a trailing dot do not count.
    pub name: String,
    /// The port the guest connects to.
    pub port: u16,
    /// The port on the host's loopback that the connection goes to.
    pub to_port: u16,
}

/// The policy of a sandbox's network. It replaces the one before.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
pub struct NetworkPolicy {
    pub mode: NetworkMode,
    /// Ports of the host that stay open in `observe`, such as the port of the engine. `allow`
    /// ignores them: every port is open.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub open_ports: Vec<u16>,
    /// TCP destinations that go to a port of the host, in both modes.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub forwards: Vec<NetworkForward>,
}

// ---------------------------------------------------------------------------
// sandbox::network::set
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[schemars(example = "network_set_request_example")]
pub struct NetworkSetRequest {
    pub sandbox_id: String,
    pub policy: NetworkPolicy,
}

fn network_set_request_example() -> serde_json::Value {
    serde_json::json!({
        "sandbox_id": "<uuid>",
        "policy": {
            "mode": "observe",
            "open_ports": [49134],
            "forwards": [{ "name": "feed.mock", "port": 8080, "to_port": 49340 }]
        }
    })
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct NetworkSetResponse {
    pub sandbox_id: String,
    /// The policy now in force.
    pub policy: NetworkPolicy,
}

// ---------------------------------------------------------------------------
// sandbox::network::events
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct NetworkEventsRequest {
    pub sandbox_id: String,
    /// The `next` of the previous reply: only the events after it come back. `0`, the default,
    /// gives them all.
    #[serde(default)]
    pub after: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct NetworkEventsResponse {
    /// In the order the adapter saw them.
    pub events: Vec<NetworkEvent>,
    /// The number of the last event of the sandbox so far; pass it as `after` to read only what
    /// comes later. Events are numbered from 1.
    pub next: u64,
    /// Events after `after` that the adapter did not keep: it keeps a bounded number per sandbox.
    /// A check that must see every event fails when this is not 0.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub dropped: u64,
}

fn is_zero(n: &u64) -> bool {
    *n == 0
}

/// One thing the guest tried to reach.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum NetworkEvent {
    Dns(DnsQuery),
    Tcp(NetworkFlow),
    /// One event per destination and second at most: a UDP flow sends many datagrams.
    Udp(NetworkFlow),
}

/// A DNS query of the guest, and what it got.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DnsQuery {
    /// Milliseconds since the Unix epoch, on the host.
    pub at_ms: u64,
    pub name: String,
    /// `A`, `AAAA`, and so on.
    pub record_type: String,
    /// The addresses of the answer. In `observe`, one address in 198.18.0.0/15 for an `A` query,
    /// and none for any other.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub answers: Vec<IpAddr>,
    /// The mode when the query came.
    pub mode: NetworkMode,
}

/// A TCP connection, or a UDP flow, of the guest, and what the network did with it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct NetworkFlow {
    /// Milliseconds since the Unix epoch, on the host.
    pub at_ms: u64,
    pub address: IpAddr,
    pub port: u16,
    /// The name the guest looked up to get `address`. Absent when the guest used the address
    /// without a lookup through the sandbox's DNS.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub to: FlowPeer,
    pub action: FlowAction,
    /// The mode when the flow started.
    pub mode: NetworkMode,
}

/// Where a flow goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum FlowPeer {
    /// The host that runs the sandbox, through the gateway address of its network.
    Host,
    /// Any other address.
    Outside,
}

/// What the network did with a flow.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum FlowAction {
    Allowed,
    Refused,
    /// Sent to a port of the host by a [`NetworkForward`].
    Forwarded,
}
