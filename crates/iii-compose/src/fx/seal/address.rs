// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The value of a key, and the destination of an address. A key reads the container env or
//! the execution configuration now; the type's default applies only when the key is absent.

use std::collections::BTreeMap;
use std::num::NonZeroU16;

use iii_sandbox_contract::{SealDestination, SealHost};

use super::diagnostic::{DiagnosticCode, KeyRef};
use super::interface::Source;
use crate::fx::json::Json;
use crate::fx::places::{self, AddressProblem, Given};

/// Who chose a value: the author (written in the type, or its default) or the operator.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Origin {
    Fixed,
    Default,
    Operator,
}

/// The values a key can read: the container env and the execution configuration.
pub(super) struct Values<'a> {
    env: &'a BTreeMap<String, String>,
    config: Given,
}

impl<'a> Values<'a> {
    pub fn new(env: &'a BTreeMap<String, String>, config: &serde_json::Value) -> Self {
        Self {
            env,
            config: Given {
                env: Json::Null,
                config: Json::from(config),
            },
        }
    }

    /// The value of `source`, and who chose it.
    pub fn get(&self, source: &Source<String>) -> Result<(String, Origin), DiagnosticCode> {
        match source {
            Source::Fixed(value) => Ok((value.clone(), Origin::Fixed)),
            Source::Keyed { key, default } => self.value(key, default.as_deref()),
        }
    }

    /// The value of `key`, else `default`. An env name that compose reserves is never read:
    /// compose sets it, and the user env cannot hold it.
    fn value(
        &self,
        key: &KeyRef,
        default: Option<&str>,
    ) -> Result<(String, Origin), DiagnosticCode> {
        let found = match key {
            KeyRef::Env(name) if reserved(name) => None,
            KeyRef::Env(name) => self.env.get(name).cloned(),
            KeyRef::Config(dotted) => {
                match places::value_at(&self.config, "config", &Json::from(dotted.as_str())) {
                    Json::Null => None,
                    Json::String(value) => Some(value),
                    _ => return Err(DiagnosticCode::ValueNotText),
                }
            }
        };
        // An empty value exists: the worker reads it, so the default does not apply.
        match (found, default) {
            (Some(value), _) if value.is_empty() => Err(DiagnosticCode::ValueEmpty),
            (Some(value), _) => Ok((value, Origin::Operator)),
            (None, Some("")) => Err(DiagnosticCode::ValueEmpty),
            (None, Some(default)) => Ok((default.to_string(), Origin::Default)),
            (None, None) => Err(DiagnosticCode::KeyUnset),
        }
    }

    /// The destination of an address. A fixed host is lowercased; a key's value is a URL or
    /// `host:port`, read as the check reads it ([`places::address_parts`]).
    pub fn destination(
        &self,
        source: &Source<(String, u16)>,
    ) -> Result<SealDestination, DiagnosticCode> {
        let (host, port) = match source {
            Source::Fixed((host, port)) => (host.to_ascii_lowercase(), *port),
            Source::Keyed { key, default } => {
                let (value, _) = self.value(key, default.as_deref())?;
                places::address_parts(&value).map_err(|problem| match problem {
                    AddressProblem::NotAnAddress => DiagnosticCode::NotAnAddress,
                    AddressProblem::NoPort => DiagnosticCode::NoPort,
                })?
            }
        };
        sealable(host, port)
    }
}

/// An env name that compose sets itself, which a key never reads.
pub(super) fn reserved(name: &str) -> bool {
    crate::spawn::is_reserved_env(name) || crate::spawn::is_host_user_id(name)
}

/// A destination of the contract: a canonical host and a port that is not zero.
pub(super) fn sealable(host: String, port: u16) -> Result<SealDestination, DiagnosticCode> {
    Ok(SealDestination {
        host: SealHost::try_from(host).map_err(|_| DiagnosticCode::HostNotSealable)?,
        port: NonZeroU16::new(port).ok_or(DiagnosticCode::NotAnAddress)?,
    })
}
