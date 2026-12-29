// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

#[derive(Debug, Clone)]
pub struct BinarySpec {
    pub name: &'static str,
    pub repo: &'static str,
    pub has_checksum: bool,
    pub supported_targets: &'static [&'static str],
    pub tag_prefix: Option<&'static str>,
}

/// Specification for iii itself: the only binary `iii update` installs.
pub static SELF_SPEC: BinarySpec = BinarySpec {
    name: "iii",
    repo: "iii-hq/iii",
    has_checksum: true,
    supported_targets: &[
        "aarch64-apple-darwin",
        "x86_64-apple-darwin",
        "x86_64-pc-windows-msvc",
        "aarch64-pc-windows-msvc",
        "x86_64-unknown-linux-gnu",
        "x86_64-unknown-linux-musl",
        "aarch64-unknown-linux-gnu",
    ],
    tag_prefix: Some("iii"),
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_self_spec_fields() {
        assert_eq!(SELF_SPEC.name, "iii");
        assert_eq!(SELF_SPEC.repo, "iii-hq/iii");
        assert!(SELF_SPEC.has_checksum);
    }

    #[test]
    fn test_self_spec_supported_targets() {
        for target in [
            "aarch64-apple-darwin",
            "x86_64-apple-darwin",
            "x86_64-unknown-linux-gnu",
            "x86_64-unknown-linux-musl",
            "aarch64-unknown-linux-gnu",
            "x86_64-pc-windows-msvc",
            "aarch64-pc-windows-msvc",
        ] {
            assert!(SELF_SPEC.supported_targets.contains(&target), "{target}");
        }
        assert_eq!(SELF_SPEC.supported_targets.len(), 7);
    }

    #[test]
    fn test_self_spec_platform_support() {
        let result = crate::cli::platform::check_platform_support(&SELF_SPEC);
        assert!(result.is_ok());
    }
}
