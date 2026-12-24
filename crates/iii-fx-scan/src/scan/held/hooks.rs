// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! What Rust code gives for a hook of the SDK (see [`crate::scan::hooks`]).

use super::*;
use crate::lang::When;

impl<'a> Scanner<'a> {
    /// The methods that the SDK runs for the hook `value`: `on_deliver` of
    /// `impl DeliverHook for Hooks`, when `value` is a `Hooks`. A closure has none.
    /// None when the scan is not sure of the type, or finds no such method of it.
    pub(in crate::scan) fn hook_methods(
        &self,
        file: usize,
        value: N<'a>,
        when: When,
    ) -> Option<Vec<At<'a>>> {
        let method = match when {
            When::Added => "on_added",
            When::Removed => "on_removed",
            When::Deliver => "on_deliver",
            When::Match => return Some(vec![]),
        };
        if self.is_rust_function(file, value) {
            return Some(vec![]);
        }
        let search = self.search();
        let all = self.definitions.get(&Key::Method(method.to_string()));
        let own = search.own_type_of(file, value).or_else(|| {
            // `Hooks`, of `struct Hooks;`
            let is_name = value.is(&["identifier", "scoped_identifier"]);
            let (_, item) = search.item_of(file, value).filter(|_| is_name)?;
            (item.kind() == "struct_item").then(|| text(item.field("name")))
        });
        if own.is_none() {
            let value = match self.rust_values_of(file, value).as_deref() {
                Some(&[one]) => one,
                _ => (file, value),
            };
            if search.has_unsure_type(value.0, value.1) {
                return None;
            }
        }
        let of_hook = |&&(file, found): &&At<'a>| {
            let item = found.parent().and_then(N::parent);
            let item = item.filter(|item| item.kind() == "impl_item");
            let of = item.and_then(|item| search.own_type(file, item));
            own.is_none() || of.is_none() || of == own
        };
        let out: Vec<At> = (all.into_iter().flatten().filter(of_hook).copied()).collect();
        (own.is_none() || !out.is_empty()).then_some(out)
    }

    /// A closure, or the name of a function of the worker.
    pub(in crate::scan) fn is_rust_function(&self, file: usize, value: N<'a>) -> bool {
        let search = self.search();
        value.kind() == "closure_expression"
            || self.langs[file] == Lang::Rust
                && value.is(&["identifier", "scoped_identifier"])
                && search.binding(value).is_none()
                && !search.definitions(file, value).is_empty()
    }

    /// The values that the Rust name `name` can have: the one of its `let`, or each one of the
    /// list of its `for`. None when the scan is not sure of them.
    pub(in crate::scan) fn rust_values_of(&self, file: usize, name: N<'a>) -> Option<Vec<At<'a>>> {
        let name = (self.langs[file] == Lang::Rust).then_some(name);
        let name = Lang::Rust.unwrap(name)?;
        let search = self.search();
        let Some(Binding::Value(value)) = search.binding(name) else {
            return None;
        };
        let around = value.parent()?;
        // A name with no `mut` has one value.
        let is_mut = |n: &N| n.kind() == "mutable_specifier";
        if around.field("pattern")?.kind() != "identifier" || around.children().iter().any(is_mut) {
            return None;
        }
        match around.kind() {
            "let_declaration" if attributes(around).is_empty() => Some(vec![(file, value)]),
            "for_expression" => search.list(file, value),
            _ => None,
        }
    }
}

impl<'a> Search<'_, 'a> {
    /// The parts of `[A, B]`, of `[A, B].iter()`, and of a constant with that value.
    fn list(&self, file: usize, value: N<'a>) -> Option<Vec<At<'a>>> {
        let mut value = Lang::Rust.unwrap(Some(value))?;
        while value.kind() == "call_expression" {
            let access = value.field("function")?;
            let method = text(access.field("field"));
            let same = ["iter", "into_iter", "copied", "cloned"].contains(&method.as_str());
            if !same || !Lang::Rust.call_args(value).is_empty() {
                return None;
            }
            value = Lang::Rust.unwrap(access.field("value"))?;
        }
        if value.kind() == "array_expression" && value.field("length").is_none() {
            return Some(elements(value).into_iter().map(|one| (file, one)).collect());
        }
        if !value.is(&["identifier", "scoped_identifier"]) || self.binding(value).is_some() {
            return None;
        }
        let &[(to, item)] = &self.constants(file, value)[..] else {
            return None;
        };
        let surely = attributes(item).is_empty() && !self.unsure(file, value);
        self.list(to, item.field("value").filter(|_| surely)?)
    }
}
