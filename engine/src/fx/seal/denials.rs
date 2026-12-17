// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! When the engine logs a refusal of the seal: once per connection and namespaced function in
//! each window, for a few of them per run, so a refused sealed boot shows and a guest cannot
//! flood the log, with more connections or more functions, or silence the refusals of
//! other runs.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;

use tokio::time::Instant;
use uuid::Uuid;

/// How long a (connection, namespace, function) key logs once.
pub(crate) const WINDOW: Duration = Duration::from_secs(60);

/// The (connection, namespace, function) keys of one run logged in a window, whatever its
/// connections.
/// One more line then says that the rest are not logged.
const MAX_PER_RUN: usize = 32;

/// The runs held. A new one past it takes the place of the one that logged last the
/// longest ago.
const MAX_RUNS: usize = 1024;

/// The bytes of a function id or namespace the table holds and the log shows.
const MAX_FUNCTION_ID: usize = 256;

/// What the engine logs for one refusal.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Refusal {
    /// The first refusal of this function to this connection in the window.
    Log,
    /// The first pair of this run past [`MAX_PER_RUN`] in the window.
    Suppress,
    /// Logged already.
    Quiet,
}

struct Run {
    pairs: HashMap<(Uuid, String, String), Instant>,
    suppressed: Option<Instant>,
    last: Instant,
}

#[derive(Default)]
pub(crate) struct Denials {
    runs: Mutex<HashMap<String, Run>>,
}

/// `function_id` cut to [`MAX_FUNCTION_ID`] bytes, at a character boundary.
pub(crate) fn shown(function_id: &str) -> &str {
    if function_id.len() <= MAX_FUNCTION_ID {
        return function_id;
    }
    let mut end = MAX_FUNCTION_ID;
    while !function_id.is_char_boundary(end) {
        end -= 1;
    }
    &function_id[..end]
}

impl Denials {
    /// What to log for the refusal of `function_id` in `namespace` to `connection` of the run
    /// `run` (its seal id) at `now`.
    pub(crate) fn note(
        &self,
        run: &str,
        connection: Uuid,
        namespace: &str,
        function_id: &str,
        now: Instant,
    ) -> Refusal {
        let open = |at: &Instant| now.saturating_duration_since(*at) < WINDOW;
        let mut runs = self
            .runs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !runs.contains_key(run) && runs.len() >= MAX_RUNS {
            runs.retain(|_, held| open(&held.last));
            if runs.len() >= MAX_RUNS
                && let Some(oldest) = runs
                    .iter()
                    .min_by_key(|(_, held)| held.last)
                    .map(|(id, _)| id.clone())
            {
                runs.remove(&oldest);
            }
        }
        let held = runs.entry(run.to_owned()).or_insert_with(|| Run {
            pairs: HashMap::new(),
            suppressed: None,
            last: now,
        });
        let key = (
            connection,
            shown(namespace).to_owned(),
            shown(function_id).to_owned(),
        );
        if held.pairs.get(&key).is_some_and(open) {
            return Refusal::Quiet;
        }
        if !held.pairs.contains_key(&key) && held.pairs.len() >= MAX_PER_RUN {
            held.pairs.retain(|_, at| open(at));
            if held.pairs.len() >= MAX_PER_RUN {
                if held.suppressed.as_ref().is_some_and(open) {
                    return Refusal::Quiet;
                }
                held.suppressed = Some(now);
                held.last = now;
                return Refusal::Suppress;
            }
        }
        held.pairs.insert(key, now);
        held.last = now;
        Refusal::Log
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
        assert_eq!(
            denials.note("r", one, "default", "a::b", start),
            Refusal::Log
        );
        assert_eq!(
            denials.note("r", one, "default", "a::b", start + WINDOW / 2),
            Refusal::Quiet
        );
        assert_eq!(
            denials.note("r", one, "default", "a::c", start),
            Refusal::Log,
            "another function"
        );
        assert_eq!(
            denials.note("r", one, "other", "a::b", start),
            Refusal::Log,
            "the same function in another namespace"
        );
        assert_eq!(
            denials.note("r", two, "default", "a::b", start),
            Refusal::Log,
            "another connection"
        );
        assert_eq!(
            denials.note("r", one, "default", "a::b", start + WINDOW),
            Refusal::Log,
            "the window ended"
        );
    }

    #[test]
    fn a_run_logs_a_few_refusals_and_then_one_line_for_the_rest() {
        let denials = Denials::default();
        let start = Instant::now();
        // Many connections of one run share its budget.
        for n in 0..MAX_PER_RUN {
            let connection = Uuid::new_v4();
            assert_eq!(
                denials.note("r", connection, "default", &n.to_string(), start),
                Refusal::Log
            );
        }
        assert_eq!(
            denials.note("r", Uuid::new_v4(), "default", "more", start),
            Refusal::Suppress
        );
        assert_eq!(
            denials.note("r", Uuid::new_v4(), "default", "again", start),
            Refusal::Quiet
        );
        let other = Uuid::new_v4();
        assert_eq!(
            denials.note("s", other, "default", "more", start),
            Refusal::Log,
            "another run logs"
        );
        assert_eq!(
            denials.note("r", other, "default", "more", start + WINDOW),
            Refusal::Log
        );
    }

    #[test]
    fn a_full_table_makes_room_for_a_new_run() {
        let denials = Denials::default();
        let start = Instant::now();
        let connection = Uuid::new_v4();
        assert_eq!(
            denials.note("first", connection, "default", "a::b", start),
            Refusal::Log
        );
        for n in 1..MAX_RUNS {
            let at = start + Duration::from_millis(n as u64);
            assert_eq!(
                denials.note(&n.to_string(), connection, "default", "a::b", at),
                Refusal::Log
            );
        }
        let late = start + WINDOW / 2;
        assert_eq!(
            denials.note("new", connection, "default", "a::b", late),
            Refusal::Log
        );
        let runs = denials.runs.lock().unwrap();
        assert_eq!(runs.len(), MAX_RUNS);
        assert!(!runs.contains_key("first"), "the oldest left");
    }

    #[test]
    fn a_long_function_id_is_cut_at_a_character_boundary() {
        let long = format!("{}é{}", "a".repeat(MAX_FUNCTION_ID - 1), "b".repeat(64));
        assert_eq!(shown(&long), "a".repeat(MAX_FUNCTION_ID - 1));
        assert_eq!(shown("a::b"), "a::b");
        let denials = Denials::default();
        let guest = Uuid::new_v4();
        let start = Instant::now();
        assert_eq!(
            denials.note("r", guest, "default", &long, start),
            Refusal::Log
        );
        assert_eq!(
            denials.note("r", guest, "default", &format!("{long}x"), start),
            Refusal::Quiet,
            "one key past the cut"
        );
    }
}
