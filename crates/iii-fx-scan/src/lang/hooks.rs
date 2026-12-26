// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The hooks of the SDK: the code that a worker gives it to run for the observers of a
//! function. The SDK calls it, and no code of the worker does.
//!
//! ```text
//! JavaScript  iii.onObservationDeliver('a::on-b', deliver)      ref.onObserverAdded(added)
//! Python      iii.on_observation_deliver("a::on-b", deliver)    @iii.on_observer_added("a::on-b")
//!             iii.on_observation_match("a::on-b", observer=f, call=g)
//! Go          client.OnObservationDeliverFor("a::on-b", deliver)
//! Rust        iii.on_observation_deliver_for("a::on-b", deliver)
//! ```

use super::{Lang, python};
use crate::tree::{N, called, text, unquote};

/// When the SDK runs a hook.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum When {
    Added,
    Removed,
    /// For each call of the function, and also for an observer that is added.
    Match,
    /// Only for a call of the function.
    Deliver,
}

/// The function that a hook is for.
#[derive(Clone, Copy)]
pub(crate) enum Of<'a> {
    /// The one with this id.
    Id(N<'a>),
    /// The one of this ref. Each function, when it is the client.
    Ref(Option<N<'a>>),
}

pub(crate) struct Hook<'a> {
    pub(crate) when: When,
    /// The call, or the decorator.
    pub(crate) call: N<'a>,
    pub(crate) of: Of<'a>,
    pub(crate) code: Vec<N<'a>>,
}

/// What the code does with the name of a hook.
pub(crate) enum Use<'a> {
    Hook(Hook<'a>),
    /// A form that the scan does not read: `const { onObserverAdded } = iii`.
    Unread(N<'a>),
}

/// The hook with the name `name`, and whether it takes an id: None when its arguments say it.
pub(crate) fn hook_name(lang: Lang, name: &str) -> Option<(When, Option<bool>)> {
    let (name, by_id) = match lang {
        Lang::JavaScript | Lang::Python => (name, None),
        Lang::Go => (
            name.strip_suffix("For").unwrap_or(name),
            Some(name.ends_with("For")),
        ),
        Lang::Rust => (
            name.strip_suffix("_for").unwrap_or(name),
            Some(name.ends_with("_for")),
        ),
    };
    let names = match lang {
        Lang::JavaScript => [
            "onObserverAdded",
            "onObserverRemoved",
            "onObservationMatch",
            "onObservationDeliver",
        ],
        Lang::Go => [
            "OnObserverAdded",
            "OnObserverRemoved",
            "OnObservationMatch",
            "OnObservationDeliver",
        ],
        Lang::Python | Lang::Rust => [
            "on_observer_added",
            "on_observer_removed",
            "on_observation_match",
            "on_observation_deliver",
        ],
    };
    let all = [When::Added, When::Removed, When::Match, When::Deliver];
    let at = names.iter().position(|one| *one == name)?;
    Some((all[at], by_id))
}

/// `ref` of `ref.onObserverAdded(..)`, a call that gives `ref` back.
pub(crate) fn object_of_hook<'a>(lang: Lang, call: N<'a>) -> Option<N<'a>> {
    let (_, object, name) = accessed(lang, called(call)?)?;
    hook_name(lang, &name).and(object)
}

/// The value of an argument that removes a hook.
fn is_none(node: N) -> bool {
    node.is(&["null", "undefined", "nil", "none"]) || ["undefined", "nil"].contains(&&*node.text())
}

/// Each use of the name of a hook in a file.
pub(crate) fn uses<'a>(lang: Lang, root: N<'a>) -> Vec<Use<'a>> {
    let mut out = Vec::new();
    for node in root.walk() {
        let Some((access, object, name)) = accessed(lang, node) else {
            continue;
        };
        let Some((when, by_id)) = hook_name(lang, &name) else {
            continue;
        };
        let call = access.and_then(|access| call_of(lang, access));
        let found = match (access, call) {
            (Some(_), Some(call)) => read(lang, when, by_id, call, object),
            // `@ref.on_observer_added`
            (Some(access), None) if lang == Lang::Python => {
                decorated(access).map(|(decorator, code)| {
                    let of = Of::Ref(object);
                    Some(Hook {
                        when,
                        call: decorator,
                        of,
                        code: vec![code],
                    })
                })
            }
            _ => None,
        };
        match found {
            Some(Some(hook)) => out.push(Use::Hook(hook)),
            Some(None) => {}
            None => out.push(Use::Unread(node)),
        }
    }
    out
}

/// A node that takes a member of an object by its name: `x.name`, `x['name']`,
/// `{ name } = x`, `getattr(x, "name")`: the access when a call can call it, the object,
/// and the name.
#[allow(clippy::type_complexity)]
fn accessed<'a>(lang: Lang, node: N<'a>) -> Option<(Option<N<'a>>, Option<N<'a>>, String)> {
    let member = |object: &str, name: &str| {
        let is_set = node.parent().is_some_and(|p| {
            // `fake.onObserverAdded = ..` makes a member.
            p.is(&["assignment_expression", "assignment"])
                && p.field("left").is_some_and(|left| left.same(node))
        });
        (!is_set).then(|| (Some(node), node.field(object), text(node.field(name))))
    };
    match (lang, node.kind()) {
        (Lang::JavaScript, "member_expression") => member("object", "property"),
        (Lang::JavaScript, "subscript_expression") => {
            Some((None, None, unquote(node.field("index"))?))
        }
        (Lang::JavaScript, "shorthand_property_identifier_pattern") => {
            Some((None, None, node.text()))
        }
        (Lang::JavaScript, "pair_pattern") => Some((None, None, text(node.field("key")))),
        (Lang::Python, "attribute") => member("object", "attribute"),
        (Lang::Python, "call") if text(node.field("function")) == "getattr" => {
            let name = lang.call_args(node).get(1).copied();
            Some((None, None, unquote(name)?))
        }
        (Lang::Go, "selector_expression") => member("operand", "field"),
        (Lang::Rust, "field_expression") => member("value", "field"),
        (Lang::Rust, "scoped_identifier") => Some((Some(node), None, text(node.field("name")))),
        // In the tokens of a macro, `x.name(..)`.
        (Lang::Rust, "identifier") if node.parent().is_some_and(|p| p.kind() == "token_tree") => {
            let before = node.prev_sibling().filter(|b| b.is(&[".", "::"]));
            before.map(|_| (None, None, node.text()))
        }
        _ => None,
    }
}

/// The call that calls `access`.
fn call_of<'a>(lang: Lang, access: N<'a>) -> Option<N<'a>> {
    let mut up = access.parent();
    while let Some(node) = up {
        if node.is(lang.call_types()) {
            return called(node)
                .map(|f| match f.kind() {
                    "generic_function" => f.field("function").unwrap_or(f),
                    _ => f,
                })
                .filter(|f| f.same(access))
                .map(|_| node);
        }
        // `(iii.onObserverAdded as Set)(..)`
        let is_around = node.is(&[
            "generic_function",
            "parenthesized_expression",
            "non_null_expression",
            "as_expression",
            "satisfies_expression",
            "type_assertion",
        ]);
        up = node.parent().filter(|_| is_around);
    }
    None
}

/// The decorator that `expression` is, and the definition under it.
fn decorated<'a>(expression: N<'a>) -> Option<(N<'a>, N<'a>)> {
    let decorator = expression.parent().filter(|p| p.kind() == "decorator")?;
    Some((decorator, decorator.parent()?.field("definition")?))
}

/// The hook that `call` sets. `Some(None)`: it sets none.
fn read<'a>(
    lang: Lang,
    when: When,
    by_id: Option<bool>,
    call: N<'a>,
    object: Option<N<'a>>,
) -> Option<Option<Hook<'a>>> {
    let mut args = lang.call_args(call);
    let spread = ["spread_element", "list_splat", "dictionary_splat"];
    let written = call.field("arguments").map(N::named).unwrap_or_default();
    if written.iter().any(|arg| arg.is(&spread)) {
        return None;
    }
    let mut object = object;
    // `IIIClient::on_observer_added_for(&iii, id, hook)`
    if lang == Lang::Rust && object.is_none() {
        if args.is_empty() {
            return None;
        }
        object = Some(args.remove(0));
    }
    let hook = |of: Of<'a>, code: Vec<N<'a>>| {
        let code: Vec<N> = code.into_iter().filter(|node| !is_none(*node)).collect();
        (!code.is_empty()).then_some(Hook {
            when,
            call,
            of,
            code,
        })
    };
    if lang == Lang::Python {
        let named = |keys: &[&str]| -> Vec<N<'a>> {
            let all = keys.iter();
            all.filter_map(|key| python::keyword_argument(call, key))
                .collect()
        };
        // `iii.on_observer_added(function_id_or_hook=added)`: the first argument by its name.
        args.extend(named(&["function_id_or_hook"]));
        let id = named(&["function_id"]).pop();
        let code = named(&["hook", "observer", "call"]);
        // `@iii.on_observer_added("a::on-b")`, `iii.on_observer_added("a::on-b")(added)`
        let under = decorated(call).map(|(_, definition)| vec![definition]);
        let next = call
            .parent()
            .filter(|p| p.kind() == "call" && p.field("function").is_some_and(|f| f.same(call)));
        let under = under.or_else(|| next.map(|next| lang.call_args(next)));
        return match (id.or(args.first().copied()), under) {
            (Some(id), Some(under)) => Some(hook(Of::Id(id), [code, under].concat())),
            // `@ref.on_observation_match()`
            (None, Some(under)) => Some(hook(Of::Ref(object), [code, under].concat())),
            (None, None) => Some(hook(Of::Ref(object), code)),
            (Some(first), None) if id.is_none() && args.len() == 1 && code.is_empty() => {
                // The id alone gives a decorator, which other code can call.
                (unquote(Some(first)).is_none()).then(|| hook(Of::Ref(object), vec![first]))
            }
            (Some(first), None) => {
                let rest = args.iter().filter(|arg| !arg.same(first)).copied();
                Some(hook(Of::Id(first), code.into_iter().chain(rest).collect()))
            }
        };
    }
    match args.split_first() {
        None => None,
        Some((id, code)) if by_id.unwrap_or(!code.is_empty()) => {
            Some(hook(Of::Id(*id), code.to_vec()))
        }
        Some(_) => Some(hook(Of::Ref(object), args)),
    }
}
