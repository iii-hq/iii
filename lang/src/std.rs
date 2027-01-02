//! What every program has: `std.iii`, of which a program reads only the functions that it uses.
use crate::ast::{FnX, Item};
use crate::{lex, parse};
use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

const TEXT: &str = include_str!("std.iii");

pub struct Entry {
    /// `String`, `List`; nothing for what stands alone; `type` for a type.
    pub on: &'static str,
    pub name: &'static str,
    pub doc: &'static str,
    /// What is between its name and its body: `(s: String, by: String): String[]`
    pub shape: &'static str,
    pub builtin: bool,
    text: &'static str,
}
pub fn all() -> &'static [Entry] { &index().0 }
fn index() -> &'static (Vec<Entry>, HashMap<(&'static str, &'static str), usize>) {
    static ALL: OnceLock<(Vec<Entry>, HashMap<(&str, &str), usize>)> = OnceLock::new();
    ALL.get_or_init(|| {
        let (mut v, mut doc, mut at) = (vec![], "", 0);
        let starts = |l: &str| ["fn ", "type ", "enum ", "const "].iter().any(|w| l.starts_with(w));
        let lines: Vec<(usize, &str)> = TEXT.split_inclusive('\n').map(|l| { let a = at; at += l.len(); (a, l.trim_end()) }).collect();
        for (n, (from, l)) in lines.iter().enumerate() {
            if let Some(d) = l.strip_prefix("/// ") { doc = d; continue }
            if !starts(l) { continue }
            // Up to the next line that starts something at the left.
            let to = lines[n + 1..].iter().find(|(_, l)| !l.is_empty() && !l.starts_with([' ', '}'])).map_or(TEXT.len(), |l| l.0);
            let text = TEXT[*from..to].trim_end();
            let (word, rest) = text.split_once(' ').unwrap();
            let end = rest.find(|c: char| !c.is_alphanumeric() && c != '_' && c != '.').unwrap();
            let (on, name) = if word == "fn" { rest[..end].split_once('.').unwrap_or(("", &rest[..end])) } else { ("type", &rest[..end]) };
            let builtin = text.ends_with(" builtin");
            let head = text.lines().next().unwrap();
            let shape = head[word.len() + 1 + end..].trim_end_matches(" builtin");
            let shape = shape.split(" extern ").next().unwrap();
            // The body starts after the type of the answer.
            let close = shape.find(')').map_or(0, |_| { let (mut d, mut e) = (0, 0); for (i, c) in shape.char_indices() { match c { '(' => d += 1, ')' => { d -= 1; if d == 0 { e = i + 1; break } } _ => {} } } e });
            let after = &shape[close..];
            let cut = after.find(" = ").or_else(|| after.strip_suffix(" {").map(|s| s.len())).unwrap_or(after.len());
            v.push(Entry { on, name, doc, shape: if word == "fn" { &shape[..close + cut] } else { shape }, builtin, text });
            doc = "";
        }
        let by = v.iter().enumerate().map(|(i, e)| ((e.on, e.name), i)).collect();
        (v, by)
    })
}
pub fn entry(on: &str, name: &str) -> Option<&'static Entry> {
    let (v, by) = index();
    // The names of a program live shorter than these.
    by.get(&(on, name)).map(|i| &v[*i])
}
/// A type of the library. One whose name a program has taken is written with a `_` more.
pub fn type_named(n: &str) -> Option<&'static Entry> { entry("type", n).or_else(|| entry("type", n.strip_suffix('_')?)) }
pub fn names(on: &str) -> impl Iterator<Item = &'static Entry> + '_ { index().0.iter().filter(move |e| e.on == on && !e.name.ends_with('_')) }
/// Its text, read. The name of a function has its type in front: `List.reverse`.
/// A type of the language whose name is in `taken` is written with a `_` at its end.
pub fn item(e: &Entry, taken: &HashSet<String>) -> Item {
    let plain = if e.on.is_empty() || e.on == "type" { e.text.to_string() } else { e.text.replacen(&format!("{}.", e.on), "", 1) };
    let mut toks = lex::lex(&plain).expect("std.iii");
    fn no_line(t: &mut [(lex::Tok, u32)]) { for (k, l) in t { *l = 0; if let lex::Tok::Str(p) = k { for q in p { if let lex::Part::Code(c) = q { no_line(c) } } } } }
    no_line(&mut toks);
    fn rename(t: &mut [(lex::Tok, u32)], taken: &HashSet<String>) { for (k, _) in t { match k { lex::Tok::Id(n) if taken.contains(n) => n.push('_'), lex::Tok::Str(p) => for q in p { if let lex::Part::Code(c) = q { rename(c, taken) } }, _ => {} } } }
    if !taken.is_empty() { rename(&mut toks, taken) }
    let mut p = parse::Parser::new(toks);
    p.std = true;
    match p.file().unwrap_or_else(|f| panic!("std.iii: {}.{}: {}", e.on, e.name, f.message)).remove(0) {
        Item::Fn(f) => Item::Fn(FnX { name: format!("{}.{}", e.on, e.name), ..f }),
        i => i,
    }
}
/// An expression of this text, as if it stood at this line.
pub fn ex(text: &str, line: u32) -> crate::ast::Ex {
    let mut toks = lex::lex(text).expect("an expression");
    for t in &mut toks { t.1 = line }
    parse::Parser::new(toks).expr().unwrap_or_else(|f| panic!("{text}: {}", f.message))
}

/// What the language comes with, one on a line: `List.reverse(..)`. What is for the library alone ends with `_`.
pub fn library() -> Vec<String> {
    let one = |s: &str| s.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut v: Vec<String> = index().0.iter().filter(|e| !e.name.ends_with('_')).map(|e| match e.on {
        "type" => one(e.text),
        "" => one(&format!("fn {}{}", e.name, e.shape)),
        on => one(&format!("fn {on}.{}{}", e.name, e.shape)),
    }).collect();
    v.sort(); v
}
#[cfg(test)]
mod tests {
    /// The line without the values that its parameters start with.
    fn bare(l: &str) -> String {
        let (mut out, mut deep, mut from) = (String::new(), 0, None);
        for (i, c) in l.char_indices() {
            if from.is_none() && deep > 0 && l[i..].starts_with(" = ") { from = Some(deep) }
            if c == ')' || c == ',' { if from == Some(deep) { from = None } }
            if from.is_none() { out.push(c) }
            match c { '(' => deep += 1, ')' => deep -= 1, _ => {} }
        }
        out
    }
    /// An edition has all of it for ever: a line goes in, and none goes out or becomes another. Only a parameter can get a value
    /// to start with, as each call that there is still fits.
    #[test]
    fn edition_1_has_all_of_it() {
        let now = super::library();
        // What an error says to a person can become clearer. Its name, code and fields stay.
        let plain = |l: &str| l.split(" says ").enumerate().map(|(i, p)| if i == 0 { p.to_string() } else { p[1..].split_once('"').map_or("", |(_, rest)| rest).to_string() }).collect::<String>();
        if std::env::var("III_WRITE").is_ok() { std::fs::write(concat!(env!("CARGO_MANIFEST_DIR"), "/editions/1/library.txt"), now.join("\n") + "\n").unwrap() }
        let gone: Vec<&str> = include_str!("../editions/1/library.txt").lines().filter(|l| !now.iter().any(|n| n == l || plain(n) == plain(l) || bare(n) == *l)).collect();
        assert!(gone.is_empty(), "the library of edition 1 has lost: {gone:#?}");
    }
}
