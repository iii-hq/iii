// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The functions, closures and loops of a file: [`Scan::bodies`](crate::Scan::bodies).
//!
//! ```text
//! a case ran only lines of the loop:  was its function called, or did the loop of the start go on?
//!   Rust, Go, JavaScript   a call runs the first line of the function too, so the loop went on
//!   Python                 the first line can be a docstring, which never runs: only a call before the
//!                          loop, on a line that a call of the function always runs, says it
//! ```

use std::collections::BTreeSet;

use crate::lang::Lang;
use crate::tree::N;

type Body = (usize, usize);

/// The first and the last line of each one.
pub(super) fn bodies(root: N, lang: Lang) -> BTreeSet<Body> {
    let (kinds, loops) = (lang.function_types(), lang.loop_types());
    let is_python = lang == Lang::Python;
    let lines = |node: N| {
        let body = node.field("body").filter(|_| is_python).unwrap_or(node);
        (body.first_line(), node.last_line())
    };
    // `function` is also the keyword.
    let nodes = |kinds| {
        let nodes = root.walk().filter(move |node: &N| node.is(kinds));
        nodes.filter(|node| node.node.is_named())
    };
    let functions: BTreeSet<Body> = nodes(kinds).map(lines).collect();
    let mut out = functions.clone();
    if is_python {
        let of_top = nodes(loops).filter(|node| function_around(*node, kinds).is_none());
        out.extend(of_top.map(|node| (node.first_line(), node.last_line())));
        for function in nodes(kinds) {
            let mut its = Vec::new();
            let mut walk = function.walk();
            while let Some(node) = walk.next() {
                if node.is(kinds) && !node.same(function) {
                    walk.pass();
                } else if node.is(loops) {
                    its.push((node.first_line(), node.last_line()));
                }
            }
            if its.is_empty() {
                continue;
            }
            let call = always_calls(function.field("body"), &functions);
            out.extend(
                its.iter()
                    .filter(|(first, _)| call.is_some_and(|call| call < *first)),
            );
        }
    } else {
        out.extend(nodes(loops).map(lines));
    }
    out
}

fn function_around<'a>(node: N<'a>, kinds: &[&str]) -> Option<N<'a>> {
    std::iter::successors(node.parent(), |node| node.parent()).find(|node| node.is(kinds))
}

/// The line of the first statement that is a call, that each call of this Python function runs, and
/// that is on no line of a function in it.
fn always_calls(block: Option<N>, functions: &BTreeSet<Body>) -> Option<usize> {
    let block = block.filter(|block| block.is(&["block"]))?;
    let its = (block.first_line(), block.last_line());
    let is_in_another = |line: usize| {
        let inner =
            |(first, last): &Body| its.0 <= *first && *last <= its.1 && (*first, *last) != its;
        let mut inner = functions.iter().filter(|body| inner(body));
        inner.any(|(first, last)| first < last && (*first..=*last).contains(&line))
    };
    block.named().into_iter().find_map(|statement| {
        if statement.is(&["with_statement", "try_statement"]) {
            return always_calls(statement.field("body"), functions);
        }
        let mut value = Some(statement).filter(|node| node.is(&["expression_statement"]))?;
        while value.is(&["expression_statement", "assignment", "await"]) {
            value = match value.is(&["assignment"]) {
                true => value.field("right")?,
                false => value.named_without(&["comment"]).first().copied()?,
            };
        }
        let line = value.is(&["call"]).then(|| value.first_line())?;
        (!is_in_another(line)).then_some(line)
    })
}
