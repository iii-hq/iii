// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

use iii_fx_policy::{FunctionId, Name, NamedTier, Origin, ScopeLimit, builtin};
use serde_json::Value;

pub(in crate::fx) enum Bound {
    Named(Name),
    Inline(NamedTier),
}

impl Bound {
    pub(in crate::fx) fn parse(value: &Value) -> Result<Self, &'static str> {
        let invalid =
            "invalid function bound: expected a tier name or an object with grade and effects";
        match value {
            Value::String(name) => Name::new(name).map(Self::Named).map_err(|_| invalid),
            Value::Object(fields) if !fields.contains_key("name") => {
                // NamedTier requires an explicit grade and rejects extra fields.
                let mut fields = fields.clone();
                fields.insert("name".into(), Value::from("inline"));
                serde_json::from_value(Value::Object(fields))
                    .map(Self::Inline)
                    .map_err(|_| invalid)
            }
            _ => Err(invalid),
        }
    }

    pub(super) fn resolve(
        self,
        id: &FunctionId,
        owner: &str,
        assigned: &[NamedTier],
    ) -> Result<ScopeLimit, String> {
        let tier = match self {
            Self::Inline(tier) => tier,
            Self::Named(name) => match name.as_str() {
                "read-only" => builtin::read_only(),
                "enforced" => builtin::enforced(),
                _ => assigned
                    .iter()
                    .find(|tier| tier.name() == &name)
                    .cloned()
                    .ok_or_else(|| {
                        format!("function bound '{name}' is not assigned to container '{owner}'")
                    })?,
            },
        };
        ScopeLimit::new(Origin::Bound(id.clone()), vec![tier]).map_err(|error| error.to_string())
    }
}
