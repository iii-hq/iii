// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! How an override merges onto a worker's configuration.

/// Merges `config_override` onto a fetched base.
///
/// Maps merge key by key. Arrays and scalars replace wholesale — half-merged
/// lists are never what an operator means. An explicit `null` is a value that
/// replaces, not a delete operator. A mapping whose `name` the override
/// changes is replaced whole: the keys beside `name` belong to the variant it
/// picks (see [`picks_another_variant`]).
pub fn merge(base: serde_yaml::Value, override_value: serde_yaml::Value) -> serde_yaml::Value {
    match (base, override_value) {
        (serde_yaml::Value::Mapping(base), serde_yaml::Value::Mapping(overrides))
            if picks_another_variant(&base, &overrides) =>
        {
            serde_yaml::Value::Mapping(overrides)
        }
        (serde_yaml::Value::Mapping(mut base), serde_yaml::Value::Mapping(overrides)) => {
            for (key, value) in overrides {
                // Merged in place so an override never reshuffles the document:
                // the delivered value stays diffable against the base.
                match base.get_mut(&key) {
                    Some(slot) => {
                        let existing = std::mem::replace(slot, serde_yaml::Value::Null);
                        *slot = merge(existing, value);
                    }
                    None => {
                        base.insert(key, value);
                    }
                }
            }
            serde_yaml::Value::Mapping(base)
        }
        (_, override_value) => override_value,
    }
}

/// `{name: …, config: …}` is how a variant is chosen everywhere in iii: the
/// adapters of state, queue, cron, pubsub and the engine's own configuration
/// worker. The keys beside `name` belong to the variant it picks, so an
/// override that picks another one replaces the mapping whole. Merging would
/// carry the old variant's keys into the new one, and a closed schema then
/// rejects the result (iii-hq/iii#2138: `store_method` from `kv` leaking into
/// `redis`).
fn picks_another_variant(base: &serde_yaml::Mapping, overrides: &serde_yaml::Mapping) -> bool {
    let key = serde_yaml::Value::from("name");
    matches!(
        (base.get(&key), overrides.get(&key)),
        (Some(serde_yaml::Value::String(a)), Some(serde_yaml::Value::String(b))) if a != b
    )
}
