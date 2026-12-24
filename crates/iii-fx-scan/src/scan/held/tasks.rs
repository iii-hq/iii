// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The Rust tasks that do the work of a function: the function sends a message, and a task of the
//! worker that waits for it runs the code. No name of the function has this code.
//!
//! ```text
//! tokio::spawn(keep(rx));            a task: `keep` waits, `rx.recv()`
//! while let Some(job) = rx.recv()    also the start: the statement of `main` that waits, and
//!                                    the ones after it
//! tx.send(job).await                 a function that sends
//! ```
//!
//! The scan pairs a function with each task that waits on the same kind of channel (`mpsc`,
//! `broadcast`, `watch`, `Notify`), but for one whose messages surely are of another type of the
//! worker. In doubt it pairs them: `x.send(job)` is a channel unless the scan knows that `x` is not.

use std::collections::BTreeSet;

use super::kept::{follows_dot, in_tokens};
use super::receiver::first_type;
use super::*;
use crate::Task;
use crate::tree::starts_lower;

const QUEUE: u8 = 1;
const BROADCAST: u8 = 2;
const WATCH: u8 = 4;
const NOTIFY: u8 = 8;
/// A channel for one message.
const ONCE: u8 = 16;

/// The types of the end of a channel that waits, in a task that reads it with a `for` or as a
/// stream.
const ENDS: [&str; 7] = [
    "BroadcastStream",
    "IntoIter",
    "Receiver",
    "ReceiverStream",
    "UnboundedReceiver",
    "UnboundedReceiverStream",
    "WatchStream",
];

/// The end of a channel.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct End {
    /// The kinds that it can be of.
    kinds: u8,
    /// The type of its messages, when the scan knows it.
    message: Option<String>,
}

impl End {
    fn meets(&self, other: &End) -> bool {
        let messages = self.message.as_ref().zip(other.message.as_ref());
        self.kinds & other.kinds != 0 && messages.is_none_or(|(a, b)| a == b)
    }
}

/// What code does with channels.
#[derive(Clone, Default)]
struct Ends {
    sends: HashSet<End>,
    waits: HashSet<End>,
}

/// The kinds of the channels of the type or the function with this path; 0 when it does not say.
fn kinds_of(path: &[String]) -> u8 {
    let of = |part: &String| match part.as_str() {
        "broadcast" | "BroadcastStream" => BROADCAST,
        "watch" | "WatchStream" => WATCH,
        "mpsc" | "UnboundedReceiver" | "UnboundedSender" | "SyncSender" => QUEUE,
        "Notify" => NOTIFY,
        "oneshot" => ONCE,
        _ => 0,
    };
    path.iter().map(of).fold(0, |all, kind| all | kind)
}

/// The kinds that the method `name` can send to, and the ones that it can wait on.
fn kinds_of_method(name: &str, arguments: usize) -> (u8, u8) {
    match (name, arguments) {
        ("send", 1..) => (QUEUE | BROADCAST | WATCH | ONCE, 0),
        (
            "blocking_send" | "force_send" | "send_async" | "send_blocking" | "send_deadline"
            | "send_timeout" | "start_send" | "try_send" | "unbounded_send",
            _,
        ) => (QUEUE, 0),
        ("try_broadcast", _) => (QUEUE | BROADCAST, 0),
        ("send_if_modified" | "send_modify" | "send_replace", _) => (WATCH, 0),
        ("notify_last" | "notify_one" | "notify_waiters", _) => (NOTIFY, 0),
        (
            "blocking_recv" | "blocking_recv_many" | "poll_recv" | "recv" | "recv_async"
            | "recv_blocking" | "recv_deadline" | "recv_many" | "recv_timeout" | "try_recv",
            _,
        ) => (0, QUEUE | BROADCAST | ONCE),
        ("changed" | "borrow_and_update" | "has_changed", 0) | ("wait_for", 1) => (0, WATCH),
        ("notified" | "notified_owned", 0) => (0, NOTIFY),
        _ => (0, 0),
    }
}

/// The number of arguments of the call of the method `name`, without the receiver of
/// `mpsc::Sender::try_send(&tx, job)`. In the tokens of a macro, 0 or 1.
fn arguments_of(name: N) -> Option<usize> {
    if in_tokens(name) {
        let list = name.next_sibling().filter(|n| n.kind() == "token_tree")?;
        let tokens = list.children().len();
        return (follows_dot(name) && list.text().starts_with('('))
            .then_some(usize::from(tokens > 2));
    }
    let access = name.parent()?;
    // `Sender::send`, `<S as Sink<Job>>::send`, not `mailer::send`
    let is_path = access.kind() == "scoped_identifier"
        && access.field("name").is_some_and(|n| n.same(name))
        && !starts_lower(last_part(&text(access.field("path")), "::"));
    (is_path || name.kind() == "field_identifier").then_some(())?;
    let callee = match access.parent()? {
        generic if generic.kind() == "generic_function" => generic,
        _ => access,
    };
    let call = callee.parent().filter(|c| c.kind() == "call_expression")?;
    call.field("function")
        .is_some_and(|f| f.same(callee))
        .then_some(())?;
    let given = elements(call.field("arguments")?).len();
    given.checked_sub(usize::from(is_path))
}

/// The arguments of `tokio::spawn(..)`, `thread::spawn(..)`, `set.spawn(..)`, `spawn_blocking(..)`,
/// which `node` is; in the tokens of a macro, `node` is its name.
fn spawned(node: N) -> Option<Vec<N>> {
    let name = node;
    if in_tokens(name) {
        let list = name.next_sibling().filter(|n| n.kind() == "token_tree")?;
        let is_call = name.kind() == "identifier" && list.text().starts_with('(');
        return (is_call && name.text().starts_with("spawn")).then(|| vec![list]);
    }
    let name = Lang::Rust.callee_name(Some(name).filter(|n| n.kind() == "call_expression")?)?;
    name.starts_with("spawn").then_some(())?;
    Some(elements(node.field("arguments")?))
}

/// The two ends of a channel that `value` makes, `mpsc::channel::<Job>(8)`: the function, and the
/// type of the message.
pub(super) fn made<'a>(value: N<'a>) -> Option<(N<'a>, Option<N<'a>>)> {
    let callee = value
        .field("function")
        .filter(|_| value.kind() == "call_expression")?;
    let given = callee.field("type_arguments");
    let function = callee
        .field("function")
        .filter(|_| given.is_some())
        .unwrap_or(callee);
    let name = function.text();
    let name = last_part(&name, "::").trim();
    let makes = ["bounded", "unbounded"].contains(&name) || name.ends_with("channel");
    let message = given.and_then(|all| all.named().first().copied());
    makes.then_some((function, message))
}

impl<'a> Scanner<'a> {
    /// The tasks of the worker that wait for a message, each with the functions that can send it
    /// one. `stop`: see [`Scanner::reach`].
    pub(in crate::scan) fn tasks(&self, stop: &dyn Fn(usize, N<'a>) -> bool) -> Vec<Task> {
        let mut channels = Channels {
            scanner: self,
            stop,
            search: self.search(),
            named: HashMap::new(),
            known: HashMap::new(),
        };
        channels.read_names();
        let mut found: Vec<(At<'a>, Vec<At<'a>>, HashSet<End>)> = Vec::new();
        for (file, root) in self.rust_files() {
            let mut todo = vec![root];
            while let Some(node) = todo.pop() {
                todo.extend(built(node));
                let Some(given) = spawned(node).filter(|_| !in_test_code(node)) else {
                    continue;
                };
                let roots = given
                    .into_iter()
                    .flat_map(|one| self.given_to_task(file, one));
                let roots: Vec<At> = roots.collect();
                let waits = channels.waits(&self.reach(&roots, &channels.not_in_a_task()));
                if !waits.is_empty() {
                    found.push(((file, node), self.reach(&roots, stop), waits));
                }
            }
        }
        let main = [Key::Name("main".to_string()), Key::Fn("main".to_string())];
        let main = main.iter().filter_map(|key| self.definitions.get(key));
        for &(file, function) in main.flatten().filter(|at| self.langs[at.0] == Lang::Rust) {
            let mut roots = Vec::new();
            let waits = channels.after_a_wait((file, function), &mut roots, &mut HashSet::new());
            if let Some(&first) = roots.first().filter(|_| !waits.is_empty()) {
                found.push((first, self.reach(&roots, stop), waits));
            }
        }
        let mut senders: Vec<(&String, HashSet<Span>, HashSet<End>)> = Vec::new();
        for (id, reached) in &self.function_reach {
            let mut sends = HashSet::new();
            for &at in reached {
                sends.extend(channels.ends(at).sends);
            }
            if !sends.is_empty() {
                let own = reached.iter().map(|&(file, node)| span_of(file, node));
                senders.push((id, own.collect(), sends));
            }
        }
        let mut out: Vec<Task> = Vec::new();
        for ((file, at), reached, waits) in found {
            let is_sent = |sends: &HashSet<End>| {
                (sends.iter()).any(|send| waits.iter().any(|wait| send.meets(wait)))
            };
            // The code of a task that the function starts is in the function.
            let is_other = |own: &HashSet<Span>| {
                (reached.iter()).any(|&(file, node)| {
                    !own.iter().any(|&(of, first, last)| {
                        of == file && first <= node.start() && node.end() <= last
                    })
                })
            };
            let functions = (senders.iter())
                .filter(|(_, own, sends)| is_sent(sends) && is_other(own))
                .map(|(id, ..)| id.to_string());
            let functions: Vec<String> = functions.collect();
            if functions.is_empty() {
                continue;
            }
            let part = |&(file, node): &At| {
                let name = self.name(file).to_string();
                (name, node.first_line(), node.last_line())
            };
            let lines: BTreeSet<_> = reached.iter().map(part).collect();
            out.push(Task {
                file: self.name(file).to_string(),
                line: at.first_line(),
                lines: lines.into_iter().collect(),
                functions,
            });
        }
        out.sort_by(|a, b| (&a.file, a.line).cmp(&(&b.file, b.line)));
        out
    }

    /// The code that the argument `given` of a `spawn` runs: also the one of its variables,
    /// `let work = keep(rx); spawn(work)`. In doubt also all of the function around it.
    fn given_to_task(&self, file: usize, given: N<'a>) -> Vec<At<'a>> {
        let mut out = vec![(file, given)];
        match self.captured(file, given) {
            Some(code) => out.extend(code),
            None => out.extend(enclosing_function(given, Lang::Rust).map(|f| (file, f))),
        }
        let search = self.search();
        let mut at = 0;
        while let Some(&(from, node)) = out.get(at) {
            at += 1;
            let names = node.walk().filter(|n| n.kind() == "identifier");
            for name in names.collect::<Vec<_>>() {
                let values = match search.binding(name) {
                    Some(Binding::Value(value)) => vec![(from, value)],
                    // `fn start(work: impl Future<Output = ()>) { tokio::spawn(work); }`
                    Some(Binding::Parameter(at)) => search.arguments(from, at).unwrap_or_default(),
                    _ => vec![],
                };
                for (from, value) in values {
                    if value.is(&["async_block", "call_expression"])
                        && !within(value, node)
                        && !out.iter().any(|(_, known)| known.same(value))
                    {
                        out.push((from, value));
                    }
                }
            }
        }
        out
    }
}

struct Channels<'s, 'a> {
    scanner: &'s Scanner<'a>,
    stop: &'s dyn Fn(usize, N<'a>) -> bool,
    search: Search<'s, 'a>,
    /// The names of the ends that wait: of a `let (tx, rx) = channel()`, a parameter, a field.
    named: HashMap<String, HashSet<End>>,
    known: HashMap<Span, Ends>,
}

impl<'s, 'a> Channels<'s, 'a> {
    fn read_names(&mut self) {
        for (file, root) in self.scanner.rust_files() {
            let mut todo = vec![root];
            while let Some(node) = todo.pop() {
                todo.extend(built(node));
                if let Some((names, end)) = self.receiver_of(file, node) {
                    for name in names {
                        self.named.entry(name).or_default().insert(end.clone());
                    }
                }
            }
        }
    }

    /// The names that `node` gives an end of a channel that waits.
    fn receiver_of(&self, file: usize, node: N<'a>) -> Option<(Vec<String>, End)> {
        let pattern = node.field("pattern");
        let names = |pattern: N| {
            let all = pattern.walk().filter(|n| n.kind() == "identifier");
            all.map(N::text).collect::<Vec<_>>()
        };
        match node.kind() {
            "let_declaration" if node.field("type").is_none() => {
                let (function, message) = made(node.field("value")?)?;
                let of = self.end(file, function, message);
                // `let (tx, rx) = channel();`, or `let ends = channel();`
                let last = pattern?.named().last().copied().or(pattern)?;
                let last = if pattern?.kind() == "tuple_pattern" {
                    last
                } else {
                    pattern?
                };
                Some((names(last), of))
            }
            "field_declaration" | "let_declaration" | "parameter" => {
                let written = node.field("type")?;
                let end = written.walk().filter(|n| n.kind() == "type_identifier");
                let end = end
                    .into_iter()
                    .find(|n| ENDS.contains(&n.text().as_str()))?;
                let mut whole = end;
                while let Some(up) = whole.parent().filter(|up| {
                    up.is(&["scoped_type_identifier", "generic_type"]) && within(*up, written)
                }) {
                    if up.kind() == "generic_type"
                        && !up.field("type").is_some_and(|t| t.same(whole))
                    {
                        break;
                    }
                    whole = up;
                }
                let names = match node.field("name") {
                    Some(name) => vec![name.text()],
                    None => names(pattern?),
                };
                Some((names, self.end(file, whole, first_type(whole))))
            }
            _ => None,
        }
    }

    /// The end that waits, of the type or of the function `written` (see [`Search::channel`]).
    fn end(&self, file: usize, written: N<'a>, message: Option<N<'a>>) -> End {
        let channel = self.search.channel(file, written, message);
        let (path, message) = channel.unwrap_or_default();
        let kinds = match kinds_of(&path) {
            0 => QUEUE | BROADCAST | WATCH | ONCE,
            kinds => kinds,
        };
        End { kinds, message }
    }

    /// The sends and the waits in the code `at`, the waits without the ones of a task that it
    /// starts.
    fn ends(&mut self, (file, node): At<'a>) -> Ends {
        let span = span_of(file, node);
        if let Some(known) = self.known.get(&span) {
            return known.clone();
        }
        let mut out = Ends::default();
        let mut todo = vec![(node, false)];
        let whole = node;
        while let Some((node, in_task)) = todo.pop() {
            if !node.same(whole) && (self.stop)(file, node) {
                continue;
            }
            // `parent` looks for the node from the root: ask it one time for each list.
            let is_list = node.kind() == "arguments" && is_of_spawn(node);
            todo.extend(built(node).into_iter().map(|part| {
                let is_given = is_list || part.kind() == "token_tree" && is_text_of_spawn(part);
                (part, in_task || is_given)
            }));
            let ends = self.ends_at(file, node);
            out.sends.extend(ends.sends);
            if !in_task {
                out.waits.extend(ends.waits);
            }
        }
        self.known.insert(span, out.clone());
        out
    }

    fn ends_at(&self, file: usize, name: N<'a>) -> Ends {
        let mut out = Ends::default();
        if !name.is(&["identifier", "field_identifier"]) {
            return out;
        }
        let written = name.text();
        let (sends, waits) = match arguments_of(name) {
            Some(arguments) => kinds_of_method(&written, arguments),
            None => (0, 0),
        };
        if sends | waits != 0 {
            let Some((path, message)) = self.search.end_at(file, name) else {
                return out;
            };
            let of = kinds_of(&path);
            let end = |kinds: u8| End {
                kinds: if of == 0 { kinds } else { of },
                message: message.clone(),
            };
            out.sends.extend((sends != 0).then(|| end(sends)));
            out.waits.extend((waits != 0).then(|| end(waits)));
        } else if let Some(ends) = self.named.get(&written)
            && self.is_read(file, name)
        {
            out.waits.extend(ends.iter().cloned());
        }
        out
    }

    /// The end `name` gives its messages there: `for job in rx`, `rx.await`, `rx.iter()`,
    /// `ReceiverStream::new(rx)`. Not in `rx.recv()`, where the method says it, and not where
    /// another name of the worker gets the end: `keep(rx)`, `Keeper { rx }`.
    fn is_read(&self, file: usize, name: N<'a>) -> bool {
        const HOLDS: [&str; 6] = ["Arc", "Box", "Mutex", "RefCell", "RwLock", "Some"];
        const SAYS_NOTHING: [&str; 8] = [
            "borrow",
            "capacity",
            "clone",
            "close",
            "is_closed",
            "is_empty",
            "len",
            "resubscribe",
        ];
        let of_method = |method: N<'a>| {
            let written = method.text();
            let waits = arguments_of(method).is_some_and(|n| kinds_of_method(&written, n).1 != 0);
            !waits && !SAYS_NOTHING.contains(&written.as_str())
        };
        if in_tokens(name) {
            let next = name.next_sibling();
            return match next
                .filter(|next| next.kind() == ".")
                .and_then(N::next_sibling)
            {
                Some(method) => of_method(method),
                None => true,
            };
        }
        let mut node = match name.kind() {
            "field_identifier" => match name.parent().filter(|p| p.kind() == "field_expression") {
                Some(access) => access,
                None => return false,
            },
            _ => name,
        };
        while let Some(up) = node.parent() {
            let is = |field: &str| up.field(field).is_some_and(|part| part.same(node));
            match up.kind() {
                "reference_expression" | "parenthesized_expression" => node = up,
                "await_expression" => return true,
                "for_expression" | "let_declaration" => return is("value"),
                "field_expression" => {
                    return is("value") && up.field("field").is_some_and(of_method);
                }
                "field_initializer" => {
                    return is("value") && !self.named.contains_key(&text(up.field("field")));
                }
                "arguments" => {
                    let Some(callee) = up.parent().and_then(|call| call.field("function")) else {
                        return true;
                    };
                    let path = callee.text();
                    let holds = path.split("::").any(|part| HOLDS.contains(&part));
                    return !holds && self.search.definitions(file, callee).is_empty();
                }
                _ => return false,
            }
        }
        false
    }

    fn waits(&mut self, reached: &[At<'a>]) -> HashSet<End> {
        let all = reached.iter().flat_map(|&at| self.ends(at).waits);
        all.collect()
    }

    /// See [`Scanner::reach`]: also not into the tasks that the code starts.
    fn not_in_a_task(&self) -> impl Fn(usize, N<'a>) -> bool + 's {
        let stop = self.stop;
        move |file, node| stop(file, node) || is_given_to_spawn(node)
    }

    /// The statements of the function `at` that run after it waits: into `roots`.
    fn after_a_wait(
        &mut self,
        (file, function): At<'a>,
        roots: &mut Vec<At<'a>>,
        seen: &mut HashSet<Span>,
    ) -> HashSet<End> {
        let Some(body) = function
            .field("body")
            .filter(|_| seen.insert(span_of(file, function)))
        else {
            return HashSet::new();
        };
        let statements = built_parts(body);
        for (index, &statement) in statements.iter().enumerate() {
            let at = (file, statement);
            let own = self.ends(at).waits;
            let stop = self.not_in_a_task();
            let reached = self.scanner.reach(&[at], &stop);
            let all = self.waits(&reached);
            if all.is_empty() {
                continue;
            }
            const LOOPS: [&str; 3] = ["for_expression", "loop_expression", "while_expression"];
            if own.is_empty() && !statement.walk().any(|n| n.is(&LOOPS)) {
                // `run(rx).await;`
                let before = roots.len();
                for &called in reached.iter().filter(|(_, f)| f.kind() == "function_item") {
                    self.after_a_wait(called, roots, seen);
                }
                if roots.len() == before {
                    roots.push(at);
                }
            } else {
                roots.push(at);
            }
            roots.extend(statements[index + 1..].iter().map(|&next| (file, next)));
            return all;
        }
        HashSet::new()
    }
}

/// The node is an argument of a `spawn`.
fn is_given_to_spawn(node: N) -> bool {
    match node.kind() {
        "token_tree" => is_text_of_spawn(node),
        _ => node
            .parent()
            .is_some_and(|list| list.kind() == "arguments" && is_of_spawn(list)),
    }
}

/// The arguments of a `spawn`.
fn is_of_spawn(arguments: N) -> bool {
    let name = arguments
        .parent()
        .and_then(|call| Lang::Rust.callee_name(call));
    name.is_some_and(|name| name.starts_with("spawn"))
}

/// The arguments of a `spawn` in the text of a macro.
fn is_text_of_spawn(tokens: N) -> bool {
    let name = tokens.prev_sibling();
    name.is_some_and(|name| spawned(name).is_some())
}
