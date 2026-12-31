// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! Who may write a configuration entry: the entry's optional `writers` list
//! and the caller of the write, read from the running invocation.

use uuid::Uuid;

use crate::{
    engine::Engine,
    observer::InvocationCtx,
    protocol::{DEFAULT_NAMESPACE, effective_namespace},
    workers::configuration::{store::StoreError, structs::ConfigurationEntry},
};

/// In a list a call sends, the caller's own name. Never a name on its own: a
/// stored `self` (written into a file by hand) names no worker.
pub const SELF: &str = "self";

/// Only the first slash separates the namespace. A stored bare `self`
/// is reserved and cannot identify a worker.
fn writer_parts(writer: &str) -> Option<(&str, &str)> {
    let (namespace, name) = writer
        .split_once('/')
        .unwrap_or((DEFAULT_NAMESPACE, writer));
    (writer != SELF && !namespace.trim().is_empty() && !name.trim().is_empty())
        .then_some((namespace, name))
}

/// The caller of a configuration write, as the writers check sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WriteCaller {
    /// No invocation context or no caller on it, including EngineTrait::call.
    /// Always a writer.
    Engine,
    /// A worker connection under the name it registered, or the one an open
    /// handover (`engine::workers::handover`) is about to give it.
    Worker { namespace: String, name: String },
    /// A caller is present but has no connection with a leased name, or the
    /// call came through an observer. Never a writer on a listed entry.
    Unnamed,
    /// A connection that has not finished registering, so its name is not
    /// known yet. The same call can succeed later.
    Registering,
}

impl WriteCaller {
    /// The caller of the invocation whose handler is running. Name and
    /// namespace are read from the connection in one lookup; a connection
    /// that has gone is no longer a writer.
    pub fn current(engine: &Engine) -> Self {
        let Some(ctx) = InvocationCtx::current() else {
            return Self::Engine;
        };
        // The observing worker chose this function and the host the payload.
        // Neither decided on the write alone, so it counts as neither's.
        if ctx.activation.is_some() {
            return Self::Unnamed;
        }
        let Some(caller) = ctx.caller() else {
            return Self::Engine;
        };
        let Some(worker_id) = caller
            .worker_id
            .as_deref()
            .and_then(|id| Uuid::parse_str(id).ok())
        else {
            return Self::Unnamed;
        };
        // Read before the name, which is stored first: a registration that
        // finishes in between is seen by its name.
        let pending = engine.registration_pending(&worker_id);
        let registered = engine
            .worker_registry
            .workers
            .get(&worker_id)
            .map(|worker| {
                let namespace = effective_namespace(&worker.namespace).to_string();
                (namespace, worker.name.clone())
            });
        match registered {
            Some((namespace, Some(name)))
                if crate::workers::engine_fn::leases_worker_name(&name) =>
            {
                Self::Worker { namespace, name }
            }
            // The replacement of an open handover waits for its name until all
            // it registers is there, and may have to write before that.
            Some((_, None)) if pending => match engine.name_to_take(worker_id) {
                Some((namespace, name)) => Self::Worker { namespace, name },
                None => Self::Registering,
            },
            _ => Self::Unnamed,
        }
    }

    /// Use the short spelling only when it decodes to this same worker.
    pub fn writer_name(&self) -> Option<String> {
        let Self::Worker { namespace, name } = self else {
            return None;
        };
        let identity = Some((namespace.as_str(), name.as_str()));
        if namespace == DEFAULT_NAMESPACE && writer_parts(name) == identity {
            return Some(name.clone());
        }
        let qualified = format!("{namespace}/{name}");
        (writer_parts(&qualified) == identity).then_some(qualified)
    }

    /// Whether the caller may write an entry with these `writers`.
    pub fn may_write(&self, writers: Option<&[String]>) -> bool {
        let Some(writers) = writers else {
            return true;
        };
        match self {
            Self::Engine => true,
            Self::Unnamed | Self::Registering => false,
            Self::Worker { namespace, name } => writers
                .iter()
                .any(|writer| writer_parts(writer) == Some((namespace.as_str(), name.as_str()))),
        }
    }

    /// Refuses the write unless the caller may write `entry`.
    pub fn check(&self, entry: &ConfigurationEntry) -> Result<(), StoreError> {
        if self.may_write(entry.writers.as_deref()) {
            return Ok(());
        }
        if *self == Self::Registering {
            return Err(StoreError::RegistrationPending);
        }
        Err(StoreError::NotAWriter {
            id: entry.id.clone(),
            caller: self
                .writer_name()
                .unwrap_or_else(|| "a caller that counts as no named worker".to_string()),
        })
    }

    /// Refuses a migration `caller` may not make: it must be a writer of each
    /// entry that has `writers`, and a real move (a source to another id)
    /// must not add `writers` to an existing destination or take them off.
    pub fn check_migration(
        &self,
        source: Option<&ConfigurationEntry>,
        destination: Option<&ConfigurationEntry>,
    ) -> Result<(), StoreError> {
        for entry in [source, destination].into_iter().flatten() {
            self.check(entry)?;
        }
        if let (Some(source), Some(destination)) = (source, destination) {
            let change = match (&source.writers, &destination.writers) {
                (Some(_), None) => Some("add"),
                (None, Some(_)) => Some("remove"),
                _ => None,
            };
            if let Some(change) = change {
                return Err(StoreError::WritersMismatch {
                    from: source.id.clone(),
                    to: destination.id.clone(),
                    change,
                });
            }
        }
        Ok(())
    }

    /// The list a call sent, with `self` replaced by the caller's name.
    pub fn resolve(&self, writers: Option<Vec<String>>) -> Result<Option<Vec<String>>, StoreError> {
        let Some(writers) = writers else {
            return Ok(None);
        };
        writers
            .into_iter()
            .map(|writer| {
                if writer != SELF && writer_parts(&writer).is_none() {
                    return Err(StoreError::InvalidWriters(
                        "a writer must name a worker with a nonempty namespace and name"
                            .to_string(),
                    ));
                }
                if writer != SELF {
                    return Ok(writer);
                }
                if *self == Self::Registering {
                    return Err(StoreError::RegistrationPending);
                }
                self.writer_name().ok_or_else(|| {
                    StoreError::InvalidWriters(
                        "`self` names the calling worker, and this call counts as no named worker's"
                            .to_string(),
                    )
                })
            })
            .collect::<Result<Vec<_>, _>>()
            .map(Some)
    }

    /// Authorize changes to an accepted entry. Without one, leave the list
    /// unresolved until the adapter knows whether the file already exists.
    pub fn writers_after(
        &self,
        id: &str,
        prior: Option<&ConfigurationEntry>,
        sent: Option<Vec<String>>,
    ) -> Result<Option<Vec<String>>, StoreError> {
        let Some(prior) = prior else {
            return Ok(sent);
        };
        self.check(prior)?;
        match &prior.writers {
            Some(kept) => Ok(Some(self.resolve(sent)?.unwrap_or_else(|| kept.clone()))),
            None => {
                Self::ignore_writers(id, sent);
                Ok(None)
            }
        }
    }

    pub fn ignore_writers(id: &str, sent: Option<Vec<String>>) {
        if sent.is_some() {
            tracing::warn!(
                configuration_id = %id,
                "Ignored `writers` sent for configuration '{id}', which exists without them; add them to the entry's file to set them"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn worker(namespace: &str, name: &str) -> WriteCaller {
        WriteCaller::Worker {
            namespace: namespace.into(),
            name: name.into(),
        }
    }

    fn list(names: &[&str]) -> Vec<String> {
        names.iter().map(|name| name.to_string()).collect()
    }

    #[test]
    fn a_worker_is_named_bare_in_the_default_namespace_and_qualified_elsewhere() {
        let writers = list(&["billing", "laptop/sync"]);
        assert!(worker("default", "billing").may_write(Some(&writers)));
        assert!(worker("laptop", "sync").may_write(Some(&writers)));
        assert!(!worker("laptop", "billing").may_write(Some(&writers)));
        assert!(!worker("default", "sync").may_write(Some(&writers)));
        assert!(worker("default", "billing").may_write(Some(&list(&["default/billing"]))));
    }

    #[test]
    fn engine_writes_anything_and_an_unnamed_caller_nothing_listed() {
        let writers = list(&["billing"]);
        assert!(WriteCaller::Engine.may_write(Some(&writers)));
        assert!(!WriteCaller::Unnamed.may_write(Some(&writers)));
        assert!(WriteCaller::Unnamed.may_write(None));
    }

    #[test]
    fn a_stored_self_names_no_worker() {
        assert!(!worker("default", "self").may_write(Some(&list(&["self"]))));
    }

    #[test]
    fn self_cannot_encode_a_namespace_containing_a_slash() {
        let caller = worker("office/laptop", "billing");
        assert!(matches!(
            caller.resolve(Some(list(&["self"]))),
            Err(StoreError::InvalidWriters(_))
        ));
        assert!(!caller.may_write(Some(&list(&["office/laptop/billing"]))));
    }

    #[test]
    fn qualified_writers_need_both_parts() {
        for writer in ["/billing", "laptop/", "laptop/ "] {
            assert!(matches!(
                WriteCaller::Engine.resolve(Some(list(&[writer]))),
                Err(StoreError::InvalidWriters(_))
            ));
        }
    }

    #[test]
    fn self_is_replaced_by_the_callers_name() {
        assert_eq!(
            worker("laptop", "sync")
                .resolve(Some(list(&["self", "billing"])))
                .unwrap(),
            Some(list(&["laptop/sync", "billing"]))
        );
        assert!(matches!(
            WriteCaller::Engine.resolve(Some(list(&["self"]))),
            Err(StoreError::InvalidWriters(_))
        ));
        assert!(matches!(
            worker("default", "billing").resolve(Some(list(&[" "]))),
            Err(StoreError::InvalidWriters(_))
        ));
    }
}
