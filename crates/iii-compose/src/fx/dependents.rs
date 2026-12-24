// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The `dependents` of a run of `cases.json`: the workers that need the worker under test, and that
//! the run starts. A run that does not give them starts all.
//!
//! ```text
//! each run: the worker under test ─► the workers that it needs
//!           + its `dependents`    ─► the workers that they need
//! ```

use std::collections::BTreeSet;

use super::error::FxError;
use super::json::Json;
use super::target::{Cases, FIRST_RUN, Member};

/// The `dependents` of a run, by name. None: all.
pub fn dependents_of(given: Option<&Json>) -> Result<Option<Vec<String>>, String> {
    let bad = "`dependents` must be a list of names of workers, such as [\"cron\"].";
    let Some(given) = given else {
        return Ok(None);
    };
    let names = given.as_array().ok_or(bad)?.iter();
    let names: Option<Vec<String>> = names.map(|name| Some(name.as_str()?.into())).collect();
    names.map(Some).ok_or_else(|| bad.into())
}

/// The names of the workers that the run starts. `target`: the worker under test.
pub fn started(members: &[Member], target: &str, run: &Cases) -> Result<BTreeSet<String>, String> {
    let names = || members.iter().map(|member| member.name.as_str());
    let Some(dependents) = &run.dependents else {
        return Ok(names().map(String::from).collect());
    };
    let always = with_needs(members, [target]);
    let needs_target = |member: &&Member| {
        member.needs.iter().any(|need| need == target) && !always.contains(&member.name)
    };
    let known: Vec<&str> = members
        .iter()
        .filter(needs_target)
        .map(|member| member.name.as_str())
        .collect();
    if let Some(name) = dependents
        .iter()
        .find(|name| !known.contains(&name.as_str()))
    {
        let why = if always.contains(name) {
            format!("it starts in each run: it is `{target}`, or `{target}` needs it")
        } else {
            format!("the compose file has no such worker that needs `{target}`")
        };
        let known = match known.as_slice() {
            [] => "`dependents` can have none here".to_string(),
            known => format!("`dependents` can have `{}`", known.join("`, `")),
        };
        return Err(format!("`dependents` has `{name}`, and {why}. {known}."));
    }
    let first = std::iter::once(target).chain(dependents.iter().map(String::as_str));
    let started = with_needs(members, first);
    let left_out: Vec<&str> = names().filter(|name| !started.contains(*name)).collect();
    for case in &run.cases {
        let of = |name: &&&str| {
            let rest = case.function.strip_prefix(**name);
            rest.is_some_and(|rest| rest.starts_with("::"))
        };
        if let Some(name) = left_out.iter().find(of) {
            return Err(format!(
                "case `{}` calls `{}`, and this run does not start `{name}`. Add `{name}` to its \
                 `dependents`.",
                case.name, case.function
            ));
        }
    }
    Ok(started)
}

/// The members of `names`, and the ones that they need in turn.
fn with_needs<'a>(
    members: &'a [Member],
    names: impl IntoIterator<Item = &'a str>,
) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    let mut next: Vec<&str> = names.into_iter().collect();
    while let Some(name) = next.pop() {
        let member = members.iter().find(|member| member.name == name);
        if let Some(member) = member.filter(|_| !out.contains(name)) {
            out.insert(name.to_string());
            next.extend(member.needs.iter().map(String::as_str));
        }
    }
    out
}

/// The members that a run of the file starts, in their order.
pub fn of_the_runs(
    members: Vec<Member>,
    target: &str,
    cases: &Cases,
) -> Result<Vec<Member>, FxError> {
    let mut names = BTreeSet::new();
    for run in cases.each_run() {
        names.extend(started(&members, target, run).map_err(|why| {
            FxError::bad(match run.run.as_str() {
                FIRST_RUN => format!("`{target}`: {why}"),
                name => format!("the run `{name}` of `{target}`: {why}"),
            })
        })?);
    }
    let started = members
        .into_iter()
        .filter(|member| names.contains(&member.name));
    Ok(started.collect())
}
