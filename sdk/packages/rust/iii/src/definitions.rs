//! The functions of the process that `#[iii_sdk::function]` defines.
//!
//! Each definition is collected before `main` runs, and [`register_worker`]
//! registers every one on each client that it makes.
//!
//! [`register_worker`]: crate::register_worker

use crate::iii::{IIIClient, RegisterFunction};

/// A function that `#[iii_sdk::function]` defines: its id, and the
/// registration of its handler with the options of the attribute.
#[doc(hidden)]
pub struct FunctionDefinition {
    id: &'static str,
    registration: fn() -> RegisterFunction,
}

impl FunctionDefinition {
    #[doc(hidden)]
    pub const fn new(id: &'static str, registration: fn() -> RegisterFunction) -> Self {
        Self { id, registration }
    }
}

inventory::collect!(FunctionDefinition);

/// `private = <bool>` of the attribute.
#[doc(hidden)]
pub fn private(registration: RegisterFunction, private: bool) -> RegisterFunction {
    if private {
        registration.private()
    } else {
        registration
    }
}

/// The definitions of the process, by id. Two with one id stay two: the
/// second registration fails as the registration call fails.
fn definitions() -> Vec<&'static FunctionDefinition> {
    let mut definitions: Vec<_> = inventory::iter::<FunctionDefinition>().collect();
    definitions.sort_by_key(|definition| definition.id);
    definitions
}

/// Registers every definition of the process on `client`.
///
/// # Panics
/// As [`IIIClient::register_function`]: when an id is already registered.
pub(crate) fn register_all(client: &IIIClient) {
    for definition in definitions() {
        client.register_function(definition.id, (definition.registration)());
    }
}
