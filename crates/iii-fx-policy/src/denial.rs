// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! Structured diagnostics for R6 tier policy refusals.

use serde_json::{Map, Value};

use crate::{Denial, EarnedGrade, GradeSource, Level, Origin, PolicyGrade, Reason};

/// Builds the shared details for a tier refusal. `missing_text` is the ordinary
/// error message. Offline callers omit `graph_version` rather than claiming a
/// live version. `path` lists the traversal in order, including the refused target.
/// A grade refusal uses the grades in its reason; all other refusals use the
/// named tier's configured grade and the supplied earned grade.
pub fn denial_details(
    denial: &Denial,
    grade_found: EarnedGrade,
    path: &[String],
    graph_version: Option<&str>,
) -> Map<String, Value> {
    let origin = origin_label(&denial.origin);
    let (grade_required, found) = match &denial.reason {
        Reason::Grade {
            required, found, ..
        } => (*required, *found),
        _ => (denial.tier_grade, grade_found),
    };
    let message = missing_text(denial, &origin);

    let mut details = Map::new();
    details.insert(
        "function_id".to_owned(),
        Value::from(denial.function_id.as_str()),
    );
    details.insert("tier".to_owned(), Value::from(denial.tier.as_str()));
    details.insert("tier_from".to_owned(), tier_from(&denial.origin));
    details.insert(
        "grade_required".to_owned(),
        Value::from(policy_label(grade_required)),
    );
    details.insert("grade_found".to_owned(), Value::from(earned_label(found)));
    details.insert("path".to_owned(), Value::from(path.to_vec()));
    details.insert(
        "change".to_owned(),
        Value::from(remediation(denial, &origin)),
    );
    if let Some(graph_version) = graph_version {
        details.insert("graph_version".to_owned(), Value::from(graph_version));
    }
    details.insert("missing_text".to_owned(), Value::from(message));

    match &denial.reason {
        Reason::Effect { level, name } => {
            let item = serde_json::json!({
                "kind": level_label(*level),
                "name": name.as_str(),
            });
            details.insert("missing".to_owned(), Value::Array(vec![item]));
        }
        Reason::Connection { name } => {
            details.insert(
                "missing_connects".to_owned(),
                Value::Array(vec![Value::from(name.as_str())]),
            );
        }
        Reason::UnnamedConnection
        | Reason::Io
        | Reason::UnknownFunction { .. }
        | Reason::Grade { .. } => {}
    }
    details
}

/// The origin as a readable phrase. A session id is not written out: it is
/// authentication context.
fn origin_label(origin: &Origin) -> String {
    match origin {
        Origin::Worker(name) => format!("worker {name}"),
        Origin::Session(_) => "the authenticated session".to_owned(),
        Origin::EntryPoint(id) => format!("entry point {id}"),
        Origin::Bound(id) => format!("bound function {id}"),
    }
}

/// The origin as written in the policy: `{"worker": "support"}`.
fn tier_from(origin: &Origin) -> Value {
    serde_json::to_value(origin).unwrap_or(Value::Null)
}

fn missing_text(denial: &Denial, origin: &str) -> String {
    let function_id = &denial.function_id;
    match &denial.reason {
        Reason::Effect { level, name } => format!(
            "{origin} refuses {function_id}: no tier allows {} of {name}.",
            level_label(*level)
        ),
        Reason::Connection { name } => {
            format!("{origin} refuses {function_id}: no tier allows the connection {name}.")
        }
        Reason::UnnamedConnection => format!(
            "{origin} refuses {function_id}: the call opens a connection without a named \
             policy identifier, and no tier allows all connections."
        ),
        Reason::Io => format!("{origin} refuses {function_id}: no tier allows the io flag."),
        Reason::UnknownFunction {
            function_id: unknown,
        } => format!(
            "{origin} refuses {function_id}: unknown function {unknown} is admitted by no tier."
        ),
        Reason::Grade {
            required,
            found,
            source,
        } => format!(
            "{origin} refuses {function_id}: the chain earns grade {} but tier {} requires {} \
             for {}.",
            earned_label(*found),
            denial.tier,
            policy_label(*required),
            source_label(source)
        ),
    }
}

fn remediation(denial: &Denial, origin: &str) -> String {
    let function_id = &denial.function_id;
    match &denial.reason {
        Reason::Effect { level, name } => format!(
            "Grant {} of {name} to a tier of {origin} only if this call really needs it, or \
             remove the call path that reaches {function_id}. Keep the grant as narrow as \
             the call needs.",
            level_label(*level)
        ),
        Reason::Connection { name } => format!(
            "List {name} in the connects list of a tier of {origin} only if the worker really \
             opens that connection; otherwise remove the code path that opens it."
        ),
        Reason::UnnamedConnection => "Give the connection a worker:VARIABLE name in the worker \
             configuration so the policy can name it. A tier that allows all connections is a \
             broader grant and needs its own review."
            .to_owned(),
        Reason::Io => format!(
            "Allow io on a tier of {origin} only if {function_id} really performs I/O; \
             otherwise remove the I/O from its call path."
        ),
        Reason::UnknownFunction {
            function_id: unknown,
        } => format!(
            "Make {unknown} readable to the checker so its effects are known, or list it under \
             unknown in a tier of {origin} only if that trust is intended."
        ),
        Reason::Grade {
            required,
            found,
            source,
        } => format!(
            "Raise the grade of the chain of {function_id} from {} to {} for {}: declare its \
             effects in code so the check can read them, and for confirmed add a test that \
             runs every line of the function. The tier's requirement stays as written.",
            earned_label(*found),
            policy_label(*required),
            source_label(source)
        ),
    }
}

fn source_label(source: &GradeSource) -> String {
    match source {
        GradeSource::Effect { level, name } => format!("the {} of {name}", level_label(*level)),
        GradeSource::Io => "the io flag".to_owned(),
        GradeSource::Connection { name } => format!("the connection {name}"),
        GradeSource::UnnamedConnection => {
            "a connection without a named policy identifier".to_owned()
        }
        GradeSource::ConnectionAbsence => "proof that no other connection is possible".to_owned(),
        GradeSource::ChainFloor => {
            "a call with no known effect (the lowest grade of the scope)".to_owned()
        }
    }
}

fn level_label(level: Level) -> &'static str {
    match level {
        Level::Read => "read",
        Level::Write => "write",
        Level::Delete => "delete",
    }
}

fn policy_label(grade: PolicyGrade) -> &'static str {
    match grade {
        PolicyGrade::SelfDeclared => "self-declared",
        PolicyGrade::Declared => "declared",
        PolicyGrade::Confirmed => "confirmed",
        PolicyGrade::Enforced => "enforced",
        PolicyGrade::Proven => "proven",
    }
}

fn earned_label(grade: EarnedGrade) -> &'static str {
    match grade {
        EarnedGrade::Unknown => "unknown",
        EarnedGrade::SelfDeclared => "self-declared",
        EarnedGrade::Declared => "declared",
        EarnedGrade::Confirmed => "confirmed",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Connection, FunctionId, Name};
    use serde_json::json;

    #[test]
    fn offline_denial_omits_graph_version_but_keeps_connection_details_and_message() {
        let denial = Denial {
            function_id: FunctionId::new("orders::get").unwrap(),
            origin: Origin::Worker(Name::new("support").unwrap()),
            tier: Name::new("read-only").unwrap(),
            tier_grade: PolicyGrade::Declared,
            reason: Reason::Connection {
                name: Connection::new("orders:DATABASE_URL").unwrap(),
            },
        };
        let path = ["app::entry".to_owned(), "orders::get".to_owned()];
        let offline = denial_details(&denial, EarnedGrade::Confirmed, &path, None);
        let mut live = denial_details(&denial, EarnedGrade::Confirmed, &path, Some("graph-v1"));
        assert_eq!(live.remove("graph_version"), Some(json!("graph-v1")));
        assert_eq!(offline, live);
        assert_eq!(offline["missing_connects"], json!(["orders:DATABASE_URL"]));
        assert_eq!(
            offline["missing_text"],
            "worker support refuses orders::get: no tier allows the connection orders:DATABASE_URL."
        );
    }
}
