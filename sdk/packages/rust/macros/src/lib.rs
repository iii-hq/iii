//! The macros of [`iii-sdk`](https://docs.rs/iii-sdk). Use them through
//! `iii_sdk`: the expansion names the `iii_sdk` crate.

mod function;
mod manifest;

use proc_macro::TokenStream;

/// Defines an iii function at module level. `register_worker` registers it.
///
/// See `iii_sdk::function` for the options, the id and the schemas.
#[proc_macro_attribute]
pub fn function(attr: TokenStream, item: TokenStream) -> TokenStream {
    let start = std::env::var_os("CARGO_MANIFEST_DIR").map(std::path::PathBuf::from);
    function::expand(attr.into(), item.into(), start.as_deref()).into()
}
