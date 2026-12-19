//! The compile errors of `#[iii_sdk::function]`. `TRYBUILD=overwrite`
//! writes the expected `.stderr` files again.
//!
//! `no_manifest.rs` needs no `iii.worker.yaml` at or above trybuild's
//! project, in the target folder.

#[test]
fn compile_errors() {
    trybuild::TestCases::new().compile_fail("tests/ui/function/*.rs");
}
