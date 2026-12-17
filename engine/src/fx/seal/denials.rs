// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! When the engine logs a refusal of the seal: once per connection and function in each
//! window, for a few functions per connection, so a refused sealed boot shows and a guest
//! cannot flood the log or silence the refusals of other runs.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;

use tokio::time::Instant;
use uuid::Uuid;

/// How long a (connection, function) pair logs once.
pub(crate) const WINDOW: Duration = Duration::from_secs(60);

/// The functions of one connection logged in a window. One more line then says that the
/// rest are not logged.
const MAX_PER_CONNECTION: usize = 32;

/// The connections held. A new one past it takes the place of the one that logged last
/// the longest ago.
const MAX_CONNECTIONS: usize = 1024;

/// The bytes of a function id the table holds and the log shows.
const MAX_FUNCTION_ID: usize = 256;

/// What the engine logs for one refusal.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Refusal {
    /// The first refusal of this function to this connection in the window.
    Log,
    /// The first function of this connection past [`MAX_PER_CONNECTION`] in the window.
    Suppress,
    /// Logged already.
    Quiet,
}

struct Connection {
    functions: HashMap<String, Instant>,
    suppressed: Option<Instant>,
    last: Instant,
}

#[derive(Default)]
pub(crate) struct Denials {
    connections: Mutex<HashMap<Uuid, Connection>>,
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
    /// What to log for the refusal of `function_id` to `connection` at `now`.
    pub(crate) fn note(&self, connection: Uuid, function_id: &str, now: Instant) -> Refusal {
        let open = |at: &Instant| now.saturating_duration_since(*at) < WINDOW;
        let mut connections = self
            .connections
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !connections.contains_key(&connection) && connections.len() >= MAX_CONNECTIONS {
            connections.retain(|_, held| open(&held.last));
            if connections.len() >= MAX_CONNECTIONS
                && let Some(oldest) = connections
                    .iter()
                    .min_by_key(|(_, held)| held.last)
                    .map(|(id, _)| *id)
            {
                connections.remove(&oldest);
            }
        }
        let held = connections.entry(connection).or_insert_with(|| Connection {
            functions: HashMap::new(),
            suppressed: None,
            last: now,
        });
        let function_id = shown(function_id);
        if held.functions.get(function_id).is_some_and(open) {
            return Refusal::Quiet;
        }
        if !held.functions.contains_key(function_id) && held.functions.len() >= MAX_PER_CONNECTION {
            held.functions.retain(|_, at| open(at));
            if held.functions.len() >= MAX_PER_CONNECTION {
                if held.suppressed.as_ref().is_some_and(open) {
                    return Refusal::Quiet;
                }
                held.suppressed = Some(now);
                held.last = now;
                return Refusal::Suppress;
            }
        }
        held.functions.insert(function_id.to_owned(), now);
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
        assert_eq!(denials.note(one, "a::b", start), Refusal::Log);
        assert_eq!(
            denials.note(one, "a::b", start + WINDOW / 2),
            Refusal::Quiet
        );
        assert_eq!(
            denials.note(one, "a::c", start),
            Refusal::Log,
            "another function"
        );
        assert_eq!(
            denials.note(two, "a::b", start),
            Refusal::Log,
            "another connection"
        );
        assert_eq!(
            denials.note(one, "a::b", start + WINDOW),
            Refusal::Log,
            "the window ended"
        );
    }

    #[test]
    fn a_connection_logs_a_few_functions_and_then_one_line_for_the_rest() {
        let denials = Denials::default();
        let (guest, other) = (Uuid::new_v4(), Uuid::new_v4());
        let start = Instant::now();
        for n in 0..MAX_PER_CONNECTION {
            assert_eq!(denials.note(guest, &n.to_string(), start), Refusal::Log);
        }
        assert_eq!(denials.note(guest, "more", start), Refusal::Suppress);
        assert_eq!(denials.note(guest, "again", start), Refusal::Quiet);
        assert_eq!(
            denials.note(other, "more", start),
            Refusal::Log,
            "another run logs"
        );
        assert_eq!(denials.note(guest, "more", start + WINDOW), Refusal::Log);
    }

    #[test]
    fn a_full_table_makes_room_for_a_new_connection() {
        let denials = Denials::default();
        let start = Instant::now();
        let first = Uuid::new_v4();
        assert_eq!(denials.note(first, "a::b", start), Refusal::Log);
        for n in 1..MAX_CONNECTIONS {
            let at = start + Duration::from_millis(n as u64);
            assert_eq!(denials.note(Uuid::new_v4(), "a::b", at), Refusal::Log);
        }
        let late = start + WINDOW / 2;
        assert_eq!(denials.note(Uuid::new_v4(), "a::b", late), Refusal::Log);
        let connections = denials.connections.lock().unwrap();
        assert_eq!(connections.len(), MAX_CONNECTIONS);
        assert!(!connections.contains_key(&first), "the oldest left");
    }

    #[test]
    fn a_long_function_id_is_cut_at_a_character_boundary() {
        let long = format!("{}é{}", "a".repeat(MAX_FUNCTION_ID - 1), "b".repeat(64));
        assert_eq!(shown(&long), "a".repeat(MAX_FUNCTION_ID - 1));
        assert_eq!(shown("a::b"), "a::b");
        let denials = Denials::default();
        let guest = Uuid::new_v4();
        let start = Instant::now();
        assert_eq!(denials.note(guest, &long, start), Refusal::Log);
        assert_eq!(
            denials.note(guest, &format!("{long}x"), start),
            Refusal::Quiet,
            "one key past the cut"
        );
    }
}
