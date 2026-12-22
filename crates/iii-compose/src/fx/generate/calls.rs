// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The calls of a worker as a tree of names, in each language: the names of
//! a function id are the names that the scan reads (see [`binding_names`]).
//!
//! ```text
//! http::status, http::webhook-listener::status
//!   typescript  http ─┬─ status
//!                     └─ webhookListener ── status
//! ```

use indexmap::IndexMap;

use super::super::error::FxError;
use super::super::json::Obj;
use super::super::target::binding_names;
use super::select::Interface;
use super::text::{id_of, public_functions};

/// The most `::` parts of a function id: each part is one level of names
/// in the files. Real ids have two to four.
pub const MAX_PARTS: usize = 32;

/// A function, or a group of names: `http.webhookListener.status`.
pub enum Node<'a> {
    Function {
        entry: &'a Obj,
        /// The names of the function id, from the first.
        names: Vec<String>,
    },
    Group(IndexMap<String, Node<'a>>),
}

/// The id of the first function under a node.
pub fn first_id<'a>(children: &IndexMap<String, Node<'a>>) -> &'a str {
    children.values().next().map_or("", |node| match node {
        Node::Function { entry, .. } => id_of(entry),
        Node::Group(children) => first_id(children),
    })
}

/// The names of each call of a tree, from the first: `["state", "list_keys"]`.
pub fn paths(tree: &IndexMap<String, Node>) -> Vec<Vec<String>> {
    let mut out = Vec::new();
    for node in tree.values() {
        match node {
            Node::Function { names, .. } => out.push(names.clone()),
            Node::Group(children) => out.extend(paths(children)),
        }
    }
    out
}

/// Adds the calls of `more` to `node`, group by group: `cron::state::get` of
/// one worker is beside `cron::runs::list` of another. No call of `more` is
/// in `node`: two workers with one call were refused before.
pub fn merge<'a>(node: &mut IndexMap<String, Node<'a>>, more: IndexMap<String, Node<'a>>) {
    for (name, item) in more {
        match (node.get_mut(&name), item) {
            (Some(Node::Group(children)), Node::Group(more)) => merge(children, more),
            (_, item) => {
                node.insert(name, item);
            }
        }
    }
}

/// The names of a function id in `language` (of [`binding_names`]), checked:
/// at most [`MAX_PARTS`] parts, and no empty one.
pub fn names_of(worker: &str, id: &str, language: &str) -> Result<Vec<String>, FxError> {
    let names = binding_names(id, language);
    if names.len() > MAX_PARTS {
        let start: String = id.chars().take(64).collect();
        return Err(FxError::bad(format!(
            "`{worker}`: the function id `{start}…` has {} parts; a function id has at most {MAX_PARTS}.",
            names.len()
        )));
    }
    if names.iter().any(String::is_empty) {
        return Err(FxError::bad(format!(
            "`{worker}`: the function id `{id}` has an empty part."
        )));
    }
    Ok(names)
}

/// The public functions of an interface as a tree of their names in
/// `language`. Two functions with one name, or a name that is a function and
/// a group, are an error; `join` shows the names of a call in the message.
pub fn tree<'a>(
    interface: &'a Interface,
    language: &str,
    join: &str,
) -> Result<IndexMap<String, Node<'a>>, FxError> {
    let mut root = IndexMap::new();
    for entry in public_functions(&interface.value) {
        let id = id_of(entry);
        let names = names_of(&interface.worker, id, language)?;
        insert(&mut root, &names, entry, &names).map_err(|()| {
            FxError::bad(format!(
                "`{}`: the call `{}` of `{id}` is the name of another function of the worker.",
                interface.worker,
                names.join(join)
            ))
        })?;
    }
    Ok(root)
}

fn insert<'a>(
    node: &mut IndexMap<String, Node<'a>>,
    names: &[String],
    entry: &'a Obj,
    all: &[String],
) -> Result<(), ()> {
    let Some((first, rest)) = names.split_first() else {
        return Err(());
    };
    if rest.is_empty() {
        if node.contains_key(first) {
            return Err(());
        }
        node.insert(
            first.clone(),
            Node::Function {
                entry,
                names: all.to_vec(),
            },
        );
        return Ok(());
    }
    match node
        .entry(first.clone())
        .or_insert_with(|| Node::Group(IndexMap::new()))
    {
        Node::Group(children) => insert(children, rest, entry, all),
        Node::Function { .. } => Err(()),
    }
}
