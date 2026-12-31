use std::marker::PhantomData;

use schemars::{JsonSchema, r#gen::SchemaGenerator, schema::Schema};
use serde::{Deserialize, Deserializer, Serialize, Serializer, de::DeserializeOwned};
use serde_json::Value;

use crate::protocol::{CallRequest, CallRequestWithMetadata, Dispatch};
use crate::{Error, current_client};

const MARKER: &str = "x-iii-function-ref";

/// A typed function ID passed in an invocation payload. On the wire it is just
/// a string, resolved by the engine in the invocation's namespace. The type
/// parameters describe the called function's input and output; they do not
/// grant access or become part of the wire value.
///
/// This is separate from [`crate::runtime::FunctionRef`], the registration
/// and lifecycle handle returned by [`crate::IIIClient::register_function`].
pub struct PayloadFunctionRef<I, O> {
    id: String,
    types: PhantomData<fn(I) -> O>,
}

impl<I, O> PayloadFunctionRef<I, O> {
    /// Build a reference to a qualified function ID (e.g. `orders::get`).
    /// This checks the spelling, not whether the function exists or is callable.
    pub fn new(id: impl Into<String>) -> Result<Self, Error> {
        let id = id.into();
        if !crate::fx_env::function_id_ok(&id) {
            return Err(Error::Serde("invalid payload function reference ID".into()));
        }
        Ok(Self {
            id,
            types: PhantomData,
        })
    }

    /// The function ID carried in the payload, with no namespace field.
    pub fn id(&self) -> &str {
        &self.id
    }

    /// Build a typed request routed through the engine. Add ordinary call
    /// options, such as timeout or metadata, before passing it to
    /// [`crate::IIIClient::call`]. Keep dispatch set to `Remote` and use the
    /// current worker's namespace to match the engine's reference resolution.
    pub fn request(&self, input: I) -> Result<CallRequestWithMetadata, Error>
    where
        I: Serialize,
    {
        Ok(CallRequest::new(&self.id, serde_json::to_value(input)?).dispatch(Dispatch::Remote))
    }

    /// Route the reference through the current SDK client, preserving the
    /// active invocation's namespace and effects context. Never runs locally
    /// or opens a connection. Deserializes the engine's reply as `O`.
    pub async fn call(&self, input: I) -> Result<O, Error>
    where
        I: Serialize,
        O: DeserializeOwned,
    {
        let client = current_client()?;
        // Match reference resolution in this worker's namespace, even for an
        // ID with a prefix that ordinary implicit calls route to `default`.
        let namespace = client
            .namespace()
            .unwrap_or_else(|| crate::protocol::DEFAULT_NAMESPACE.to_owned());
        let output = client
            .call(self.request(input)?.namespace(namespace))
            .await?;
        Ok(serde_json::from_value(output)?)
    }
}

impl<I, O> Clone for PayloadFunctionRef<I, O> {
    fn clone(&self) -> Self {
        Self {
            id: self.id.clone(),
            types: PhantomData,
        }
    }
}

impl<I, O> std::fmt::Debug for PayloadFunctionRef<I, O> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("PayloadFunctionRef([redacted])")
    }
}

impl<I, O> Serialize for PayloadFunctionRef<I, O> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.id)
    }
}

impl<'de, I, O> Deserialize<'de> for PayloadFunctionRef<I, O> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let id = String::deserialize(deserializer)
            .map_err(|_| serde::de::Error::custom("payload function reference must be a string"))?;
        Self::new(id).map_err(serde::de::Error::custom)
    }
}

impl<I, O> JsonSchema for PayloadFunctionRef<I, O> {
    fn schema_name() -> String {
        "PayloadFunctionRef".to_owned()
    }

    fn is_referenceable() -> bool {
        false
    }

    fn json_schema(generator: &mut SchemaGenerator) -> Schema {
        let mut schema = String::json_schema(generator).into_object();
        schema.extensions.insert(MARKER.into(), Value::Bool(true));
        Schema::Object(schema)
    }
}

/// The smallest request schema with a reference.
#[cfg(test)]
pub(crate) fn marked_schema() -> Value {
    serde_json::json!({ MARKER: true })
}

/// Find declarations at schema positions, not in annotations or among property
/// names. Walk even unsupported applicators: only the engine validates which
/// marked shapes can be safely interpreted.
pub(crate) fn schema_marks_function_ref(schema: &Value) -> bool {
    let mut pending = vec![schema];
    while let Some(schema) = pending.pop() {
        let Some(schema) = schema.as_object() else {
            continue;
        };
        if schema.contains_key(MARKER) {
            return true;
        }
        for (keyword, value) in schema {
            match keyword.as_str() {
                "properties" | "patternProperties" | "definitions" | "$defs" | "dependencies"
                | "dependentSchemas" => {
                    if let Some(schemas) = value.as_object() {
                        pending.extend(schemas.values());
                    }
                }
                "allOf" | "anyOf" | "oneOf" | "prefixItems" | "items" if value.is_array() => {
                    if let Some(schemas) = value.as_array() {
                        pending.extend(schemas);
                    }
                }
                "not"
                | "if"
                | "then"
                | "else"
                | "additionalProperties"
                | "additionalItems"
                | "contains"
                | "propertyNames"
                | "unevaluatedItems"
                | "unevaluatedProperties"
                | "items"
                | "contentSchema" => pending.push(value),
                _ => {}
            }
        }
    }
    false
}
