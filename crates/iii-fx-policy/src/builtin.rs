//! The two tiers that iii ships (earned-effects.md section 16).
//!
//! `read-only` allows reads of any worker at `declared` or above. `enforced` allows
//! everything at `enforced`: only a chain whose every function is `confirmed`,
//! trusted and under a live seal passes it. Neither grants `io` through `connects`.

use serde_json::json;

use crate::limit::NamedTier;

/// The built-in `read-only` tier.
pub fn read_only() -> NamedTier {
    built_in(json!({
        "name": "read-only",
        "effects": {"read": "all", "connects": "all"},
        "grade": "declared"
    }))
}

/// The built-in `enforced` tier: anything, at `enforced`.
pub fn enforced() -> NamedTier {
    built_in(json!({
        "name": "enforced",
        "effects": {"read": "all", "write": "all", "delete": "all", "io": true, "connects": "all"},
        "grade": "enforced"
    }))
}

// The literals above are fixed and valid; a failure here is a bug in this file,
// caught by the crate's tests.
fn built_in(value: serde_json::Value) -> NamedTier {
    serde_json::from_value(value).expect("built-in tier literal is valid")
}
