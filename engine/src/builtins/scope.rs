// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

use std::{collections::HashMap, fmt, sync::Arc};

use serde::{Deserialize, Deserializer, Serialize, Serializer, ser::SerializeMap};
use serde_json::Value;

/// Removed slots a scope keeps before it closes its gaps, whatever its size.
const MIN_GAPS: usize = 32;

type Slot = Option<(Arc<str>, Arc<Value>)>;

/// The entries of one scope, in the order their keys were first inserted.
///
/// An `IndexMap` keeps that order on removal by moving every later entry down,
/// so taking the oldest key out of a large scope costs its whole length. Here a
/// removal leaves a gap, and the gaps are closed together once they outnumber
/// the entries: each removal pays for a constant number of moves.
#[derive(Clone, Default)]
pub(super) struct Scope {
    slots: Vec<Slot>,
    /// Where each live key is in `slots`.
    positions: HashMap<Arc<str>, usize>,
}

impl Scope {
    pub(super) fn is_empty(&self) -> bool {
        self.positions.is_empty()
    }

    pub(super) fn len(&self) -> usize {
        self.positions.len()
    }

    fn position(&self, key: &str) -> Option<usize> {
        // One entry is compared, not hashed, as `IndexMap` does.
        if let [Some((only, _))] = self.slots.as_slice() {
            return (only.as_ref() == key).then_some(0);
        }
        self.positions.get(key).copied()
    }

    pub(super) fn get(&self, key: &str) -> Option<&Arc<Value>> {
        let slot = self.slots[self.position(key)?].as_ref();
        slot.map(|(_, value)| value)
    }

    /// Sets `key` and returns the value it had. A key that is present keeps
    /// its place; a new one, or one that was removed, goes last.
    pub(super) fn insert(&mut self, key: String, value: Arc<Value>) -> Option<Arc<Value>> {
        if let Some(position) = self.position(&key)
            && let Some((_, current)) = &mut self.slots[position]
        {
            return Some(std::mem::replace(current, value));
        }
        let key: Arc<str> = key.into();
        self.positions.insert(Arc::clone(&key), self.slots.len());
        self.slots.push(Some((key, value)));
        None
    }

    /// Removes `key` and returns its value. The other entries keep their order.
    pub(super) fn remove(&mut self, key: &str) -> Option<Arc<Value>> {
        let position = self.positions.remove(key)?;
        let removed = self.slots[position].take();
        let gaps = self.slots.len() - self.positions.len();
        if gaps > self.positions.len().max(MIN_GAPS) {
            self.close_gaps();
        }
        removed.map(|(_, value)| value)
    }

    fn close_gaps(&mut self) {
        self.slots.retain(Option::is_some);
        for (position, (key, _)) in self.slots.iter().flatten().enumerate() {
            if let Some(current) = self.positions.get_mut(key) {
                *current = position;
            }
        }
        // Give back what a scope that was once much larger still holds.
        self.slots.shrink_to(self.slots.len() * 2);
        self.positions.shrink_to(self.positions.len() * 2);
    }

    pub(super) fn iter(&self) -> impl Iterator<Item = (&str, &Arc<Value>)> {
        self.slots
            .iter()
            .flatten()
            .map(|(key, value)| (key.as_ref(), value))
    }

    pub(super) fn values(&self) -> impl Iterator<Item = &Arc<Value>> {
        self.iter().map(|(_, value)| value)
    }
}

impl std::ops::Index<&str> for Scope {
    type Output = Arc<Value>;

    fn index(&self, key: &str) -> &Arc<Value> {
        self.get(key).expect("the scope holds the key")
    }
}

/// Two scopes are equal when they hold the same entries, in any order.
impl PartialEq for Scope {
    fn eq(&self, other: &Self) -> bool {
        self.len() == other.len()
            && self
                .iter()
                .all(|(key, value)| other.get(key) == Some(value))
    }
}

impl fmt::Debug for Scope {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_map().entries(self.iter()).finish()
    }
}

impl FromIterator<(String, Arc<Value>)> for Scope {
    fn from_iter<I: IntoIterator<Item = (String, Arc<Value>)>>(entries: I) -> Self {
        let mut scope = Self::default();
        for (key, value) in entries {
            scope.insert(key, value);
        }
        scope
    }
}

impl Serialize for Scope {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(self.len()))?;
        for (key, value) in self.iter() {
            map.serialize_entry(key, value)?;
        }
        map.end()
    }
}

impl<'de> Deserialize<'de> for Scope {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Entries;

        impl<'de> serde::de::Visitor<'de> for Entries {
            type Value = Scope;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a map")
            }

            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut map: A,
            ) -> Result<Scope, A::Error> {
                let mut scope = Scope::default();
                while let Some((key, value)) = map.next_entry()? {
                    scope.insert(key, value);
                }
                Ok(scope)
            }
        }

        deserializer.deserialize_map(Entries)
    }
}

#[cfg(test)]
mod tests {
    use indexmap::IndexMap;
    use rand::{Rng, SeedableRng, rngs::StdRng};

    use super::*;

    /// Any sequence of operations leaves a scope and an `IndexMap` with the
    /// same entries in the same order, and the same JSON text.
    #[test]
    fn a_scope_does_what_an_index_map_does() {
        let mut rng = StdRng::seed_from_u64(7);
        for keys in [4, 60, 2_000] {
            let mut scope = Scope::default();
            let mut model: IndexMap<String, Arc<Value>> = IndexMap::new();
            for step in 0..20_000 {
                let key = format!("k{}", rng.gen_range(0..keys));
                // Fills up for a while, then drains.
                if rng.gen_bool(if step % 8_000 < 4_000 { 0.7 } else { 0.2 }) {
                    let value = Arc::new(Value::from(step));
                    assert_eq!(
                        scope.insert(key.clone(), Arc::clone(&value)),
                        model.insert(key, value)
                    );
                } else {
                    assert_eq!(scope.remove(&key), model.shift_remove(&key));
                }
                assert_eq!(scope.len(), model.len());
                assert!(scope.slots.len() <= 2 * scope.len().max(MIN_GAPS) + 1);
                if step % 97 == 0 {
                    assert!(scope.iter().eq(model.iter().map(|(k, v)| (k.as_str(), v))));
                    assert!(model.iter().all(|(k, v)| scope.get(k) == Some(v)));
                }
            }
            let text = serde_json::to_string(&scope).unwrap();
            assert_eq!(text, serde_json::to_string(&model).unwrap());
            let read: Scope = serde_json::from_str(&text).unwrap();
            assert_eq!(read, scope);
            assert!(read.iter().eq(scope.iter()));
        }
    }
}
