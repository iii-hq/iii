// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The `mocks` of a run: they answer from the start of the workers to the last case, also when no
//! case runs.
//!
//! ```text
//! a call that a mock of the run answered
//!   ├─ of a function (the record says which)      an effect of that function, as with a mock of a
//!   │                                             case
//!   └─ with no caller function
//!        ├─ the worker made one when no function ran (its start, a case that the engine refused)
//!        │                                        a loop: no effect of a function, and a warning. A
//!        │                                        later one can be work that a function gave to the
//!        │                                        loop: one that states no effect is `declared`
//!        └─ it did not                            in doubt: an effect of the function of the case,
//!                                                 and a warning
//! ```
//!
//! A function makes a call with no caller function in work that it starts and does not wait for, when
//! the SDK cannot follow it.

use std::collections::BTreeSet;

use iii_sandbox_contract::CHECK_MOCKED_FUNCTIONS;

use super::error::FxError;
use super::json::py_str;
use super::mocks::peer_of;
use super::run::{Plan, Step};

/// The calls with no caller function that the mocks of a run answered ([`Step::loose`]).
#[derive(Clone, Debug, Default)]
pub struct Loose {
    of_nobody: BTreeSet<String>,
    /// The ones of `of_nobody` that the worker called after its start.
    pub later: BTreeSet<String>,
    /// The ones in doubt, each with its first case.
    in_doubt: Vec<(String, String)>,
    /// The places of the mocks that answered.
    pub used: BTreeSet<usize>,
}

impl Loose {
    /// The ones of the start.
    pub fn of_start(step: &mut Step) -> Loose {
        let mut loose = Loose::default();
        loose.take(step, None);
        loose.later.clear();
        loose
    }

    /// Takes the ones of a step. One in doubt goes to the other calls of the step, so it counts for
    /// the function of the case. `case`: none for a step where no function ran.
    pub fn take(&mut self, step: &mut Step, case: Option<&str>) {
        self.used.extend(&step.used_of_run);
        for id in std::mem::take(&mut step.loose) {
            // A read of the engine is an effect of no function.
            let is_read = CHECK_MOCKED_FUNCTIONS.contains(&id.as_str());
            match case.filter(|_| !is_read && !self.of_nobody.contains(&id)) {
                None => {
                    if !is_read {
                        self.later.insert(id.clone());
                    }
                    self.of_nobody.insert(id);
                }
                Some(case) => {
                    step.calls.push(id.clone());
                    if !self.in_doubt.iter().any(|(known, _)| *known == id) {
                        self.in_doubt.push((id, case.to_string()));
                    }
                }
            }
        }
    }

    /// Each such function one time, and each mock of the run that is not in `used`.
    pub fn warnings(&self, plan: &Plan, used: &BTreeSet<usize>) -> Vec<String> {
        let name = &plan.name;
        let of_nobody = self.of_nobody.iter().map(|id| {
            format!(
                "a mock of the run answered calls of `{id}` that no function of `{name}` made: \
                 interface.json has no effect for them."
            )
        });
        let in_doubt = self.in_doubt.iter().map(|(id, case)| {
            format!(
                "a mock of the run answered a call of `{id}` in {case}, and the record does not say \
                 which function made it. `{name}` did not make it at its start, so it counts for \
                 the function of the case."
            )
        });
        let mocks = (1..).zip(&plan.mocks).enumerate();
        let not_used = mocks.filter(|(at, _)| !used.contains(at));
        let not_used = not_used.map(|(_, (number, mock))| {
            let id = mock.get("function").map(py_str).unwrap_or_default();
            format!("mock {number} in the `mocks` of the run, of `{id}`, answered no call.")
        });
        of_nobody.chain(in_doubt).chain(not_used).collect()
    }
}

/// The error for a mock of the run that is of a function of the worker itself: the cases would test
/// the mock.
pub fn no_own_mock(plan: &Plan, is_own: impl Fn(&str) -> bool) -> Result<(), FxError> {
    let mut of_check = plan.mocks.iter().filter(|mock| peer_of(mock).is_none());
    let own = of_check.find_map(|mock| mock.get("function")?.as_str().filter(|id| is_own(id)));
    match own {
        None => Ok(()),
        Some(id) => Err(FxError::bad(format!(
            "the `mocks` of the run: `{id}` is a function of `{}`, the worker under test. A mock \
             of a run answers for another worker.",
            plan.name
        ))),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use iii_fx_coverage::{FileTotal, Snapshot, Tool};
    use serde_json::{Value, json};

    use super::super::json::{Json, Obj, dumps};
    use super::super::judge::Known;
    use super::super::list::Checked;
    use super::super::run::{
        Case, Delivered, Observed, Recorded, Replay, RunError, Started, check,
    };
    use super::super::sealed_calls::EngineCall;
    use super::*;

    const READ: &str = "vault::read";

    fn mocks(ids: &[&str]) -> Vec<Obj> {
        let mock = |id| json!({ "type": "function", "function": id });
        let all: Vec<Value> = ids.iter().map(mock).collect();
        serde_json::from_value(Value::Array(all)).expect("mocks")
    }

    /// A step where a mock of the run answered calls that name no function.
    fn loose(ids: &[&str]) -> Step {
        Step {
            ok: true,
            loose: ids.iter().map(|id| id.to_string()).collect(),
            ..Step::default()
        }
    }

    /// The check of `w::a`, `w::b`, `w::c`: one case each, and each line of it ran.
    fn checked(plan: Plan, start: Step, cases: Vec<Step>) -> Result<Checked, RunError> {
        let ids = ["w::a", "w::b", "w::c"];
        let ids = &ids[..cases.len()];
        let handlers = (10..).zip(ids);
        let handlers =
            handlers.map(|(line, id)| (id.to_string(), vec![("w.ts".into(), line, line)]));
        let case = |id: &str| Case {
            function: id.into(),
            name: "c".into(),
            ..Case::default()
        };
        let plan = Plan {
            name: "w".into(),
            tool: Some(Tool::V8),
            cases: ids.iter().map(|id| case(id)).collect(),
            handlers: Some(handlers.collect()),
            ..plan
        };
        let runs = (10..)
            .zip(ids)
            .zip(cases)
            .map(|((line, id), step)| Recorded {
                function: id.to_string(),
                case: "c".into(),
                with_mocks: false,
                step: Step {
                    snapshot: Some(Snapshot {
                        last: BTreeMap::from([("w.ts".to_string(), vec![line])]),
                        total: BTreeMap::from([("w.ts".to_string(), FileTotal::default())]),
                        ..Snapshot::default()
                    }),
                    ..step
                },
            });
        let observed = Observed {
            worker: "w".into(),
            start: Started {
                mine: ids.iter().map(|id| id.to_string()).collect(),
                step: start,
            },
            catalog: ids
                .iter()
                .map(|id| (id.to_string(), Json::Object(Obj::new())))
                .collect(),
            runs: runs.collect(),
            ..Observed::default()
        };
        futures::executor::block_on(check(&plan, &mut Replay::new(observed)))
    }

    /// The grade of a function in interface.json, and whether it has an effect for `READ`.
    fn grade(checked: &Checked, id: &str) -> (String, bool) {
        let functions = checked.interface.get("functions").and_then(Json::as_array);
        let mut functions = functions
            .expect("functions")
            .iter()
            .filter_map(Json::as_obj);
        let entry = functions.find(|entry| entry.get("id") == Some(&id.into()));
        let entry = entry.expect(id);
        let grade = entry.get("grade").and_then(Json::as_str);
        let has = dumps(&Json::Object(entry.clone())).contains(READ);
        (grade.expect("a grade").to_string(), has)
    }

    /// A loop of the worker: the call that the mock answers is an effect of no function, and the
    /// report names it. A function that makes the same call has it. One that states no effect can
    /// be the cause of the later calls.
    #[test]
    fn a_call_that_no_function_made_is_a_warning_and_no_effect() {
        let states = |id: &str, calls: &[&str]| {
            let known = Known::Source {
                worker: "w".into(),
                types: Vec::new(),
                calls: calls.iter().map(|id| Some(id.to_string())).collect(),
            };
            (id.to_string(), known)
        };
        let project = [
            states("w::a", &[]),
            states("w::b", &[READ]),
            states("w::c", &[]),
        ];
        let plan = || Plan {
            mocks: mocks(&[READ]),
            project: project.clone().into(),
            ..Plan::default()
        };
        let with = |step: Step| Step {
            used_of_run: vec![0],
            ..step
        };
        let makes_it = Step {
            calls: vec![READ.into()],
            not_own: vec![READ.into()],
            called_by: vec![Delivered {
                function_id: READ.into(),
                caller_function: Some("w::b".into()),
            }],
            ..loose(&[READ])
        };
        let steps = vec![with(loose(&[READ])), with(makes_it), loose(&[])];
        let start = || with(loose(&[READ]));
        let result = checked(plan(), start(), steps).expect("checked");
        // The text of `not_seen` names it too.
        assert_eq!(grade(&result, "w::a").0, "declared");
        assert_eq!(grade(&result, "w::b"), ("confirmed".to_string(), true));
        assert_eq!(grade(&result, "w::c").0, "declared");
        let text = "a mock of the run answered calls of `vault::read` that no function of `w` made: \
                    interface.json has no effect for them.";
        assert_eq!(result.warnings, [text]);

        let steps = vec![loose(&[]), loose(&[]), loose(&[])];
        let result = checked(plan(), start(), steps).expect("checked");
        assert_eq!(grade(&result, "w::a"), ("confirmed".to_string(), false));
        assert_eq!(result.warnings, [text]);
    }

    /// The worker did not make the call when no function ran: it can be late work of a function.
    #[test]
    fn a_call_in_doubt_counts_for_the_function_of_the_case() {
        let plan = Plan {
            mocks: mocks(&[READ, "vault::none"]),
            ..Plan::default()
        };
        let step = Step {
            used_of_run: vec![0],
            ..loose(&[READ])
        };
        let checked = checked(plan, loose(&[]), vec![loose(&[]), step]).expect("checked");
        assert!(!grade(&checked, "w::a").1);
        assert!(grade(&checked, "w::b").1);
        assert_eq!(
            checked.warnings,
            [
                "a mock of the run answered a call of `vault::read` in w::b, case `c`, and the \
                 record does not say which function made it. `w` did not make it at its start, so \
                 it counts for the function of the case.",
                "mock 2 in the `mocks` of the run, of `vault::none`, answered no call."
            ]
        );
    }

    /// A call that the mock does not match goes on: the check says that no worker has it, as with
    /// no mock.
    #[test]
    fn a_mock_that_does_not_match_hides_no_error() {
        let nobody = || Step {
            engine: vec![EngineCall {
                function_id: READ.into(),
                nobody: true,
                ..EngineCall::default()
            }],
            ..loose(&[])
        };
        let of = |mocks: Vec<Obj>| {
            let plan = Plan {
                mocks,
                ..Plan::default()
            };
            checked(plan, nobody(), vec![nobody()]).expect("checked")
        };
        let (with, without) = (of(mocks(&[READ])), of(Vec::new()));
        assert_eq!(grade(&with, "w::a"), grade(&without, "w::a"));
        assert_eq!(grade(&with, "w::a").0, "declared");
        let text = "no worker of the run has it";
        assert!(
            with.warnings.iter().any(|w| w.contains(text)),
            "{:?}",
            with.warnings
        );
        assert_eq!(with.warnings.len(), without.warnings.len() + 1);
    }

    #[test]
    fn a_mock_of_the_worker_itself_is_refused() {
        let of = |mock: Value| {
            let plan = Plan {
                mocks: serde_json::from_value(json!([mock])).expect("mocks"),
                ..Plan::default()
            };
            checked(plan, loose(&[]), vec![loose(&[])])
        };
        let error = of(json!({ "type": "function", "function": "w::a" })).expect_err("its own");
        assert_eq!(
            error.to_string(),
            "the `mocks` of the run: `w::a` is a function of `w`, the worker under test. A mock of a \
             run answers for another worker."
        );
        // On the engine of a peer it is a function of the peer.
        let of_peer = json!({ "type": "function", "function": "w::a", "host": "p", "port": 1 });
        of(of_peer).expect("a mock of the peer");
    }
}
