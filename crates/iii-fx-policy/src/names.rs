//! Validated names. Every value is checked once, when it is built or read, so the
//! evaluator never sees a malformed name.
//!
//! - `Name`: a worker or a tier, `[a-z0-9][a-z0-9_.-]*`.
//! - `FunctionId`: `a::b`, with at least two non-empty segments of `[A-Za-z0-9_-]`.
//! - `EffectName`: `worker:Type`, the place of a read, write or delete.
//! - `Connection`: `worker:VARIABLE`, the connection a limit lists.
//! - `Selector`: `worker` or `worker:Type`, one item of a limit's read, write or delete list.
//! - `SessionId`: the id of an authenticated session, non-empty, without control characters.

use std::{fmt, sync::Arc};

use crate::error::PolicyError;

fn name_ok(value: &str) -> bool {
    let mut chars = value.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_lowercase() || c.is_ascii_digit())
        && chars
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '_' | '.' | '-'))
}

fn ident_ok(value: &str) -> bool {
    !value.is_empty()
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
}

fn function_id_ok(value: &str) -> bool {
    let mut count = 0;
    for segment in value.split("::") {
        count += 1;
        if segment.is_empty()
            || !segment
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
        {
            return false;
        }
    }
    count >= 2
}

/// The schema of an effect: `^[^:]+:[^:]+$`. Only one colon, and both sides non-empty.
fn effect_ok(value: &str) -> bool {
    value
        .split_once(':')
        .is_some_and(|(worker, kind)| !worker.is_empty() && !kind.is_empty() && !kind.contains(':'))
}

fn pair_ok(value: &str) -> bool {
    value
        .split_once(':')
        .is_some_and(|(worker, rest)| name_ok(worker) && ident_ok(rest))
}

fn selector_ok(value: &str) -> bool {
    if value.contains(':') {
        effect_ok(value)
    } else {
        name_ok(value)
    }
}

fn session_ok(value: &str) -> bool {
    !value.is_empty() && !value.chars().any(char::is_control)
}

macro_rules! text_type {
    ($(#[$doc:meta])* $ty:ident, $check:ident) => {
        $(#[$doc])*
        #[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, serde::Deserialize)]
        #[serde(try_from = "String", into = "String")]
        // Shared text: a call graph holds the same names many times over.
        pub struct $ty(Arc<str>);

        impl $ty {
            /// Builds the value, or refuses it with the rule it breaks.
            pub fn new(value: &str) -> Result<Self, PolicyError> {
                if $check(value) {
                    Ok(Self(value.into()))
                } else {
                    Err(PolicyError::invalid(stringify!($ty), value))
                }
            }

            /// The text, exactly as it was written.
            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl TryFrom<String> for $ty {
            type Error = PolicyError;

            fn try_from(value: String) -> Result<Self, PolicyError> {
                Self::new(&value)
            }
        }

        impl From<$ty> for String {
            fn from(value: $ty) -> String {
                value.0.as_ref().to_owned()
            }
        }

        impl fmt::Display for $ty {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }
    };
}

text_type!(
    /// A worker name or a tier name.
    Name,
    name_ok
);

text_type!(
    /// A function id, such as `orders::get`.
    FunctionId,
    function_id_ok
);

text_type!(
    /// The effect of a function on a place: `orders:Orders`.
    EffectName,
    effect_ok
);

text_type!(
    /// A connection of a worker: `orders:DATABASE_URL`.
    Connection,
    pair_ok
);

text_type!(
    /// One item of a limit list: `worker` (every type of the worker) or `worker:Type`.
    Selector,
    selector_ok
);

text_type!(
    /// The id of an authenticated session that carries its own limit.
    SessionId,
    session_ok
);

impl EffectName {
    /// The worker part of `worker:Type`. Valid by construction.
    pub fn worker(&self) -> &str {
        self.0.split_once(':').map_or("", |(worker, _)| worker)
    }
}

impl Selector {
    /// Whether this item of a limit list names `effect`: a worker name names
    /// every type of that worker, and `worker:Type` names exactly that type.
    pub fn matches(&self, effect: &EffectName) -> bool {
        if self.0.contains(':') {
            self.0 == effect.0
        } else {
            self.as_str() == effect.worker()
        }
    }
}
