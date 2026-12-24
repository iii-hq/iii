// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.
//! `iii-fx-claims <proof>`: what a proof claims, as JSON, without checking it. With
//! `--foundations`: the fingerprints of its library and axioms, for `claim.rs`.

use std::process::ExitCode;

use iii_fx_proof::Export;

fn main() -> ExitCode {
    let mut args = std::env::args().skip(1).collect::<Vec<_>>();
    let foundations = args.first().is_some_and(|arg| arg == "--foundations");
    if foundations {
        args.remove(0);
    }
    let [path] = &args[..] else {
        eprintln!("usage: iii-fx-claims [--foundations] <proof>");
        return ExitCode::from(2);
    };
    let read = || -> Result<serde_json::Value, String> {
        let bytes = std::fs::read(path).map_err(|error| error.to_string())?;
        let export = Export::read(&bytes).map_err(|error| error.to_string())?;
        if foundations {
            let (library, axioms) = export.foundations();
            let store = export.store_library();
            return Ok(serde_json::json!({ "library": library, "store": store, "axioms": axioms }));
        }
        let claims = export.claims().map_err(|error| error.to_string())?;
        Ok(serde_json::json!(claims))
    };
    match read() {
        Ok(said) => {
            println!("{said:#}");
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("{path}: {error}");
            ExitCode::FAILURE
        }
    }
}
