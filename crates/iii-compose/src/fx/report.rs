// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! What the check shows its caller: a row per worker while it runs, then the
//! report of the demo (`print_list`, `print_grades`, `print_check`).

use std::sync::{Arc, Mutex, PoisonError};

use iii_fx_scan::START;

use super::json::{Json, Obj, py_str};
use super::list::{Checked, Fault, errors_of, numbers_of};
use super::places::given_by;
use super::refusals::Reasons;
use super::run::spans;
use crate::operation::Operation;

/// The report of a check whose caller reads it from `stdout`, apart from the progress.
#[derive(Clone, Default)]
pub struct ReportText(Arc<Mutex<String>>);

impl ReportText {
    fn add(&self, lines: &[String]) {
        let mut text = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        for line in lines {
            text.push_str(line);
            text.push('\n');
        }
    }

    pub fn take(&self) -> String {
        std::mem::take(&mut *self.0.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

/// The progress of one check: the events and the lines of its operation. With
/// no operation (a test), it shows nothing.
#[derive(Clone, Default)]
pub struct Progress {
    operation: Option<Arc<Operation>>,
    /// Where the report goes. None: to the operation, with the progress.
    report: Option<ReportText>,
}

impl Progress {
    pub fn new(operation: Arc<Operation>, report: Option<ReportText>) -> Self {
        Progress {
            operation: Some(operation),
            report,
        }
    }

    /// A line of the whole check.
    pub async fn phase(&self, text: impl Into<String>) {
        if let Some(operation) = &self.operation {
            operation.emit(None, "fx", text).await;
        }
    }

    /// The row of a worker: what it does now.
    pub async fn working(&self, worker: &str, detail: impl Into<String>) {
        self.row(worker, "working", detail).await;
    }

    /// The row of a worker: done, and how.
    pub async fn done(&self, worker: &str, detail: impl Into<String>) {
        self.row(worker, "built", detail).await;
    }

    pub async fn failed(&self, worker: &str, detail: impl Into<String>) {
        self.row(worker, "failed", detail).await;
    }

    async fn row(&self, worker: &str, phase: &str, detail: impl Into<String>) {
        if let Some(operation) = &self.operation {
            operation.emit(Some(worker), phase, detail).await;
        }
    }

    /// The report, under the label of `worker`: each line reaches the caller,
    /// as the output of a worker may not.
    pub fn lines(&self, worker: &str, lines: &[String]) {
        if let Some(report) = &self.report {
            report.add(lines);
        } else if let Some(operation) = &self.operation {
            operation.output_whole(worker, lines);
        }
    }
}

/// The report of the demo: the list, the grades, and the check. A function
/// with an ERROR has the grade of its `interface.json`: `unknown`.
pub fn report(checked: &Checked) -> Vec<String> {
    let mut lines = list_lines(&checked.list);
    lines.push(String::new());
    lines.extend(grade_lines(
        &checked.list,
        &checked.errors,
        &checked.reasons,
    ));
    lines.push(String::new());
    lines.extend(check_lines(&checked.error_texts(), &checked.warnings));
    lines
}

fn text(effect: &Obj, key: &str) -> String {
    effect.get(key).map_or_else(|| "None".into(), py_str)
}

fn truthy(effect: &Obj, key: &str) -> bool {
    effect.get(key).is_some_and(Json::truthy)
}

fn functions(list: &Obj) -> impl Iterator<Item = (&String, &Obj)> {
    list.get("functions")
        .and_then(Json::as_obj)
        .into_iter()
        .flatten()
        .filter_map(|(id, data)| data.as_obj().map(|data| (id, data)))
}

fn effects(data: &Obj) -> impl Iterator<Item = &Obj> {
    data.get("effects")
        .and_then(Json::as_array)
        .unwrap_or_default()
        .iter()
        .filter_map(Json::as_obj)
}

/// The lines of `not_reached`: the ones that no case ran, and the ones that a case ran and that do
/// not count for the function. Its reasons say why.
fn not_reached(data: &Obj) -> Vec<(&'static str, String)> {
    let of = |key: &str| data.get(key).and_then(Json::as_obj);
    let mut out = Vec::new();
    for (file, all) in of("not_reached").into_iter().flatten() {
        let all = numbers_of(&py_str(all));
        let not_counted = of("not_counted").and_then(|files| files.get(file));
        let not_counted = not_counted.map(|text| numbers_of(&py_str(text)));
        let not_counted = not_counted.unwrap_or_default();
        for (what, lines) in [
            ("no case ran", &all - &not_counted),
            ("ran in a case, and does not count", not_counted),
        ] {
            if !lines.is_empty() {
                out.push((what, format!("{file}:{}", spans(&lines))));
            }
        }
    }
    out
}

/// One effect in one line: `write table orders on pg.orders.internal`.
pub fn effect_text(effect: &Obj) -> String {
    let kind = text(effect, "kind");
    let by = given_by(effect).map(|(what, key)| format!("({what} {})", py_str(key)));
    // A place, and the key that gives it. A key can have no place in the check.
    let with_key = |place: &str| match &by {
        Some(by) if place == "None" => by.clone(),
        Some(by) => format!("{place} {by}"),
        None => place.to_string(),
    };
    let host = with_key(&text(effect, "host"));
    let function = text(effect, "function");
    match kind.as_str() {
        "unknown" if function == "an id not known" => "a call with an id not known".into(),
        "unknown" => format!("call {function}: no source, not known"),
        "connection" => {
            let what = if truthy(effect, "method") {
                text(effect, "method")
            } else {
                text(effect, "protocol")
            };
            format!("{what} {}:{}", text(effect, "host"), text(effect, "port"))
        }
        "call" => format!("call {function}"),
        "get" | "post" => format!("{} {host}", kind.to_uppercase()),
        "connect" if !truthy(effect, "host") => format!("connect {host}"),
        "connect" => format!(
            "connect {}",
            with_key(&format!(
                "{}:{}",
                text(effect, "host"),
                text(effect, "port")
            ))
        ),
        _ => {
            let place = if effect.contains_key("table") {
                format!("table {} on {host}", text(effect, "table"))
            } else if effect.contains_key("folder") {
                format!("folder {}", with_key(&text(effect, "folder")))
            } else if effect.contains_key("file") {
                format!("file {}", with_key(&text(effect, "file")))
            } else {
                format!("memory {}", text(effect, "memory"))
            };
            format!("{kind} {place}")
        }
    }
}

/// `print_list` of the demo.
pub fn list_lines(list: &Obj) -> Vec<String> {
    let worker = list.get("worker").map(py_str).unwrap_or_default();
    let mut out = vec![format!(
        "== the list of `{worker}`: what each function does"
    )];
    if !functions(list).any(|(_, data)| effects(data).next().is_some()) {
        out.push("   (nothing)".into());
    }
    for (function_id, data) in functions(list) {
        let not_reached = not_reached(data);
        if effects(data).next().is_none() && not_reached.is_empty() {
            continue;
        }
        out.push(function_id.clone());
        for effect in effects(data) {
            let kind = text(effect, "kind");
            if effect.contains_key("by") {
                let what = if effect.get("function") == effect.get("by") && kind == "unknown" {
                    "not known: no source".to_string()
                } else {
                    effect_text(effect)
                };
                out.push(format!("   {:<8}   by {}: {what}", "", text(effect, "by")));
                continue;
            }
            if effect.contains_key("observing") {
                let what = if kind == "unknown" {
                    format!("not known: {} has no source", text(effect, "function"))
                } else {
                    let text = effect_text(effect);
                    text.strip_prefix("read ").unwrap_or(&text).to_string()
                };
                out.push(format!("   {:<8}   it reads: {what}", ""));
                continue;
            }
            if kind == "observe" {
                let private = if truthy(effect, "private") {
                    " (private)"
                } else {
                    ""
                };
                let source = format!("observe {}{private}", text(effect, "function"));
                out.push(format!(
                    "   {:<8} {source:<40} {}",
                    text(effect, "evidence"),
                    text(effect, "at")
                ));
                let args = if truthy(effect, "args") {
                    format!(", {}", text(effect, "args"))
                } else {
                    String::new()
                };
                out.push(format!(
                    "   {:<8}   the target: {}{args}",
                    "",
                    text(effect, "target")
                ));
                continue;
            }
            let evidence = if effect.contains_key("error") {
                "ERROR".to_string()
            } else {
                text(effect, "evidence")
            };
            let at = if truthy(effect, "type") {
                text(effect, "type")
            } else if truthy(effect, "at") {
                text(effect, "at")
            } else if kind == "call" {
                "the engine saw it".into()
            } else {
                "no type".into()
            };
            out.push(format!("   {evidence:<8} {:<40} {at}", effect_text(effect)));
            for folder in effect
                .get("made")
                .and_then(Json::as_array)
                .into_iter()
                .flatten()
            {
                out.push(format!(
                    "   {:<8}   made on the way: {}",
                    "",
                    py_str(folder)
                ));
            }
            if truthy(effect, "observer") {
                out.push(format!(
                    "   {:<8}   the observer: {}",
                    "",
                    text(effect, "observer")
                ));
            }
        }
        for (what, lines) in not_reached {
            out.push(format!("   {:<8} {what}: {lines}", ""));
        }
    }
    out
}

/// `print_grades` of the demo, with the ERRORs of each function, and with the `reasons` that a
/// warning on other code of the worker gives.
pub fn grade_lines(list: &Obj, errors: &[Fault], reasons: &Reasons) -> Vec<String> {
    let worker = list.get("worker").map(py_str).unwrap_or_default();
    let mut out = vec![
        format!("== the grade of each function of `{worker}`"),
        "   confirmed: the cases ran each line of the function. declared: a line did not run, \
         or the check did not see what the function does to a table."
            .into(),
    ];
    for (function_id, data) in functions(list) {
        if function_id == START {
            continue;
        }
        let grade = text(data, "grade");
        let faults = errors_of(errors, function_id).len();
        if faults > 0 && grade != "unknown" {
            let count = if faults == 1 {
                "an ERROR".to_string()
            } else {
                format!("{faults} ERRORs")
            };
            out.push(format!(
                "   {:<10} {function_id:<24} {count} in the check below: interface.json says unknown",
                "unknown"
            ));
            continue;
        }
        if grade == "unknown" {
            out.push(format!(
                "   {:<10} {function_id:<24} no source: the test reads no type",
                "unknown"
            ));
            continue;
        }
        let mut notes: Vec<String> = data
            .get("laws")
            .and_then(Json::as_array)
            .unwrap_or_default()
            .iter()
            .map(|law| {
                let law = py_str(law);
                let tests = data.get("law_tests").and_then(Json::as_obj);
                match tests.and_then(|tests| tests.get(law.as_str())?.as_str()) {
                    Some("tested") => format!("{law}: tested"),
                    Some(why) => format!("states {law}: {why}"),
                    None => format!("states {law}: not tested"),
                }
            })
            .collect();
        let throws = data.get("throws").and_then(Json::as_array);
        let throws = throws.unwrap_or_default().iter().filter_map(Json::as_obj);
        let not_seen = throws.filter(|one| text(one, "evidence") != "seen");
        let not_seen: Vec<_> = not_seen.map(|one| text(one, "code").to_string()).collect();
        if !not_seen.is_empty() {
            notes.push(format!("no case ends with {}", not_seen.join(", ")));
        }
        notes.extend(
            not_reached(data)
                .into_iter()
                .map(|(what, lines)| format!("{what} {lines}")),
        );
        let with_faults = data.get("with_faults").and_then(Json::as_array);
        for one in with_faults
            .unwrap_or_default()
            .iter()
            .filter_map(Json::as_obj)
        {
            notes.push(format!(
                "only with a fault that the check made (case {}): {}:{}",
                text(one, "case"),
                text(one, "file"),
                text(one, "lines")
            ));
        }
        if grade == "declared" && !data.contains_key("cases") {
            notes.push("no case calls it".into());
        }
        let blind = data.get("not_seen").and_then(Json::as_array);
        notes.extend(blind.unwrap_or_default().iter().map(py_str));
        let reasons = reasons.get(function_id.as_str());
        let reasons = reasons.into_iter().flatten();
        notes.extend(reasons.map(|why| format!("at most declared: {why}")));
        let line = format!("   {grade:<10} {function_id:<24} {}", notes.join(" · "));
        out.push(line.trim_end().to_string());
    }
    out
}

/// `print_check` of the demo.
pub fn check_lines(errors: &[String], warnings: &[String]) -> Vec<String> {
    let mut out = vec!["== check: what the test saw has a type on a line that ran".to_string()];
    out.extend(errors.iter().map(|error| format!("   ERROR    {error}")));
    out.extend(
        warnings
            .iter()
            .map(|warning| format!("   warning  {warning}")),
    );
    if errors.is_empty() && warnings.is_empty() {
        out.push("   each one has a type. A call gives what the called function does.".into());
    }
    out.push(format!(
        "   {} error(s), {} warning(s)",
        errors.len(),
        warnings.len()
    ));
    out
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_report_with_a_place_of_its_own_is_plain_text() {
        let text = super::ReportText::default();
        let progress = super::Progress {
            operation: None,
            report: Some(text.clone()),
        };
        progress.lines("orders", &["a".into(), String::new()]);
        progress.lines("orders", &["b".into()]);
        assert_eq!(text.take(), "a\n\nb\n");
        assert_eq!(text.take(), "");
    }

    use super::super::testing::obj;
    use super::*;

    #[test]
    fn an_effect_in_one_line_as_the_demo() {
        let cases = [
            (
                r#"{"kind": "write", "table": "orders", "host": "pg", "config": "db.url"}"#,
                "write table orders on pg (config db.url)",
            ),
            (
                r#"{"kind": "write", "file": "/data/a.log"}"#,
                "write file /data/a.log",
            ),
            // The key of each entry of a map: no one place.
            (
                r#"{"kind": "read", "file": null, "config": "buckets.*.key"}"#,
                "read file (config buckets.*.key)",
            ),
            (
                r#"{"kind": "connect", "config": "dbs.*.url"}"#,
                "connect (config dbs.*.url)",
            ),
            (
                r#"{"kind": "write", "table": "orders", "config": "dbs.*.url"}"#,
                "write table orders on (config dbs.*.url)",
            ),
            (
                r#"{"kind": "read", "memory": "stock"}"#,
                "read memory stock",
            ),
            (
                r#"{"kind": "post", "host": "carrier.mock", "env": "CARRIER_URL"}"#,
                "POST carrier.mock (env CARRIER_URL)",
            ),
            (
                r#"{"kind": "connection", "protocol": "tcp", "host": "a", "port": 6379}"#,
                "tcp a:6379",
            ),
            (
                r#"{"kind": "call", "function": "audit::log"}"#,
                "call audit::log",
            ),
            (
                r#"{"kind": "unknown", "function": "an id not known"}"#,
                "a call with an id not known",
            ),
            (
                r#"{"kind": "unknown", "function": "x::y"}"#,
                "call x::y: no source, not known",
            ),
        ];
        for (effect, want) in cases {
            assert_eq!(effect_text(&obj(effect)), want, "{effect}");
        }
    }

    #[test]
    fn the_report_has_the_list_the_grades_and_the_check() {
        let list = obj(r#"{"worker": "stock", "functions": {
                "start": {"effects": []},
                "stock::reserve": {"grade": "declared", "laws": ["idempotent"], "cases": 2,
                    "effects": [
                        {"kind": "call", "function": "audit::log", "evidence": "ran", "type": null, "at": "main.go:52"},
                        {"kind": "write", "memory": "stock", "evidence": "ran", "type": "Stock", "error": "x"}
                    ],
                    "not_reached": {"main.go": "50,53-54"}},
                "stock::count": {"grade": "declared", "laws": [], "effects": []},
                "stock::list": {"grade": "declared", "laws": [], "cases": 1, "effects": [],
                    "not_reached": {"main.go": "60-62,70"}, "not_counted": {"main.go": "61-62"},
                    "not_seen": ["its table t is on pg:5432: x"]},
                "stock::add": {"grade": "declared", "laws": [], "cases": 1, "effects": []},
                "stock::other": {"grade": "unknown", "laws": [], "effects": []}
            }}"#);
        let errors = [Fault {
            text: "e1".into(),
            functions: Some(vec!["stock::count".into()]),
        }];
        let why = |id: &str| (id.to_string(), vec!["one".to_string(), "two".into()]);
        let lines = report(&Checked {
            list,
            errors: errors.into(),
            reasons: ["stock::count", "stock::add", "stock::other"]
                .map(why)
                .into(),
            ..Checked::default()
        });
        let want = [
            "== the list of `stock`: what each function does",
            "stock::reserve",
            "   ran      call audit::log                          main.go:52",
            "   ERROR    write memory stock                       Stock",
            "            no case ran: main.go:50,53-54",
            "stock::list",
            "            no case ran: main.go:60,70",
            "            ran in a case, and does not count: main.go:61-62",
            "",
            "== the grade of each function of `stock`",
            "   confirmed: the cases ran each line of the function. declared: a line did not run, or the check did not see what the function does to a table.",
            "   declared   stock::reserve           states idempotent: not tested · no case ran main.go:50,53-54",
            "   unknown    stock::count             an ERROR in the check below: interface.json says unknown",
            "   declared   stock::list              no case ran main.go:60,70 · ran in a case, and does not count main.go:61-62 · its table t is on pg:5432: x",
            "   declared   stock::add               at most declared: one · at most declared: two",
            "   unknown    stock::other             no source: the test reads no type",
            "",
            "== check: what the test saw has a type on a line that ran",
            "   ERROR    e1",
            "   1 error(s), 0 warning(s)",
        ];
        assert_eq!(lines, want);
    }

    #[test]
    fn a_check_with_nothing_found_says_so() {
        assert_eq!(
            check_lines(&[], &[]),
            [
                "== check: what the test saw has a type on a line that ran",
                "   each one has a type. A call gives what the called function does.",
                "   0 error(s), 0 warning(s)",
            ]
        );
    }
}
