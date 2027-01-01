//! The least that a worker needs: the effect sets that admit a list of calls and nothing more.
//! What no effect set can admit is named, so nobody finds out at run time.

use std::collections::BTreeSet;

use serde_json::{Map, Value, json};

use crate::{
    CallSummary, Denial, EarnedGrade, FunctionId, Level, Name, NamedEffectSet, Origin, PolicyError,
    ScopeLimit, evaluate,
};

/// What [`needs`] found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Needs {
    /// The effect sets to assign, never empty: a worker that calls nothing gets one that allows
    /// nothing. The first has the name of the worker. A second, `<name>-unknown`, admits the
    /// functions whose effects nobody knows, one by one.
    pub allowed_effects: Vec<NamedEffectSet>,
    /// The calls that these effect sets still refuse, such as one that reaches an unknown function
    /// behind a known one. Each with its first reason.
    pub refused: Vec<Box<Denial>>,
}

/// The effect sets that `calls` need. `calls` has every summary that the engine checks: the
/// effective one and the guard of each called function. `observes` names the workers whose
/// functions this one observes.
///
/// The grade is the lowest of the calls, at most `confirmed`: a seal is there only while it holds.
pub fn needs(
    worker: &Name,
    calls: &[&CallSummary],
    observes: &BTreeSet<Name>,
) -> Result<Needs, PolicyError> {
    // An unknown function that is called itself can be named. One behind a known function can not.
    let direct = |call: &CallSummary| call.unknown().binary_search(call.function_id()).is_ok();
    let unknown: BTreeSet<&FunctionId> = calls
        .iter()
        .filter(|call| direct(call))
        .map(|call| call.function_id())
        .collect();
    let known: Vec<&CallSummary> = calls.iter().filter(|call| !direct(call)).copied().collect();
    let grade = known
        .iter()
        .map(|call| call.grade())
        .min()
        .unwrap_or(EarnedGrade::Confirmed)
        .clamp(EarnedGrade::SelfDeclared, EarnedGrade::Confirmed);

    let mut effects = Map::new();
    for level in Level::ALL {
        let mut names: BTreeSet<&str> = known
            .iter()
            .flat_map(|call| call.effects(level))
            .map(|effect| effect.as_str())
            .collect();
        if level == Level::Read {
            names.extend(observes.iter().map(Name::as_str));
        }
        if !names.is_empty() {
            effects.insert(key(level).into(), json!(names));
        }
    }
    if known.iter().any(|call| call.io()) {
        effects.insert("io".into(), Value::Bool(true));
    }
    // A list of connections is a promise that there is no other one, which only a confirmed
    // chain can keep.
    let connects: BTreeSet<&str> = known
        .iter()
        .flat_map(|call| call.connects())
        .map(|connection| connection.as_str())
        .collect();
    if grade < EarnedGrade::Confirmed || known.iter().any(|call| call.unnamed_connections() > 0) {
        effects.insert("connects".into(), json!("all"));
    } else if !connects.is_empty() {
        effects.insert("connects".into(), json!(connects));
    }

    let set = |body: Value| {
        serde_json::from_value::<NamedEffectSet>(body)
            .map_err(|error| PolicyError::Malformed(error.to_string()))
    };
    let mut allowed_effects = vec![set(
        json!({"name": worker, "grade": grade, "effects": effects}),
    )?];
    if !unknown.is_empty() {
        allowed_effects.push(set(json!({
            "name": format!("{worker}-unknown"),
            "grade": EarnedGrade::SelfDeclared,
            "effects": {"connects": "all"},
            "unknown": unknown,
        }))?);
    }
    let scope = [ScopeLimit::new(
        Origin {
            worker: worker.clone(),
        },
        allowed_effects,
    )?];
    let mut refused: Vec<Box<Denial>> = vec![];
    for call in calls {
        if let Err(denial) = evaluate(&scope, call)
            && !refused
                .iter()
                .any(|one| one.function_id == denial.function_id)
        {
            refused.push(denial);
        }
    }
    Ok(Needs {
        allowed_effects: scope[0].allowed_effects().to_vec(),
        refused,
    })
}

/// The word of a level in an effect set.
pub fn key(level: Level) -> &'static str {
    match level {
        Level::Read => "read",
        Level::Write => "write",
        Level::Delete => "delete",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(id: &str, body: Value) -> CallSummary {
        let mut all = json!({"function_id": id, "read": [], "write": [], "delete": [],
            "connects": [], "io": false, "grade": "confirmed", "unknown": []});
        all.as_object_mut()
            .unwrap()
            .extend(body.as_object().unwrap().clone());
        serde_json::from_value(all).unwrap()
    }
    fn of(calls: &[CallSummary]) -> Needs {
        let calls: Vec<_> = calls.iter().collect();
        needs(&Name::new("shop").unwrap(), &calls, &BTreeSet::new()).unwrap()
    }
    fn sets(needs: &Needs) -> Value {
        json!(needs.allowed_effects)
    }

    #[test]
    fn the_sum_of_the_calls_and_nothing_more() {
        let found = of(&[
            call("state::get", json!({"read": ["state:Entry"]})),
            call(
                "state::set",
                json!({"write": ["state:Entry"], "connects": ["state:REDIS_URL"]}),
            ),
        ]);
        assert!(found.refused.is_empty(), "{:?}", found.refused);
        assert_eq!(
            sets(&found),
            json!([{"name": "shop", "grade": "confirmed", "effects":
                {"read": ["state:Entry"], "write": ["state:Entry"], "connects": ["state:REDIS_URL"]}}])
        );
        let other = call("state::delete", json!({"delete": ["state:Entry"]}));
        let scope = ScopeLimit::new(
            Origin {
                worker: Name::new("shop").unwrap(),
            },
            found.allowed_effects,
        )
        .unwrap();
        assert!(evaluate(&[scope], &other).is_err());
    }

    #[test]
    fn a_worker_that_calls_nothing_may_call_nothing() {
        let found = of(&[]);
        assert_eq!(
            sets(&found),
            json!([{"name": "shop", "grade": "confirmed", "effects": {}}])
        );
    }

    #[test]
    fn a_lower_grade_opens_the_connections() {
        let found = of(&[call(
            "mail::send",
            json!({"grade": "declared", "write": ["mail:Mail"], "connects": ["mail:SMTP"]}),
        )]);
        assert!(found.refused.is_empty(), "{:?}", found.refused);
        assert_eq!(
            sets(&found)[0]["effects"],
            json!({"write": ["mail:Mail"], "connects": "all"})
        );
        assert_eq!(sets(&found)[0]["grade"], "declared");
    }

    #[test]
    fn an_unknown_function_is_named_and_one_behind_a_known_one_is_refused() {
        let found = of(&[
            call(
                "old::job",
                json!({"grade": "unknown", "unknown": ["old::job"]}),
            ),
            call("state::get", json!({"read": ["state:Entry"]})),
            call(
                "deep::run",
                json!({"write": ["deep:Run"], "unknown": ["old::other"]}),
            ),
        ]);
        assert_eq!(
            sets(&found)[1],
            json!({"name": "shop-unknown", "grade": "self-declared",
                "effects": {"connects": "all"}, "unknown": ["old::job"]})
        );
        let refused: Vec<_> = found
            .refused
            .iter()
            .map(|denial| denial.function_id.as_str())
            .collect();
        assert_eq!(refused, ["deep::run"]);
    }

    #[test]
    fn what_it_observes_is_read() {
        let found = needs(
            &Name::new("shop").unwrap(),
            &[],
            &BTreeSet::from([Name::new("queue").unwrap()]),
        )
        .unwrap();
        assert_eq!(sets(&found)[0]["effects"], json!({"read": ["queue"]}));
    }
}
