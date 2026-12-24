// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The closures that are in no value: `f` of `open(url).map_err(f)?`.
//!
//! A `?` takes only a `Result`, an `Option`, a `Poll` or a `ControlFlow`, so the
//! call of `map_err` has ended there. When the code goes on, the value came from
//! `open(url)`, and `f` did not run. When `f` ran, its result left by the `?`, and
//! `f` ended there. In the two cases, no later code runs `f`.
//!
//! ```text
//! open(url).map_err(f)          no `?`: a stream or a future keeps `f` for later
//! watch(f)?                     another function: its value can keep `f`
//! trait Keep { fn map_err(..) } a method of the worker: it can keep `f`
//! |e| { hooks.push(save); e }   what `f` leaves behind can run later
//! ```

use super::*;

/// The methods of `Result`, `Option` and `Poll` whose closure makes the error.
const TO_ERROR: [&str; 2] = ["map_err", "ok_or_else"];

/// The method of [`TO_ERROR`] that the name `node` can define: the name of a
/// function with `self`, or one in the tokens of a macro with no `.` before it.
pub(super) fn defined_method(node: N) -> Option<&'static str> {
    let written = node.text();
    let name = written.strip_prefix("r#").unwrap_or(&written);
    let method = TO_ERROR.into_iter().find(|method| *method == name)?;
    let parent = node.parent()?;
    let defines = match parent.kind() {
        "function_item" | "function_signature_item" => Lang::Rust.has_self(parent),
        "token_tree" => node
            .prev_sibling()
            .is_none_or(|before| before.kind() != "."),
        _ => false,
    };
    defines.then_some(method)
}

impl<'a> Search<'_, 'a> {
    /// The closure `node` is surely in no value, and leaves no function of the
    /// worker behind (see the module text).
    pub(super) fn has_ended(&self, file: usize, node: N<'a>) -> bool {
        makes_error(node).is_some_and(|method| self.is_of_std(&method))
            && !in_async_block(node)
            && self.leaves_no_function(file, node)
    }

    /// No code of the worker, also code that the scan does not read, defines `method`.
    fn is_of_std(&self, method: &str) -> bool {
        let types = self.types;
        !types.includes
            && !types.own_methods.contains(method)
            && !types.broken.contains(method)
            && !self.hides(method)
    }

    /// The code of `closure` has no function in it, and names none of the worker.
    fn leaves_no_function(&self, file: usize, closure: N<'a>) -> bool {
        closure.walk().skip(1).all(|part| match part.kind() {
            "closure_expression" | "async_block" => false,
            // A closure or an `async` block in the tokens of a macro.
            "|" | "||" | "async" => part.parent().is_none_or(|p| p.kind() != "token_tree"),
            "identifier" | "field_identifier" | "scoped_identifier" => {
                !self.names_function(file, part, closure)
            }
            _ => true,
        })
    }

    /// `name`, in `closure`, can be a function of the worker or a place that holds one.
    fn names_function(&self, file: usize, name: N<'a>, closure: N<'a>) -> bool {
        let shapes = &self.scanner.shapes;
        let is_known = |key: &Key| self.scanner.definitions.contains_key(key);
        if !Lang::Rust.foreign(name, file, shapes)
            && (Lang::Rust.reference_keys(name, file, shapes).iter()).any(is_known)
        {
            return true;
        }
        let written = name.text();
        let holds = |&(_, item): &At<'a>| {
            let data = item.field("type").is_some_and(|written| {
                self.types.function(written, item, &mut HashSet::new()) == Function::No
            });
            !data || item.kind() == "static_item"
        };
        match name.kind() {
            "field_identifier" => self.holds_function(&written) != Function::No,
            "identifier" => {
                let mut globals = self.types.globals.get(&written).into_iter().flatten();
                let known = globals.any(holds) || is_known(&Key::Fn(written));
                let own = |binding: Binding<'a>| within(binding.at(), closure);
                known && !self.binding(name).is_some_and(own)
            }
            _ => false,
        }
    }
}

/// The method `map_err` when `closure` is `f` of `x.map_err(f)?`.
fn makes_error(closure: N) -> Option<String> {
    let list = closure.parent().filter(|p| p.kind() == "arguments")?;
    let call = list.parent().filter(|p| p.kind() == "call_expression")?;
    call.parent().filter(|p| p.kind() == "try_expression")?;
    let callee = call
        .field("function")
        .filter(|f| f.kind() == "field_expression")?;
    let method = text(callee.field("field"));
    (elements(list).len() == 1 && TO_ERROR.contains(&method.as_str())).then_some(method)
}

/// The code of an `async` block runs when somebody polls it: the closure has not ended.
fn in_async_block(closure: N) -> bool {
    let mut at = closure.parent();
    while let Some(part) = at {
        match part.kind() {
            "async_block" => return true,
            "function_item" | "closure_expression" => return false,
            _ => at = part.parent(),
        }
    }
    false
}
