// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The `drop` of a Rust type runs with no call in the code. So code that can make a
//! value of a type of the worker reaches the `drop` of that type.
//!
//! ```text
//! Ticket { id }, Ticket(id), Self(id), Slot::Full(id)   a value
//! Ticket::default(), .map(Ticket)                       it can give one
//! ```
//!
//! The scan goes by the name only: two types with one name give the two `drop`. A value
//! that no code of the function makes is not here: `self.ticket.take()` of the start's.

use std::collections::HashMap;

use super::{At, Scanner};
use crate::lang::{Key, Lang, impl_of, impl_trait_path};
use crate::tree::{N, text};

/// The impl of `method` is of a trait of its own module: `trait Cleanup { .. }` is beside
/// `impl Cleanup for ..`. No `use` can give that name to `Drop` there. With an attribute the
/// trait can be of another build: `#[cfg(..)]`.
fn is_trait_beside(method: N, path: &str) -> bool {
    let mut item = method.parent();
    while let Some(up) = item.filter(|up| up.kind() != "impl_item") {
        item = up.parent();
    }
    let beside = item.and_then(N::parent).map(N::named).unwrap_or_default();
    beside.iter().any(|one| {
        one.kind() == "trait_item"
            && text(one.field("name")) == path
            && one.surely_has_no_attribute()
    })
}

/// The `drop` of each type, by each name of the type.
pub(super) type Drops<'a> = HashMap<String, Vec<At<'a>>>;

impl<'a> Scanner<'a> {
    fn all_drops(&self) -> Drops<'a> {
        let mut out = Drops::new();
        for (key, definitions) in &self.definitions {
            let Key::Path(Some(owner), name) = key else {
                continue;
            };
            if name != "drop" {
                continue;
            }
            // `PinnedDrop` too. Not the own `fn drop` of a type: a call names it.
            let of_trait = |&&(file, node): &&At<'a>| {
                self.langs[file] == Lang::Rust
                    && impl_trait_path(node).is_some_and(|path| !is_trait_beside(node, &path))
            };
            let drops: Vec<At> = definitions.iter().filter(of_trait).copied().collect();
            if drops.is_empty() {
                continue;
            }
            for name in self.names_of_type(owner) {
                out.entry(name).or_default().extend(&drops);
            }
        }
        out
    }

    /// A type with this name has an own `drop`.
    pub(super) fn has_drop(&self, name: &str) -> bool {
        self.drops
            .get_or_init(|| self.all_drops())
            .contains_key(name)
    }

    /// The `drop` of each type of which the Rust node `node` can make a value.
    pub(super) fn drops(&self, file: usize, node: N<'a>) -> Vec<At<'a>> {
        let all = self.drops.get_or_init(|| self.all_drops());
        if all.is_empty() {
            return Vec::new();
        }
        let part_of = |kind: &str| node.parent().is_some_and(|p| p.kind() == kind);
        let names = match node.kind() {
            "struct_expression" => node.field("name"),
            // The longest path has each name of it. A pattern makes no value.
            "identifier" | "scoped_identifier"
                if !part_of("scoped_identifier") && !part_of("tuple_struct_pattern") =>
            {
                Some(node)
            }
            _ => None,
        };
        let sees = self.sees.get(self.crate_of[file]);
        let mut out = Vec::new();
        for name in names.into_iter().flat_map(N::walk) {
            if !name.children().is_empty() {
                continue;
            }
            let of = match name.text() {
                text if text == "Self" => impl_of(name).unwrap_or_default(),
                text => text,
            };
            let drops = all.get(&of).into_iter().flatten();
            out.extend(
                drops.filter(|(to, _)| sees.is_none_or(|sees| sees.contains(&self.crate_of[*to]))),
            );
        }
        out
    }
}
