//! The one error type of the crate: a policy that is malformed is refused, never run.

use thiserror::Error;

/// Why a policy value is refused.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum PolicyError {
    /// A value breaks the rule of its type (name, function id, effect, connection, selector).
    #[error("invalid {what}: {value:?}")]
    Invalid { what: &'static str, value: String },
    /// A name appears twice in one list or one scope.
    #[error("{what} {value:?} is repeated")]
    Repeated { what: &'static str, value: String },
    /// A list that must hold at least one entry is empty.
    #[error("{what} must not be empty")]
    Empty { what: &'static str },
    /// A structure has a key or shape that the format does not allow.
    #[error("{0}")]
    Malformed(String),
}

impl PolicyError {
    pub(crate) fn invalid(what: &'static str, value: &str) -> Self {
        if let Some(worker) = value.strip_suffix(":*") {
            return Self::Malformed(format!(
                "'{value}' names no type: write '{worker}' for every type of that worker"
            ));
        }
        Self::Invalid {
            what,
            value: value.to_owned(),
        }
    }
}
