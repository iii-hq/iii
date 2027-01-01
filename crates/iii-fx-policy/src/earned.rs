//! How a function earns its grade, for a worker in any language.
//!
//! A tool that looked at a function (a compiler, a test run, a proof) says what
//! it did in `earned_by`. It does not say a grade: [`EarnedBy::supports`] gives
//! the grade from what the tool did, the same for each language. So a language
//! is supported when its tool can fill in this record.
//!
//! The record is the word of the tool that wrote it. Whether a user believes the
//! tool of this worker is the matter of the ceiling, which caps the grade after.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::EarnedGrade;

/// What a tool did to know the effects of a function.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Method {
    /// Nothing: the author wrote the effects down.
    Stated,
    /// It read the code, and did not run it or follow each path.
    Read,
    /// It ran the function, and compared what it did with its effects.
    Tested,
    /// A compiler took the effects from each path of the code, run or not.
    Compiled,
    /// A checker accepted a proof about the code.
    Proved,
    /// A method that this version does not know: it counts as `stated`.
    #[serde(other)]
    Other,
}

/// The lines of a function, and how many of them a test ran.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Lines {
    pub all: u64,
    pub ran: u64,
}

/// The cases of a test. A case that fails on purpose, and says so, passes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cases {
    pub all: u64,
    pub passed: u64,
}

/// The calls in a function of code that is not of the worker and that can act outside of it, as of a
/// library, and how many of them ran. A line can hold a call that a condition on the line skips.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Calls {
    pub all: u64,
    pub ran: u64,
}

/// What a tool did for one function. A key that this version does not know is
/// left out, so that a newer tool can say more to an older engine.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EarnedBy {
    /// The tool and its version, as `rattle 0.3.1`.
    pub tool: String,
    pub method: Method,
    /// The language of the function, as `blood`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
    /// Each thing that can hide an effect from the tool, in words: a call into C,
    /// a line that did not run, a name that is only known at run time.
    ///
    /// No default: a tool that does not look for gaps can not say that it has none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gaps: Option<Vec<String>>,
    /// Whether two calls at one moment with the same input can have two answers, because it
    /// reads the clock or takes something random. `None`: the tool does not say.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub varies: Option<bool>,
    /// What it takes as true with no check: an axiom, a contract of a C function.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub assumes: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cases: Option<Cases>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lines: Option<Lines>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub calls: Option<Calls>,
    /// How each law of the function is known. A law that is not here is stated.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub laws: BTreeMap<String, Method>,
}

impl EarnedBy {
    /// The highest grade that this supports, and what it needs for the next one
    /// (`None` at the top).
    pub fn supports(&self) -> (EarnedGrade, Option<String>) {
        use EarnedGrade::{Confirmed, Declared, SelfDeclared};
        match self.method {
            Method::Stated | Method::Other => {
                return (
                    SelfDeclared,
                    Some("no tool looked at the code of the function".into()),
                );
            }
            Method::Read => {
                return (
                    Declared,
                    Some("a test of each line, or a compiler that follows each path".into()),
                );
            }
            Method::Tested | Method::Compiled | Method::Proved => (),
        }
        let Some(gaps) = &self.gaps else {
            return (
                Declared,
                Some(format!("{} does not say if it has gaps", self.tool)),
            );
        };
        if let Some(gap) = gaps.first() {
            let more = gaps.len() - 1;
            let more = if more > 0 {
                format!(" (and {more} more)")
            } else {
                String::new()
            };
            return (Declared, Some(format!("{gap}{more}")));
        }
        if self.method == Method::Tested {
            let Some(cases) = self.cases.filter(|cases| cases.all > 0) else {
                return (Declared, Some("no case called the function".into()));
            };
            // One case that passes says nothing about the ones that do not.
            if cases.passed < cases.all {
                let failed = cases.all - cases.passed;
                return (
                    Declared,
                    Some(format!("{failed} of {} cases failed", cases.all)),
                );
            }
            match self.lines {
                Some(lines) if lines.all > 0 && lines.ran >= lines.all => (),
                Some(lines) if lines.all > 0 => {
                    return (
                        Declared,
                        Some(format!(
                            "the cases ran {} of {} lines",
                            lines.ran, lines.all
                        )),
                    );
                }
                _ => {
                    return (
                        Declared,
                        Some("the test does not know which lines ran".into()),
                    );
                }
            }
            // Each line ran, and a call on one of them can still be one that no case made.
            match self.calls {
                Some(calls) if calls.ran >= calls.all => (),
                Some(calls) => {
                    return (
                        Declared,
                        Some(format!(
                            "the cases ran {} of {} calls of other code",
                            calls.ran, calls.all
                        )),
                    );
                }
                None => {
                    return (
                        Declared,
                        Some("the test does not know which calls of other code ran".into()),
                    );
                }
            }
        }
        (Confirmed, None)
    }
}

/// The grade of a function from its registration. `listed`: its effects are
/// there, also when there are none. `stated`: the grade that the registration
/// has, which only lowers.
pub fn earned_grade(
    listed: bool,
    stated: Option<EarnedGrade>,
    earned_by: Option<&EarnedBy>,
) -> EarnedGrade {
    if !listed {
        return EarnedGrade::Unknown;
    }
    let supported = earned_by.map_or(EarnedGrade::SelfDeclared, |by| by.supports().0);
    stated.map_or(supported, |stated| stated.min(supported))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    /// The cases that each SDK and each tool can replay.
    #[test]
    fn the_shared_cases() {
        let text = include_str!("../../../sdk/fixtures/fx/earned-by-cases.json");
        let file: Value = serde_json::from_str(text).unwrap();
        let cases = file["cases"].as_array().unwrap();
        assert!(cases.len() > 15);
        for case in cases {
            let name = case["name"].as_str().unwrap();
            let stated = case
                .get("grade")
                .map(|grade| serde_json::from_value(grade.clone()).unwrap());
            let by: Option<EarnedBy> = case
                .get("earned_by")
                .map(|by| serde_json::from_value(by.clone()).unwrap());
            let listed = !case["list"].is_null();
            let grade = earned_grade(listed, stated, by.as_ref());
            assert_eq!(json!(grade), case["expect"], "{name}");
            if let Some(needs) = case.get("needs") {
                assert_eq!(json!(by.unwrap().supports().1), *needs, "{name}");
            }
        }
        for case in file["invalid"].as_array().unwrap() {
            let by = serde_json::from_value::<EarnedBy>(case["earned_by"].clone());
            assert!(by.is_err(), "{}", case["name"]);
        }
    }
}
