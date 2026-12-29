// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The engine's public path to the shared namespace graph.

pub use iii_fx_policy::graph::*;

#[cfg(test)]
mod tests {
    use super::Namespace;

    #[test]
    fn explicit_namespace_matches_handshake_without_normalizing() {
        for raw in ["", " ", "\t\n\u{2003}", " a ", "a b", "a\tb", "a\0b"] {
            let ns = Namespace::new(raw);
            assert_eq!(
                ns.is_err(),
                crate::protocol::is_blank_namespace(&Some(raw.into()))
            );
            if let Ok(ns) = ns {
                assert_eq!(ns.as_str(), raw);
            }
        }
    }
}
