// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! Whether a value of Rust is the client of the SDK. Another type can have a method of the same name:
//! `metrics.observe("requests", "POST")`.
//!
//! ```text
//! iii: IIIClient                       the type that the code writes, of a name or of a field, also
//!                                      through `&`, `Arc`, `Box`, `Rc` and a `type`
//! let iii = register_worker(..);       a function of the SDK, or one of the worker that writes the type
//! iii.clone(), Arc::new(iii), &iii     what `iii` is
//! ```

use super::receiver::MOST_STEPS;
use super::*;

const SDK: &str = "iii_sdk";
/// The functions of the SDK that make a client.
const MAKERS: [&str; 2] = ["register_worker", "register_worker_from_env"];

impl<'a> Scanner<'a> {
    /// The method call `call` surely is one of the client.
    pub(in crate::scan) fn is_of_client(&self, file: usize, call: N<'a>) -> bool {
        let access = call.field("function");
        let access = access.filter(|access| access.kind() == "field_expression");
        let of = access.and_then(|access| access.field("value"));
        of.is_some_and(|of| self.search().is_client(file, of, MOST_STEPS))
    }
}

impl<'a> Search<'_, 'a> {
    fn is_client(&self, file: usize, value: N<'a>, steps: usize) -> bool {
        let Some(steps) = steps.checked_sub(1) else {
            return false;
        };
        if let Some(of) = self.type_of(file, value, MOST_STEPS) {
            return self.is_type_of_client(of);
        }
        match value.kind() {
            "identifier" => match self.binding(value) {
                Some(Binding::Parameter(parameter)) => {
                    let of = parameter.field("type");
                    of.is_some_and(|of| self.is_type_of_client((file, of)))
                }
                Some(Binding::Value(given)) => {
                    match let_of(given).and_then(|own| own.field("type")) {
                        Some(of) => self.is_type_of_client((file, of)),
                        None => self.is_client(file, given, steps),
                    }
                }
                _ => false,
            },
            "reference_expression" | "parenthesized_expression" => {
                let inner = value.named_without(&["comment", "mutable_specifier"]);
                (inner.last()).is_some_and(|inner| self.is_client(file, *inner, steps))
            }
            "call_expression" => self.gives_client(file, value, steps),
            _ => false,
        }
    }

    fn gives_client(&self, file: usize, call: N<'a>, steps: usize) -> bool {
        let Some(function) = call.field("function") else {
            return false;
        };
        let given = Lang::Rust.call_args(call);
        if function.kind() == "field_expression" {
            let is_copy = text(function.field("field")) == "clone" && given.is_empty();
            if let Some(of) = function.field("value").filter(|_| is_copy) {
                return self.is_client(file, of, steps);
            }
        }
        if let ["Arc" | "Box" | "Rc", "new"] = ends(&function.text())
            && let [inner] = given[..]
        {
            return self.is_client(file, inner, steps);
        }
        let path = self.path(function).filter(|path| path.len() > 1);
        if path.is_some_and(|path| path[0] == SDK && MAKERS.contains(&ends(&path.join("::"))[1])) {
            return true;
        }
        let made = self.definitions(file, function.field("field").unwrap_or(function));
        let writes_it = |&(to, made): &At<'a>| {
            let of = made.field("return_type");
            of.is_some_and(|of| self.is_type_of_client((to, of)))
        };
        !made.is_empty() && made.iter().all(writes_it)
    }

    fn is_type_of_client(&self, (mut file, mut written): At<'a>) -> bool {
        for _ in 0..MOST_STEPS {
            let next = match written.kind() {
                "reference_type" => written.field("type").map(|of| (file, of)),
                "type_identifier" if written.text() == "Self" => {
                    impl_type(written).map(|of| (file, of))
                }
                "type_identifier" | "scoped_type_identifier" | "generic_type" => {
                    let path = self.path(written).unwrap_or_default();
                    if path.first().is_some_and(|of| of == SDK) {
                        return path.last().is_some_and(|name| name == "IIIClient");
                    }
                    match self.item_of(file, written) {
                        Some((to, item)) => item
                            .field("type")
                            .filter(|_| item.kind() == "type_item")
                            .map(|of| (to, of)),
                        None => self
                            .is_pointer(file, written)
                            .then(|| super::receiver::first_type(written))
                            .flatten()
                            .map(|of| (file, of)),
                    }
                }
                _ => None,
            };
            let Some(next) = next else {
                return false;
            };
            (file, written) = next;
        }
        false
    }
}

/// The last two parts of a path.
fn ends(path: &str) -> [&str; 2] {
    let mut parts = path.rsplit("::").map(str::trim);
    let last = parts.next().unwrap_or_default();
    [parts.next().unwrap_or_default(), last]
}
