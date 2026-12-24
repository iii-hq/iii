// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The function that each predicate of a registration is for (see [`crate::lang::predicates`]). The
//! SDK runs it at each call of the function, before the handler. So its code is of the function, and
//! the registration does not run it.
//!
//! The scan follows only the plain form: a function, or the name of one of the same file, in the
//! options of one registration. For each other place with the name of the option, it does not know
//! which code runs for which function. Then a [`Doubt`] says that no function is `confirmed`:
//!
//! ```text
//! iii.registerFunction('a::b', f, { tracePayloads: rule })     the code of `rule` is in `a::b`
//! iii.registerFunction('a::b', f, { tracePayloads: false })    no code
//! iii.registerFunction(id, f, { ...base, tracePayloads })      a doubt, when `tracePayloads` is no
//! options.tracePayloads = rule                                 function of the file, or `id` is not
//! kit.options({ tracePayloads: rule })                         one id
//! ```

use super::*;
use crate::Doubt;
use crate::lang::predicates;

/// A registration, and the functions that it registers.
pub(super) struct Registered<'a> {
    pub(super) file: usize,
    pub(super) call: N<'a>,
    pub(super) handler: N<'a>,
    pub(super) ids: BTreeSet<String>,
    /// The scan knows the id of each caller of the helper that the registration is in.
    pub(super) all_known: bool,
}

#[derive(Default)]
pub(super) struct Predicates<'a> {
    /// The code of each function.
    pub(super) of: BTreeMap<String, Vec<At<'a>>>,
    /// Where the reach of other code stops: at the predicate in the options.
    pub(super) spans: Vec<Span>,
    pub(super) doubt: Option<Doubt>,
}

impl<'a> Scanner<'a> {
    pub(super) fn predicates(&self, all: &[Registered<'a>]) -> Predicates<'a> {
        let mut out = Predicates::default();
        // A registration in a helper is one for each caller: each one must have one id.
        let [mut known, mut failed] = [HashSet::new(), HashSet::new()];
        for one in all {
            let (file, lang) = (one.file, self.langs[one.file]);
            for (name, value) in predicates::at_call(lang, one.call, one.handler) {
                let code = self.code_of_value(file, &value);
                let has_one_id = one.all_known && one.ids.len() == 1;
                let Some(code) = code.filter(|_| has_one_id) else {
                    failed.insert(span_of(file, name));
                    continue;
                };
                known.insert(span_of(file, name));
                // `tracePayloads: rule` also names the member.
                let pair = name.parent().filter(|up| up.kind() == "pair");
                let nodes = value.iter().copied().chain(pair);
                out.spans.extend(nodes.map(|node| span_of(file, node)));
                for id in &one.ids {
                    out.of.entry(id.clone()).or_default().extend(&code);
                }
            }
        }
        known.retain(|name| !failed.contains(name));
        let mut others: Vec<(&str, usize, Lang)> = Vec::new();
        for (file, &root) in self.roots.iter().enumerate() {
            let (lang, scopes) = (self.langs[file], &self.scopes[file]);
            for (name, value) in predicates::mentions(lang, root) {
                let is_none = value.is_some_and(|v| predicates::is_no_function(lang, scopes, v));
                if !is_none && !in_tests(lang, name) && !known.contains(&span_of(file, name)) {
                    others.push((self.name(file), name.first_line(), lang));
                }
            }
        }
        others.sort_by_key(|&(file, line, _)| (file, line));
        others.dedup_by_key(|&mut (file, line, _)| (file, line));
        out.doubt = others.first().map(|&(file, line, lang)| Doubt {
            file: file.to_string(),
            line,
            why: format!(
                "the scan does not know which code this `{}` runs, or for which function, so no \
                 function of the worker is `confirmed`{}. Give it {}a function of the same file{}, in \
                 the registration of one function",
                predicates::option(lang),
                match others.len() - 1 {
                    0 => String::new(),
                    more => format!(" (more lines with it: {more})"),
                },
                match lang {
                    Lang::JavaScript => "`true`, `false` or ",
                    Lang::Python => "`True`, `False` or ",
                    Lang::Go | Lang::Rust => "",
                },
                match lang {
                    Lang::Rust => "",
                    _ => " that uses no variable of a function around it",
                },
            ),
            limits: true,
        });
        out
    }

    /// The code that the predicate `value` runs: in the options, and the functions that it names.
    /// `None`: the scan does not know all of it.
    fn code_of_value(&self, file: usize, value: &[N<'a>]) -> Option<Vec<At<'a>>> {
        let (lang, scopes) = (self.langs[file], &self.scopes[file]);
        let is_tokens = value
            .first()?
            .parent()
            .is_some_and(|up| up.kind() == "token_tree");
        let functions = match value {
            _ if is_tokens => predicates::functions_of_tokens(scopes, value)?,
            [value] => vec![predicates::function(lang, scopes, *value)?],
            _ => return None,
        };
        if !(functions.iter()).all(|function| predicates::stands_alone(lang, scopes, *function)) {
            return None;
        }
        let code = value.iter().copied().chain(functions);
        let mut code: Vec<At> = code.map(|node| (file, node)).collect();
        // Rust: also what the closure takes from the function around it, as `check` of
        // `move |input| check(input)`.
        if let ([closure], Lang::Rust, false) = (value, lang, is_tokens) {
            code.extend(self.captured(file, *closure)?);
        }
        Some(code)
    }
}
