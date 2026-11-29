//! What a function declares that it touches (Earned Effects, prototype).
//!
//! The declaration is the total: what the function touches itself, and what
//! it touches through the functions it calls. The engine compares it with the
//! tier of the caller before it delivers a call.

use serde::{Deserialize, Serialize};

/// The effects of a function. Each key is a list of resources.
///
/// ```rust
/// # use iii_sdk::{Effects, Resource};
/// let effects = Effects::new()
///     .read(Resource::new("state").fields(["scope"]))
///     .external(Resource::new("stripe"));
/// ```
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Effects {
    /// The resources the function reads.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub read: Vec<Resource>,
    /// The resources the function changes.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub write: Vec<Resource>,
    /// The resources where the function removes information.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub destroy: Vec<Resource>,
    /// The destinations outside the engine.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub external: Vec<Resource>,
}

impl Effects {
    /// Effects that touch nothing. It serializes as `{}`.
    pub fn new() -> Self {
        Self::default()
    }

    pub fn read(mut self, resource: Resource) -> Self {
        self.read.push(resource);
        self
    }

    pub fn write(mut self, resource: Resource) -> Self {
        self.write.push(resource);
        self
    }

    pub fn destroy(mut self, resource: Resource) -> Self {
        self.destroy.push(resource);
        self
    }

    pub fn external(mut self, resource: Resource) -> Self {
        self.external.push(resource);
        self
    }
}

/// One resource a function touches.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Resource {
    /// The name of the resource: `state`, `stripe`.
    pub resource: String,
    /// The payload fields of this function that hold the scope. Empty: the
    /// function has no binding.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fields: Vec<String>,
}

impl Resource {
    pub fn new(resource: impl Into<String>) -> Self {
        Self {
            resource: resource.into(),
            fields: Vec::new(),
        }
    }

    /// The payload fields that hold the scope of this resource.
    pub fn fields<I, S>(mut self, fields: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.fields = fields.into_iter().map(Into::into).collect();
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn empty_effects_serialize_as_an_empty_object() {
        assert_eq!(serde_json::to_value(Effects::new()).unwrap(), json!({}));
    }

    #[test]
    fn a_binding_serializes_as_fields() {
        let effects = Effects::new().write(Resource::new("state").fields(["scope"]));
        assert_eq!(
            serde_json::to_value(effects).unwrap(),
            json!({ "write": [ { "resource": "state", "fields": ["scope"] } ] })
        );
    }
}
