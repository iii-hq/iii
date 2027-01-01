//! `iiic release`: what a worker says is what others are built against. This looks at what has changed since the
//! last release, and names the callers for whom it does not work any more.
use crate::{build, native::Mode, peek};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::path::Path;

/// What is different for a caller, by function. `stored`: it is not a caller but a file that is there already.
pub struct Change {
    pub of: String,
    pub what: String,
}

fn types(s: &Value) -> Vec<&str> {
    match &s["type"] { Value::String(t) => vec![t], Value::Array(a) => a.iter().filter_map(Value::as_str).collect(), _ => vec![] }
}
fn words(s: &Value) -> String {
    if let Some(t) = s["title"].as_str() { return t.into() }
    match &types(s)[..] {
        [] if s["oneOf"].is_array() || s["anyOf"].is_array() => "one of several".into(),
        [] => "Json".into(),
        t => t.iter().map(|t| match *t { "string" => "String", "integer" => "Int", "number" => "Float", "boolean" => "Bool", "null" => "None", "array" => "a list", "object" => "a record", t => t }).collect::<Vec<_>>().join(" or "),
    }
}
/// Every value of `a` is one of `b`, or what is in the way. In a request `b` is new, in an answer `a` is.
fn fits(a: &Value, b: &Value, at: &str, asked: bool, out: &mut Vec<String>) {
    let here = if at.is_empty() { if asked { "it".to_string() } else { "its answer".into() } } else { format!("`{at}`") };
    let (ta, tb) = (types(a), types(b));
    if b.as_object().is_none_or(|o| o.is_empty()) { return }
    if ta.contains(&"null") && !tb.contains(&"null") && !tb.is_empty() {
        out.push(if asked { format!("{here} can not be None any more") } else { format!("{here} can be None now") });
    }
    let whole = |t: &&str| tb.contains(t) || **t == *"integer" && tb.contains(&"number") || **t == *"null";
    if ta.is_empty() != tb.is_empty() || !ta.iter().all(|t| whole(&t)) {
        let (old, new) = if asked { (a, b) } else { (b, a) };
        out.push(format!("{here} was {} and is {} now", words(old), words(new)));
        return;
    }
    let mut told = false;
    let n = |s: &Value, k: &str| s[k].as_f64();
    for (k, low, is) in [("minimum", true, "or more"), ("exclusiveMinimum", true, "at least more than"), ("maximum", false, "or less"), ("exclusiveMaximum", false, "less than"), ("minLength", true, "characters or more"), ("maxLength", false, "characters or less")] {
        let Some(y) = n(b, k) else { continue };
        let other = match k { "minimum" => n(a, "exclusiveMinimum"), "maximum" => n(a, "exclusiveMaximum"), "exclusiveMinimum" => n(a, "minimum").filter(|v| *v > y), "exclusiveMaximum" => n(a, "maximum").filter(|v| *v < y), _ => None };
        if n(a, k).or(other).is_some_and(|x| if low { x >= y } else { x <= y }) { continue }
        told = true;
        let bound = if is.contains("than") { format!("{} {y}", if low { "more than" } else { "less than" }) } else { format!("{y} {is}") };
        out.push(if asked { format!("{here} has to be {bound} now") } else { format!("{here} is not always {bound} any more") });
    }
    for k in ["pattern", "x-iii-rule"] {
        if !told && b[k].is_string() && a[k] != b[k] {
            told = true;
            let rule = b["x-iii-rule"].as_str().or(b[k].as_str()).unwrap();
            out.push(if asked { format!("`{rule}` has to be true of {here} now") } else { format!("`{rule}` is not always true of {here} any more") });
        }
    }
    let names = |s: &Value| -> Option<BTreeSet<String>> { Some(s["enum"].as_array()?.iter().map(|v| v.as_str().map_or(v.to_string(), Into::into)).collect()) };
    if let Some(y) = names(b) {
        match names(a) {
            None => out.push(format!("{here} is one of {} only", y.into_iter().collect::<Vec<_>>().join(", "))),
            Some(x) => for v in x.difference(&y) { out.push(if asked { format!("{here} can not be {v} any more") } else { format!("{here} can be {v} now") }) },
        }
    }
    if let (Some(x), Some(y)) = (a["oneOf"].as_array(), b["oneOf"].as_array()) {
        let tag = |s: &Value| s["const"].as_str().or(s["required"][0].as_str()).unwrap_or("?").to_string();
        for v in x {
            let t = tag(v);
            match y.iter().find(|w| tag(w) == t) {
                None => out.push(if asked { format!("{here} can not be {t} any more") } else { format!("{here} can be {t} now") }),
                Some(w) if v["const"].is_string() && w["const"].is_string() => {}
                Some(w) => fits(&v["properties"][&t], &w["properties"][&t], &join(at, &t), asked, out),
            }
        }
    }
    if a["items"].is_object() { fits(&a["items"], &b["items"], &format!("{at}[]"), asked, out) }
    if a["x-iii-items"].is_object() { fits(&a["x-iii-items"], &b["x-iii-items"], &format!("{at}[]"), asked, out) }
    if a["additionalProperties"].is_object() && b["additionalProperties"].is_object() { fits(&a["additionalProperties"], &b["additionalProperties"], &format!("{at}[]"), asked, out) }
    let (Some(x), Some(y)) = (a["properties"].as_object(), b["properties"].as_object()) else { return };
    if a.get("x-iii-items").is_some() { return }
    let need = |s: &Value, k: &str| s["required"].as_array().is_some_and(|r| r.iter().any(|v| v == k));
    for (k, v) in y {
        let at = join(at, k);
        match x.get(k) {
            None if need(b, k) => out.push(if asked { format!("`{at}` has to be there now") } else { format!("`{at}` is gone") }),
            None => {}
            Some(u) => {
                if need(b, k) && !need(a, k) { out.push(if asked { format!("`{at}` has to be there now") } else { format!("`{at}` can be missing now") }) }
                fits(u, v, &at, asked, out);
            }
        }
    }
    if asked { for k in x.keys().filter(|k| !y.contains_key(*k)) { out.push(format!("`{}` is not taken any more", join(at, k))) } }
}
fn join(at: &str, k: &str) -> String { if at.is_empty() { k.into() } else { format!("{at}.{k}") } }

pub fn changes(old: &Value, new: &Value) -> Vec<Change> {
    let mut all = vec![];
    let list = |v: &Value, k: &str| v[k].as_array().cloned().unwrap_or_default();
    let (was, is) = (list(old, "functions"), list(new, "functions"));
    for f in &was {
        let id = f["id"].as_str().unwrap_or("?");
        // An observer has no caller.
        if f["request"].is_null() { continue }
        let mut out = vec![];
        match is.iter().find(|g| g["id"] == id) {
            None => out.push("it is gone".into()),
            Some(g) => {
                fits(&f["request"], &g["request"], "", true, &mut out);
                fits(&g["response"], &f["response"], "", false, &mut out);
                let (a, b) = (list(&f["request"], "x-iii-args"), list(&g["request"], "x-iii-args"));
                if out.is_empty() && !b.starts_with(&a) { out.push(format!("its parameters have another order: {}", b.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(", "))) }
                let codes = |f: &Value| list(f, "error_codes").iter().filter_map(|c| c["code"].as_str().map(String::from)).collect::<BTreeSet<_>>();
                for c in codes(g).difference(&codes(f)) { out.push(format!("it can fail with `{c}` now")) }
                for c in list(f, "error_codes") { if let Some(d) = list(g, "error_codes").iter().find(|d| d["code"] == c["code"]) { if c["payload"].is_object() && d["payload"].is_object() { fits(&d["payload"], &c["payload"], c["code"].as_str().unwrap_or(""), false, &mut out) } } }
                for l in list(f, "laws").iter().filter(|l| !list(g, "laws").contains(l)).filter_map(Value::as_str) { out.push(format!("it is not {l} any more, and a caller may count on that")) }
                let acts = |f: &Value| list(f, "effects").iter().filter(|e| !matches!(e["kind"].as_str(), Some("read" | "get" | "call"))).map(|e| format!("{} {}", e["kind"].as_str().unwrap_or("?"), e["name"].as_str().or(e["function"].as_str()).unwrap_or("something"))).collect::<BTreeSet<_>>();
                if acts(f).is_empty() && f["effects"].is_array() { for a in acts(g) { out.push(format!("it only looked, and it does {a} now")) } }
            }
        }
        all.extend(out.into_iter().map(|what| Change { of: id.into(), what }));
    }
    let (was, is) = (list(old, "stored"), list(new, "stored"));
    for s in &was {
        let Some(t) = is.iter().find(|t| t["name"] == s["name"]) else { continue };
        let mut out = vec![];
        fits(&s["schema"], &t["schema"], "", true, &mut out);
        // What is in a file and nobody reads is no harm.
        out.retain(|w| !w.ends_with("is not taken any more"));
        all.extend(out.into_iter().map(|what| Change { of: format!("the files of {}", s["name"].as_str().unwrap_or("?")), what: format!("{what}, and those that are there were written before") }));
    }
    all
}
fn read(p: &Path) -> Option<Value> { serde_json::from_str(&std::fs::read_to_string(p).ok()?).ok() }

/// One line for `check` and `build`.
pub fn note(dir: &Path) {
    let (Some(old), Some(new)) = (read(&dir.join("released.json")), read(&dir.join("interface.json"))) else { return };
    let all = changes(&old, &new);
    if let Some(c) = all.first() {
        println!("  since the last release, {}: {}{}", c.of, c.what, if all.len() > 1 { format!(" (and {} more)", all.len() - 1) } else { String::new() });
    }
}
pub fn release(dir: &Path, anyway: bool) -> Result<(), String> {
    let name = build(dir, Mode::Release)?;
    let mut new = read(&dir.join("interface.json")).ok_or("there is no interface.json")?;
    new.as_object_mut().unwrap().remove("source");
    let put = |new: &Value| std::fs::write(dir.join("released.json"), serde_json::to_string_pretty(new).unwrap() + "\n").map_err(|e| e.to_string());
    let Some(old) = read(&dir.join("released.json")) else {
        put(&new)?;
        println!("{name}: the first release. released.json holds what the next one is compared with; keep it with the code");
        return Ok(());
    };
    let all = changes(&old, &new);
    if all.is_empty() {
        put(&new)?;
        let more = new["functions"].as_array().map_or(0, Vec::len) as i64 - old["functions"].as_array().map_or(0, Vec::len) as i64;
        println!("{name}: released; every caller of the last release goes on working{}", if more > 0 { format!(", {more} new function{}", if more == 1 { "" } else { "s" }) } else { String::new() });
        return Ok(());
    }
    // Who calls what: every worker next to this one, in any language.
    let up = dir.canonicalize().map_err(|e| e.to_string())?;
    let mut near: Vec<_> = std::fs::read_dir(up.parent().unwrap()).map_err(|e| e.to_string())?.flatten().map(|d| d.path()).filter(|p| *p != up).collect();
    near.sort();
    let others: Vec<Value> = near.iter().filter_map(|p| read(&p.join("interface.json"))).filter(|v| v["worker"] != name.as_str()).collect();
    let callers = |id: &str| -> Vec<String> {
        others.iter().flat_map(|v| v["functions"].as_array().cloned().unwrap_or_default()).filter(|f| f["effects"].as_array().is_some_and(|e| e.iter().any(|e| e["kind"] == "call" && e["function"] == id && e["from"].is_null())))
            .filter_map(|f| f["id"].as_str().map(String::from)).collect()
    };
    let (mut text, mut last) = (String::new(), "");
    for c in &all {
        if c.of != last {
            let who = callers(&c.of);
            text += &format!("\n{}{}", c.of, if who.is_empty() { String::new() } else { format!(", which {} call{}", who.join(" and "), if who.len() == 1 { "s" } else { "" }) });
            last = &c.of;
        }
        text += &format!("\n  {}", c.what);
    }
    // The workers of this language say the line.
    let mut lines = String::new();
    for p in near.iter().filter(|p| p.join("src").is_dir()) {
        let uses = others.iter().any(|v| p.file_name().is_some_and(|n| v["worker"] == n.to_string_lossy().as_ref()) && v["functions"].as_array().into_iter().flatten().any(|f| f["effects"].as_array().into_iter().flatten().any(|e| e["function"].as_str().is_some_and(|f| f.starts_with(&format!("{name}::"))))));
        if uses { if let Err(e) = peek(p) { lines += &format!("\n{e}") } }
    }
    if !lines.is_empty() { text += &format!("\n\nThese do not build with it:{lines}") }
    if anyway {
        put(&new)?;
        println!("{name}: released, and it breaks:{text}");
        return Ok(());
    }
    Err(format!("{name}: a caller of the last release does not go on working with this:{text}\n  fix: keep the old function and add a new one next to it, or `iiic release --breaking {}`", dir.display()))
}
pub fn stored(c: &[(String, Value)]) -> Value { c.iter().map(|(n, s)| json!({"name": n, "schema": s})).collect() }
