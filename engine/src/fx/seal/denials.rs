// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! When the engine logs a refusal of the seal: once per connection and function in each
//! window, so a refused sealed boot shows and a guest that retries cannot flood the log.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;

use tokio::time::Instant;
use uuid::Uuid;

/// How long a (connection, function) pair logs once.
pub(crate) const WINDOW: Duration = Duration::from_secs(60);

/// The most pairs held. A full table drops the pairs whose window ended; when none did,
/// a new pair logs nothing until one does.
const MAX_HELD: usize = 1024;

#[derive(Default)]
pub(crate) struct Denials {
    logged: Mutex<HashMap<(Uuid, String), Instant>>,
}

impl Denials {
    /// Whether the refusal of `function_id` to `connection` at `now` is the first of its
    /// window, and so is logged.
    pub(crate) fn first_in_window(
        &self,
        connection: Uuid,
        function_id: &str,
        now: Instant,
    ) -> bool {
        let mut logged = self
            .logged
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let key = (connection, function_id.to_owned());
        let open = |at: &Instant| now.saturating_duration_since(*at) < WINDOW;
        match logged.get(&key) {
            Some(at) if open(at) => return false,
            Some(_) => {}
            None if logged.len() >= MAX_HELD => {
                logged.retain(|_, at| open(at));
                if logged.len() >= MAX_HELD {
                    return false;
                }
            }
            None => {}
        }
        logged.insert(key, now);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pair_logs_once_per_window() {
        let denials = Denials::default();
        let (one, two) = (Uuid::new_v4(), Uuid::new_v4());
        let start = Instant::now();
        assert!(denials.first_in_window(one, "a::b", start));
        assert!(!denials.first_in_window(one, "a::b", start + WINDOW / 2));
        assert!(
            denials.first_in_window(one, "a::c", start),
            "another function"
        );
        assert!(
            denials.first_in_window(two, "a::b", start),
            "another connection"
        );
        assert!(
            denials.first_in_window(one, "a::b", start + WINDOW),
            "the window ended"
        );
    }

    #[test]
    fn a_full_table_logs_a_new_pair_only_once_a_window_ends() {
        let denials = Denials::default();
        let connection = Uuid::new_v4();
        let start = Instant::now();
        for n in 0..MAX_HELD {
            assert!(denials.first_in_window(connection, &n.to_string(), start));
        }
        assert!(!denials.first_in_window(connection, "new", start + WINDOW / 2));
        assert!(denials.first_in_window(connection, "new", start + WINDOW));
        assert_eq!(
            denials.logged.lock().unwrap().len(),
            1,
            "the ended pairs left"
        );
    }
}
