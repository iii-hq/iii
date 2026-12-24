// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! Structured diagnostics for tier policy refusals.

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
        } => {
            let mut text = format!(
                "{origin} refuses {function_id}: the chain earns grade {} but tier {} requires {} \
                 for {}.",
                earned_label(*found),
                denial.tier,
                policy_label(*required),
                source_label(source)
            );
            if *required == PolicyGrade::Enforced && *found == EarnedGrade::Confirmed {
                text.push_str(
                    " A function on the chain, or one whose effects it copies, is not enforced \
                     now: it does not run under a live seal, or its worker has a recorded breach.",
                );
            }
            if *required == PolicyGrade::Proven {
                text.push_str(
                    " A function on the chain, or one whose effects it copies, is not proven now: \
                     the engine holds no checked proof for the program that its worker runs, the \
                     proof was withdrawn, or the worker does not run under a live seal.",
                );
            }
            text
        }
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
            "Make {unknown} readable to the checker so its effects are known. An entry under \
             unknown in a tier of {origin} is for a direct call only: it admits the call when the \
             effects of {function_id} are not known, its chain has no known effect, and that tier \
             allows all connections. Add one only if that trust is intended."
        ),
        Reason::Grade {
            required: PolicyGrade::Proven,
            ..
        } => format!(
            "Give every function on the chain of {function_id} a proof, or let a tier of {origin} \
             admit it at a lower grade: that changes what you accept, not what the function \
             earned. {PROOF_RULE}"
        ),
        Reason::Grade {
            required, found, ..
        } if *required == PolicyGrade::Enforced && *found == EarnedGrade::Confirmed => {
            format!(
                "Run each worker on the chain of {function_id} with fx.sealed: true. {SEAL_RULE}"
            )
        }
        Reason::Grade {
            required,
            found,
            source,
        } => {
            // The engine does not know what limits the grade: only the report of the check says it.
            let mut text = format!(
                "The chain of {function_id} earns {}, and needs {} for {}. Run fx::check on the \
                 worker of each function on the chain: its report says what keeps a function below \
                 confirmed. When it names an effect with no type or a line that no case ran, \
                 declare the effect or add a case. When it says that the check cannot see an \
                 operation, such as a read or a write of a database table, more cases do not help.",
                earned_label(*found),
                policy_label(*required),
                source_label(source)
            );
            if *required == PolicyGrade::Enforced {
                text.push_str(" Enforced also needs fx.sealed: true on each worker of the chain.");
            }
            text.push_str(" The tier's requirement stays as written.");
            text
        }
    }
}

/// What earns `enforced`, in words a caller can act on. It names no boundary.
const SEAL_RULE: &str = "A function earns enforced only while it is confirmed, from a trusted \
     package, under a live seal and with no recorded breach. The tier's requirement stays as \
     written.";

/// What earns `proven`. It names no language and no prover: neither counts.
const PROOF_RULE: &str = "A function earns proven only while it is declared or better, from a \
     trusted package, under a live seal, and the engine holds a checked proof for the program that \
     runs, whose effects are among those that the function states. engine::functions::info says \
     what is missing. The tier's requirement stays as written.";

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
        EarnedGrade::Enforced => "enforced",
        EarnedGrade::Proven => "proven",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Connection, EffectName, FunctionId, Name};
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

    fn grade_denial(found: EarnedGrade) -> Denial {
        Denial {
            function_id: FunctionId::new("orders::create").unwrap(),
            origin: Origin::Worker(Name::new("agent").unwrap()),
            tier: Name::new("enforced").unwrap(),
            tier_grade: PolicyGrade::Enforced,
            reason: Reason::Grade {
                required: PolicyGrade::Enforced,
                found,
                source: GradeSource::ChainFloor,
            },
        }
    }

    /// Words that name a sandbox backend or the boundary. A caller acts on the
    /// seal, never on the backend that applies it.
    const BACKEND_WORDS: [&str; 7] = [
        "vm", "jail", "microvm", "kvm", "libkrun", "backend", "boundary",
    ];

    fn names_no_backend(text: &str) {
        let lower = text.to_lowercase();
        for word in lower.split(|c: char| !c.is_ascii_alphanumeric()) {
            assert!(!BACKEND_WORDS.contains(&word), "{word:?} in {text:?}");
        }
    }

    #[test]
    fn missing_seal_refusal_names_no_backend() {
        let path = ["orders::create".to_owned()];
        let details = denial_details(
            &grade_denial(EarnedGrade::Confirmed),
            EarnedGrade::Confirmed,
            &path,
            None,
        );
        let message = details["missing_text"].as_str().unwrap();
        let change = details["change"].as_str().unwrap();
        assert!(
            message.contains("does not run under a live seal"),
            "{message}"
        );
        assert!(change.contains("fx.sealed: true"), "{change}");
        assert!(
            change.contains("trusted") && change.contains("breach"),
            "{change}"
        );
        assert_eq!(details["grade_found"], "confirmed");
        assert_eq!(details["grade_required"], "enforced");
        names_no_backend(message);
        names_no_backend(change);
    }

    /// An entry of a function further down the chain opens nothing.
    #[test]
    fn unknown_refusal_says_that_an_entry_is_for_a_direct_call() {
        let denial = Denial {
            reason: Reason::UnknownFunction {
                function_id: FunctionId::new("judge::evaluate").unwrap(),
            },
            ..grade_denial(EarnedGrade::Unknown)
        };
        let path = ["orders::create".to_owned()];
        let details = denial_details(&denial, EarnedGrade::Unknown, &path, None);
        let change = details["change"].as_str().unwrap();
        assert!(change.contains("is for a direct call only"), "{change}");
        assert!(change.contains("effects of orders::create"), "{change}");
    }

    #[test]
    fn below_confirmed_refusal_for_enforced_names_grade_and_seal() {
        let path = ["orders::create".to_owned()];
        let details = denial_details(
            &grade_denial(EarnedGrade::Declared),
            EarnedGrade::Declared,
            &path,
            None,
        );
        let message = details["missing_text"].as_str().unwrap();
        let change = details["change"].as_str().unwrap();
        assert!(!message.contains("live seal"), "{message}");
        assert!(
            change.contains("Run fx::check") && change.contains("fx.sealed: true"),
            "{change}"
        );
        names_no_backend(message);
        names_no_backend(change);
    }

    /// The engine does not know why the grade is low: a line that no case ran, or an operation
    /// that the check cannot see. The text is true for both, and names the check, which knows.
    #[test]
    fn a_grade_refusal_points_to_the_report_of_the_check() {
        let denial = Denial {
            reason: Reason::Grade {
                required: PolicyGrade::Confirmed,
                found: EarnedGrade::Declared,
                source: GradeSource::Effect {
                    level: Level::Read,
                    name: EffectName::new("orders:Orders").unwrap(),
                },
            },
            ..grade_denial(EarnedGrade::Declared)
        };
        let path = ["orders::create".to_owned()];
        let details = denial_details(&denial, EarnedGrade::Declared, &path, None);
        assert_eq!(
            details["change"],
            "The chain of orders::create earns declared, and needs confirmed for the read of \
             orders:Orders. Run fx::check on the worker of each function on the chain: its report \
             says what keeps a function below confirmed. When it names an effect with no type or \
             a line that no case ran, declare the effect or add a case. When it says that the \
             check cannot see an operation, such as a read or a write of a database table, more \
             cases do not help. The tier's requirement stays as written."
        );
        names_no_backend(details["change"].as_str().unwrap());
    }

    #[test]
    fn an_enforced_chain_is_labelled_enforced() {
        let denial = Denial {
            reason: Reason::Grade {
                required: PolicyGrade::Proven,
                found: EarnedGrade::Enforced,
                source: GradeSource::ChainFloor,
            },
            ..grade_denial(EarnedGrade::Enforced)
        };
        let details = denial_details(
            &denial,
            EarnedGrade::Enforced,
            &["orders::create".to_owned()],
            None,
        );
        assert_eq!(details["grade_found"], "enforced");
        assert_eq!(details["grade_required"], "proven");
    }

    #[test]
    fn a_proven_requirement_says_what_a_proof_needs_and_that_the_user_can_accept_less() {
        for found in [
            EarnedGrade::Declared,
            EarnedGrade::Confirmed,
            EarnedGrade::Enforced,
        ] {
            let denial = Denial {
                reason: Reason::Grade {
                    required: PolicyGrade::Proven,
                    found,
                    source: GradeSource::ChainFloor,
                },
                ..grade_denial(found)
            };
            let details = denial_details(&denial, found, &["orders::create".to_owned()], None);
            let change = details["change"].as_str().unwrap();
            assert!(
                change.contains("a checked proof for the program that runs")
                    && change.contains("at a lower grade")
                    && change.contains("not what the function earned"),
                "{change}"
            );
            // Neither more cases nor a seal alone gives a proof.
            assert!(
                !change.contains("fx::check") && !change.contains("fx.sealed"),
                "{change}"
            );
            names_no_backend(change);
        }
    }
}
