// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The functions that a handler takes from the code around it: `h` of
//! `RegisterFunction::new(move |x| h(x))`.
//!
//! `h` can be a parameter, a variable or a field, and its function is then in
//! no name that the handler has. The scan reads the value of `h`, and the
//! arguments of each caller. Where it cannot, the handler is unread.
//!
//! A value of a struct of the worker, as `ctx` with `ctx.save`, is not read: the
//! code that reads the field has its own answer (see [`super::kept`]).

use super::*;

impl<'a> Search<'_, 'a> {
    /// Adds the functions that `value` takes from the code around it. `given`:
    /// `value` is the handler itself, and not data for it. None when the scan is
    /// not sure that it has each function.
    pub(super) fn taken(&mut self, file: usize, value: N<'a>, given: bool) -> Option<()> {
        if !self.taken.insert((span_of(file, value), given)) {
            return Some(());
        }
        let mut todo = vec![value];
        while let Some(node) = todo.pop() {
            // The handler of a function of the worker is the code of that function.
            if self.is_handler(file, node) && !node.same(value) {
                continue;
            }
            todo.extend(built(node));
            let is_given = || given && self.is_given(file, node, value);
            match node.kind() {
                // One in the handler, or in another closure, is code already.
                "closure_expression"
                    if !self.is_handler(file, value)
                        && !in_closure(node.parent(), value)
                        && !self.has_ended(file, node) =>
                {
                    self.code.push((file, node));
                }
                "identifier" if is_value_name(node) && !in_struct(node) => {
                    let given = is_given();
                    self.taken_name(file, node, value, given)?;
                }
                "scoped_identifier" if is_value_name(node) && !in_struct(node) => {
                    let given = is_given();
                    self.taken_item(file, node, value, given)?;
                }
                "field_expression" if !in_struct(node) => {
                    let given = is_given();
                    self.taken_field(file, node, value, given)?;
                }
                _ => {}
            }
        }
        Some(())
    }

    fn taken_name(&mut self, file: usize, node: N<'a>, value: N<'a>, given: bool) -> Option<()> {
        let Some(binding) = self.binding(node) else {
            return self.taken_item(file, node, value, given);
        };
        // The walk of `value` reads what binds it.
        if within(binding.at(), value) {
            return Some(());
        }
        if is_called(node) {
            return self.variable(file, node, binding);
        }
        // A struct of the worker: the code that reads its fields has the answer.
        let of_struct = |owner: String| !self.types.structs_named(&owner).is_empty();
        if !given && self.owner(file, node, 8).is_some_and(of_struct) {
            return Some(());
        }
        let at = binding.at();
        let source = match binding {
            Binding::Value(source) | Binding::Part(source) => source,
            Binding::Unknown(at) => {
                let unread = given || self.binds_function(at, &node.text());
                return (!unread).then_some(());
            }
            Binding::Parameter(parameter) => {
                let function = enclosing_item(node)?;
                let written = parameter.field("type")?;
                let of_type = self.types.function(written, function, &mut HashSet::new());
                if of_type == Function::Yes {
                    return self.variable(file, node, binding);
                }
                // `h: H` of `H: other_crate::Handler`
                let of_trait = written.walk().any(|n| {
                    n.kind() == "abstract_type"
                        || n.kind() == "type_identifier" && bounds_of(&n.text(), function).is_some()
                });
                if of_type == Function::Maybe && (given || of_trait) {
                    for (from, argument) in self.arguments(file, parameter)? {
                        self.taken(from, argument, true)?;
                    }
                } else if of_type == Function::Maybe {
                    // `h: other_crate::Callback`, made of a function of the worker
                    self.evidence(file, node, 5);
                }
                return Some(());
            }
        };
        self.taken(file, source, given)?;
        let (others, or_item) = self.other_values(node, source)?;
        for other in others {
            self.taken(file, other, given)?;
        }
        if or_item {
            self.taken_item(file, node, value, given)?;
        }
        let Some(later) = self.later_values(node, at) else {
            // Something can put another function in it.
            return None;
        };
        for value in later {
            // The walk of the handler reads the ones in it, and `d` of another
            // `let d = ..` is another variable.
            let read = (self.handler)
                .is_some_and(|(from, handler)| from == file && within(value, handler));
            let same = changed(value)
                .and_then(|name| self.binding(name))
                .is_some_and(|binding| binding.at().same(at));
            if !read && same && !self.is_handler(file, value) {
                self.taken(file, value, given)?;
            }
        }
        Some(())
    }

    /// Whether `name` of the patterns in `at` is surely a function: `h` of
    /// `Spec { handler: h, .. }` and of `|h: Handler|`.
    fn binds_function(&self, at: N<'a>, name: &str) -> bool {
        at.walk().any(|node| match node.kind() {
            "field_pattern" => {
                let named = node.walk().any(|n| is_name(n, name));
                named && self.holds_function(&text(node.field("name"))) == Function::Yes
            }
            "parameter" => {
                let binds = (node.field("pattern")).is_some_and(|p| binds(p, name).is_some());
                let written = node.field("type").filter(|_| binds);
                written.is_some_and(|written| {
                    self.types.function(written, node, &mut HashSet::new()) == Function::Yes
                })
            }
            _ => false,
        })
    }

    /// `save`, `SAVE` and `make(x)`. The names in the handler itself are in the
    /// reach of the function already.
    fn taken_item(&mut self, file: usize, node: N<'a>, value: N<'a>, given: bool) -> Option<()> {
        if self.unsure(file, node) {
            return None;
        }
        for (_, item) in self.constants(file, node) {
            let written = item.field("type")?;
            let of_type = self.types.function(written, item, &mut HashSet::new());
            if of_type == Function::Yes || of_type == Function::Maybe && given {
                self.item(file, node)?;
            }
        }
        let called = is_called(node);
        if self.is_handler(file, value) && !(called && given) {
            return Some(());
        }
        for (to, definition) in self.definitions(file, node) {
            if !called || given {
                if called {
                    self.makers.push(self.code.len());
                }
                self.code.push((to, definition));
            }
            let gives = definition.field("return_type").is_some_and(|returned| {
                self.types
                    .function(returned, definition, &mut HashSet::new())
                    == Function::Yes
            });
            if called && gives {
                self.results(to, definition)?;
            }
        }
        Some(())
    }

    fn taken_field(&mut self, file: usize, node: N<'a>, value: N<'a>, given: bool) -> Option<()> {
        let field = node.field("field")?;
        if is_called_field(node) {
            return Some(());
        }
        if is_called(field) {
            return self.taken_item(file, field, value, given);
        }
        let name = match field.kind() {
            "integer_literal" => "0".to_string(),
            _ => field.text(),
        };
        let holds = self.holds_function(&name);
        // In a closure: `let f = ctx.save.clone(); f()` has no answer yet.
        if in_closure(Some(node), value)
            || holds == Function::No
            || holds == Function::Maybe && !given
        {
            return Some(());
        }
        let (owner, name) = self.known_field(file, node)?;
        if holds == Function::Yes {
            return self.field(&owner, &name);
        }
        for (from, value) in self.values_of(&owner, &name)? {
            self.taken(from, value, true)?;
        }
        Some(())
    }

    /// Whether `node` is what `value` gives: `h` of `RegisterFunction::new(h.clone())`,
    /// and not `x` of `make(x)`.
    fn is_given(&self, file: usize, node: N<'a>, value: N<'a>) -> bool {
        let mut node = node;
        while !node.same(value) {
            let Some(parent) = node.parent() else {
                return false;
            };
            node = match parent.kind() {
                "arguments" => {
                    let Some(call) = parent.parent() else {
                        return false;
                    };
                    let first = elements(parent).first().copied();
                    let callee = call.field("function");
                    let of_worker = callee.is_none_or(|callee| {
                        callee.kind() == "field_expression"
                            || !self.definitions(file, callee).is_empty()
                    });
                    if of_worker || !first.is_some_and(|f| f.same(node)) {
                        return false;
                    }
                    call
                }
                // The callee: `make` of `make(x)`, `h` of `h.clone()`.
                "field_expression" => match call_of(node) {
                    Some(call) => call,
                    None if parent.field("value").is_some_and(|v| v.same(node))
                        && parent.field("field").is_some_and(is_called) =>
                    {
                        parent
                    }
                    None => return false,
                },
                "call_expression"
                | "generic_function"
                | "parenthesized_expression"
                | "reference_expression"
                | "try_expression"
                | "type_cast_expression"
                | "block"
                | "if_expression"
                | "else_clause"
                | "match_expression"
                | "match_block"
                | "match_arm"
                | "expression_statement" => parent,
                _ => return false,
            };
        }
        true
    }
}

/// The variable that gets `value`, one of [`later_values`].
fn changed(value: N) -> Option<N> {
    let parent = value.parent()?;
    first(match parent.kind() {
        "arguments" => parent.parent()?.field("function")?,
        _ => parent.field("left")?,
    })
}

/// `node` is a closure of `value`, or is in one.
pub(super) fn in_closure(node: Option<N>, value: N) -> bool {
    let mut up = node.filter(|n| within(*n, value));
    while let Some(n) = up {
        if n.kind() == "closure_expression" {
            return true;
        }
        up = n.parent().filter(|_| !n.same(value));
    }
    false
}

/// `node`, or its clone, is the value of a field of a struct expression.
pub(super) fn in_struct(node: N) -> bool {
    let mut node = node;
    while let Some(parent) = node.parent() {
        node = match parent.kind() {
            "field_initializer" | "shorthand_field_initializer" => return true,
            "reference_expression" | "parenthesized_expression" => parent,
            "field_expression"
                if ["clone", "into", "to_owned"]
                    .contains(&text(parent.field("field")).as_str()) =>
            {
                parent
            }
            "call_expression" if parent.field("function").is_some_and(|f| f.same(node)) => parent,
            "arguments"
                if parent.parent().is_some_and(|call| {
                    let callee = text(call.field("function"));
                    let mut parts = callee.rsplit("::").skip(1);
                    parts
                        .next()
                        .is_some_and(|owner| ["Arc", "Rc", "Box"].contains(&owner))
                }) =>
            {
                match parent.parent() {
                    Some(call) => call,
                    None => return false,
                }
            }
            _ => return false,
        };
    }
    false
}
