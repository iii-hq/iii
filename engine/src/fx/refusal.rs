// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! Structured diagnostics for R6 tier policy refusals.
//!
//! [`denial_error`] turns one [`Denial`] from `iii_fx_policy::evaluate` into the
//! caller-facing `FX_DENIED` [`ErrorBody`]. It reads only the denial, the scopes of
//! the call path, the earned grade, the authorized path and the graph version. It
//! never reads or includes a payload, authentication context, credentials or
//! resolved connection addresses, and it attaches no stacktrace.

use iii_fx_policy::{
    Denial, EarnedGrade, GradeSource, Level, Name, Origin, PolicyGrade, Reason, ScopeLimit,
};
use serde_json::{Map, Value};

use crate::protocol::ErrorBody;

/// The code of every tier policy refusal.
const CODE: &str = "FX_DENIED";

/// Builds the `FX_DENIED` error for a refused call.
///
/// `path` is the full authorized traversal in order, including the refused target.
/// `grade_found` is the grade the chain earned; a grade refusal carries its own
/// found grade, which is used instead. For a refusal that is not about grade, the
/// required grade is read from the tier named by the denial, in the scope with the
/// same origin. It falls back to `self-declared` only when no matching scope was
/// provided.
pub(crate) fn denial_error(
    denial: &Denial,
    scopes: &[ScopeLimit],
    grade_found: EarnedGrade,
    path: &[String],
    graph_version: &str,
) -> ErrorBody {
    let origin = origin_label(&denial.origin);
    let (grade_required, found) = match &denial.reason {
        Reason::Grade {
            required, found, ..
        } => (*required, *found),
        _ => (
            lookup_grade(scopes, &denial.origin, &denial.tier),
            grade_found,
        ),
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
    details.insert("graph_version".to_owned(), Value::from(graph_version));
    details.insert("missing_text".to_owned(), Value::from(message.as_str()));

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

    ErrorBody::new(CODE, message).with_details(details)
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

/// The grade of the tier named by the denial, in the scope with the same origin.
/// Falls back to the lowest policy grade when no such scope was provided.
fn lookup_grade(scopes: &[ScopeLimit], origin: &Origin, tier: &Name) -> PolicyGrade {
    scopes
        .iter()
        .filter(|scope| scope.origin() == origin)
        .flat_map(|scope| scope.tiers())
        .find(|named| named.name() == tier)
        .map_or(PolicyGrade::SelfDeclared, |named| named.grade())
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
    use iii_fx_policy::{EffectName, FunctionId};
    use serde_json::json;

    use super::*;

    fn scope(value: Value) -> ScopeLimit {
        serde_json::from_value(value)
            .ok()
            .expect("valid test scope")
    }

    fn worker_origin() -> Origin {
        Origin::Worker(Name::new("support").ok().expect("valid test name"))
    }

    fn denial(reason: Reason) -> Denial {
        Denial {
            function_id: FunctionId::new("orders::delete")
                .ok()
                .expect("valid test id"),
            origin: worker_origin(),
            tier: Name::new("read-only").ok().expect("valid test name"),
            reason,
        }
    }

    fn support_scopes(grade: &str) -> Vec<ScopeLimit> {
        vec![scope(json!({
            "origin": {"worker": "support"},
            "tiers": [{
                "name": "read-only",
                "effects": {"read": ["orders"]},
                "grade": grade,
            }],
        }))]
    }

    fn path() -> Vec<String> {
        vec!["app::entry".to_owned(), "orders::delete".to_owned()]
    }

    fn details_of(error: &ErrorBody) -> &Map<String, Value> {
        error.details.as_deref().expect("details")
    }

    #[test]
    fn effect_denial_names_the_missing_effect_and_scope_grade() {
        let effect = Reason::Effect {
            level: Level::Write,
            name: EffectName::new("orders:Orders")
                .ok()
                .expect("valid test effect"),
        };
        let error = denial_error(
            &denial(effect),
            &support_scopes("declared"),
            EarnedGrade::SelfDeclared,
            &path(),
            "graph-v1",
        );
        let details = details_of(&error);

        assert_eq!(error.code, "FX_DENIED");
        assert!(error.stacktrace.is_none());
        assert_eq!(details["function_id"], "orders::delete");
        assert_eq!(details["tier"], "read-only");
        assert_eq!(details["tier_from"], json!({"worker": "support"}));
        assert_eq!(details["grade_required"], "declared");
        assert_eq!(details["grade_found"], "self-declared");
        assert_eq!(
            details["missing"],
            json!([{"kind": "write", "name": "orders:Orders"}])
        );
        assert!(!details.contains_key("missing_connects"));
        assert_eq!(details["path"], json!(["app::entry", "orders::delete"]));
        assert_eq!(details["graph_version"], "graph-v1");
        assert!(
            details["change"]
                .as_str()
                .is_some_and(|text| !text.is_empty())
        );
        assert!(
            details["missing_text"]
                .as_str()
                .is_some_and(|text| text.contains("write of orders:Orders"))
        );
    }

    #[test]
    fn grade_denial_uses_reason_grades_and_omits_missing_effect() {
        let grade = Reason::Grade {
            required: PolicyGrade::Confirmed,
            found: EarnedGrade::Declared,
            source: GradeSource::Effect {
                level: Level::Write,
                name: EffectName::new("orders:Orders")
                    .ok()
                    .expect("valid test effect"),
            },
        };
        let error = denial_error(
            &denial(grade),
            &support_scopes("confirmed"),
            EarnedGrade::Declared,
            &path(),
            "graph-v1",
        );
        let details = details_of(&error);

        assert_eq!(details["grade_required"], "confirmed");
        assert_eq!(details["grade_found"], "declared");
        assert!(!details.contains_key("missing"));
        assert!(!details.contains_key("missing_connects"));
        assert!(
            details["missing_text"]
                .as_str()
                .is_some_and(|text| text.contains("requires confirmed"))
        );
    }

    #[test]
    fn effect_denial_falls_back_to_self_declared_without_matching_scope() {
        let effect = Reason::Effect {
            level: Level::Read,
            name: EffectName::new("orders:Orders")
                .ok()
                .expect("valid test effect"),
        };
        let error = denial_error(
            &denial(effect),
            &[],
            EarnedGrade::Unknown,
            &path(),
            "graph-v1",
        );

        assert_eq!(details_of(&error)["grade_required"], "self-declared");
    }
}
