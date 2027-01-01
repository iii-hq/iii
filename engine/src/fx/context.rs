// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! Restricted delivery references belong to one live worker connection. A root with
//! no limits does not create a binding. The reference is not an invocation/trace ID.

use std::{
    collections::{HashMap, hash_map::Entry},
    fmt,
    sync::{Arc, Mutex, MutexGuard, OnceLock, Weak},
};

use iii_fx_policy::{NamedEffectSet, ScopeLimit};
use serde::{Deserialize, Deserializer, Serialize};
use uuid::Uuid;

use crate::protocol::ErrorBody;

/// Private transport data: never print the value in a message or deserialization error.
#[derive(Clone, Copy, Eq, Hash, PartialEq, Serialize)]
#[serde(transparent)]
pub struct FxReference(Uuid);

impl fmt::Debug for FxReference {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("FxReference([redacted])")
    }
}

impl<'de> Deserialize<'de> for FxReference {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        Uuid::deserialize(d)
            .map(Self)
            .map_err(|_| serde::de::Error::custom("invalid fx context reference"))
    }
}

/// `fx_context` of a call. To a worker: the reference of a delivery with limits. From a worker:
/// that reference, or the limits that the caller puts on this one call.
///
/// An engine that does not know the second form refuses the frame, so nobody runs such a call
/// without its limits.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(untagged)]
pub enum FxContext {
    Delivery(FxReference),
    Asked(Box<Asked>),
}

/// The limits that a caller puts on one call, and on every call made from it. They come on top of
/// what the caller itself is under: they narrow, and never widen.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Asked {
    /// The delivery that the call is made from, when that has limits too.
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub within: Option<FxReference>,
    pub allowed_effects: Vec<NamedEffectSet>,
}

impl FxContext {
    pub(crate) fn reference(&self) -> Option<FxReference> {
        match self {
            Self::Delivery(reference) => Some(*reference),
            Self::Asked(asked) => asked.within,
        }
    }

    pub(crate) fn asked(&self) -> Option<&[NamedEffectSet]> {
        match self {
            Self::Delivery(_) => None,
            Self::Asked(asked) => Some(&asked.allowed_effects),
        }
    }
}

impl From<FxReference> for FxContext {
    fn from(reference: FxReference) -> Self {
        Self::Delivery(reference)
    }
}

impl<'de> Deserialize<'de> for FxContext {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        match serde_json::Value::deserialize(d)? {
            asked @ serde_json::Value::Object(_) => serde_json::from_value(asked).map(Self::Asked),
            reference => serde_json::from_value(reference).map(Self::Delivery),
        }
        .map_err(serde::de::Error::custom)
    }
}

/// Use with serde(default) on the optional wire field: *present* null is not absence.
pub(crate) fn present<'de, T: Deserialize<'de>, D: Deserializer<'de>>(
    d: D,
) -> Result<Option<T>, D::Error> {
    T::deserialize(d).map(Some)
}

/// Engine-owned ordered limits, never decoded from the invocation payload.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct FxPath {
    scopes: Arc<[ScopeLimit]>,
    calls: Arc<[String]>,
    entered_worker: bool,
}

impl FxPath {
    pub(crate) fn root(scope: &ScopeLimit) -> Self {
        Self {
            scopes: Arc::from([scope.clone()]),
            calls: Arc::from([]),
            entered_worker: false,
        }
    }

    pub(crate) fn with_worker(path: Option<Self>, scope: Option<&ScopeLimit>) -> Option<Self> {
        match (path, scope) {
            (None, None) => None,
            (Some(path), None) => Some(path),
            (None, Some(scope)) => Some(Self::root(scope)),
            (Some(path), Some(scope)) if path.scopes.contains(scope) => Some(path),
            (Some(mut path), Some(scope)) => {
                let mut scopes = path.scopes.to_vec();
                scopes.push(scope.clone());
                path.scopes = scopes.into();
                Some(path)
            }
        }
    }

    pub(crate) fn calls(&self) -> &[String] {
        &self.calls
    }

    pub(crate) fn is_entry(&self) -> bool {
        !self.entered_worker
    }

    pub(crate) fn entered(&self, function_id: &str, worker: bool) -> Self {
        let mut calls = self.calls.to_vec();
        calls.push(function_id.to_owned());
        Self {
            scopes: self.scopes.clone(),
            calls: calls.into(),
            entered_worker: self.entered_worker || worker,
        }
    }
}
impl TryFrom<Vec<ScopeLimit>> for FxPath {
    type Error = &'static str;

    fn try_from(scopes: Vec<ScopeLimit>) -> Result<Self, Self::Error> {
        if scopes.is_empty() {
            return Err("a restricted path requires at least one scope");
        }
        Ok(Self {
            scopes: scopes.into(),
            calls: Arc::from([]),
            entered_worker: false,
        })
    }
}

impl AsRef<[ScopeLimit]> for FxPath {
    fn as_ref(&self) -> &[ScopeLimit] {
        &self.scopes
    }
}

#[derive(Clone)]
struct Binding {
    namespace: Arc<str>,
    path: FxPath,
}
#[derive(Default)]
struct Table {
    closed: bool,
    live: HashMap<FxReference, Binding>,
}
type Store = Mutex<Table>;
fn table(store: &Store) -> MutexGuard<'_, Table> {
    store.lock().unwrap_or_else(|e| e.into_inner())
}
pub(crate) fn unavailable() -> ErrorBody {
    ErrorBody::new(
        "FX_DENIED",
        "No matching live FX delivery context on this worker connection",
    )
}

/// A call that brings no limits and names a handler that the engine does not know, on a connection
/// that answers a call with an effect set.
pub(crate) fn unknown_handler() -> ErrorBody {
    ErrorBody::new(
        "FX_DENIED",
        "This worker answers a call that has an effect set at this moment, and the engine does not know \
         the handler that this call names: it ended, or it is a function that another function of \
         the worker called. The engine cannot tell if the effect set is for this call. Make the call in \
         the handler, with its context.",
    )
}

/// Shared by clones of a connection, never by a reconnect. The unnegotiated, unrestricted
/// path need not allocate the table or take a lock.
#[derive(Clone, Default)]
pub(crate) struct FxBindings(Arc<OnceLock<Arc<Store>>>);

impl FxBindings {
    pub(crate) fn unused(&self) -> bool {
        self.0.get().is_none()
    }
    pub(crate) fn issue(&self, namespace: &str, path: FxPath) -> Result<FxLease, ErrorBody> {
        let store = self.0.get_or_init(Default::default);
        let mut t = table(store);
        if t.closed {
            return Err(unavailable());
        }
        loop {
            let reference = FxReference(Uuid::new_v4());
            if let Entry::Vacant(slot) = t.live.entry(reference) {
                slot.insert(Binding {
                    namespace: namespace.into(),
                    path,
                });
                return Ok(FxLease {
                    store: Arc::downgrade(store),
                    reference,
                });
            }
        }
    }

    /// `source_namespace` is the actual namespace of the sending connection's
    /// parent delivery, not the namespace requested for a new call.
    pub(crate) fn resolve(
        &self,
        reference: Option<FxReference>,
        source_namespace: &str,
    ) -> Result<Option<FxPath>, ErrorBody> {
        let Some(store) = self.0.get() else {
            return reference.map_or(Ok(None), |_| Err(unavailable()));
        };
        let t = table(store);
        match reference {
            None if !t.closed && t.live.is_empty() => Ok(None),
            Some(r) if !t.closed => t
                .live
                .get(&r)
                .filter(|b| b.namespace.as_ref() == source_namespace)
                .map(|b| Some(b.path.clone()))
                .ok_or_else(unavailable),
            _ => Err(unavailable()),
        }
    }

    /// The connection ended: no call of it passes any more.
    pub(crate) fn is_closed(&self) -> bool {
        self.0.get().is_some_and(|store| table(store).closed)
    }

    pub(crate) fn close(&self) {
        let mut t = table(self.0.get_or_init(Default::default));
        t.closed = true;
        t.live.clear();
    }
}

/// Owned by the engine's delivery lifetime, not the worker. Dropping an unfinished
/// delivery invalidates exactly its reference, even if a request ID is used again.
pub(crate) struct FxLease {
    store: Weak<Store>,
    reference: FxReference,
}
impl FxLease {
    pub(crate) fn reference(&self) -> FxReference {
        self.reference
    }
}
impl Drop for FxLease {
    fn drop(&mut self) {
        if let Some(store) = self.store.upgrade() {
            table(&store).live.remove(&self.reference);
        }
    }
}

/// One restricted delivery. The invocation manager and the actual executor share this
/// state; the response path can revoke it before waking the waiting caller.
/// A cancelled or completed delivery cannot issue another lease.
#[derive(Clone)]
pub(crate) struct FxDelivery(Arc<DeliveryInner>);
struct DeliveryInner {
    path: FxPath,
    namespace: Arc<str>,
    state: Mutex<DeliveryState>,
}
enum DeliveryState {
    Pending,
    Sent { owner: Uuid, _lease: FxLease },
    Closed,
}
impl FxDelivery {
    pub(crate) fn new(path: FxPath, namespace: &str) -> Self {
        Self(Arc::new(DeliveryInner {
            path,
            namespace: namespace.into(),
            state: Mutex::new(DeliveryState::Pending),
        }))
    }
    pub(crate) fn path(&self) -> &FxPath {
        &self.0.path
    }

    pub(crate) fn for_destination(&self, namespace: &str) -> Self {
        Self::new(self.0.path.clone(), namespace)
    }

    /// Bind only under the real worker's send guard, immediately before issuing the frame.
    pub(crate) fn attach(
        &self,
        worker: Uuid,
        store: &FxBindings,
    ) -> Result<FxReference, ErrorBody> {
        let mut state = self.0.state.lock().unwrap_or_else(|e| e.into_inner());
        if !matches!(*state, DeliveryState::Pending) {
            return Err(unavailable());
        }
        let lease = store.issue(&self.0.namespace, self.0.path.clone())?;
        let reference = lease.reference();
        *state = DeliveryState::Sent {
            owner: worker,
            _lease: lease,
        };
        Ok(reference)
    }
    pub(crate) fn owned_by(&self, worker: Uuid) -> bool {
        matches!(*self.0.state.lock().unwrap_or_else(|e| e.into_inner()), DeliveryState::Sent {owner, ..} if owner == worker)
    }
    pub(crate) fn close(&self) {
        *self.0.state.lock().unwrap_or_else(|e| e.into_inner()) = DeliveryState::Closed;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn path(worker: &str) -> FxPath {
        let scope = serde_json::from_value(serde_json::json!({"origin":{"worker":worker},"allowed_effects":[{"name":"reader","grade":"declared","effects":{"read":"all","connects":"all"}}]})).unwrap();
        FxPath::try_from(vec![scope]).unwrap()
    }
    #[test]
    fn a_delivery_can_bind_once_and_cannot_reopen_after_close() {
        let table = FxBindings::default();
        let owner = Uuid::new_v4();
        let delivery = FxDelivery::new(path("alpha"), "shop");
        assert!(!delivery.owned_by(owner));
        let reference = delivery.attach(owner, &table).unwrap();
        assert!(delivery.owned_by(owner));
        assert!(!delivery.owned_by(Uuid::new_v4()));
        assert!(delivery.attach(owner, &table).is_err());
        delivery.close();
        assert!(table.resolve(Some(reference), "shop").is_err());
        assert!(delivery.attach(owner, &table).is_err());
        assert!(table.resolve(None, "shop").unwrap().is_none());
    }
    #[test]
    fn overlapping_leases_expire_independently_and_never_cross_connections_or_namespaces() {
        let conn = FxBindings::default();
        let other = FxBindings::default();
        assert!(conn.resolve(None, "one").unwrap().is_none());
        let a = conn.issue("one", path("alpha")).unwrap();
        let b = conn.issue("one", path("beta")).unwrap();
        let old = b.reference();
        assert_ne!(old, a.reference());
        assert_eq!(
            conn.resolve(Some(old), "one").unwrap().unwrap().as_ref(),
            path("beta").as_ref()
        );
        assert!(conn.resolve(None, "one").is_err());
        assert!(other.resolve(Some(old), "one").is_err());
        assert!(conn.resolve(Some(old), "two").is_err());
        drop(b);
        assert!(conn.resolve(Some(old), "one").is_err());
        assert_eq!(
            conn.resolve(Some(a.reference()), "one").unwrap(),
            Some(path("alpha"))
        );
        conn.close();
        assert!(conn.resolve(Some(a.reference()), "one").is_err());
        assert!(conn.issue("one", path("gamma")).is_err());
        assert_eq!(format!("{:?}", a.reference()), "FxReference([redacted])");
    }
}
