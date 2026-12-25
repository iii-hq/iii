// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The calls that hold a function when no case of it ran them.
//!
//! ```text
//! value.ok_or_else(|| refused(id))?              `refused` only makes an error: it does not hold it
//! value.ok_or_else(|| self.save(id))?            `save` calls a server
//! value.ok_or_else(|| self.close(id))?           `close` has `self.path = other`: a later line reads it
//! let path = if all { shared() } else { mine() } a later line writes to another path
//! ```
//!
//! A call does not hold the function only when it can have no effect, its value goes only to an error
//! or a log, and its code changes nothing that other code has.
//!
//! A [`Risk`] says what one line can do. A fault does not hide one operation, as `remove_file(path)`,
//! and here it counts: with another path, it is another effect. This is only of a call that did not
//! run: for a line, see [`shared`](super::shared).

use std::collections::{BTreeMap, BTreeSet};

use iii_fx_scan::{Risk, Risks, ValueFlows};

/// The places that can have an effect, and where a value goes.
#[derive(Clone, Debug, Default)]
pub struct Acts {
    /// Of each line, the columns of the calls that can have one. `None`: something else on it. A file
    /// that is not here is not known.
    files: BTreeMap<String, BTreeMap<u32, BTreeSet<Option<u32>>>>,
    flows: ValueFlows,
}

impl Acts {
    /// `implicit`: the code that runs with no call, as the `Display` of a type. When some of it can
    /// have an effect, no line shows that, so each one can have it.
    pub fn of(risks: &Risks, implicit: &Risks, flows: &ValueFlows) -> Acts {
        let files = risks.keys().map(|file| (file.clone(), BTreeMap::new()));
        let mut out = Acts {
            files: files.collect(),
            flows: flows.clone(),
        };
        let each = risks.iter();
        let each = each.flat_map(|(file, of)| of.iter().map(move |risk| (file, risk)));
        let (mut left, now): (Vec<_>, Vec<_>) = each.partition(|(_, risk)| !risk.own.is_empty());
        for (file, risk) in now {
            out.add(file, risk);
        }
        // A call of code of the worker, until nothing more is new.
        loop {
            let (new, rest): (Vec<_>, Vec<_>) =
                left.into_iter().partition(|(_, risk)| out.is_one(risk));
            if new.is_empty() {
                break;
            }
            for (file, risk) in new {
                out.add(file, risk);
            }
            left = rest;
        }
        match implicit.values().flatten().any(|risk| out.is_one(risk)) {
            true => Acts::default(),
            false => out,
        }
    }

    /// Whether the code of the risk can have an effect, or change what other code has. With no lines of
    /// it, the scan does not know it.
    fn is_one(&self, risk: &Risk) -> bool {
        risk.own.is_empty() || risk.own.iter().any(|own| self.is_in(own))
    }

    fn add(&mut self, file: &str, risk: &Risk) {
        let of = self.files.entry(file.to_string()).or_default();
        let column = risk.is_call.then_some(risk.column);
        of.entry(risk.line).or_default().insert(column);
    }

    /// Whether a line of the code can have an effect, or changes what other code has. True for a file
    /// that the scan did not read.
    pub fn is_in(&self, (file, first, last): &(String, usize, usize)) -> bool {
        let lines = || *first as u32..=*last as u32;
        let (Some(acts), Some(flow)) = (self.files.get(file), self.flows.get(file)) else {
            return true;
        };
        acts.range(lines()).next().is_some() || flow.changes.range(lines()).next().is_some()
    }

    /// The scan read the file, and no code that runs with no call can have an effect.
    pub fn knows(&self, file: &str) -> bool {
        self.files.contains_key(file)
    }

    /// Whether the call holds a function. The place of something else on the line is not the one of a
    /// call: with one there, it does.
    pub fn holds(&self, file: &str, line: u32, column: u32) -> bool {
        let (Some(acts), Some(flow)) = (self.files.get(file), self.flows.get(file)) else {
            return true;
        };
        let is_in_error = flow
            .errors
            .iter()
            .any(|part| part.contains(&(line, column)));
        let of = acts.get(&line);
        !is_in_error || of.is_some_and(|of| of.contains(&None) || of.contains(&Some(column)))
    }
}

#[cfg(test)]
mod tests {
    use iii_fx_scan::ValueFlow;

    use super::*;

    const FILE: &str = "src/a.rs";

    fn risk(line: u32, column: u32, own: &[(usize, usize)]) -> Risk {
        let own = own.iter().map(|(from, to)| (FILE.to_string(), *from, *to));
        Risk {
            line,
            column,
            what: "x".into(),
            is_call: true,
            own: own.collect(),
            is_operation: false,
            typed: None,
        }
    }

    /// Each call at the columns 1 to 9 is in an error.
    fn acts_with(risks: Vec<Risk>, implicit: Vec<Risk>, changes: &[u32]) -> Acts {
        let of = |risks| Risks::from([(FILE.to_string(), risks)]);
        let flow = ValueFlow {
            errors: (1..=99).map(|line| (line, 1)..(line, 10)).collect(),
            changes: changes.iter().copied().collect(),
        };
        let flows = ValueFlows::from([(FILE.to_string(), flow)]);
        Acts::of(&of(risks), &of(implicit), &flows)
    }

    fn acts(risks: Vec<Risk>, implicit: Vec<Risk>) -> Acts {
        acts_with(risks, implicit, &[])
    }

    /// The lines with a call at the column 5 that holds a function.
    fn lines(of: &Acts) -> Vec<u32> {
        (1..=99).filter(|line| of.holds(FILE, *line, 5)).collect()
    }

    #[test]
    fn a_call_of_own_code_holds_when_a_line_of_it_does() {
        // 1 calls 10-12, which calls 20-22: `write` on 21. 2 calls 30-32, which only makes an error.
        // 3 and 41 call each other. 4 calls one of two functions.
        let of = acts(
            vec![
                risk(1, 5, &[(10, 12)]),
                risk(2, 5, &[(30, 32)]),
                risk(3, 5, &[(40, 42)]),
                risk(4, 5, &[(30, 32), (20, 22)]),
                risk(11, 5, &[(20, 22)]),
                risk(21, 5, &[]),
                risk(41, 5, &[(3, 3)]),
            ],
            vec![],
        );
        assert_eq!(lines(&of), [1, 4, 11, 21]);
        assert!(!of.holds(FILE, 1, 6));
    }

    #[test]
    fn an_operation_with_its_type_holds() {
        let operation = Risk {
            is_operation: true,
            ..risk(1, 5, &[])
        };
        assert_eq!(lines(&acts(vec![operation], vec![])), [1]);
    }

    /// 1 calls 10-12, which calls 20-22, with `self.path = other` on 21. The line of a call can change
    /// something too: `self.size = size.map_err(|e| refused(e))?`.
    #[test]
    fn a_call_holds_when_its_code_changes_something() {
        let calls = || vec![risk(1, 5, &[(10, 12)]), risk(11, 5, &[(20, 22)])];
        assert_eq!(lines(&acts_with(calls(), vec![], &[21])), [1, 11]);
        assert_eq!(lines(&acts_with(calls(), vec![], &[1, 11])), [1]);
        assert_eq!(lines(&acts(calls(), vec![])), [0; 0]);
    }

    #[test]
    fn a_call_holds_when_its_value_goes_to_other_code() {
        let of = acts(vec![], vec![]);
        assert!(!of.holds(FILE, 1, 5) && of.holds(FILE, 1, 10));
    }

    #[test]
    fn code_that_the_scan_does_not_know_holds() {
        assert!(acts(vec![], vec![]).holds("src/b.rs", 1, 5));
        assert!(Acts::default().holds(FILE, 1, 5));
        let risks = Risks::from([(FILE.to_string(), vec![])]);
        let of = Acts::of(&risks, &Risks::new(), &ValueFlows::new());
        assert!(of.holds(FILE, 1, 5));
    }

    #[test]
    fn a_file_is_not_known_when_code_with_no_call_can_act() {
        let of = |acts: Acts| (acts.knows(FILE), acts.knows("src/b.rs"));
        assert_eq!(of(acts(vec![risk(1, 5, &[])], vec![])), (true, false));
        assert_eq!(of(acts(vec![], vec![risk(9, 1, &[])])), (false, false));
    }

    /// `Display` in 10-12, which can delete on 11.
    #[test]
    fn code_that_runs_with_no_call_can_act_behind_each_line() {
        let fmt = || vec![risk(9, 1, &[(10, 12)])];
        assert_eq!(lines(&acts(vec![risk(21, 5, &[])], fmt())), [21]);
        assert_eq!(lines(&acts(vec![risk(11, 5, &[])], fmt())).len(), 99);
        // The code of a macro that the scan cannot read.
        assert_eq!(lines(&acts(vec![], vec![risk(9, 1, &[])])).len(), 99);
    }

    #[test]
    fn a_line_with_something_that_is_no_call_holds_for_each_call_on_it() {
        let other = Risk {
            is_call: false,
            ..risk(1, 30, &[])
        };
        assert_eq!(lines(&acts(vec![other], vec![])), [1]);
    }

    /// A `Display` runs with no call on the line that prints. One that only writes its text can have no
    /// effect.
    #[test]
    fn a_display_that_only_writes_its_text_can_have_no_effect() {
        let is_quiet = |of_note: &str, of_part: &str| {
            let folder = tempfile::tempdir().expect("a folder");
            let code = format!(
                "use std::fmt::{{Display, Formatter, Result, Write}};
static COUNT: AtomicU32 = AtomicU32::new(0);
struct Note {{ id: String, part: Part, log: String }}
struct Part;
impl Display for Note {{
    fn fmt(&self, f: &mut Formatter<'_>) -> Result {{
        {of_note}
    }}
}}
impl Display for Part {{
    fn fmt(&self, f: &mut Formatter<'_>) -> Result {{
        {of_part}
    }}
}}
fn gone(note: &Note) -> String {{
    std::fs::remove_file(\"/data/a\").ok();
    String::new()
}}
fn short(note: &Note) -> &str {{
    note.id.trim()
}}
fn main() {{
    iii.register_function(\"w::f\", RegisterFunction::new_async(f));
}}
async fn f(note: Note) {{
    read(note);
}}
"
            );
            std::fs::write(folder.path().join("main.rs"), code).expect("a file");
            let scan = iii_fx_scan::scan(folder.path(), None).expect("the scan");
            Acts::of(&scan.risks, &scan.implicit, &scan.flows).knows("main.rs")
        };
        let text = "f.write_str(\"a\")";
        for (of_note, of_part, wanted) in [
            ("write!(f, \"{}\", self.id)", text, true),
            ("f.write_str(&self.id)", text, true),
            ("f.pad(&self.id)", text, true),
            (
                "f.debug_struct(\"Note\").field(\"id\", &self.id).finish()",
                text,
                true,
            ),
            ("write!(f, \"{}\", short(self))", text, true),
            ("write!(f, \"{}\", self.part)", text, true),
            (
                "write!(f, \"{}\", self.part)",
                "COUNT.fetch_add(1, Relaxed); Ok(())",
                false,
            ),
            ("write!(f, \"{}\", gone(self))", text, false),
            ("write!(self.log, \"a\")", text, false),
            ("write!(LOG.lock()?, \"a\")", text, false),
            ("let f = &mut self.log; write!(f, \"a\")", text, false),
        ] {
            assert_eq!(is_quiet(of_note, of_part), wanted, "{of_note} | {of_part}");
        }
    }
}
