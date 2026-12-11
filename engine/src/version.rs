// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The version this `iii` binary reports: `iii --version`, the version Compose resolves workers
//! for, and the one its engine announces.
//!
//! A debug build carries a slot a test can write another version into, so one build can play the
//! engine an update starts from and the one it installs, each copy reporting its own. Release
//! builds have no slot: they always report the version they were built as.

/// The version of this binary.
pub fn current() -> &'static str {
    #[cfg(debug_assertions)]
    if let Some(version) = slot::written() {
        return version;
    }
    env!("CARGO_PKG_VERSION")
}

#[cfg(debug_assertions)]
mod slot {
    /// What precedes the slot in the binary, for a test to find it. The version follows it,
    /// NUL-terminated; an empty slot reports the built version.
    pub const MARKER: &[u8] = b"III-TEST-ENGINE-VERSION-SLOT:";
    const LENGTH: usize = 96;

    #[used]
    static SLOT: [u8; LENGTH] = {
        let mut slot = [0_u8; LENGTH];
        let mut i = 0;
        while i < MARKER.len() {
            slot[i] = MARKER[i];
            i += 1;
        }
        slot
    };

    /// The version written into this file's slot, if any.
    pub fn written() -> Option<&'static str> {
        static WRITTEN: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
        WRITTEN
            .get_or_init(|| {
                // Read as the file holds it, not as the compiler last saw it.
                // SAFETY: `SLOT` is a valid, initialised static of this exact type.
                let slot = unsafe { std::ptr::read_volatile(&raw const SLOT) };
                let value = &slot[MARKER.len()..];
                let end = value
                    .iter()
                    .position(|byte| *byte == 0)
                    .unwrap_or(value.len());
                std::str::from_utf8(&value[..end])
                    .ok()
                    .map(str::trim)
                    .filter(|version| !version.is_empty())
                    .map(str::to_string)
            })
            .as_deref()
    }

    #[cfg(test)]
    mod tests {
        #[test]
        fn an_unwritten_slot_reports_the_built_version() {
            assert_eq!(super::written(), None);
            assert_eq!(super::super::current(), env!("CARGO_PKG_VERSION"));
        }
    }
}
