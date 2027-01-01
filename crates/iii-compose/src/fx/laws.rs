//! The laws of a function, tested with its cases.
//!
//! After all the steps of a run, the check calls the function of a case again and asks the functions
//! that read what it changed:
//!
//! ```text
//! idempotent     f(p), read, f(p), read             the two reads are equal
//! commutative    f(p), f(q), read, f(q), f(p), read the two reads are equal
//! deterministic  f(p), f(p)                         the two answers are equal
//! ```
//!
//! The calls go through the engine, so the language of the worker does not matter. A law that the
//! calls break is an ERROR. A law that the check cannot try stays the word of the author, with the
//! reason: no case reads what the function writes, or it reaches a server.
//!
//! The order of the calls of `commutative` starts from what the calls before it left, and not from
//! the same state. So only a function that is idempotent too has an answer.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::Value;

use super::{
    json::{Obj, py_str},
    judge::{does, kind_of},
    run::{Case, Driver, Plan, RunError, RunResult},
};

/// What the check found for a law that an author states.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Tried {
    /// The check could not try it: why.
    Open(String),
    /// Each call kept it.
    Kept,
    /// A call broke it: how.
    Broken(String),
}

/// {function: {law: what the check found}}. Empty: the driver calls no function again.
pub type Laws = BTreeMap<String, BTreeMap<String, Tried>>;

/// The most cases of a function that are called again.
const MOST_CASES: usize = 8;

/// Adds what another run found: a broken law stays broken, and one run that kept it is enough.
pub fn add(into: &mut Laws, more: &Laws) {
    let rank = |tried: &Tried| match tried {
        Tried::Open(_) => 0,
        Tried::Kept => 1,
        Tried::Broken(_) => 2,
    };
    for (id, laws) in more {
        let of = into.entry(id.clone()).or_default();
        for (law, tried) in laws {
            match of.get(law) {
                Some(known) if rank(known) >= rank(tried) => (),
                _ => drop(of.insert(law.clone(), tried.clone())),
            }
        }
    }
}

type Answer = Result<Value, String>;

/// The resources that a function changes and the ones that it reads, each as its place, or why the
/// check cannot know what it leaves.
struct Does {
    changes: BTreeMap<String, String>,
    reads: BTreeSet<String>,
    hidden: Option<String>,
}

fn what(id: &str, plan: &Plan) -> Does {
    let mut out = Does {
        changes: BTreeMap::new(),
        reads: BTreeSet::new(),
        hidden: None,
    };
    for effect in does(id, &plan.project) {
        let name = effect.get("name").or_else(|| effect.get("function"));
        let name = name.map(py_str).unwrap_or_default();
        match kind_of(&effect) {
            Some("read") => drop(out.reads.insert(place(&effect))),
            Some("write" | "delete") => drop(out.changes.insert(place(&effect), name)),
            Some("call") => (),
            Some("unknown") => {
                let why = format!("nobody says what `{name}` does");
                out.hidden.get_or_insert(why);
            }
            _ => {
                let why = format!("it reaches the server `{name}`, and what it leaves there");
                out.hidden
                    .get_or_insert(format!("{why} is not in an answer"));
            }
        }
    }
    out
}

/// The resource of an effect, without what the function does to it.
fn place(effect: &Obj) -> String {
    let mut keys: Vec<String> = effect
        .iter()
        .filter(|(key, _)| !["kind", "evidence", "from"].contains(&key.as_str()))
        .map(|(key, value)| format!("{key}={}", py_str(value)))
        .collect();
    keys.sort();
    keys.join(" ")
}

/// A case that the check can send again as it is: it breaks nothing and has no stand-in.
fn is_plain(case: &Case) -> bool {
    case.mocks.is_empty()
        && case.faults.is_empty()
        && case.down.is_empty()
        && case.vm_command.is_none()
        && case.caller.is_none()
        && case.expect.is_none()
        && !case.cleaned
        && !case.left_out
}

/// Tries each law of the worker, after all the steps of a run.
pub async fn try_laws<D: Driver>(
    plan: &Plan,
    run: &RunResult,
    driver: &mut D,
) -> Result<Laws, RunError> {
    let mut out = Laws::new();
    if !driver.calls_again() {
        return Ok(out);
    }
    let is_own = |id: &String| run.mine.contains(id);
    let good = run.good.iter().map(|at| &plan.cases[*at]);
    let good: Vec<&Case> = good
        .filter(|case| is_plain(case) && is_own(&case.function))
        .collect();
    for (id, laws) in plan.laws.iter().filter(|(id, _)| is_own(id)) {
        let cases = good.iter().filter(|case| case.function == *id);
        let cases: Vec<&Case> = cases.copied().take(MOST_CASES).collect();
        let tried = out.entry(id.clone()).or_default();
        let does = what(id, plan);
        let why = match (&does.hidden, cases.is_empty()) {
            (_, true) => Some("no case without a mock or a fault calls it and passes".to_string()),
            (Some(why), _) => Some(why.clone()),
            _ => None,
        };
        if let Some(why) = why {
            tried.extend(
                laws.iter()
                    .map(|law| (law.clone(), Tried::Open(why.clone()))),
            );
            continue;
        }
        let mut asked = Asked::of(&does, &good, plan, driver).await?;
        let has = |law: &str| laws.iter().any(|stated| stated == law);
        if has("idempotent") || has("commutative") {
            let idempotent = asked.idempotent(&cases, driver).await?;
            if has("commutative") {
                let commutative = match &idempotent {
                    Tried::Kept => asked.commutative(&cases, driver).await?,
                    Tried::Open(why) => Tried::Open(why.clone()),
                    Tried::Broken(_) => Tried::Open(
                        "the check can try the two orders only when a second call changes nothing"
                            .into(),
                    ),
                };
                tried.insert("commutative".into(), commutative);
            }
            if has("idempotent") {
                tried.insert("idempotent".into(), idempotent);
            }
        }
        if has("deterministic") {
            tried.insert("deterministic".into(), deterministic(&cases, driver).await?);
        }
    }
    Ok(out)
}

/// The cases that show what a function changed.
struct Asked<'a> {
    readers: Vec<&'a Case>,
    /// A resource that no case reads.
    not_read: Option<String>,
}

impl<'a> Asked<'a> {
    /// The cases of functions that only read, and that read what `of` changes. One that gives two
    /// answers with no call between them, as with the time in it, says nothing.
    async fn of<D: Driver>(
        of: &Does,
        good: &[&'a Case],
        plan: &Plan,
        driver: &mut D,
    ) -> Result<Self, RunError> {
        let mut left = of.changes.clone();
        let mut readers = Vec::new();
        for &case in good {
            let it = what(&case.function, plan);
            let reads = it.reads.iter().any(|place| of.changes.contains_key(place));
            if !reads || it.hidden.is_some() || !it.changes.is_empty() {
                continue;
            }
            let (one, two) = (driver.again(case).await?, driver.again(case).await?);
            if one.is_ok() && one == two {
                left.retain(|place, _| !it.reads.contains(place));
                readers.push(case);
            }
        }
        let not_read = left.into_values().next();
        Ok(Self { readers, not_read })
    }

    async fn read<D: Driver>(&self, driver: &mut D) -> Result<Vec<Answer>, RunError> {
        let mut out = Vec::new();
        for case in &self.readers {
            out.push(driver.again(case).await?);
        }
        Ok(out)
    }

    /// The first reader whose answer changed, and where.
    fn differs(&self, one: &[Answer], two: &[Answer]) -> Option<String> {
        let answers = one.iter().zip(two).zip(&self.readers);
        answers.into_iter().find_map(|((one, two), case)| {
            let at = difference(one, two)?;
            Some(format!("`{}` (case `{}`) {at}", case.function, case.name))
        })
    }

    fn no_reader(&self) -> Option<Tried> {
        let name = self.not_read.as_ref()?;
        Some(Tried::Open(format!(
            "no case calls a function that only reads `{name}`: add one, and the check compares its answers"
        )))
    }

    async fn idempotent<D: Driver>(
        &mut self,
        cases: &[&Case],
        driver: &mut D,
    ) -> Result<Tried, RunError> {
        if let Some(open) = self.no_reader() {
            return Ok(open);
        }
        for case in cases {
            if let Err(error) = driver.again(case).await? {
                return Ok(Tried::Open(not_again(case, &error)));
            }
            let one = self.read(driver).await?;
            // It can answer with an error the second time, as `ALREADY_THERE`: the law is about
            // what the call leaves.
            driver.again(case).await?.ok();
            let two = self.read(driver).await?;
            if let Some(how) = self.differs(&one, &two) {
                return Ok(Tried::Broken(format!(
                    "after the case `{}` a second time, {how}",
                    case.name
                )));
            }
        }
        Ok(Tried::Kept)
    }

    async fn commutative<D: Driver>(
        &mut self,
        cases: &[&Case],
        driver: &mut D,
    ) -> Result<Tried, RunError> {
        let mut tried = false;
        for pair in cases.windows(2) {
            let (p, q) = (pair[0], pair[1]);
            if p.payload == q.payload && p.take.is_empty() && q.take.is_empty() {
                continue;
            }
            let mut reads = Vec::new();
            for order in [[p, q], [q, p]] {
                for case in order {
                    if let Err(error) = driver.again(case).await? {
                        return Ok(Tried::Open(not_again(case, &error)));
                    }
                }
                reads.push(self.read(driver).await?);
            }
            tried = true;
            if let Some(how) = self.differs(&reads[0], &reads[1]) {
                return Ok(Tried::Broken(format!(
                    "the cases `{}` and `{}` in the other order: {how}",
                    p.name, q.name
                )));
            }
        }
        Ok(match tried {
            true => Tried::Kept,
            false => Tried::Open("it needs two cases with different payloads".into()),
        })
    }
}

async fn deterministic<D: Driver>(cases: &[&Case], driver: &mut D) -> Result<Tried, RunError> {
    for case in cases {
        let (one, two) = (driver.again(case).await?, driver.again(case).await?);
        if let (Err(error), Err(_)) = (&one, &two) {
            return Ok(Tried::Open(not_again(case, error)));
        }
        if let Some(at) = difference(&one, &two) {
            return Ok(Tried::Broken(format!(
                "the case `{}` a second time {at}",
                case.name
            )));
        }
    }
    Ok(Tried::Kept)
}

fn not_again(case: &Case, error: &str) -> String {
    format!(
        "the case `{}` ends with {error} when the check calls it again",
        case.name
    )
}

/// Where two answers differ. The values are not in the text: they can be private.
fn difference(one: &Answer, two: &Answer) -> Option<String> {
    match (one, two) {
        (Ok(one), Ok(two)) => {
            let at = first_change(one, two, "")?;
            let at = if at.is_empty() { "/" } else { &at };
            Some(format!("gives another answer, at `{at}`"))
        }
        (Err(one), Err(two)) if one == two => None,
        (Ok(_), Err(error)) => Some(format!("ends with {error}")),
        (Err(error), _) => Some(format!("no longer ends with {error}")),
    }
}

/// The place of the first value that is not equal, as a JSON pointer.
fn first_change(one: &Value, two: &Value, at: &str) -> Option<String> {
    if one == two {
        return None;
    }
    let inner = match (one, two) {
        (Value::Object(one), Value::Object(two)) => {
            let keys: BTreeSet<&String> = one.keys().chain(two.keys()).collect();
            keys.into_iter().find_map(|key| {
                let at = format!("{at}/{}", key.replace('~', "~0").replace('/', "~1"));
                match (one.get(key), two.get(key)) {
                    (Some(one), Some(two)) => first_change(one, two, &at),
                    _ => Some(at),
                }
            })
        }
        (Value::Array(one), Value::Array(two)) if one.len() == two.len() => (one.iter().zip(two))
            .enumerate()
            .find_map(|(n, (one, two))| first_change(one, two, &format!("{at}/{n}"))),
        _ => None,
    };
    Some(inner.unwrap_or_else(|| at.to_string()))
}

#[cfg(test)]
mod tests {
    use iii_fx_coverage::{FileTotal, Snapshot, Tool};
    use indexmap::IndexMap;
    use serde_json::json;

    use super::super::{
        json::Json,
        judge::{Found, Known},
        run::{Run, Started, Step, one_run},
        testing::obj,
    };
    use super::*;

    /// A worker with a list of texts. Each function is a closure on it.
    type Body = fn(&mut Vec<String>, &Value) -> Answer;

    struct Worker {
        list: Vec<String>,
        functions: BTreeMap<&'static str, Body>,
        /// A replay calls nothing again.
        replays: bool,
    }

    impl Worker {
        fn run(&mut self, case: &Case) -> Answer {
            let payload = serde_json::to_value(&case.payload).expect("a payload");
            self.functions[case.function.as_str()](&mut self.list, &payload)
        }
    }

    impl Driver for Worker {
        async fn start(&mut self) -> Result<Started, RunError> {
            Ok(Started {
                mine: self.functions.keys().map(|id| id.to_string()).collect(),
                step: Step::default(),
            })
        }

        async fn catalog(
            &mut self,
            functions: &BTreeSet<String>,
        ) -> Result<IndexMap<String, Json>, RunError> {
            let details = functions.iter().cloned();
            Ok(details.map(|id| (id, Json::Object(Obj::new()))).collect())
        }

        async fn call(&mut self, run: Run<'_>) -> Result<Step, RunError> {
            let error = self.run(run.case).err();
            Ok(Step {
                ok: error.is_none(),
                error,
                snapshot: Some(Snapshot {
                    last: [("w.ts".to_string(), vec![1, 2])].into(),
                    total: [("w.ts".to_string(), FileTotal::default())].into(),
                    ..Snapshot::default()
                }),
                ..Step::default()
            })
        }

        fn calls_again(&self) -> bool {
            !self.replays
        }

        async fn again(&mut self, case: &Case) -> Result<Answer, RunError> {
            Ok(self.run(case))
        }

        async fn clear_mocks(&mut self) -> Result<(), RunError> {
            Ok(())
        }

        async fn refused(&mut self) -> Result<bool, RunError> {
            Ok(false)
        }

        async fn hosted(&mut self, _: &BTreeSet<String>) -> Result<BTreeSet<String>, RunError> {
            Ok(BTreeSet::new())
        }

        async fn registered(&mut self) -> Result<IndexMap<String, String>, RunError> {
            Ok(IndexMap::new())
        }
    }

    fn text(payload: &Value) -> String {
        payload.as_str().unwrap_or_default().to_string()
    }

    fn known(id: &str, effects: &[&str]) -> (String, Known) {
        let types = effects.iter().map(|effect| Found {
            file: "w.ts".into(),
            line: 1,
            lines: (1, 1),
            text: "Write<List>".into(),
            effect: Some(obj(effect)),
            why: String::new(),
            functions: vec![id.into()],
        });
        let source = Known::Source {
            worker: "w".into(),
            types: types.collect(),
            calls: vec![],
        };
        (id.into(), source)
    }

    /// What the check says of `law` on `w::f`, whose body is `body`, with cases of these payloads.
    fn tried(law: &str, body: Body, payloads: &[&str], effects: &[&str], read: bool) -> Tried {
        let mut functions = BTreeMap::from([("w::f", body)]);
        let case = |function: &str, payload: &str| Case {
            function: function.into(),
            name: format!("{function} {payload}"),
            payload: Some(payload.into()),
            ..Case::default()
        };
        let mut cases: Vec<Case> = payloads.iter().map(|p| case("w::f", p)).collect();
        if read {
            functions.insert("w::list", |list, _| Ok(json!({ "all": list })));
            cases.push(case("w::list", ""));
        }
        let reads = r#"{"kind": "read", "name": "List", "memory": "list"}"#;
        let plan = Plan {
            name: "w".into(),
            cases,
            laws: BTreeMap::from([("w::f".to_string(), vec![law.to_string()])]),
            project: [known("w::f", effects), known("w::list", &[reads])].into(),
            ..Plan::default()
        };
        let mut worker = Worker {
            list: vec![],
            functions,
            replays: false,
        };
        let one = futures::executor::block_on(one_run(&plan, &mut worker)).expect("the run");
        worker.replays = true;
        let none = futures::executor::block_on(one_run(&plan, &mut worker)).expect("the run");
        assert_eq!(none.laws, Laws::new());
        one.laws["w::f"][law].clone()
    }

    const WRITES: &str = r#"{"kind": "write", "name": "List", "memory": "list"}"#;

    fn push(list: &mut Vec<String>, payload: &Value) -> Answer {
        list.push(text(payload));
        Ok(Value::Null)
    }

    fn insert(list: &mut Vec<String>, payload: &Value) -> Answer {
        if !list.contains(&text(payload)) {
            list.push(text(payload));
            list.sort();
        }
        Ok(json!(list.len()))
    }

    fn last(list: &mut Vec<String>, payload: &Value) -> Answer {
        *list = vec![text(payload)];
        Ok(json!(list.len()))
    }

    #[test]
    fn a_second_call_keeps_or_breaks_idempotent() {
        let of = |body, read| tried("idempotent", body, &["a", "b"], &[WRITES], read);
        assert_eq!(of(insert, true), Tried::Kept);
        assert_eq!(
            of(push, true),
            Tried::Broken(
                "after the case `w::f a` a second time, `w::list` (case `w::list `) gives another \
                 answer, at `/all`"
                    .into()
            )
        );
        // Nothing shows what it leaves.
        assert_eq!(
            of(push, false),
            Tried::Open(
                "no case calls a function that only reads `w:List`: add one, and the check \
                 compares its answers"
                    .into()
            )
        );
        // A function that changes nothing leaves what was there.
        assert_eq!(tried("idempotent", insert, &["a"], &[], false), Tried::Kept);
    }

    #[test]
    fn the_other_order_keeps_or_breaks_commutative() {
        let of = |body, payloads: &[&str]| tried("commutative", body, payloads, &[WRITES], true);
        assert_eq!(of(insert, &["a", "b", "c"]), Tried::Kept);
        assert!(matches!(of(last, &["a", "b"]), Tried::Broken(how) if how.contains("/all/0")));
        for (body, payloads) in [(push as Body, &["a", "b"][..]), (insert, &["a", "a"])] {
            assert!(matches!(of(body, payloads), Tried::Open(_)), "{payloads:?}");
        }
    }

    #[test]
    fn a_second_answer_keeps_or_breaks_deterministic() {
        let of = |body, effects: &[&str]| tried("deterministic", body, &["a"], effects, false);
        assert_eq!(of(insert, &[WRITES]), Tried::Kept);
        let count: Body = |list, payload| {
            list.push(text(payload));
            Ok(json!({ "n": [list.len()] }))
        };
        let broken = "the case `w::f a` a second time gives another answer, at `/n/0`";
        assert_eq!(of(count, &[WRITES]), Tried::Broken(broken.into()));
        let server = r#"{"kind": "post", "name": "Mail", "host": "mail.example", "port": 443}"#;
        let why = "it reaches the server `w:List`, and what it leaves there is not in an answer";
        assert_eq!(of(insert, &[server]), Tried::Open(why.into()));
        let once: Body = |list, payload| match list.is_empty() {
            true => push(list, payload),
            false => Err("the error `TAKEN`".into()),
        };
        let why = "the case `w::f a` ends with the error `TAKEN` when the check calls it again";
        assert_eq!(of(once, &[WRITES]), Tried::Open(why.into()));
    }

    #[test]
    fn a_run_that_broke_a_law_counts_more_than_the_other_ones() {
        let of = |tried: Tried| {
            Laws::from([(
                "w::f".into(),
                BTreeMap::from([("idempotent".into(), tried)]),
            )])
        };
        let (open, broken) = (Tried::Open("x".into()), Tried::Broken("y".into()));
        for (each, expect) in [
            ([open.clone(), Tried::Kept], Tried::Kept),
            ([Tried::Kept, open.clone()], Tried::Kept),
            ([broken.clone(), Tried::Kept], broken.clone()),
            ([open, broken.clone()], broken),
        ] {
            let mut sum = Laws::new();
            each.into_iter().for_each(|tried| add(&mut sum, &of(tried)));
            assert_eq!(sum, of(expect));
        }
    }

    /// What a case saw goes to the interface: a law that the calls kept, and the errors. A law that
    /// they broke and an error that the type does not have are ERRORs of the function.
    #[test]
    fn the_interface_says_what_the_cases_showed() {
        let mut expect_taken = Case {
            function: "w::f".into(),
            name: "taken".into(),
            payload: Some("taken".into()),
            ..Case::default()
        };
        expect_taken.expect = Some(super::super::run::Expected::Code("TAKEN".into()));
        let body: Body = |list, payload| match text(payload).as_str() {
            "taken" => Err("the error `TAKEN`".into()),
            _ => insert(list, payload),
        };
        let checked = |body: Body, throws: Option<&[&str]>| {
            let case = Case {
                name: "one".into(),
                payload: Some("one".into()),
                expect: None,
                ..expect_taken.clone()
            };
            let id = "w::f".to_string();
            let throws = throws.map(|codes| codes.iter().map(|code| code.to_string()).collect());
            let plan = Plan {
                name: "w".into(),
                cases: vec![case, expect_taken.clone()],
                laws: BTreeMap::from([(id.clone(), vec!["deterministic".to_string()])]),
                throws: throws
                    .map(|codes| (id.clone(), codes))
                    .into_iter()
                    .collect(),
                tool: Some(Tool::V8),
                handlers: Some(BTreeMap::from([(id, vec![("w.ts".into(), 1, 2)])])),
                project: [known("w::f", &[])].into(),
                ..Plan::default()
            };
            let mut worker = Worker {
                list: vec![],
                functions: BTreeMap::from([("w::f", body)]),
                replays: false,
            };
            let run = super::super::run::check(&plan, &mut worker);
            let checked = futures::executor::block_on(run).expect("the check");
            let interface: Value = serde_json::from_str(&checked.interface_text()).expect("JSON");
            let of = interface["functions"][0].clone();
            let errors: Vec<String> = checked.error_texts();
            (of, errors)
        };
        let (of, errors) = checked(body, None);
        assert_eq!(errors, [""; 0]);
        assert_eq!(of["laws"], json!(["deterministic"]));
        assert_eq!(of["earned_by"]["laws"], json!({"deterministic": "tested"}));
        assert_eq!(of["throws"], json!([{"code": "TAKEN", "evidence": "seen"}]));

        let (of, errors) = checked(body, Some(&["FULL", "TAKEN"]));
        assert_eq!(errors, [""; 0]);
        let stated = json!({"code": "FULL", "evidence": "stated"});
        assert_eq!(of["throws"][0], stated);

        let (_, errors) = checked(body, Some(&["FULL"]));
        assert!(
            errors[0].contains("ends with the error `TAKEN`"),
            "{errors:?}"
        );

        let count: Body = |list, payload| match text(payload).as_str() {
            "taken" => Err("the error `TAKEN`".into()),
            _ => push(list, payload).map(|_| json!(list.len())),
        };
        let (of, errors) = checked(count, None);
        assert!(
            errors[0].contains("w::f is not deterministic"),
            "{errors:?}"
        );
        assert_eq!(of["laws"], json!([]));
    }
}
