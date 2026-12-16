// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The engine wire wrapper for a tier policy refusal.

use iii_fx_policy::{Denial, EarnedGrade, FunctionId, Reason, denial_details};
use serde_json::Value;

use crate::protocol::ErrorBody;

/// Builds the `FX_DENIED` error for a refused call, including its live graph version.
pub(crate) fn denial_error(
    denial: &Denial,
    grade_found: EarnedGrade,
    path: &[String],
    graph_version: &str,
) -> ErrorBody {
    let details = denial_details(denial, grade_found, path, Some(graph_version));
    let message = details["missing_text"]
        .as_str()
        .expect("the denial formatter always supplies a message");
    ErrorBody::new("FX_DENIED", message).with_details(details)
}

/// The breach of the worker of a function, as a refusal explains it.
pub(crate) struct Breached {
    pub namespace: String,
    pub worker: String,
    /// The table was unreadable at start: only the operator ends the breach.
    pub unreadable: bool,
}

/// Says why a function counts as unknown when its worker is breached (a connection its
/// seal refused, or a breach table the engine could not read): an unknown function, or a
/// call whose chain grade is unknown. For a chain, `lowest` (the function that set its
/// grade) is asked first, then the called function. `breached` answers for one function.
/// Other refusals stay as they are.
pub(crate) fn explain_breach(
    mut error: ErrorBody,
    denial: &Denial,
    lowest: Option<&FunctionId>,
    breached: impl Fn(&FunctionId) -> Option<Breached>,
) -> ErrorBody {
    let found = match &denial.reason {
        Reason::UnknownFunction { function_id } => {
            breached(function_id).map(|breach| (function_id, breach))
        }
        Reason::Grade {
            found: EarnedGrade::Unknown,
            ..
        } => lowest
            .into_iter()
            .chain([&denial.function_id])
            .find_map(|id| breached(id).map(|breach| (id, breach))),
        _ => None,
    };
    let Some((function_id, breach)) = found else {
        return error;
    };
    let clear = format!(
        "iii call engine::fx::clear-breach namespace={} worker={}",
        breach.namespace, breach.worker
    );
    let (why, recovery) = if breach.unreadable {
        (
            "the breach table could not be read at start (a failed write of the table leaves \
             it empty), so every worker counts as breached",
            format!(
                "Only the operator ends it, one worker at a time: {clear}. Then its functions \
                 take the grades of their entries."
            ),
        )
    } else {
        (
            "its worker has a recorded breach",
            format!(
                "A start of the worker of {function_id} from a new package, or \
                 engine::fx::clear-breach by the operator ({clear}), ends the breach. Then its \
                 functions take the grades of their entries."
            ),
        )
    };
    let message = format!(
        "{} {function_id} counts as unknown because {why}.",
        error.message
    );
    if let Some(details) = error.details.as_mut() {
        details.insert("missing_text".into(), Value::String(message.clone()));
        // The tier may still need more than the entries give: keep what it says.
        let change = match details.get("change").and_then(Value::as_str) {
            Some(grade) if !grade.is_empty() => format!("{recovery} {grade}"),
            _ => recovery,
        };
        details.insert("change".into(), Value::String(change));
    }
    error.message = message;
    error
}

#[cfg(test)]
mod tests {
    use iii_fx_policy::{CallSummary, PolicyGrade, ScopeLimit, evaluate};
    use serde_json::{Map, Value, json};

    use super::*;

    fn support_scope(effects: Value, grade: &str) -> ScopeLimit {
        serde_json::from_value(json!({
            "origin": {"worker": "support"},
            "tiers": [{"name": "orders", "effects": effects, "grade": grade}],
        }))
        .expect("valid test scope")
    }

    fn call(write: &[&str], connects: &[&str], grade: &str) -> CallSummary {
        serde_json::from_value(json!({
            "function_id": "orders::delete",
            "read": [], "write": write, "delete": [], "connects": connects,
            "io": false, "grade": grade, "unknown": [],
        }))
        .expect("valid test call")
    }

    fn path() -> Vec<String> {
        vec!["app::entry".to_owned(), "orders::delete".to_owned()]
    }

    fn details_of(error: &ErrorBody) -> &Map<String, Value> {
        error.details.as_deref().expect("details")
    }

    fn breach_of(hit: bool, unreadable: bool) -> Option<Breached> {
        hit.then(|| Breached {
            namespace: "orders".into(),
            worker: "orders".into(),
            unreadable,
        })
    }

    fn recorded(hit: bool) -> Option<Breached> {
        breach_of(hit, false)
    }

    #[test]
    fn effect_denial_names_the_missing_effect_and_scope_grade() {
        let scopes = [support_scope(json!({"read": ["orders"]}), "declared")];
        let call = call(&["orders:Orders"], &[], "self-declared");
        let denial = evaluate(&scopes, &call).expect_err("write is not allowed");
        let error = denial_error(&denial, call.effective_grade(), &path(), "graph-v1");
        let details = details_of(&error);

        assert_eq!(error.code, "FX_DENIED");
        assert!(error.stacktrace.is_none());
        assert_eq!(details["function_id"], "orders::delete");
        assert_eq!(details["tier"], "orders");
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
        assert_eq!(details["missing_text"], error.message.as_str());
    }

    #[test]
    fn grade_denial_uses_reason_grades_and_omits_missing_effect() {
        let scopes = [support_scope(
            json!({"connects": ["orders:DATABASE_URL"]}),
            "declared",
        )];
        let call = call(&[], &["orders:DATABASE_URL"], "declared");
        let denial = evaluate(&scopes, &call).expect_err("listed connection needs confirmed");
        assert_eq!(denial.tier_grade, PolicyGrade::Declared);
        let error = denial_error(&denial, EarnedGrade::Unknown, &path(), "graph-v1");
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
    fn effect_denial_uses_the_denying_scope_when_origin_and_tier_name_repeat() {
        let old = support_scope(json!({"write": ["orders"], "connects": "all"}), "declared");
        let new = support_scope(json!({"read": ["orders"]}), "enforced");
        let call = call(&["orders:Orders"], &[], "declared");

        assert!(evaluate(std::slice::from_ref(&old), &call).is_ok());
        let denial = evaluate(&[old, new], &call).expect_err("only the new scope refuses");
        let error = denial_error(&denial, call.effective_grade(), &path(), "graph-v1");
        let details = details_of(&error);
        assert_eq!(details["tier_from"], json!({"worker": "support"}));
        assert_eq!(details["tier"], "orders");
        assert_eq!(details["grade_required"], "enforced");
    }

    fn unknown_denial() -> Denial {
        let scopes = [support_scope(
            json!({"read": "all", "connects": "all"}),
            "declared",
        )];
        let call: CallSummary = serde_json::from_value(json!({
            "function_id": "orders::get", "read": [], "write": [], "delete": [],
            "connects": [], "io": false, "grade": "confirmed", "unknown": ["orders::get"],
        }))
        .expect("valid test call");
        *evaluate(&scopes, &call).expect_err("unknown is not admitted")
    }

    #[test]
    fn a_breached_unknown_function_is_explained_without_naming_a_backend() {
        let denial = unknown_denial();
        let plain = denial_error(&denial, EarnedGrade::Unknown, &path(), "graph-v1");
        let error = explain_breach(plain.clone(), &denial, None, |id| {
            recorded(id.as_str() == "orders::get")
        });
        let details = details_of(&error);
        assert!(
            error.message.ends_with(
                "orders::get counts as unknown because its worker has a recorded breach."
            )
        );
        assert_eq!(details["missing_text"], error.message.as_str());
        let change = details["change"].as_str().unwrap();
        assert!(change.contains("engine::fx::clear-breach") && change.contains("new package"));
        for text in [error.message.as_str(), change] {
            let lower = text.to_lowercase();
            for word in ["vm", "jail", "microvm", "kvm", "backend", "boundary"] {
                assert!(
                    !lower
                        .split(|c: char| !c.is_ascii_alphanumeric())
                        .any(|w| w == word),
                    "{text}"
                );
            }
        }
        assert_eq!(details["grade_found"], details_of(&plain)["grade_found"]);
    }

    #[test]
    fn other_refusals_and_unbreached_functions_are_unchanged() {
        let denial = unknown_denial();
        let plain = denial_error(&denial, EarnedGrade::Unknown, &path(), "graph-v1");
        let same = explain_breach(plain.clone(), &denial, None, |_| None);
        assert_eq!(same.message, plain.message);
        assert_eq!(same.details, plain.details);

        let scopes = [support_scope(json!({"read": ["orders"]}), "declared")];
        let call = call(&["orders:Orders"], &[], "declared");
        let effect = evaluate(&scopes, &call).expect_err("write is refused");
        let plain = denial_error(&effect, call.effective_grade(), &path(), "graph-v1");
        let same = explain_breach(plain.clone(), &effect, None, |_| panic!("not asked"));
        assert_eq!(same.message, plain.message);
    }

    #[test]
    fn an_unknown_chain_grade_of_a_breached_function_is_explained() {
        let scopes = [support_scope(json!({"write": ["orders"]}), "declared")];
        let low = call(&["orders:Orders"], &[], "unknown");
        let grade = evaluate(&scopes, &low).expect_err("an unknown chain is refused");
        assert!(matches!(grade.reason, Reason::Grade { .. }));
        let plain = denial_error(&grade, low.effective_grade(), &path(), "graph-v1");
        let explained = explain_breach(plain.clone(), &grade, None, |id| {
            recorded(id.as_str() == "orders::delete")
        });
        assert!(
            explained.message.ends_with(
                "orders::delete counts as unknown because its worker has a recorded breach."
            ),
            "{}",
            explained.message
        );
        let same = explain_breach(plain.clone(), &grade, None, |_| None);
        assert_eq!(same.message, plain.message);
    }

    #[test]
    fn a_breach_keeps_the_remediation_of_the_required_grade() {
        let scopes = [support_scope(json!({"write": ["orders"]}), "proven")];
        let low = call(&["orders:Orders"], &[], "unknown");
        let grade = evaluate(&scopes, &low).expect_err("no chain earns proven");
        let plain = denial_error(&grade, low.effective_grade(), &path(), "graph-v1");
        let explained = explain_breach(plain, &grade, None, |id| {
            recorded(id.as_str() == "orders::delete")
        });
        let change = details_of(&explained)["change"].as_str().unwrap();
        assert!(change.contains("No chain earns proven"), "{change}");
        assert!(change.contains("engine::fx::clear-breach"), "{change}");
    }

    #[test]
    fn a_breached_callee_that_lowers_the_chain_is_explained() {
        let scopes = [support_scope(json!({"write": ["orders"]}), "declared")];
        let low = call(&["orders:Orders"], &[], "unknown");
        let grade = evaluate(&scopes, &low).expect_err("an unknown chain is refused");
        let plain = denial_error(&grade, low.effective_grade(), &path(), "graph-v1");
        let callee = FunctionId::new("stock::reserve").unwrap();
        let explained = explain_breach(plain.clone(), &grade, Some(&callee), |id| {
            recorded(id.as_str() == "stock::reserve")
        });
        assert!(
            explained.message.ends_with(
                "stock::reserve counts as unknown because its worker has a recorded breach."
            ),
            "{}",
            explained.message
        );
        let change = details_of(&explained)["change"].as_str().unwrap();
        assert!(change.contains("worker of stock::reserve"), "{change}");
        // The called function is still asked when the lowest is not breached.
        let target = explain_breach(plain.clone(), &grade, Some(&callee), |id| {
            recorded(id.as_str() == "orders::delete")
        });
        assert!(
            target.message.ends_with(
                "orders::delete counts as unknown because its worker has a recorded breach."
            ),
            "{}",
            target.message
        );
    }

    #[test]
    fn an_unreadable_table_tells_the_operator_the_exact_clear() {
        let denial = unknown_denial();
        let plain = denial_error(&denial, EarnedGrade::Unknown, &path(), "graph-v1");
        let error = explain_breach(plain, &denial, None, |_| breach_of(true, true));
        assert!(
            error.message.ends_with(
                "orders::get counts as unknown because the breach table could not be read at \
                 start (a failed write of the table leaves it empty), so every worker counts as \
                 breached."
            ),
            "{}",
            error.message
        );
        let change = details_of(&error)["change"].as_str().unwrap();
        assert!(
            change.contains("iii call engine::fx::clear-breach namespace=orders worker=orders"),
            "{change}"
        );
        assert!(!change.contains("new package"), "{change}");
    }
}
