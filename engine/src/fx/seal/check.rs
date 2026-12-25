// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The engine of `fx::check`. The workers of a check are code that nobody trusts yet, and the
//! check controls their VMs, its mocks and its record through functions of this engine. So a
//! worker gets what a sealed run gets ([`Engine::sealed_allows`]), and a few names more.
//!
//! ```text
//!  the check's client, its adapter ── Bearer <check token> ─► main listener (else 401)
//!  a worker, in its VM or jail     ── Bearer <its token> ───► sealed listener
//!                                                              └► bond { worker, check }
//! ```
//!
//! The token says who a connection is. What a worker says of itself is only shown.

use std::sync::atomic::Ordering;

use axum::extract::{Request, State};
use axum::http::{HeaderMap, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use iii_sandbox_contract::{
    CHECK_ENGINE_EVENTS, CHECK_ENGINE_FUNCTIONS, FX_SEAL_FORBIDDEN, TokenHash,
};

use sha2::{Digest, Sha256};
use uuid::Uuid;

use super::listener::bearer;
use super::{COMPOSE_PREFIX, ReadOwner, SealBond, SealRegistry};
use crate::engine::{Engine, InvocationKind};
use crate::protocol::DEFAULT_NAMESPACE;
use crate::worker_connections::WorkerConnection;
use crate::workers::calls_record::{self, CallEvent, Refused, RefusedAction, Sent, SentMessage};

/// The longest id, in bytes, that the record of a check has whole.
const MAX_ID: usize = 4096;

/// The refused connections that the record names. A port scan must not fill it.
const MAX_REFUSED_CONNECTIONS: usize = 8;

/// `id` as the record of a check has it: two different ids are never one. One past [`MAX_ID`]
/// is its start, its length and its hash.
pub(crate) fn kept(id: &str) -> String {
    if id.len() <= MAX_ID {
        return id.to_owned();
    }
    let hash = hex::encode(Sha256::digest(id));
    let start = super::denials::shown(id);
    format!("{start}… ({} bytes, sha256 {hash})", id.len())
}

impl SealRegistry {
    /// Whether this is the engine of a check.
    pub(crate) fn is_check(&self) -> bool {
        self.check_token.get().is_some()
    }

    /// Whether `headers` have the token of the check. `None`: the engine of no check.
    pub(crate) fn has_check_token(&self, headers: &HeaderMap) -> Option<bool> {
        let expected = self.check_token.get()?;
        Some(bearer(headers).is_some_and(|token| TokenHash::of(token) == *expected))
    }

    /// Whether `name` is another worker of the check of `bond`.
    pub(crate) fn names_another_worker(&self, bond: &SealBond, name: &str) -> bool {
        name != bond.worker
            && self
                .lock()
                .by_worker
                .contains_key(&(bond.namespace.clone(), name.to_owned()))
    }
}

/// On every listener but the sealed one: the engine of a check refuses, before any upgrade, a
/// request without the check's token. Every other engine lets each request through.
pub(crate) async fn require_check_token(
    State(engine): State<std::sync::Arc<Engine>>,
    request: Request,
    next: Next,
) -> Response {
    if engine.fx_seal.has_check_token(request.headers()) == Some(false) {
        engine.record_refused_connection();
        return (
            StatusCode::UNAUTHORIZED,
            axum::Json(serde_json::json!({
                "code": FX_SEAL_FORBIDDEN,
                "message": "this is the engine of an fx::check: it accepts only its own connections",
            })),
        )
            .into_response();
    }
    next.run(request).await
}

/// What the engine refused to a worker of a check.
pub(crate) struct Refusal<'a> {
    pub action: RefusedAction,
    pub namespace: Option<&'a str>,
    /// The function, or the name for [`RefusedAction::Name`].
    pub function_id: &'a str,
    /// The function whose handler asked, as the SDK says.
    pub by: Option<&'a str>,
    /// The `id` of the payload of a call: the entry of a configuration call.
    pub id: Option<&'a str>,
}

impl Engine {
    /// Makes this the engine of a check: `token` opens every listener but the sealed one, and the
    /// record has what the check reads.
    pub(crate) fn set_check_token(&self, token: TokenHash) {
        let _ = self.fx_seal.check_token.set(token);
        self.calls.keep_names_only();
    }

    /// [`Engine::sealed_allows`] for a worker of a check, past the functions that every sealed
    /// run may call:
    ///
    /// - [`CHECK_ENGINE_FUNCTIONS`];
    /// - a function that a worker of the check registered: never one of the adapter;
    /// - an id that nothing has. Nothing runs: a mock of the case answers, or
    ///   `function_not_found`, as on any engine.
    ///
    /// Everything else that the engine hosts is closed.
    pub(super) fn check_allows(
        &self,
        bond: &SealBond,
        namespace: &str,
        function_id: &str,
        owner_of: ReadOwner<'_>,
    ) -> Option<bool> {
        if CHECK_ENGINE_FUNCTIONS.contains(&function_id) {
            return Some(namespace == DEFAULT_NAMESPACE);
        }
        if function_id.starts_with(COMPOSE_PREFIX) {
            return Some(false);
        }
        Some(
            match owner_of(&(namespace.to_owned(), function_id.to_owned()))? {
                Some((owner, kind)) => {
                    namespace == bond.namespace
                        && kind == InvocationKind::Regular
                        && self
                            .worker_registry
                            .get_worker(&owner)
                            .and_then(|owner| owner.fx_seal)
                            .is_some_and(|owner| owner.check)
                }
                None => self.functions.get_handler(namespace, function_id).is_none(),
            },
        )
    }

    /// Whether `function_id` is of the check: no worker of it registers the id. The engine hosts
    /// it, the adapter or the check has it, or the router of the engine calls the adapter by it.
    pub(crate) fn check_holds(&self, bond: &SealBond, namespace: &str, function_id: &str) -> bool {
        let of_adapter = || {
            function_id.starts_with(iii_sandbox_contract::PUBLIC_PREFIX)
                || function_id
                    .strip_prefix(iii_sandbox_contract::DEFAULT_ADAPTER)
                    .is_some_and(|rest| rest.starts_with("::"))
        };
        let taken = || {
            let key = (namespace.to_owned(), function_id.to_owned());
            let owner = self.function_owners.get(&key).map(|owner| owner.value().0);
            match owner {
                Some(owner) => self
                    .worker_registry
                    .get_worker(&owner)
                    .is_some_and(|owner| owner.fx_seal.is_none()),
                None => self.functions.get_handler(namespace, function_id).is_some(),
            }
        };
        bond.check && (of_adapter() || taken())
    }

    /// Whether a worker of a check may observe the engine event `function_id`
    /// ([`CHECK_ENGINE_EVENTS`]), never a worker's function of that name.
    pub(crate) fn check_observes(
        &self,
        bond: &SealBond,
        namespace: &str,
        function_id: &str,
    ) -> bool {
        bond.check
            && namespace == DEFAULT_NAMESPACE
            && CHECK_ENGINE_EVENTS.contains(&function_id)
            && !self
                .function_owners
                .contains_key(&(namespace.to_owned(), function_id.to_owned()))
    }

    /// Records what the engine refused to a worker of a check. The check reports it, and the
    /// function that asked is not `confirmed`. The payload is not kept.
    pub(crate) fn record_refusal(&self, bond: &SealBond, refusal: Refusal<'_>) {
        if !bond.check || !self.calls.is_on() {
            return;
        }
        self.calls.record(CallEvent::Refused(Refused {
            at_ms: calls_record::now_ms(),
            action: refusal.action,
            worker: Some(bond.worker.clone()),
            namespace: kept(refusal.namespace.unwrap_or(DEFAULT_NAMESPACE)),
            function_id: (refusal.action != RefusedAction::Namespace)
                .then(|| kept(refusal.function_id)),
            caller_function_id: refusal.by.map(kept),
            id: refusal.id.map(kept),
        }));
    }

    /// Records a message that a worker of a check sent.
    pub(crate) fn record_sent(
        &self,
        worker: &WorkerConnection,
        message: SentMessage,
        answers: Option<Uuid>,
    ) {
        let bond = worker.fx_seal.as_ref().filter(|bond| bond.check);
        if let Some(bond) = bond.filter(|_| self.calls.is_on()) {
            self.calls.record(CallEvent::Sent(Sent {
                at_ms: calls_record::now_ms(),
                worker: bond.worker.clone(),
                message,
                invocation_id: answers.map(|id| id.to_string()),
            }));
        }
    }

    /// Records a connection with no token of the check, the first few only.
    pub(crate) fn record_refused_connection(&self) {
        if !self.fx_seal.is_check()
            || !self.calls.is_on()
            || self
                .fx_seal
                .refused_connections
                .fetch_add(1, Ordering::Relaxed)
                >= MAX_REFUSED_CONNECTIONS
        {
            return;
        }
        self.calls.record(CallEvent::Refused(Refused {
            at_ms: calls_record::now_ms(),
            action: RefusedAction::Connect,
            worker: None,
            namespace: DEFAULT_NAMESPACE.to_owned(),
            function_id: None,
            caller_function_id: None,
            id: None,
        }));
    }
}
