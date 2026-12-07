// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

pub mod build;
pub mod cloud;
pub mod download;
pub mod engine_release;
pub mod error;
pub mod gen_docs;
pub mod github;
pub mod platform;
pub mod project;
pub mod ps;
pub mod registry;
pub mod state;
pub mod telemetry;
pub mod update;

use colored::Colorize;

/// Handle the update command.
pub async fn handle_update(target: Option<&str>) -> i32 {
    let client = match github::build_client() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("{} Failed to create HTTP client: {}", "error:".red(), e);
            return 1;
        }
    };

    let mut app_state = match state::AppState::load(&platform::state_file_path()) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("{} Failed to load state: {}", "error:".red(), e);
            return 1;
        }
    };

    // Ensure storage directories exist
    if let Err(e) = platform::ensure_dirs() {
        eprintln!("{} {}", "error:".red(), e);
        return 1;
    }

    update::print_retired_binaries_note();

    let results = match target {
        Some(name @ ("iii" | "iii-cli" | "self" | "cloud" | "iii-cloud")) => {
            if name.contains("cloud") {
                eprintln!("  iii cloud is part of iii now: updating iii itself.");
            }
            // Self-update only ("iii-cli" accepted for backward compat)
            vec![update::self_update(&client, &mut app_state).await]
        }
        Some(other) => {
            eprintln!("{} unknown update target `{other}`", "error:".red());
            eprintln!(
                "  {} run `iii update --list-targets` to see valid targets.",
                "hint:".dimmed()
            );
            return 1;
        }
        None => vec![update::self_update(&client, &mut app_state).await],
    };

    // Print results
    let mut self_updated = false;
    for result in &results {
        update::print_update_result(result);
        if let Ok(update::UpdateResult::Updated { binary, .. }) = result
            && binary == "iii"
        {
            self_updated = true;
        }
    }

    // Print restart note after self-update
    if self_updated {
        eprintln!();
        eprintln!(
            "  {} iii has been updated. Restart your shell or run the command again to use the new version.",
            "note:".cyan(),
        );
    }

    // Save state
    app_state.mark_update_checked();
    if let Err(e) = app_state.save(&platform::state_file_path()) {
        eprintln!("{} Failed to save state: {}", "warning:".yellow(), e);
    }

    // Return non-zero if any update failed
    if results.iter().any(|r| r.is_err()) {
        1
    } else {
        0
    }
}
