// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The calls that did not run: a line can run with a call on it that did not. LLVM and V8 give a
//! count to a part of a line; Go and coverage.py do not.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ops::Range;
use std::path::Path;
use std::sync::Arc;

use anyhow::Result;
use iii_fx_scan::{CallPlace, Calls, Own, Place, calls};

use crate::snapshot::{NotCalled, NotRun};

/// `(line, column, count, has count, region entry, gap)`.
pub(crate) type Segment = (u32, u64, u64, bool, bool, bool);

/// What V8 did not run of a line that ran in part: `(line, first column, end)`, from 1, in UTF-16
/// units.
pub(crate) type Off = (u32, u32, u32);

/// The calls of the files of a worker. Each file is read once.
#[derive(Debug, Default)]
pub(crate) struct Asked {
    /// The names of the worker, after the first snapshot.
    pub(crate) own: Option<Own>,
    files: BTreeMap<String, File>,
}

#[derive(Debug, Default)]
struct File {
    calls: Calls,
    lines: Vec<Arc<str>>,
}

impl Asked {
    fn of(&mut self, file: &str, code: impl FnOnce() -> Option<Vec<u8>>) -> Result<&File> {
        if !self.files.contains_key(file) {
            let code = code().unwrap_or_default();
            // Node removes a byte order mark too.
            let code = code.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&code);
            let own = self.own.get_or_insert_default();
            let read = File {
                calls: calls(Path::new(file), code, own)?,
                lines: code
                    .split(|byte| *byte == b'\n')
                    .map(|line| String::from_utf8_lossy(line).into())
                    .collect(),
            };
            self.files.insert(file.to_string(), read);
        }
        Ok(&self.files[file])
    }

    /// What the segments of a Rust file (`sorted`) say of its calls.
    pub(crate) fn rust(
        &mut self,
        file: &str,
        sorted: &[Segment],
        code: impl FnOnce() -> Option<Vec<u8>>,
    ) -> Result<Said> {
        let read = self.of(file, code)?;
        let counts = Counts(sorted);
        let mut said = Said::default();
        for call in &read.calls.calls {
            if let Some(ran) = counts.ran(call) {
                said.calls.push((read.not_called(call), ran));
            }
        }
        // rustc gives a `?` the count of its error, so a line with only a `?` has the count 0 when
        // there was no error.
        let mut lines: BTreeMap<u32, Vec<Place>> = BTreeMap::new();
        for segment in sorted.iter().filter(|segment| is_counted(segment)) {
            lines.entry(segment.0).or_default().push(place(segment));
        }
        for question in &read.calls.questions {
            let count = counts.at(question.call).filter(|&count| count > 0);
            if let Some(count) = count
                && lines
                    .get(&question.at.0)
                    .is_some_and(|parts| *parts == [question.at])
            {
                said.lines.push((question.at.0, count));
            }
        }
        Ok(said)
    }

    /// The calls of a JavaScript or TypeScript file that did not run, sorted. `not_run`: the lines
    /// that did not run.
    pub(crate) fn js(
        &mut self,
        file: &str,
        not_run: &[(u32, String)],
        off: &[Off],
        code: impl FnOnce() -> Option<Vec<u8>>,
    ) -> Result<Vec<NotCalled>> {
        let read = self.of(file, code)?;
        let not_run: HashSet<u32> = not_run.iter().map(|(line, _)| *line).collect();
        let mut parts: HashMap<u32, Vec<(u32, u32)>> = HashMap::new();
        for &(line, from, end) in off {
            parts.entry(line).or_default().push((from, end));
        }
        for parts in parts.values_mut() {
            parts.sort_unstable();
            // Each part has the last end until it.
            for n in 1..parts.len() {
                parts[n].1 = parts[n].1.max(parts[n - 1].1);
            }
        }
        let mut calls: Vec<&CallPlace> = read.calls.calls.iter().collect();
        calls.sort_by_key(|call| call.at);
        // V8 counts in UTF-16. A line of a bundle has thousands of calls: it is read once.
        let (mut line, mut byte, mut unit) = (0, 0, 1);
        calls.retain(|call| {
            if not_run.contains(&call.at.0) {
                return true;
            }
            let Some(parts) = parts.get(&call.at.0) else {
                return false;
            };
            if line != call.at.0 {
                (line, byte, unit) = (call.at.0, 0, 1);
            }
            let text = read.lines.get(line as usize - 1).map_or("", |line| line);
            let to = call.at.1 as usize - 1;
            let between = text.get(byte..to).unwrap_or_default();
            unit += between.encode_utf16().count() as u32;
            byte = to;
            let next = parts.partition_point(|(from, _)| *from <= unit);
            next > 0 && unit < parts[next - 1].1
        });
        Ok(calls
            .into_iter()
            .map(|call| read.not_called(call))
            .collect())
    }
}

impl File {
    fn not_called(&self, call: &CallPlace) -> NotCalled {
        let (line, column) = call.at;
        let code = self.lines.get(line as usize - 1).cloned();
        NotCalled {
            line,
            column,
            name: call.name.clone(),
            code: code.unwrap_or_default(),
        }
    }
}

/// Adds the calls of a later part of one step to the ones of the parts before it (`known`): a call did
/// not run in the step when it ran in none of the parts that ran its line. `had` and `has`: whether the
/// parts before, and the later one, ran a line.
pub(crate) fn add_part(
    known: &mut NotRun,
    had: impl Fn(&str, u32) -> bool,
    later: NotRun,
    has: impl Fn(&str, u32) -> bool,
) {
    let at = |call: &NotCalled| (call.line, call.column);
    let left = |calls: &NotRun, other: &NotRun, ran: &dyn Fn(&str, u32) -> bool| {
        let mut out = calls.clone();
        for (file, calls) in &mut out {
            let other = other.get(file).map_or(&[][..], Vec::as_slice);
            let is_in = |call: &NotCalled| other.binary_search_by_key(&at(call), at).is_ok();
            calls.retain(|call| is_in(call) || !ran(file, call.line));
        }
        out
    };
    let mut all = left(known, &later, &has);
    for (file, calls) in left(&later, known, &had) {
        let into = all.entry(file).or_default();
        into.extend(calls);
        into.sort_by_key(at);
        into.dedup_by_key(|call| at(call));
    }
    *known = all;
}

/// What the counts of a Rust file say of its calls.
#[derive(Debug, Default)]
pub(crate) struct Said {
    /// Each call that the coverage knows, and whether it ran.
    pub(crate) calls: Vec<(NotCalled, bool)>,
    /// The lines with only a `?`, each with the count of its call.
    pub(crate) lines: Vec<(u32, u64)>,
}

/// The segments of a file, in their order.
struct Counts<'a>(&'a [Segment]);

impl Counts<'_> {
    fn at(&self, at: Place) -> Option<u64> {
        let next = self.0.partition_point(|segment| place(segment) <= at);
        let segment = self.0.get(next.checked_sub(1)?)?;
        is_counted(segment).then_some(segment.2)
    }

    /// The counts of the parts on `code`.
    fn on(&self, code: &Range<Place>) -> impl Iterator<Item = u64> {
        let next = self
            .0
            .partition_point(|segment| place(segment) <= code.start);
        let parts = self.0[next.saturating_sub(1)..].iter();
        let parts = parts.take_while(move |segment| place(segment) < code.end);
        parts
            .filter(|segment| is_counted(segment))
            .map(|segment| segment.2)
    }

    /// Whether the call ran; `None` when the coverage does not say it and there is no doubt.
    fn ran(&self, call: &CallPlace) -> Option<bool> {
        if let Some(count) = self.at(call.at) {
            return Some(count > 0);
        }
        let open = call.open.as_ref()?;
        // A statement with no count: see `iii_fx_scan::no_count`.
        self.on(&open.statement).next()?;
        let with = open.with.iter().filter(|part| part.start < part.end);
        Some(with.flat_map(|part| self.on(part)).any(|count| count > 0))
    }
}

fn is_counted(segment: &Segment) -> bool {
    segment.3 && !segment.5
}

pub(crate) fn place(segment: &Segment) -> Place {
    (segment.0, u32::try_from(segment.1).unwrap_or(u32::MAX))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The segments of `code`, with each part that has a count as `«count:text»`, and the code.
    fn counted(code: &str) -> (Vec<Segment>, String) {
        let (mut segments, mut text) = (Vec::new(), String::new());
        let here = |text: &str| {
            let line = text.matches('\n').count() as u32 + 1;
            (
                line,
                (text.len() - text.rfind('\n').map_or(0, |n| n + 1)) as u64 + 1,
            )
        };
        for (n, part) in code.split(['«', '»']).enumerate() {
            let (line, column) = here(&text);
            if n % 2 == 0 {
                if n > 0 {
                    segments.push((line, column, 0, false, false, false));
                }
                text.push_str(part);
            } else {
                let (count, part) = part.split_once(':').expect("a count");
                segments.push((line, column, count.parse().unwrap(), true, true, false));
                text.push_str(part);
            }
        }
        (segments, text)
    }

    /// The names of the calls that did not run, and the lines with only a `?` whose call ran.
    fn said(code: &str) -> (Vec<String>, Vec<u32>) {
        let (segments, text) = counted(code);
        let own = iii_fx_scan::own_names([(Path::new("a.rs"), text.as_bytes())]).unwrap();
        let mut asked = Asked {
            own: Some(own),
            ..Asked::default()
        };
        let code = || Some(text.into_bytes());
        let said = asked.rust("a.rs", &segments, code).unwrap();
        let calls = said.calls.into_iter().filter(|(_, ran)| !ran);
        let calls = calls.map(|(call, _)| call.name).collect();
        (
            calls,
            said.lines.into_iter().map(|(line, _)| line).collect(),
        )
    }

    #[test]
    fn a_call_did_not_run_when_its_name_has_the_count_0() {
        for (code, expected) in [
            // rustc 1.97: the name has a count. The closure has none.
            (
                "fn f() { Ok(«1:open»(«1:p»)«1:?».«0:with»(|t| 3)) }",
                &[".with"][..],
            ),
            ("fn f() { Ok(«1:open»(«1:p»)«0:?».«1:with»(|t| 3)) }", &[]),
            (
                "fn f() { «1:save»(«1:p»).«1:map_err»(|e| «0:discard»(«0:e»)); }",
                &["discard"],
            ),
            // Only calls that make a value: a second one takes the list away.
            (
                "fn f() { «1:save»(«1:p»).«1:map_err»(|e| «0:format!»(\"{e}\"))«0:?»; }",
                &[],
            ),
            (
                "fn f() { «1:save»(«1:p»).«1:map_err»(|e| «0:format!»(\"{}\", «0:discard(e)»)); }",
                &["discard"],
            ),
            (
                "fn f() { «1:m».«1:lock»().«1:unwrap_or_else»(|p| «0:p».«0:into_inner»()); }",
                &[],
            ),
            (
                "fn f() { «1:q» && «0:save(p)»; «1:r» || «1:save(p)»; }",
                &["save"],
            ),
            // rustc 1.100: no count for the name of a method with a closure.
            (
                "fn f() { let n = «1:open(p)»«1:?».with(|t| 3); «0:n»«1:}»",
                &[".with"],
            ),
            (
                "fn f() { let n = «1:open(p)»«0:?».with(|t| 3); «1:n»«1:}»",
                &[],
            ),
            ("fn f() { «1:open(p)»«0:?».with(|t| «2:t»); «1:}»", &[]),
            (
                "fn f() { let n = «1:v.iter()».map(|t| 3).min(); «1:n» }",
                &[],
            ),
            // The coverage cannot say it: only a `}` ran after it, which each way out does.
            ("fn f() { «1:open(p)»«0:?».with(|t| 3) «1:}»", &[".with"]),
            // Not in the build.
            ("fn f() { #[cfg(windows)] { p?.with(|t| 3) } «1:n» }", &[]),
        ] {
            assert_eq!(said(code).0, expected, "{code}");
        }
    }

    /// Each form has one call of `with` that runs only with `run`: `off` and `on` are the counts
    /// of rustc for the two runs. rustc 1.100.1 gives no count to the name `with`.
    #[test]
    fn a_call_in_a_block_with_other_code_on_its_line() {
        let code = include_str!("../tests/fixtures/llvm-calls/one_line.rs");
        let counts = include_str!("../tests/fixtures/llvm-calls/one_line.json");
        let counts: BTreeMap<String, Vec<Segment>> = serde_json::from_str(counts).unwrap();
        let (mut form, mut forms) = ("", Vec::new());
        for (n, line) in (1..).zip(code.lines()) {
            if let Some(name) = line.strip_prefix("pub fn ") {
                form = name.split('(').next().unwrap();
            } else if line.contains(".with") {
                forms.push((n, form));
            }
        }
        assert_eq!(forms.len(), 18);
        for (run, segments) in counts {
            let code = || Some(code.as_bytes().to_vec());
            let said = Asked::default().rust("one_line.rs", &segments, code);
            let calls = said.unwrap().calls.into_iter();
            let not_run: Vec<u32> = calls
                .filter(|(call, ran)| !ran && call.name.starts_with(".with"))
                .map(|(call, _)| call.line)
                .collect();
            let wrong = |ran: bool| {
                let lines = forms.iter().filter(|(n, _)| not_run.contains(n) == ran);
                lines.map(|(_, form)| *form).collect::<Vec<_>>()
            };
            let ran = run.ends_with(" on");
            assert_eq!(wrong(ran), [""; 0], "{run}");
            assert_eq!(not_run.len(), if ran { 0 } else { forms.len() }, "{run}");
        }
    }

    #[test]
    fn a_line_with_only_a_question_mark_has_the_count_of_its_call() {
        // `bad` failed: `two` did not run.
        let code = |bad: u8, two: u8| {
            format!(
                "fn f() {{\n«{two}:two»(\n«1:bad»()«{bad}:?»,\n«{two}:2»,\n)«0:?»;\n«1:open»(p)\n  \
                 .«1:await»\n  «0:?»;\n«1:x»«0:?»; «0:?»\nmatch x {{ _ => «1:save»(x),\n}}«0:?»;\n}}"
            )
        };
        assert_eq!(said(&code(1, 0)).1, [8]);
        assert_eq!(said(&code(0, 1)).1, [5, 8]);
    }

    #[test]
    fn a_javascript_call_did_not_run_when_v8_did_not_run_its_name() {
        let code = "\u{feff}import a from 'a'\n\
                    const x = '\u{1f600}é' && save(1) && keep(2)\n\
                    x || drop(new Error('a'))\nkeep(3)\n";
        let not_run = [(3, String::new())];
        // `save(1)` is at 20 to 27 in the text of Node.
        let calls = |off: &[Off]| {
            let mut asked = Asked::default();
            let code = || Some(code.as_bytes().to_vec());
            let calls = asked.js("src/a.ts", &not_run, off, code).unwrap();
            let calls = calls.into_iter();
            calls.map(|call| (call.line, call.name)).collect::<Vec<_>>()
        };
        let drop = (3, "drop".to_string());
        let both = [(2, "save".to_string()), drop.clone()];
        assert_eq!(calls(&[(2, 20, 27)]), both);
        // One part can be in another one.
        assert_eq!(calls(&[(2, 18, 19), (2, 17, 27)]), both);
        assert_eq!(calls(&[(2, 21, 27), (4, 5, 6)]), [drop]);
    }

    #[test]
    fn a_call_of_a_step_ran_when_one_part_of_the_step_ran_it() {
        let of = |calls: &[(u32, u32)]| {
            let call = |&(line, column): &(u32, u32)| NotCalled {
                line,
                column,
                name: "save".into(),
                code: "".into(),
            };
            NotRun::from([("a.rs".to_string(), calls.iter().map(call).collect())])
        };
        // Line 1 ran in the two parts, line 2 in the first one, line 3 in the second one.
        let mut known = of(&[(1, 5), (1, 9), (2, 5)]);
        let later = of(&[(1, 2), (1, 9), (3, 5)]);
        add_part(&mut known, |_, line| line < 3, later, |_, line| line != 2);
        assert_eq!(known, of(&[(1, 9), (2, 5), (3, 5)]));
        let mut none = NotRun::new();
        add_part(&mut none, |_, _| false, known.clone(), |_, _| true);
        assert_eq!(none, known);
    }

    /// A minified bundle has its code on one line: the text of the line is there once.
    #[test]
    fn the_calls_of_a_bundle_are_small() {
        let (calls, call) = (100_000, "a();");
        let code = call.repeat(calls);
        let mut asked = Asked::default();
        let bytes = || Some(code.clone().into_bytes());
        let off = [(1, 1, code.len() as u32 + 1)];
        let found = asked.js("bundle.js", &[], &off, bytes).unwrap();
        assert_eq!(found.len(), calls);
        let texts: BTreeMap<*const u8, usize> = found
            .iter()
            .map(|call| (call.code.as_ptr(), call.code.len()))
            .collect();
        let names: usize = found.iter().map(|call| call.name.capacity()).sum();
        let kept = std::mem::size_of_val(&found[..]) + names + texts.values().sum::<usize>();
        assert!(kept < 80 * calls, "{kept} bytes");
        assert_eq!(found[calls / 2].text(), call.repeat(50));
    }
}
