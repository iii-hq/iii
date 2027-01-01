//! The two effect sets that iii ships.
//!
//! `read-only` allows reads of any worker at `declared` or above. `enforced` allows
//! everything at `enforced`: only a chain whose every function is `confirmed`,
//! trusted and under a live seal passes it. Neither grants `io` through `connects`.

use serde_json::json;

use crate::limit::NamedEffectSet;

/// The built-in `read-only` effect set.
pub fn read_only() -> NamedEffectSet {
    built_in(json!({
        "name": "read-only",
        "effects": {"read": "all", "connects": "all"},
        "grade": "declared"
    }))
}

/// The built-in `enforced` effect set: anything, at `enforced`.
pub fn enforced() -> NamedEffectSet {
    built_in(json!({
        "name": "enforced",
        "effects": {"read": "all", "write": "all", "delete": "all", "io": true, "connects": "all"},
        "grade": "enforced"
    }))
}

// The literals above are fixed and valid; a failure here is a bug in this file,
// caught by the crate's tests.
fn built_in(value: serde_json::Value) -> NamedEffectSet {
    serde_json::from_value(value).expect("built-in effect set literal is valid")
}
