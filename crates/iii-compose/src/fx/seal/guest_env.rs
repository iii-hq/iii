// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The `env` of a sealed start (R7 task 6): the container's own variables, with no `III_*`
//! name of its own, and the [`SEALED_GUEST_ENV`] values Compose sets. `III_FX` is not one:
//! the ceiling reaches the engine through `engine::fx::seal::arm`. The adapter adds `III_URL`,
//! `III_ENGINE_URL` and `III_WORKER_NAME` itself.

use std::collections::BTreeMap;

use iii_sandbox_contract::SEALED_GUEST_ENV;

/// The prefix of the names that a sealed guest takes from Compose and the adapter only: a user
/// variable with it is refused at validation (`FX_SEALED_RESERVED_ENV`) and never reaches the
/// guest. The one place of this list.
const RESERVED_PREFIX: &str = "III_";

/// Whether a sealed container cannot set the variable `name`.
pub fn is_reserved_sealed_env(name: &str) -> bool {
    name.starts_with(RESERVED_PREFIX)
}

/// What Compose sets of [`SEALED_GUEST_ENV`] for one start.
pub struct GuestValues<'a> {
    /// The run token: the guest's bearer on the sealed listener.
    pub token: &'a str,
    pub namespace: &'a str,
    /// `III_CONFIG_NAME`, when the container has a configuration entry.
    pub config_name: Option<&'a str>,
    /// `III_COMPOSE_DIR`: grants keep their host path in the guest, so a relative path of the
    /// configuration reads the same file.
    pub compose_dir: &'a str,
}

/// `user_env` without any `III_*` name, then the values of [`SEALED_GUEST_ENV`].
pub fn guest_env(
    user_env: &BTreeMap<String, String>,
    values: &GuestValues<'_>,
) -> BTreeMap<String, String> {
    let mut env: BTreeMap<String, String> = user_env
        .iter()
        .filter(|(name, _)| !is_reserved_sealed_env(name))
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect();
    for name in SEALED_GUEST_ENV {
        let value = match name {
            "III_TOKEN" => Some(values.token),
            "III_NAMESPACE" => Some(values.namespace),
            "III_CONFIG_NAME" => values.config_name,
            "III_COMPOSE_DIR" => Some(values.compose_dir),
            _ => None,
        };
        if let Some(value) = value {
            env.insert(name.to_string(), value.to_string());
        }
    }
    env
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guest_env_keeps_the_allow_list_and_never_iii_fx_interface_or_sandbox_names() {
        let user = BTreeMap::from(
            [
                ("DATABASE_URL", "postgres://db:5432/x"),
                ("III_TOKEN", "the user's own"),
                ("III_FX", "{\"ceiling\":\"confirmed\"}"),
                ("III_INTERFACE", "/srv/app/api/interface.json"),
                ("III_SANDBOX_TOKEN", "scoped"),
                ("III_CALL_DEFAULTS", "{}"),
                ("III_COMPOSE_FILE", "/srv/app/worker-compose.yaml"),
                ("III_URL", "ws://127.0.0.1:49134"),
            ]
            .map(|(name, value)| (name.to_string(), value.to_string())),
        );
        let env = guest_env(
            &user,
            &GuestValues {
                token: "a1b2",
                namespace: "shop",
                config_name: Some("shop.api"),
                compose_dir: "/srv/app",
            },
        );
        assert_eq!(
            env,
            BTreeMap::from(
                [
                    ("DATABASE_URL", "postgres://db:5432/x"),
                    ("III_COMPOSE_DIR", "/srv/app"),
                    ("III_CONFIG_NAME", "shop.api"),
                    ("III_NAMESPACE", "shop"),
                    ("III_TOKEN", "a1b2"),
                ]
                .map(|(name, value)| (name.to_string(), value.to_string()))
            )
        );
        let env = guest_env(
            &BTreeMap::new(),
            &GuestValues {
                token: "a1b2",
                namespace: "shop",
                config_name: None,
                compose_dir: "/srv/app",
            },
        );
        assert!(!env.contains_key("III_CONFIG_NAME"));
    }
}
