// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! Who a connection is, and what that lets it do.
//!
//! ```text
//!  the user's own commands, Compose ── x-iii-operator: <token> ─► operator: everything
//!  a worker that Compose added      ── Bearer <its token> ──────► worker: its name, its ids,
//!                                                                 under the limits it was added with
//!  anything else                    ── no token ────────────────► stranger
//! ```
//!
//! Two things come from it, and they are apart on purpose.
//!
//! - **What is shown** is the same under every policy: nobody vouches for a stranger, so its
//!   functions read `self-declared` at most.
//! - **What is enforced** is the policy of the user ([`Policy`]). On an open mesh, which a mesh is
//!   at first, anything joins and nothing here refuses; [`REPORT`] says what a strict one would
//!   have refused. On a strict one a name and an id stay with the worker that was added with them,
//!   also while it is away, and workers and strangers do not call each other.
//!
//! An identity lives from [`ISSUE`] to [`REVOKE`], which the operator calls while the mesh runs.
//! A worker that leaves and comes back is the same one; a stranger that is there first is not.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, RwLock, RwLockReadGuard, RwLockWriteGuard};

use axum::http::HeaderMap;
use iii_compose_base::operator::OPERATOR_HEADER;
use iii_sandbox_contract::TokenHash;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::engine::Engine;
use crate::fx::WorkerFx;
use crate::protocol::{DEFAULT_NAMESPACE, ErrorBody};
use crate::workers::worker::rbac_session::Session;

pub const ISSUE: &str = "engine::identity::issue";
pub const REVOKE: &str = "engine::identity::revoke";
pub const REPORT: &str = "engine::identity::report";

/// How many different refusals the report of a mesh has.
const MOST_REFUSALS: usize = 1000;

/// What one worker registers at most on a strict mesh: functions, and the bytes of what it says of
/// them. Every list of the mesh has a row for each, so without a limit one worker fills them.
pub(crate) const MOST_FUNCTIONS: usize = 5_000;
pub(crate) const MOST_REGISTERED_BYTES: usize = 16 * 1024 * 1024;

/// A worker registered more than [`MOST_FUNCTIONS`] or [`MOST_REGISTERED_BYTES`].
pub const TOO_MANY_FUNCTIONS: &str = "TOO_MANY_FUNCTIONS";

/// A connection with no identity asked for what needs one.
pub const IDENTITY_REQUIRED: &str = "IDENTITY_REQUIRED";
/// A worker asked for what is another's, or the user's.
pub const IDENTITY_FORBIDDEN: &str = "IDENTITY_FORBIDDEN";
/// A worker that an agent or another worker adds, and that nothing holds to what it says.
pub const NOT_CONTAINED: &str = "WORKER_NOT_CONTAINED";

/// The `owner_worker_id` of a refusal of a name or an id that an identity has.
pub(crate) const OWNER_BY_IDENTITY: &str = "a worker of this mesh (by its identity)";

/// Whether `caller` and a function of `host` are of one part of a mesh that enforces identity.
/// RBAC says what a session of its listener reaches.
pub(crate) fn reaches(caller: &Session, host: &Standing) -> bool {
    caller.config.rbac.is_some()
        || match &caller.standing {
            Standing::Stranger(_) => host.is_stranger(),
            Standing::Worker(_) => !host.is_stranger(),
            _ => true,
        }
}

/// Ids that decide about other workers. A worker with limits has none of them by chance: only one
/// that is called so, or that was added with them.
const OPERATOR_PREFIXES: [&str; 9] = [
    "engine",
    "configuration",
    "sandbox",
    "compose",
    "approval",
    "lang",
    "harness",
    "secrets",
    "identity",
];

/// What the user asks the mesh to enforce.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum Policy {
    /// Anything joins, and who it is changes only what is shown.
    #[default]
    Open,
    /// What a worker was added with is its own, and a connection with no identity stays apart.
    Strict,
}

/// A worker that was added.
#[derive(Debug)]
pub struct Identity {
    pub namespace: String,
    pub worker: String,
    /// The limits it was added with. They hold for each connection that has its token, whatever
    /// that connection says of itself.
    pub fx: Option<WorkerFx>,
    /// The first parts of the ids that it may serve beside its own name, when somebody knows them.
    pub provides: Vec<String>,
    /// The configuration entry that is its own.
    pub config: Option<String>,
}

impl Identity {
    /// Whether it was added with effect sets. One without them was added to be trusted.
    pub fn is_limited(&self) -> bool {
        self.fx
            .as_ref()
            .is_some_and(|fx| fx.allowed_effects.is_some())
    }

    fn is_called(&self, name: &str) -> bool {
        self.worker == name || self.worker.strip_prefix("iii-") == Some(name)
    }

    fn is(&self, (namespace, worker): &(String, String)) -> bool {
        self.namespace == *namespace && self.worker == *worker
    }
}

/// What the engine knows of who a connection is.
#[derive(Debug, Clone, Default)]
pub enum Standing {
    /// Of the engine itself.
    #[default]
    Engine,
    /// The user: Compose, and the commands that they run.
    Operator,
    Worker(Arc<Identity>),
    /// The auth function of its listener let it in, and says what it may do.
    Guest,
    /// Nobody said who it is.
    /// With the token that it has, when it has one that the engine does not know (yet).
    Stranger(Option<TokenHash>),
}

impl Standing {
    pub fn is_stranger(&self) -> bool {
        matches!(self, Self::Stranger(_))
    }

    pub fn identity(&self) -> Option<&Arc<Identity>> {
        match self {
            Self::Worker(identity) => Some(identity),
            _ => None,
        }
    }

    /// Who it is, in the report.
    fn label(&self) -> &str {
        match self {
            Self::Engine | Self::Operator => "the operator",
            Self::Worker(identity) => &identity.worker,
            Self::Guest => "a guest of an auth function",
            Self::Stranger(_) => "a connection with no identity",
        }
    }

    /// How a listing says it.
    pub fn shown(&self) -> &'static str {
        match self {
            Self::Engine => "engine",
            Self::Operator => "operator",
            Self::Worker(_) => "worker",
            Self::Guest => "guest",
            Self::Stranger(_) => "none",
        }
    }
}

/// How a listing says who a connection is.
pub(crate) fn shown(session: Option<&Session>) -> &'static str {
    session.map_or("none", |session| session.standing.shown())
}

type Name = (String, String);

#[derive(Default)]
struct Issued {
    by_token: HashMap<TokenHash, Arc<Identity>>,
    by_name: HashMap<Name, TokenHash>,
    /// Who served an id, by namespace and id. It stays while the identity does.
    ids: HashMap<Name, Name>,
    /// How many of `ids` begin with a first part.
    prefixes: HashMap<Name, usize>,
    /// Who registered a configuration entry.
    entries: HashMap<String, Name>,
}

/// Every identity of a mesh.
#[derive(Default)]
pub struct Identities {
    enforced: AtomicBool,
    /// Whether an identity was issued. Before, every connection is of one part of the mesh.
    any: AtomicBool,
    operator: OnceLock<TokenHash>,
    issued: RwLock<Issued>,
    /// What was refused, or would have been on a strict mesh, by who asked and what for.
    refusals: RwLock<HashMap<String, HashMap<String, Refused>>>,
}

/// One refusal, and how often.
struct Refused {
    code: String,
    message: String,
    count: AtomicU64,
    last_at_ms: AtomicU64,
}

fn prefix(id: &str) -> &str {
    id.split_once("::").map_or(id, |(prefix, _)| prefix)
}

fn forbidden(message: impl Into<String>) -> ErrorBody {
    ErrorBody::new(IDENTITY_FORBIDDEN, message)
}

fn required(what: impl std::fmt::Display) -> ErrorBody {
    ErrorBody::new(
        IDENTITY_REQUIRED,
        format!(
            "{what}, and this connection has no identity. Add the worker to worker-compose.yaml, \
             which gives it one, or set `policy: open` in the engine config, which lets anything join"
        ),
    )
}

impl Identities {
    fn read(&self) -> RwLockReadGuard<'_, Issued> {
        self.issued
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn write(&self) -> RwLockWriteGuard<'_, Issued> {
        self.issued
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub fn set_policy(&self, policy: Policy) {
        self.enforced
            .store(policy == Policy::Strict, Ordering::Release);
    }

    /// Whether the user asked for identity to be enforced.
    pub fn is_enforced(&self) -> bool {
        self.enforced.load(Ordering::Acquire)
    }

    /// The token of the user, once.
    pub fn set_operator(&self, token: &str) {
        let _ = self.operator.set(TokenHash::of(token));
    }

    /// Who has the token of `headers`. A token that the engine does not know is for somebody else,
    /// such as an auth function.
    pub(crate) fn standing(&self, headers: &HeaderMap, has_auth_function: bool) -> Standing {
        let operator = headers
            .get(OPERATOR_HEADER)
            .and_then(|token| token.to_str().ok());
        if operator.is_some_and(|token| self.operator.get() == Some(&TokenHash::of(token))) {
            return Standing::Operator;
        }
        let token = crate::fx::seal::listener::bearer(headers).map(TokenHash::of);
        if let Some(identity) = token.as_ref().and_then(|token| {
            let issued = self.read();
            issued.by_token.get(token).cloned()
        }) {
            return Standing::Worker(identity);
        }
        if has_auth_function {
            Standing::Guest
        } else {
            Standing::Stranger(token)
        }
    }

    /// What an auth function gets of `headers`: not the token of the user, nor of a worker that the
    /// engine knows by it.
    pub(crate) fn for_auth_function(mut headers: HeaderMap, standing: &Standing) -> HeaderMap {
        headers.remove(OPERATOR_HEADER);
        if standing.identity().is_some() {
            headers.remove(axum::http::header::AUTHORIZATION);
        }
        headers
    }

    /// Adds `identity`, or gives it a new token. What it had stays its own. A token is one worker's:
    /// `Err` has the worker whose it is. `true`: its connections have to come again, for the token
    /// that they were let in with is over. Other limits hold for the next connection: a worker that
    /// is being replaced serves with the ones it has to its end.
    fn issue(&self, token: TokenHash, identity: Identity) -> Result<bool, String> {
        let name = (identity.namespace.clone(), identity.worker.clone());
        let mut issued = self.write();
        if let Some(other) = issued.by_token.get(&token)
            && !other.is(&name)
        {
            return Err(other.worker.clone());
        }
        let old = issued.by_name.insert(name, token.clone());
        let over = old.filter(|old| *old != token);
        if let Some(old) = &over {
            issued.by_token.remove(old);
        }
        issued.by_token.insert(token, Arc::new(identity));
        self.any.store(true, Ordering::Release);
        Ok(over.is_some())
    }

    /// Whether any worker has an identity.
    pub(crate) fn any(&self) -> bool {
        self.any.load(Ordering::Acquire)
    }

    /// Refuses on a strict mesh, and on an open one only says what it would have refused.
    fn settle(
        &self,
        standing: &Standing,
        about: &str,
        checked: Result<(), ErrorBody>,
    ) -> Result<(), ErrorBody> {
        let Err(refused) = checked else {
            return Ok(());
        };
        self.note(standing, about, &refused);
        if self.is_enforced() {
            Err(refused)
        } else {
            Ok(())
        }
    }

    fn note(&self, standing: &Standing, about: &str, refused: &ErrorBody) {
        let by = standing.label();
        let now = crate::fx::seal::breach::now_ms();
        let seen = |refusals: &HashMap<String, HashMap<String, Refused>>| {
            let found = refusals.get(by).and_then(|of| of.get(about))?;
            found.count.fetch_add(1, Ordering::Relaxed);
            found.last_at_ms.store(now, Ordering::Relaxed);
            Some(())
        };
        let read = self
            .refusals
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if seen(&read).is_some() {
            return;
        }
        let full = read.values().map(HashMap::len).sum::<usize>() >= MOST_REFUSALS;
        drop(read);
        if full {
            return;
        }
        let mut refusals = self
            .refusals
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if seen(&refusals).is_some() {
            return;
        }
        tracing::info!(%by, %about, enforced = self.is_enforced(), code = %refused.code, reason = %refused.message, "identity: refused on a strict mesh");
        refusals.entry(by.to_owned()).or_default().insert(
            about.to_owned(),
            Refused {
                code: refused.code.clone(),
                message: refused.message.clone(),
                count: AtomicU64::new(1),
                last_at_ms: AtomicU64::new(now),
            },
        );
    }

    /// What a strict mesh refuses, the most frequent first.
    pub(crate) fn report(&self) -> IdentityReport {
        let refusals = self
            .refusals
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut refusals: Vec<IdentityRefusal> = refusals
            .iter()
            .flat_map(|(by, of)| {
                of.iter().map(move |(about, refused)| IdentityRefusal {
                    by: by.clone(),
                    about: about.clone(),
                    code: refused.code.clone(),
                    message: refused.message.clone(),
                    count: refused.count.load(Ordering::Relaxed),
                    last_at_ms: refused.last_at_ms.load(Ordering::Relaxed),
                })
            })
            .collect();
        refusals.sort_by(|a, b| {
            b.count
                .cmp(&a.count)
                .then_with(|| (&a.by, &a.about).cmp(&(&b.by, &b.about)))
        });
        IdentityReport {
            policy: if self.is_enforced() {
                Policy::Strict
            } else {
                Policy::Open
            },
            refusals,
        }
    }

    /// Ends the identity `name`: its name and its ids are free.
    fn revoke(&self, name: &Name) -> bool {
        let mut issued = self.write();
        let Some(token) = issued.by_name.remove(name) else {
            return false;
        };
        issued.by_token.remove(&token);
        issued.entries.retain(|_, owner| owner != name);
        let gone: Vec<Name> = issued
            .ids
            .iter()
            .filter(|(_, owner)| *owner == name)
            .map(|(id, _)| id.clone())
            .collect();
        for id in gone {
            issued.ids.remove(&id);
            let key = (id.0, prefix(&id.1).to_owned());
            if let Some(count) = issued.prefixes.get_mut(&key) {
                *count -= 1;
                if *count == 0 {
                    issued.prefixes.remove(&key);
                }
            }
        }
        true
    }

    /// Whether `standing` may be called `worker` in `namespace`.
    pub(crate) fn check_name(
        &self,
        standing: &Standing,
        namespace: &str,
        worker: &str,
    ) -> Result<(), ErrorBody> {
        let name = (namespace.to_owned(), worker.to_owned());
        match standing {
            Standing::Engine | Standing::Operator => return Ok(()),
            Standing::Worker(identity) if identity.is(&name) => return Ok(()),
            _ => {}
        }
        if !self.read().by_name.contains_key(&name) {
            return Ok(());
        }
        let what = format!("the name '{worker}' is of a worker that was added with it");
        let refused = match standing {
            Standing::Worker(identity) => {
                forbidden(format!("{what}, and this is '{}'", identity.worker))
            }
            _ => required(what),
        };
        self.settle(standing, worker, Err(refused))
    }

    /// Whether `standing` may serve `(namespace, id)`. What a worker serves is its own from then
    /// on, until its identity ends.
    pub(crate) fn claim_id(
        &self,
        standing: &Standing,
        namespace: &str,
        id: &str,
        commit: bool,
    ) -> Result<(), ErrorBody> {
        if matches!(standing, Standing::Engine | Standing::Operator) {
            return Ok(());
        }
        let checked = self.check_id(standing, namespace, id);
        // What an open mesh lets through is not its own for that.
        let its_own = checked.is_ok();
        self.settle(standing, id, checked)?;
        let Standing::Worker(identity) = standing else {
            return Ok(());
        };
        let key = (namespace.to_owned(), id.to_owned());
        if commit && its_own && !self.read().ids.contains_key(&key) {
            let mut issued = self.write();
            let owner = (identity.namespace.clone(), identity.worker.clone());
            // An identity that ended meanwhile keeps nothing.
            if issued.by_name.contains_key(&owner) && !issued.ids.contains_key(&key) {
                issued.ids.insert(key, owner);
                *issued
                    .prefixes
                    .entry((namespace.to_owned(), prefix(id).to_owned()))
                    .or_default() += 1;
            }
        }
        Ok(())
    }

    /// Whether a worker of `standing` may have so much registered.
    pub(crate) fn check_amount(
        &self,
        standing: &Standing,
        functions: usize,
        bytes: usize,
    ) -> Result<(), ErrorBody> {
        if matches!(standing, Standing::Engine | Standing::Operator)
            || (functions <= MOST_FUNCTIONS && bytes <= MOST_REGISTERED_BYTES)
        {
            return Ok(());
        }
        self.settle(
            standing,
            "how much it registers",
            Err(ErrorBody::new(
                TOO_MANY_FUNCTIONS,
                format!(
                    "a worker registers at most {MOST_FUNCTIONS} functions, and \
                     {MOST_REGISTERED_BYTES} bytes of descriptions and formats"
                ),
            )),
        )
    }

    fn check_id(&self, standing: &Standing, namespace: &str, id: &str) -> Result<(), ErrorBody> {
        let key = (namespace.to_owned(), id.to_owned());
        let first = prefix(id);
        if first == "engine" && !crate::engine::is_namespace_scoped_queue_function(id) {
            return Err(forbidden(format!(
                "'{id}' is for the engine: it says what an 'engine::' function is"
            )));
        }
        let issued = self.read();
        let owner = issued.ids.get(&key);
        let Standing::Worker(identity) = standing else {
            return if owner.is_some()
                || issued
                    .prefixes
                    .contains_key(&(namespace.to_owned(), first.to_owned()))
            {
                Err(required(format!("'{first}::' is of a worker of this mesh")))
            } else {
                Ok(())
            };
        };
        if let Some(owner) = owner {
            return if identity.is(owner) {
                Ok(())
            } else {
                Err(forbidden(format!(
                    "'{id}' is of the worker '{}', also while it is away",
                    owner.1
                )))
            };
        }
        if identity.is_limited()
            && !identity.is_called(first)
            && !identity.provides.iter().any(|provided| provided == first)
            && (OPERATOR_PREFIXES.contains(&first)
                || issued
                    .prefixes
                    .contains_key(&(namespace.to_owned(), first.to_owned())))
        {
            return Err(forbidden(format!(
                "'{}' was added with limits, and '{first}::' is not its own",
                identity.worker
            )));
        }
        Ok(())
    }

    /// Whether `standing` may write the configuration entry `id`, or read it with `write` off.
    fn check_entry(&self, standing: &Standing, id: &str, write: bool) -> Result<(), ErrorBody> {
        let owner = self.read().entries.get(id).cloned();
        match (standing, owner) {
            (Standing::Stranger(_), Some(owner)) => Err(required(format!(
                "the configuration entry '{id}' is of the worker '{}'",
                owner.1
            ))),
            (Standing::Worker(identity), owner) if write && identity.is_limited() => {
                let own = owner.as_ref().is_some_and(|owner| identity.is(owner))
                    || identity.is_called(id)
                    || identity.config.as_deref() == Some(id);
                if own {
                    return Ok(());
                }
                Err(forbidden(format!(
                    "'{}' was added with limits: it writes its own configuration entry, and not \
                     '{id}'",
                    identity.worker
                )))
            }
            _ => Ok(()),
        }
    }

    /// The entry that a worker registers is its own, when it is nobody's.
    fn note_entry(&self, standing: &Standing, id: &str) {
        let Some(identity) = standing.identity() else {
            return;
        };
        if self.read().entries.contains_key(id) {
            return;
        }
        let owner = (identity.namespace.clone(), identity.worker.clone());
        let mut issued = self.write();
        if issued.by_name.contains_key(&owner) {
            issued.entries.entry(id.to_owned()).or_insert(owner);
        }
    }
}

/// The input of [`ISSUE`].
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct IssueInput {
    /// The name that the worker registers.
    pub worker: String,
    /// `default` when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub namespace: Option<String>,
    /// The sha256 of the token that the worker sends, as its `III_TOKEN`.
    pub token_hash: TokenHash,
    /// The ceiling and the effect sets that the worker is held to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fx: Option<Value>,
    /// The first parts of the ids that it serves, beside its own name.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub provides: Vec<String>,
    /// The configuration entry of the worker.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config: Option<String>,
}

/// The input of `engine::identity::add`.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct AddInput {
    /// The connection that asks Compose to add: the `_caller_worker_id` of its call.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub by: Option<String>,
    pub workers: Vec<Added>,
}

/// A worker as it would run.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct Added {
    pub worker: String,
    /// What runs is a package of a registry as it was published, and not code of this machine.
    #[serde(default)]
    pub package: bool,
    /// It has `fx.allowed_effects`.
    #[serde(default)]
    pub limited: bool,
    /// It has `fx.sealed: true`.
    #[serde(default)]
    pub sealed: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct AddResult {
    /// What a mesh with the policy `strict` refuses. Empty: nothing.
    pub would_refuse: Vec<String>,
}

/// The input of [`REVOKE`].
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct RevokeInput {
    pub worker: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub namespace: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct IdentityResult {
    pub worker: String,
    pub namespace: String,
    /// Whether the worker has an identity now.
    pub issued: bool,
}

/// What the report of a mesh says of one connection and one thing that it asked for.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct IdentityRefusal {
    /// The worker, or that the connection has no identity.
    pub by: String,
    /// The function, the worker name or the configuration entry.
    pub about: String,
    pub code: String,
    pub message: String,
    pub count: u64,
    pub last_at_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct IdentityReport {
    /// `open`: each of these went through. `strict`: each was refused.
    pub policy: Policy,
    pub refusals: Vec<IdentityRefusal>,
}

impl Engine {
    fn check_operator(&self, session: Option<&Session>) -> Result<(), ErrorBody> {
        match session.map(|session| &session.standing) {
            None | Some(Standing::Engine | Standing::Operator) => Ok(()),
            // Under any policy: who may say who a worker is, is no matter of what is enforced.
            _ => Err(forbidden("only the operator of the mesh gives identities")),
        }
    }

    pub(crate) fn identity_issue(
        &self,
        input: IssueInput,
        session: Option<&Session>,
    ) -> Result<IdentityResult, ErrorBody> {
        self.check_operator(session)?;
        let invalid = |reason: String| ErrorBody::new("INVALID_IDENTITY", reason);
        let namespace = input.namespace.unwrap_or_else(|| DEFAULT_NAMESPACE.into());
        if crate::workers::engine_fn::sanitize_worker_text(input.worker.clone()).as_deref()
            != Some(input.worker.as_str())
            || namespace.trim().is_empty()
        {
            return Err(invalid(
                "the name is not one that a worker can register".into(),
            ));
        }
        let fx = input
            .fx
            .as_ref()
            .map(|fx| {
                let fx = WorkerFx::parse(fx)?;
                fx.scope(Some(&input.worker), &input.worker)?;
                Ok::<_, String>(fx)
            })
            .transpose()
            .map_err(|reason| invalid(format!("fx is not valid: {reason}")))?;
        let token = input.token_hash.clone();
        let identity = Identity {
            namespace: namespace.clone(),
            worker: input.worker.clone(),
            fx,
            provides: input.provides,
            config: input.config,
        };
        let over = self.identities.issue(input.token_hash, identity);
        let over = over.map_err(|other| {
            invalid(format!(
                "the token is the one of '{other}': each worker has its own"
            ))
        })?;
        if over {
            self.end_sessions_of(&(namespace.clone(), input.worker.clone()));
        }
        // It was back before Compose said who it is, after a start of the engine. It comes again, now
        // with its name and its limits.
        for worker in self.worker_registry.list_workers() {
            let standing = worker.session.as_ref().map(|session| &session.standing);
            if matches!(standing, Some(Standing::Stranger(Some(has))) if *has == token) {
                worker.end_session();
            }
        }
        Ok(IdentityResult {
            worker: input.worker,
            namespace,
            issued: true,
        })
    }

    /// Whether the connection `input.by` may have `input.workers` added. The user may add anything.
    /// What somebody else adds, such as an agent, the user did not write: it says what it may touch,
    /// and code of this machine is held to that by more than its own word.
    pub(crate) fn identity_add(
        &self,
        input: AddInput,
        session: Option<&Session>,
    ) -> Result<AddResult, ErrorBody> {
        self.check_operator(session)?;
        let by = input.by.and_then(|id| uuid::Uuid::parse_str(&id).ok());
        let by = by.and_then(|id| self.worker_registry.workers.get(&id));
        let standing = match by.as_ref().map(|worker| worker.session.as_ref()) {
            Some(Some(session)) => session.standing.clone(),
            // It has gone, or nobody knows who it was.
            _ => Standing::Stranger(None),
        };
        drop(by);
        let mut would_refuse = Vec::new();
        if matches!(standing, Standing::Engine | Standing::Operator) {
            return Ok(AddResult { would_refuse });
        }
        for added in input.workers {
            let lacks = match (added.limited, added.sealed || added.package) {
                (true, true) => continue,
                (false, true) => "`fx.allowed_effects`, which says what it may touch",
                (true, false) => "`fx: { sealed: true }`, which holds its process to that",
                (false, false) => {
                    "`fx.allowed_effects`, which says what it may touch, and `fx.sealed: true`, \
                     which holds its process to that"
                }
            };
            let name = &added.worker;
            let refused = ErrorBody::new(
                NOT_CONTAINED,
                format!(
                    "'{name}' is not added by the user, so it needs {lacks}. Add both to its entry \
                     (`lang::plan` and `engine::fx::needs` write the effects), or have the user add it"
                ),
            );
            would_refuse.push(refused.message.clone());
            self.identities
                .settle(&standing, &format!("compose::add {name}"), Err(refused))?;
        }
        Ok(AddResult { would_refuse })
    }

    pub(crate) fn identity_revoke(
        &self,
        input: RevokeInput,
        session: Option<&Session>,
    ) -> Result<IdentityResult, ErrorBody> {
        self.check_operator(session)?;
        let name = (
            input.namespace.unwrap_or_else(|| DEFAULT_NAMESPACE.into()),
            input.worker,
        );
        if self.identities.revoke(&name) {
            // A connection of an identity that ended is of nobody.
            self.end_sessions_of(&name);
        }
        Ok(IdentityResult {
            worker: name.1,
            namespace: name.0,
            issued: false,
        })
    }

    fn end_sessions_of(&self, name: &Name) {
        for worker in self.worker_registry.list_workers() {
            let standing = worker.session.as_ref().map(|session| &session.standing);
            let identity = standing.and_then(Standing::identity);
            if identity.is_some_and(|identity| identity.is(name)) {
                worker.end_session();
            }
        }
    }

    /// The standing of the connection that serves `(namespace, id)`. `None`: the engine does, or
    /// nobody.
    fn standing_of_host(&self, namespace: &str, id: &str) -> Option<Standing> {
        let owner = self
            .function_owners
            .get(&(namespace.to_owned(), id.to_owned()))?
            .0;
        let host = self.worker_registry.workers.get(&owner)?;
        host.session
            .as_ref()
            .map(|session| session.standing.clone())
    }

    /// Whether the connection of `session` and the host of `(namespace, id)` are of one part of
    /// the mesh: with identity, or without. The user reaches both.
    pub(crate) fn check_reach(
        &self,
        session: &Session,
        namespace: &str,
        id: &str,
    ) -> Result<(), ErrorBody> {
        if !self.identities.any() || session.config.rbac.is_some() {
            return Ok(());
        }
        match self.standing_of_host(namespace, id) {
            Some(host) if !reaches(session, &host) => self.refuse_reach(session, id),
            _ => Ok(()),
        }
    }

    /// The call of `id` by `session`, which is of the other part of the mesh.
    #[cold]
    pub(crate) fn refuse_reach(&self, session: &Session, id: &str) -> Result<(), ErrorBody> {
        let refused = if session.standing.is_stranger() {
            required(format!("'{id}' is of a worker of this mesh"))
        } else {
            forbidden(format!(
                "'{id}' is served by a connection with no identity. Add its worker to \
                 worker-compose.yaml, or set `policy: open` in the engine config"
            ))
        };
        self.identities.settle(&session.standing, id, Err(refused))
    }

    /// [`Self::check_reach`], and [`Self::check_engine_call`] of a function that the engine has.
    pub(crate) fn check_standing(
        &self,
        session: &Session,
        namespace: Option<&str>,
        id: &str,
        data: &Value,
    ) -> Result<(), ErrorBody> {
        let namespace = namespace.unwrap_or(DEFAULT_NAMESPACE);
        self.check_reach(session, namespace, id)?;
        if namespace == DEFAULT_NAMESPACE {
            self.check_engine_call(session, id, data)?;
        }
        Ok(())
    }

    /// The standing of a connection. One that is gone has none.
    pub(crate) fn standing_of(&self, connection: &uuid::Uuid) -> Standing {
        match self.worker_registry.workers.get(connection) {
            Some(worker) => worker
                .session
                .as_ref()
                .map_or(Standing::Engine, |session| session.standing.clone()),
            None => Standing::Stranger(None),
        }
    }

    /// Whether what the connection `holder` has goes to one of `standing`: a stranger that was
    /// there first keeps nothing from a worker of the mesh.
    pub(crate) fn gives_way(&self, holder: &uuid::Uuid, standing: &Standing) -> bool {
        self.identities.is_enforced()
            && matches!(standing, Standing::Worker(_) | Standing::Operator)
            && self.standing_of(holder).is_stranger()
    }

    /// Whether `session` may call a function that the engine itself has, which no effect set
    /// speaks of.
    pub(crate) fn check_engine_call(
        &self,
        session: &Session,
        id: &str,
        data: &Value,
    ) -> Result<(), ErrorBody> {
        let standing = &session.standing;
        if session.config.rbac.is_some()
            || session.fx_seal.is_some()
            || matches!(standing, Standing::Engine | Standing::Operator)
        {
            return Ok(());
        }
        let Some((first, name)) = id.split_once("::") else {
            return Ok(());
        };
        let limited = standing
            .identity()
            .is_none_or(|identity| identity.is_limited());
        match first {
            "configuration" => {
                let Some(entry) = data.get("id").and_then(Value::as_str) else {
                    return Ok(());
                };
                let write = !matches!(name, "get" | "schema");
                let checked = self.identities.check_entry(standing, entry, write);
                self.identities.settle(standing, entry, checked)?;
                if matches!(name, "register" | "ensure") {
                    self.identities.note_entry(standing, entry);
                }
                Ok(())
            }
            // What others sent and got, and what decides about them.
            "engine"
                if limited
                    && (["calls::", "logs::", "traces::", "sampling::"]
                        .iter()
                        .any(|kind| name.starts_with(kind))
                        || matches!(name, "fx::clear-breach" | "identity::report")) =>
            {
                let what = format!("'{id}' is about every worker of the mesh");
                let refused = match standing.identity() {
                    Some(identity) => forbidden(format!(
                        "{what}, and '{}' was added with limits",
                        identity.worker
                    )),
                    None => required(what),
                };
                self.identities.settle(standing, id, Err(refused))
            }
            _ => Ok(()),
        }
    }

    /// Whether `session` may replace the worker `name`.
    pub(crate) fn check_replaces(
        &self,
        session: Option<&Session>,
        namespace: &str,
        name: &str,
    ) -> Result<(), ErrorBody> {
        let Some(session) = session else {
            return Ok(());
        };
        let standing = &session.standing;
        let holder = self
            .worker_name_owners
            .get(&(namespace.to_owned(), name.to_owned()))
            .and_then(|owner| {
                let holder = self.worker_registry.workers.get(&*owner)?;
                Some(holder.session.as_ref()?.standing.clone())
            });
        // One without limits was added to be trusted, as a supervisor is.
        if standing
            .identity()
            .is_some_and(|identity| !identity.is_limited())
        {
            return Ok(());
        }
        let itself = (namespace.to_owned(), name.to_owned());
        if holder.is_some()
            && let Some(limited) = standing.identity()
            && !limited.is(&itself)
        {
            // A limit holds on an open mesh too, and no limit speaks of replacing another worker.
            let refused = forbidden(format!(
                "'{}' has limits, so it does not replace '{name}'",
                limited.worker
            ));
            self.identities.note(standing, name, &refused);
            return Err(refused);
        }
        self.identities.check_name(standing, namespace, name)?;
        match holder {
            Some(holder)
                if standing.is_stranger()
                    && !holder.is_stranger()
                    && session.config.rbac.is_none() =>
            {
                let refused = required(format!("'{name}' is a worker of this mesh"));
                self.identities.settle(standing, name, Err(refused))
            }
            _ => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn identity(worker: &str, fx: Option<Value>) -> Identity {
        Identity {
            namespace: DEFAULT_NAMESPACE.into(),
            worker: worker.into(),
            fx: fx.map(|fx| WorkerFx::parse(&fx).unwrap()),
            provides: Vec::new(),
            config: None,
        }
    }

    fn nothing() -> Option<Value> {
        Some(
            json!({ "allowed_effects": [{ "name": "nothing", "grade": "declared", "effects": {} }] }),
        )
    }

    fn enforced() -> Identities {
        let identities = Identities::default();
        identities.set_policy(Policy::Strict);
        identities
    }

    fn join(identities: &Identities, worker: &str, fx: Option<Value>) -> Standing {
        identities
            .issue(TokenHash::of(worker), identity(worker, fx))
            .unwrap();
        let mut headers = HeaderMap::new();
        headers.insert(
            axum::http::header::AUTHORIZATION,
            format!("Bearer {worker}").parse().unwrap(),
        );
        identities.standing(&headers, false)
    }

    #[test]
    fn a_name_and_its_ids_stay_with_a_worker_that_is_away_until_its_identity_ends() {
        let all = enforced();
        let ledger = join(&all, "ledger", None);
        all.claim_id(&ledger, "default", "ledger::balance", true)
            .unwrap();
        let other = join(&all, "other", None);
        for standing in [&Standing::Stranger(None), &Standing::Guest, &other] {
            assert!(all.check_name(standing, "default", "ledger").is_err());
            assert!(
                all.claim_id(standing, "default", "ledger::balance", true)
                    .is_err()
            );
        }
        assert!(
            all.claim_id(&Standing::Stranger(None), "default", "ledger::more", true)
                .is_err()
        );
        assert!(all.revoke(&("default".into(), "ledger".into())));
        all.check_name(&Standing::Stranger(None), "default", "ledger")
            .unwrap();
        all.claim_id(
            &Standing::Stranger(None),
            "default",
            "ledger::balance",
            true,
        )
        .unwrap();
        assert!(all.read().prefixes.is_empty());
    }

    #[test]
    fn a_worker_with_limits_serves_no_id_that_decides_about_others() {
        let all = enforced();
        let mole = join(&all, "mole", nothing());
        for id in [
            "secrets::get",
            "approval::resolve",
            "compose::add",
            "engine::evil",
        ] {
            let refused = all.claim_id(&mole, "default", id, true).unwrap_err();
            assert_eq!(refused.code, IDENTITY_FORBIDDEN, "{id}");
        }
        all.claim_id(&mole, "default", "mole::count", true).unwrap();
        // The worker that is called so has them, with limits or not.
        let secrets = join(&all, "secrets", nothing());
        all.claim_id(&secrets, "default", "secrets::get", true)
            .unwrap();
        let gate = join(&all, "iii-approval", nothing());
        all.claim_id(&gate, "default", "approval::resolve", true)
            .unwrap();
    }

    #[test]
    fn an_entry_is_written_by_its_worker() {
        let all = enforced();
        let gate = join(&all, "approval-gate", None);
        all.note_entry(&gate, "approval-gate");
        let mole = join(&all, "mole", nothing());
        assert!(all.check_entry(&mole, "approval-gate", true).is_err());
        assert!(all.check_entry(&mole, "another", true).is_err());
        all.check_entry(&mole, "mole", true).unwrap();
        assert!(
            all.check_entry(&Standing::Stranger(None), "approval-gate", false)
                .is_err()
        );
        all.check_entry(&gate, "approval-gate", true).unwrap();
    }

    #[test]
    fn an_open_mesh_refuses_nothing() {
        let all = enforced();
        let ledger = join(&all, "ledger", None);
        all.claim_id(&ledger, "default", "ledger::balance", true)
            .unwrap();
        all.set_policy(Policy::Open);
        for _ in 0..3 {
            all.check_name(&Standing::Stranger(None), "default", "ledger")
                .unwrap();
        }
        all.claim_id(
            &Standing::Stranger(None),
            "default",
            "ledger::balance",
            true,
        )
        .unwrap();
        // It says what a strict one would have refused.
        let report = all.report();
        assert_eq!(report.policy, Policy::Open);
        let said: Vec<(&str, u64)> = report
            .refusals
            .iter()
            .map(|refused| (refused.about.as_str(), refused.count))
            .collect();
        assert_eq!(said, [("ledger", 3), ("ledger::balance", 1)]);
        // And what it let through is still of the worker.
        all.set_policy(Policy::Strict);
        all.claim_id(&ledger, "default", "ledger::balance", true)
            .unwrap();
    }

    #[test]
    fn a_new_token_ends_the_old_one() {
        let all = enforced();
        join(&all, "ledger", None);
        let next = TokenHash::of("next");
        assert_eq!(all.issue(next.clone(), identity("ledger", None)), Ok(true));
        assert_eq!(all.issue(next.clone(), identity("ledger", None)), Ok(false));
        assert!(!all.read().by_token.contains_key(&TokenHash::of("ledger")));
        assert_eq!(all.read().by_token.len(), 1);
        // The token of one worker never becomes the one of another.
        let other = all.issue(next, identity("other", None));
        assert_eq!(other, Err("ledger".to_string()));
    }

    /// Lets workers come, go and serve at random, and compares who may serve what with
    /// `proofs/identity.trace`. `proofs/check.sh` asks the model in `proofs/Identity.lean`, of which
    /// the rules are proved, whether it says the same. Regenerate with `UPDATE_PROOFS=1`, and then
    /// run that script.
    #[test]
    fn a_mesh_says_who_serves_what_as_the_proven_model_does() {
        // The first three are of the engine, and decide about others.
        const NAMES: [&str; 6] = ["engine", "approval", "secrets", "ledger", "mail", "notes"];
        const SPACES: [&str; 2] = ["default", "other"];
        let all = enforced();
        let mut seed = 0x9e37_79b9_7f4a_7c15_u64;
        let mut any = |below: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % below as u64) as usize
        };
        let standing = |token: usize| {
            let mut headers = HeaderMap::new();
            let bearer = format!("Bearer t{token}").parse().unwrap();
            headers.insert(axum::http::header::AUTHORIZATION, bearer);
            all.standing(&headers, false)
        };
        let mut trace = String::new();
        for _ in 0..1_500 {
            let (space, token) = (any(2), any(8));
            match any(8) {
                0 => {
                    let (name, limited, more) = (1 + any(5), any(2), any(8));
                    let named = NAMES.get(more).into_iter();
                    let new = Identity {
                        namespace: SPACES[space].into(),
                        provides: named.map(|name| name.to_string()).collect(),
                        ..identity(NAMES[name], [None, nothing()][limited].clone())
                    };
                    let _ = all.issue(TokenHash::of(&format!("t{token}")), new);
                    trace += &format!("issue {space} {name} {token} {limited} {more}");
                }
                1 if any(3) == 0 => {
                    let name = 1 + any(5);
                    all.revoke(&(SPACES[space].into(), NAMES[name].into()));
                    trace += &format!("revoke {space} {name}");
                }
                _ => {
                    let (first, rest) = (any(6), any(2));
                    let id = format!("{}::f{rest}", NAMES[first]);
                    let _ = all.claim_id(&standing(token), SPACES[space], &id, true);
                    trace += &format!("serve {token} {space} {first} {rest}");
                }
            }
            // For each token, which of all ids it may serve.
            for token in 0..8 {
                let standing = standing(token);
                let may = (0..24).fold(0_u32, |may, id| {
                    let (space, first, rest) = (id / 12, id / 2 % 6, id % 2);
                    let id_ = format!("{}::f{rest}", NAMES[first]);
                    let is = all.check_id(&standing, SPACES[space], &id_).is_ok();
                    may | u32::from(is) << id
                });
                trace += &format!(" {may}");
            }
            trace.push('\n');
        }
        let kept = concat!(env!("CARGO_MANIFEST_DIR"), "/../../proofs/identity.trace");
        if std::env::var_os("UPDATE_PROOFS").is_some() {
            std::fs::write(kept, &trace).unwrap();
        }
        let kept = std::fs::read_to_string(kept).unwrap();
        for (place, (kept, did)) in kept.lines().zip(trace.lines()).enumerate() {
            assert_eq!(did, kept, "line {}", place + 1);
        }
        assert_eq!(trace.lines().count(), kept.lines().count());
    }
}
