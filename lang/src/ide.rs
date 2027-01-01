//! What an editor and an agent ask of a worker while it is written: what is wrong, what a name is, what can stand
//! here, where it comes from, another name for it, and the one way to write it.
use crate::{ast, check, fx, gen, lex, mesh, parse, Fault};
use check::{Checker, Mark, HERE};
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// The files of a worker: what is on the disk, with what somebody has open in its place.
pub struct Work { pub dir: PathBuf, pub name: String, pub files: BTreeMap<String, String> }
#[derive(Serialize, Clone, PartialEq, Debug)]
pub struct Problem { pub file: String, pub line: u32, pub column: u32, pub end: u32, pub message: String, #[serde(skip_serializing_if = "String::is_empty")] pub fix: String }
#[derive(Serialize, Clone, PartialEq, Debug)]
pub struct Place { pub file: String, pub line: u32, pub column: u32, pub end: u32 }
#[derive(Serialize, Clone, Debug)]
pub struct Offer { pub label: String, pub kind: String, pub detail: String, #[serde(skip_serializing_if = "String::is_empty")] pub doc: String }
#[derive(Serialize, Clone, Debug)]
pub struct Symbol { pub name: String, pub kind: &'static str, pub place: Place, pub exported: bool }

pub struct Seen { pub problems: Vec<Problem>, pub functions: Vec<Value>, /* the functions of other workers that it observes */ pub observes: Vec<String>, marks: Vec<(String, Mark)>, offers: Vec<Mark> }

impl Work {
    pub fn read(dir: &Path, open: &BTreeMap<String, String>) -> Result<Work, String> {
        let manifest = std::fs::read_to_string(dir.join("iii.worker.yaml")).map_err(|_| format!("{} is not the folder of a worker: it has no iii.worker.yaml\nfix: `iiic new {}`", dir.display(), dir.display()))?;
        let name = manifest.lines().find_map(|l| l.strip_prefix("name:")).map(|n| n.trim().trim_matches('"').to_string()).ok_or("iii.worker.yaml has no `name:`\nfix: add `name: <the worker>`")?;
        crate::edition(&manifest)?;
        let mut files = BTreeMap::new();
        for p in std::fs::read_dir(dir.join("src")).into_iter().flatten().flatten().map(|f| f.path()).filter(|p| p.extension().is_some_and(|e| e == "iii")) {
            files.insert(format!("src/{}", p.file_name().unwrap().to_string_lossy()), std::fs::read_to_string(&p).map_err(|e| format!("{}: {e}", p.display()))?);
        }
        for (f, text) in open { files.insert(f.clone(), text.clone()); }
        Ok(Work { dir: dir.into(), name, files })
    }
    /// Keeps in `mesh/` what the workers say that this one uses and that have no folder beside it, so that a build sees
    /// the same as `look` did. Gives the names of all that it uses.
    pub fn settle(&self, seen: &Seen, live: &[Value]) -> Result<Vec<String>, String> {
        let of = |id: &str| id.split("::").next().unwrap_or_default().to_string();
        let mut used: Vec<String> = seen.functions.iter().flat_map(|f| f["effects"].as_array().into_iter().flatten()).filter_map(|e| Some(of(e["function"].as_str()?))).chain(seen.observes.iter().map(|o| of(o))).collect();
        used.sort();
        used.dedup();
        let up = self.dir.canonicalize().ok().and_then(|d| d.parent().map(Path::to_path_buf)).unwrap_or_default();
        let beside = mesh::Mesh::read(&up, Path::new("/nonexistent"), &self.name)?;
        used.retain(|n| *n != self.name);
        for n in used.iter().filter(|n| !beside.workers().any(|b| b == *n)) {
            let functions: Vec<&Value> = live.iter().filter(|f| of(f["id"].as_str().unwrap_or_default()) == *n).collect();
            if !functions.is_empty() { crate::live::keep(&self.dir, n, &functions)?; }
        }
        Ok(used)
    }
    /// Looks at all of it. `live`: the functions that run now, as `live::entry` has them.
    pub fn look(&self, live: &[Value]) -> Seen {
        let mut out = Seen { problems: vec![], functions: vec![], observes: vec![], marks: vec![], offers: vec![] };
        let (mut items, mut starts, mut base, mut lost) = (vec![], vec![], 0u32, vec![]);
        let mut cut: Vec<(u32, u32)> = vec![];
        for (f, text) in &self.files {
            starts.push((base, f.clone()));
            let read = |t: &str, at: u32| -> Result<Vec<ast::Item>, Fault> {
                let mut toks = lex::lex(t).map_err(|mut f| { f.line += at; f })?;
                crate::shift(&mut toks, at);
                parse::Parser::new(toks).file()
            };
            match read(text, base) {
                Ok(i) => items.extend(i),
                // One thing after the other, so that a line that is not done yet hides nothing else.
                Err(first) => {
                    let mut any = false;
                    for (at, part) in parts(text) {
                        match read(part, base + at) {
                            Ok(i) => items.extend(i),
                            Err(f) => {
                                any = true;
                                out.problems.push(self.problem(&starts, &f));
                                // How it is called can be read all the same, so the others still know it.
                                let w = words(part);
                                let d = w.iter().take_while(|w| !matches!(w.text, "=>")).filter(|w| w.text == "{" && w.line <= w.line).map(|w| w.from).find(|i| read(&format!("{} {{ }}", &part[..*i]), base + at).is_ok());
                                match d.and_then(|i| read(&format!("{} {{ }}", &part[..i]), base + at).ok()) {
                                    Some(i) => { items.extend(i); cut.push((base + at, base + at + part.lines().count() as u32)) }
                                    None => lost.extend(declared(part).map(|d| d.0)),
                                }
                            }
                        }
                    }
                    if !any { out.problems.push(self.problem(&starts, &first)) }
                }
            }
            base += text.lines().count() as u32 + 1;
        }
        let up = self.dir.canonicalize().ok().and_then(|d| d.parent().map(Path::to_path_buf)).unwrap_or_default();
        let mut mesh = match mesh::Mesh::read(&up, &self.dir, &self.name) { Ok(m) => m, Err(m) => { out.problems.push(Problem { file: String::new(), line: 1, column: 1, end: 1, message: m, fix: String::new() }); mesh::Mesh::default() } };
        mesh.live(live);
        let mut c = Checker::new(self.name.clone(), &mesh);
        c.ide = true;
        if let Err(f) = c.program(items) { c.faults.push(f) }
        for f in std::mem::take(&mut c.faults) {
            if f.message == HERE || cut.iter().any(|c| f.line > c.0 && f.line <= c.1) { continue }
            // Of what could not be read, nobody has to hear that it is missing.
            if lost.iter().any(|n| f.message.contains(&format!("`{n}`"))) && f.message.starts_with("there is no") { continue }
            let p = self.problem(&starts, &f);
            if !out.problems.contains(&p) { out.problems.push(p) }
        }
        let at = |l: u32| starts.iter().rev().find(|s| s.0 < l).unwrap_or(&starts[0]).clone();
        if !starts.is_empty() {
            out.marks = std::mem::take(&mut c.marks).into_iter().filter(|m| m.line > 0).map(|mut m| { let (b, f) = at(m.line); m.line -= b; (f, m) }).collect();
        }
        out.offers = std::mem::take(&mut c.offers);
        if out.problems.is_empty() && out.offers.is_empty() && !starts.is_empty() {
            match fx::effects(&c) {
                Ok(fx) => {
                    out.observes = c.observed();
                    if let Value::Array(f) = gen::Gen::new(&c, &fx, false).program().1 { out.functions = f }
                }
                Err(f) => out.problems.push(self.problem(&starts, &f)),
            }
        }
        out
    }
    fn problem(&self, starts: &[(u32, String)], f: &Fault) -> Problem {
        let (b, file) = starts.iter().rev().find(|s| s.0 < f.line).unwrap_or(&starts[0]).clone();
        let line = f.line.max(b + 1) - b;
        let text = self.files[&file].lines().nth(line as usize - 1).unwrap_or("");
        let (what, fix) = f.message.split_once("\nfix: ").unwrap_or((&f.message, ""));
        // The first name that it speaks of and that stands there; else the whole line.
        let named = what.split('`').skip(1).step_by(2).filter(|n| !n.is_empty()).find_map(|n| text.find(n).map(|a| (a, a + n.len())));
        let (a, e) = named.unwrap_or((text.len() - text.trim_start().len(), text.trim_end().len()));
        let col = |i: usize| text[..i].encode_utf16().count() as u32 + 1;
        Problem { file, line, column: col(a), end: col(e.max(a)).max(col(a) + 1), message: what.into(), fix: fix.into() }
    }
    fn at<'a>(&'a self, file: &str, line: u32, column: u32) -> Option<(Vec<Word<'a>>, usize)> {
        let w = words(self.files.get(file)?);
        let i = w.iter().position(|w| w.kind == Kind::Name && w.line == line && w.column <= column && column <= w.column + w.len16())?;
        Some((w, i))
    }
    /// What the name here is: how it is called or its type, and what it does.
    pub fn hover(&self, seen: &Seen, file: &str, line: u32, column: u32) -> Option<(Offer, Place)> {
        let (w, i) = self.at(file, line, column)?;
        let (name, place) = (w[i].text, w[i].place(file));
        let path = path_at(&w, i);
        let dotted = i > 0 && w[i - 1].text == ".";
        let want = if dotted { format!(".{name}") } else { path.clone().unwrap_or(name.into()) };
        let want = if dotted { want } else { imported(&self.files).into_iter().find(|i| i.0 == name).map_or(want, |i| i.1) };
        let plain = |s: &str| s.replace('-', "_");
        let hit = seen.marks.iter().filter(|(f, m)| f == file && plain(&m.name) == plain(&want)).min_by_key(|(_, m)| (m.kind == "bind" && m.line != line, m.line.abs_diff(line) + if m.kind == "bind" && m.line > line { 10000 } else { 0 }));
        let offer = |m: &Mark| Offer { label: name.into(), kind: if m.kind == "bind" { "value".into() } else { m.kind.into() }, detail: m.text.clone(), doc: m.doc.clone() };
        if let Some((_, m)) = hit.filter(|(_, m)| m.line == line || m.kind == "bind") { return Some((offer(m), place)) }
        // A name that an import gives, or one that stands at its own definition.
        if let Some((_, m)) = seen.marks.iter().find(|(_, m)| m.name == want || m.name.ends_with(&format!("::{name}"))) { if !dotted { return Some((offer(m), place)) } }
        if let Some(e) = crate::prelude::entry("", name).or(crate::prelude::entry("type", name)) { return Some((Offer { label: name.into(), kind: "function".into(), detail: format!("{name}{}", e.shape), doc: e.doc.into() }, place)) }
        let (f, d) = self.symbols().into_iter().find(|s| s.name == name).map(|s| (s.place.file.clone(), s))?;
        let text = self.files[&f].lines().nth(d.place.line as usize - 1)?.trim_end_matches('{').trim().to_string();
        Some((Offer { label: name.into(), kind: d.kind.into(), detail: text, doc: doc_above(&self.files[&f], d.place.line) }, place))
    }
    /// What can stand at a place, which is between two letters: column 1 is before the first.
    pub fn complete(&self, live: &[Value], file: &str, line: u32, column: u32) -> Vec<Offer> {
        let Some(text) = self.files.get(file) else { return vec![] };
        let Some(at) = offset(text, line, column) else { return vec![] };
        let from = text[..at].rfind(|c: char| !c.is_alphanumeric() && c != '_' && c != '-').map_or(0, |i| i + text[i..].chars().next().unwrap().len_utf8());
        let to = at + text[at..].find(|c: char| !c.is_alphanumeric() && c != '_').unwrap_or(text.len() - at);
        let before = &text[..from];
        let here = before[before.rfind('\n').map_or(0, |i| i + 1)..].to_string();
        let up = self.dir.canonicalize().ok().and_then(|d| d.parent().map(Path::to_path_buf)).unwrap_or_default();
        let mut mesh = mesh::Mesh::read(&up, &self.dir, &self.name).unwrap_or_default();
        mesh.live(live);
        let far = |w: &str, whole: bool| -> Vec<Offer> {
            let mut c = Checker::new(self.name.clone(), &mesh);
            mesh.functions.keys().filter_map(|id| id.strip_prefix(&format!("{w}::")).map(|n| (n, id))).map(|(n, id)| { let (detail, doc) = c.told_far(id); Offer { label: if whole { id.clone() } else { n.into() }, kind: "function".into(), detail, doc } }).collect()
        };
        // `state::`
        if let Some(p) = before.strip_suffix("::") {
            let w = &p[p.rfind(|c: char| !c.is_alphanumeric() && c != '_' && c != '-').map_or(0, |i| i + 1)..];
            return far(w, false);
        }
        let t = here.trim_start();
        // `import { | } from state`
        if t.starts_with("import") {
            if t.contains(" from ") { return mesh.workers().map(|w| Offer { label: w.clone(), kind: "worker".into(), detail: "a worker of the mesh".into(), doc: String::new() }).collect() }
            let rest = &text[to..text[to..].find('\n').map_or(text.len(), |i| to + i)];
            return match rest.split_once(" from ") { Some((_, w)) => far(w.trim().trim_matches('"'), false), None => mesh.workers().flat_map(|w| far(w, true)).collect() };
        }
        let mut with = Work { dir: self.dir.clone(), name: self.name.clone(), files: self.files.clone() };
        with.files.insert(file.into(), format!("{before}{HERE}{}", &text[to..]));
        let seen = with.look(live);
        let mut out: Vec<Offer> = seen.offers.iter().map(|m| Offer { label: m.name.clone(), kind: m.kind.into(), detail: m.text.clone(), doc: m.doc.clone() }).collect();
        // `charge({ | })`: what the function wants to know.
        if let Some(id) = called(before) {
            let id = if id.contains("::") { id } else { imported(&self.files).into_iter().find(|i| i.0 == id).map_or(id, |i| i.1) };
            if let Some(f) = mesh.functions.iter().find(|f| f.0.replace('-', "_") == id.replace('-', "_")).map(|f| f.1) {
                let need = f.request.as_ref().map_or(vec![], |r| r["required"].as_array().cloned().unwrap_or_default());
                let mut all: Vec<Offer> = f.request.as_ref().and_then(|r| r["properties"].as_object()).into_iter().flatten().map(|(k, s)| Offer {
                    label: k.clone(), kind: "field".into(), detail: format!("{}{}", s["type"].as_str().unwrap_or("any"), if need.iter().any(|n| n == k) { "" } else { ", optional" }), doc: s["description"].as_str().unwrap_or("").into() }).collect();
                all.append(&mut out);
                out = all;
            }
        }
        out
    }
    /// Where the name here is made. For a function of another worker whose source is beside this one: there.
    pub fn definition(&self, file: &str, line: u32, column: u32) -> Option<Place> {
        let (w, i) = self.at(file, line, column)?;
        let name = w[i].text;
        let far = path_at(&w, i).or_else(|| imported(&self.files).into_iter().find(|i| i.0 == name).map(|i| i.1));
        if let Some((worker, f)) = far.as_deref().and_then(|p| p.split_once("::")) {
            let dir = self.dir.canonicalize().ok()?.parent()?.join(worker);
            let other = Work::read(&dir, &BTreeMap::new()).ok()?;
            let s = other.symbols().into_iter().find(|s| s.exported && s.name.replace('-', "_") == f.replace('-', "_"))?;
            return Some(Place { file: format!("../{worker}/{}", s.place.file), ..s.place });
        }
        if let Some((_, p)) = self.local(file, line, name) { return Some(p) }
        self.symbols().into_iter().find(|s| s.name == name).map(|s| s.place)
    }
    /// The function around a line, as the words in it, and where it makes a name.
    fn local(&self, file: &str, line: u32, name: &str) -> Option<((u32, u32), Place)> {
        let text = self.files.get(file)?;
        let (from, part) = parts(text).into_iter().rev().find(|p| p.0 < line)?;
        let to = from + part.lines().count() as u32;
        let w: Vec<Word> = words(text).into_iter().filter(|w| w.line > from && w.line <= to).collect();
        if !part.lines().any(|l| ["fn ", "export fn ", "test "].iter().any(|s| l.starts_with(s)) || l.contains("~>")) { return None }
        // After `const`, `let`, `for` or `using`; a parameter; or a part of a pattern or a lambda.
        let makes = |i: usize| w[i].text == name && w[i].kind == Kind::Name && (i > 0 && matches!(w[i - 1].text, "const" | "let" | "for" | "using" | "mut")
            || w.get(i + 1).is_some_and(|n| matches!(n.text, "=>"))
            || i > 0 && matches!(w[i - 1].text, "(" | ",") && w.get(i + 1).is_some_and(|n| matches!(n.text, ":" | ")" | ",")) && closes(&w, i).is_some_and(|c| w.get(c + 1).is_some_and(|n| matches!(n.text, "=>" | ":" | "{" | "if" | "=" | "throws"))));
        (0..w.len()).filter(|i| makes(*i)).filter(|i| w[*i].line <= line).next_back().or((0..w.len()).find(|i| makes(*i))).map(|i| ((from, to), w[i].place(file)))
    }
    pub fn symbols(&self) -> Vec<Symbol> {
        let mut out = vec![];
        for (f, text) in &self.files {
            for (at, part) in parts(text) {
                for (name, kind, line, column, exported) in declared(part).map(|d| (d.0, d.1, d.2, d.3, d.4)) {
                    let end = column + name.encode_utf16().count() as u32;
                    out.push(Symbol { name, kind, place: Place { file: f.clone(), line: at + line, column, end }, exported });
                }
            }
        }
        out
    }
    /// Every place of the name here.
    pub fn places(&self, file: &str, line: u32, column: u32) -> Vec<Place> {
        let Some((w, i)) = self.at(file, line, column) else { return vec![] };
        let name = w[i].text.to_string();
        if i > 0 && w[i - 1].text == "." && !self.symbols().iter().any(|s| s.name == name && s.kind == "function") { return vec![] }
        let of = |f: &str, text: &str, from: u32, to: u32, fields: bool| -> Vec<Place> {
            let w = words(text);
            (0..w.len()).filter(|i| w[*i].text == name && w[*i].kind == Kind::Name && w[*i].line > from && w[*i].line <= to && (fields || *i == 0 || w[i - 1].text != ".") && path_at(&w, *i).is_none()
                // `{ name: value }` and the name of a field in a type is not this name.
                && !(w.get(i + 1).is_some_and(|n| n.text == ":") && *i > 0 && matches!(w[i - 1].text, "{" | ",") && opens(&w, *i).is_some_and(|o| w[o].text == "{"))).map(|i| w[i].place(f)).collect()
        };
        if let Some(((from, to), _)) = self.local(file, line, &name) { return of(file, &self.files[file], from, to, false) }
        if !self.symbols().iter().any(|s| s.name == name) && !imported(&self.files).iter().any(|i| i.0 == name) { return vec![] }
        self.files.iter().flat_map(|(f, t)| of(f, t, 0, u32::MAX, true)).collect()
    }
    /// The files with another name for what stands here. It is refused when the worker is not the same afterwards.
    pub fn rename(&self, live: &[Value], file: &str, line: u32, column: u32, new: &str) -> Result<BTreeMap<String, String>, String> {
        if new.is_empty() || !new.chars().all(|c| c.is_alphanumeric() || c == '_') || new.starts_with(|c: char| c.is_ascii_digit()) { return Err(format!("`{new}` can not be a name\nfix: use letters, digits and `_`, and start with a letter")) }
        let (w, i) = self.at(file, line, column).ok_or("there is no name here")?;
        let old = w[i].text.to_string();
        if let Some(s) = self.symbols().iter().find(|s| s.name == old && s.exported && s.kind != "type" && self.local(file, line, &old).is_none()) {
            return Err(format!("`{}` is called by its name over the mesh, so another name breaks who calls it\nfix: write `export fn {new} as \"{old}\"`, which keeps the name for the others", s.name));
        }
        let was = self.look(live);
        if let Some(p) = was.problems.first() { return Err(format!("{}:{}: {}\nfix: put this right first, so that a new name can be checked", p.file, p.line, p.message)) }
        let places = self.places(file, line, column);
        if places.is_empty() { return Err(format!("`{old}` is not a name that this worker gives\nfix: rename a value, a function, a type or a resource of it")) }
        let mut changed = BTreeMap::new();
        for (f, text) in &self.files {
            let mut out = text.clone();
            let w = words(text);
            for p in places.iter().filter(|p| p.file == *f).rev() {
                let i = w.iter().position(|w| w.line == p.line && w.column == p.column).unwrap();
                // `{ name }` stands for `{ name: name }`.
                let short = i > 0 && matches!(w[i - 1].text, "{" | ",") && w.get(i + 1).is_some_and(|n| matches!(n.text, "}" | ",")) && opens(&w, i).is_some_and(|o| w[o].text == "{" && !(o > 0 && w[o - 1].text == "import"));
                let import = opens(&w, i).is_some_and(|o| o > 0 && w[o - 1].text == "import") && w.get(i.wrapping_sub(1)).is_some_and(|p| p.text != "as");
                let text = if short { format!("{old}: {new}") } else if import { format!("{old} as {new}") } else { new.into() };
                out.replace_range(w[i].from..w[i].from + w[i].text.len(), &text);
            }
            if out != *text { changed.insert(f.clone(), out); }
        }
        let mut files = self.files.clone();
        files.extend(changed.clone());
        let now = Work { dir: self.dir.clone(), name: self.name.clone(), files }.look(live);
        if let Some(p) = now.problems.first() { return Err(format!("with the name `{new}` the worker is not right any more: {}:{}: {}\nfix: take a name that is not in use here", p.file, p.line, p.message)) }
        let shape = |s: &Seen| s.functions.iter().map(|f| json!([f["id"], f["request"], f["response"], f["effects"], f["error_codes"]])).collect::<Vec<_>>();
        if shape(&was) != shape(&now) && !self.symbols().iter().any(|s| s.name == old && s.kind != "function" && s.kind != "const") { return Err(format!("with the name `{new}` the worker does something else\nfix: take a name that is not in use here")) }
        Ok(changed)
    }
}

/// In plain words, what a function can change or look at outside of itself.
pub fn touches(effects: &[Value]) -> Vec<String> {
    let mut out: Vec<String> = vec![];
    for e in effects {
        let (kind, name) = (e["kind"].as_str().unwrap_or(""), e["name"].as_str().unwrap_or(""));
        let place = &e["place"];
        if name.ends_with("Iii_config") { if !out.iter().any(|o| o == "reads its settings") { out.push("reads its settings".into()) } continue }
        let at = place["memory"].as_str().map(|_| format!("`{}` in the memory of its worker", name.split(':').next_back().unwrap_or(name)))
            .or(place["protocol"].as_str().map(|way| match place["listen"].as_str() {
                Some(at) => format!("who connects to {at} ({way})"),
                None => format!("`{}` over {way}{}", name.split(':').next_back().unwrap_or(name), match (place["host"].as_str().or(place["socket"].as_str()), &place["port"]) { (Some(h), Value::Number(p)) => format!(", at {h}:{p}"), (Some(h), _) => format!(", at {h}"), _ => String::new() }),
            }))
            .or(place["file"].as_str().map(|f| format!("the file {f}"))).or(place["folder"].as_str().map(|f| format!("the folder {f}")))
            .unwrap_or_else(|| if name.is_empty() { "something that nobody names".into() } else { format!("`{name}`") });
        let text = match kind {
            "call" => format!("calls `{}`", e["function"].as_str().unwrap_or(name)),
            "observe" => format!("observes `{}`", e["function"].as_str().unwrap_or(name)),
            "read" | "get" => format!("reads {at}"),
            "write" | "set" | "delete" => format!("changes {at}"),
            "unknown" => {
                let f = e["function"].as_str().unwrap_or("?");
                out.retain(|o| *o != format!("calls `{f}`"));
                format!("calls `{f}`, and nobody says what that touches")
            }
            k => format!("{k} {at}"),
        };
        if out.iter().any(|o| *o == text || o.strip_suffix(", and nobody says what that touches") == Some(&text)) { continue }
        out.push(text)
    }
    out
}

// ── words: the tokens with the place of each, for what works on the text itself
#[derive(PartialEq, Clone, Copy, Debug)]
pub enum Kind { Name, Text, Note, Other }
#[derive(Clone, Copy, Debug)]
pub struct Word<'a> { pub kind: Kind, pub text: &'a str, pub from: usize, pub line: u32, pub column: u32 }
impl Word<'_> {
    fn len16(&self) -> u32 { self.text.encode_utf16().count() as u32 }
    fn place(&self, file: &str) -> Place { Place { file: file.into(), line: self.line, column: self.column, end: self.column + self.len16() } }
}
/// Without the notes, which are for [`fmt`].
pub fn words(text: &str) -> Vec<Word<'_>> { all_words(text).into_iter().filter(|w| w.kind != Kind::Note).collect() }
fn all_words(text: &str) -> Vec<Word<'_>> {
    let (mut out, mut i) = (vec![], 0);
    scan(text, &mut i, &mut out, false);
    // Lines and columns, in one walk.
    let (mut line, mut start, mut at) = (1, 0, 0);
    for w in &mut out {
        for (k, c) in text[at..w.from].char_indices() { if c == '\n' { line += 1; start = at + k + 1 } }
        at = w.from;
        (w.line, w.column) = (line, text[start..w.from].encode_utf16().count() as u32 + 1);
    }
    out
}
/// `inner`: the code in a text, up to the `}` that ends it.
fn scan<'a>(t: &'a str, i: &mut usize, out: &mut Vec<Word<'a>>, inner: bool) {
    let b = t.as_bytes();
    let mut depth = 0;
    let put = |out: &mut Vec<Word<'a>>, kind, a: usize, e: usize| out.push(Word { kind, text: &t[a..e], from: a, line: 0, column: 0 });
    while *i < b.len() {
        let s = *i;
        match b[s] {
            b' ' | b'\t' | b'\r' | b'\n' => *i += 1,
            b'/' if b[s..].starts_with(b"//") => { *i = t[s..].find('\n').map_or(b.len(), |n| s + n); put(out, Kind::Note, s, *i) }
            b'r' if matches!(b.get(s + 1), Some(b'"' | b'`')) => { let q = b[s + 1]; *i = s + 2; while *i < b.len() && b[*i] != q { *i += 1 } *i = (*i + 1).min(b.len()); put(out, Kind::Text, s, *i) }
            q @ (b'"' | b'`') => {
                *i += 1;
                let mut from = s;
                while *i < b.len() && b[*i] != q {
                    if b[*i] == b'\\' { *i += 2; continue }
                    if b[*i..].starts_with(b"${") { *i += 2; put(out, Kind::Text, from, *i); scan(t, i, out, true); from = (*i).min(b.len()); continue }
                    if b[*i] == b'\n' && q == b'"' { break }
                    *i += 1;
                }
                *i = (*i + 1).min(b.len());
                while !t.is_char_boundary(*i) { *i += 1 }
                put(out, Kind::Text, from, *i);
            }
            c if c.is_ascii_alphabetic() || c == b'_' || c >= 0x80 => { *i = s + t[s..].find(|c: char| !c.is_alphanumeric() && c != '_').unwrap_or(b.len() - s).max(1); while !t.is_char_boundary(*i) { *i += 1 } put(out, Kind::Name, s, *i) }
            c if c.is_ascii_digit() => { *i = s + t[s..].find(|c: char| !c.is_alphanumeric() && c != '_' && c != '.').unwrap_or(b.len() - s); while t[s..*i].ends_with('.') || t[s..*i].contains("..") { *i = s + t[s..*i].rfind('.').unwrap() } put(out, Kind::Other, s, *i) }
            c => {
                if inner && c == b'}' && depth == 0 { return }
                depth += (c == b'{') as i32 - (c == b'}') as i32;
                let n = ["...", "|>", "~>", "?>", "=>", "<<", ">>", "<=", ">=", "==", "!=", "&&", "||", "::", "..", "+=", "-=", "*=", "/=", "%="].iter().find(|o| t[s..].starts_with(**o)).map_or(1, |o| o.len());
                *i += n;
                put(out, Kind::Other, s, *i);
            }
        }
    }
}
fn opens(w: &[Word], i: usize) -> Option<usize> {
    let mut d = 0;
    (0..i).rev().find(|k| { match w[*k].text { ")" | "]" | "}" => d += 1, "(" | "[" | "{" => { if d == 0 { return true } d -= 1 } _ => {} } false })
}
fn closes(w: &[Word], i: usize) -> Option<usize> {
    let mut d = 0;
    (i..w.len()).find(|k| { match w[*k].text { "(" | "[" | "{" => d += 1, ")" | "]" | "}" => { if d == 0 { return true } d -= 1 } _ => {} } false })
}
/// `state::get`, when the word is a part of it.
fn path_at(w: &[Word], i: usize) -> Option<String> {
    let (mut a, mut e) = (i, i);
    while a >= 2 && w[a - 1].text == "::" { a -= 2; while a >= 2 && w[a - 1].text == "-" && w[a].from == w[a - 1].from + 1 { a -= 2 } }
    while e + 2 < w.len() && (w[e + 1].text == "::" || w[e + 1].text == "-" && w[e + 1].from == w[e].from + w[e].text.len() && w[e + 2].from == w[e + 1].from + 1 && w[a..=e].iter().any(|w| w.text == "::")) { e += 2 }
    (a != e && w[a..=e].iter().any(|w| w.text == "::")).then(|| w[a..=e].iter().map(|w| w.text).collect())
}
/// The name in this worker, and what it is over the mesh.
fn imported(files: &BTreeMap<String, String>) -> Vec<(String, String)> {
    let mut out = vec![];
    for t in files.values() {
        let w = words(t);
        for i in (0..w.len()).filter(|i| w[*i].text == "import" && w.get(i + 1).is_some_and(|n| n.text == "{")) {
            let Some(c) = closes(&w, i + 2) else { continue };
            let Some(from) = w.get(c + 2).filter(|_| w[c + 1].text == "from") else { continue };
            let mut worker = from.text.trim_matches('"').to_string();
            let mut k = c + 3;
            while w.get(k).is_some_and(|d| d.text == "-" && d.from == w[k - 1].from + w[k - 1].text.len()) { worker += "-"; worker += w.get(k + 1).map_or("", |w| w.text); k += 2 }
            let mut k = i + 2;
            while k < c {
                let n = w[k].text;
                let b = if w[k + 1].text == "as" { k += 2; w[k].text } else { n };
                out.push((b.to_string(), format!("{worker}::{n}")));
                k += 1;
                if w[k].text == "," { k += 1 }
            }
        }
    }
    out
}
/// The function whose arguments are written at the end of this text.
fn called(before: &str) -> Option<String> {
    let w = words(before);
    let mut o = opens(&w, w.len())?;
    if w[o].text == "{" && o > 0 && w[o - 1].text == "(" { o -= 1 }
    if w[o].text != "(" || o == 0 || w[o - 1].kind != Kind::Name { return None }
    Some(path_at(&w[..o], o - 1).unwrap_or(w[o - 1].text.into()))
}
fn offset(text: &str, line: u32, column: u32) -> Option<usize> {
    let start = if line == 1 { 0 } else { text.match_indices('\n').nth(line as usize - 2)?.0 + 1 };
    let mut n = 1;
    for (i, c) in text[start..].char_indices() { if n >= column || c == '\n' { return Some(start + i) } n += c.len_utf16() as u32 }
    Some(text.len())
}
fn doc_above(text: &str, line: u32) -> String {
    let l: Vec<&str> = text.lines().collect();
    let mut a = line as usize - 1;
    while a > 0 && l[a - 1].trim_start().starts_with("///") { a -= 1 }
    l[a..line as usize - 1].iter().map(|l| l.trim_start().trim_start_matches('/').trim()).collect::<Vec<_>>().join("\n")
}
/// The things at the left of a file, each with its notes above, and how many lines are before it.
fn parts(text: &str) -> Vec<(u32, &str)> {
    let mut cuts: Vec<(u32, usize)> = vec![];
    let (mut at, mut note) = (0, false);
    for (n, l) in text.split_inclusive('\n').enumerate() {
        let starts = l.chars().next().is_some_and(|c| !c.is_whitespace() && !"})]|.?&+-*".contains(c));
        let is_note = l.starts_with("//");
        if starts && !note { cuts.push((n as u32, at)) }
        note = is_note;
        at += l.len();
    }
    (0..cuts.len()).map(|i| (cuts[i].0, &text[cuts[i].1..cuts.get(i + 1).map_or(text.len(), |c| c.1)])).collect()
}
/// What a part gives a name to: the name, what it is, where, and whether others see it.
fn declared(part: &str) -> impl Iterator<Item = (String, &'static str, u32, u32, bool)> {
    let w = words(part);
    let e = w.first().is_some_and(|w| w.text == "export") as usize;
    let kind = match w.get(e).map_or("", |w| w.text) { "fn" => "function", "event" => "event", "type" => "type", "enum" => "enum", "const" => "const", "resource" => "resource", "config" => "config", "test" => "test", _ => "" };
    let n = if kind == "config" { w.get(e) } else { w.get(e + 1) };
    n.filter(|n| !kind.is_empty() && (n.kind == Kind::Name || kind == "test")).map(|n| (n.text.trim_matches('"').to_string(), kind, n.line, n.column, e == 1)).into_iter()
}

// ── the one way to write it
/// Two spaces for each level, one empty line at most, no space at the end of a line, and one space around what stands
/// between two values. Where a line ends stays as it was written.
pub fn format(text: &str) -> Result<String, String> {
    let toks = |t: &str| lex::lex(t).map(|t| t.into_iter().filter(|t| t.0 != lex::Tok::Nl).map(|t| strip(t.0)).collect::<Vec<_>>()).map_err(|f| format!("line {}: {}", f.line, f.message));
    let was = toks(text)?;
    let all = all_words(text);
    let lines: Vec<&str> = text.split('\n').collect();
    let mut out = String::with_capacity(text.len() + 64);
    // For each open bracket: how far in the line stands that opened it, and whether it was the last of its line.
    let (mut open, mut empty, mut k, mut more): (Vec<(usize, usize)>, _, _, bool) = (vec![], 0, 0, false);
    let mut inside = vec![false; lines.len() + 1]; // a line that starts in a text
    for w in all.iter().filter(|w| w.kind == Kind::Text) { for i in 1..=w.text.matches('\n').count() { inside[w.line as usize - 1 + i] = true } }
    for (n, l) in lines.iter().enumerate() {
        let from = k;
        while k < all.len() && all[k].line == n as u32 + 1 { k += 1 }
        let w = &all[from..k];
        if inside[n] { out += l; out.push('\n'); track(w, &mut open, 0, n); empty = 0; continue }
        if l.trim().is_empty() { empty += 1; continue }
        if empty > 0 && !out.is_empty() && !out.ends_with("{\n") && !matches!(w[0].text, "}" | ")" | "]") { out.push('\n') }
        empty = 0;
        let closing = w.iter().take_while(|w| matches!(w.text, "}" | ")" | "]")).count();
        let level = if closing > 0 { open.get(open.len().wrapping_sub(closing)).map_or(0, |o| o.0) } else {
            let base = open.last().map_or(0, |o| o.0 + 1);
            let first = w[0].text;
            base + (w[0].kind != Kind::Note && (matches!(first, "." | "|>" | "?>" | "~>" | "&&" | "||" | "+" | "*" | "/" | "==" | "<=" | ">=" | "!=" | "throws" | "description" | "effects" | "execution") && !(matches!(first, "throws" | "description" | "effects" | "execution") && !open.is_empty()) || more)) as usize
        };
        for _ in 0..level { out += "  " }
        out += &spaced(l, w);
        out.push('\n');
        track(w, &mut open, level, n);
        more = w.iter().rev().find(|w| w.kind != Kind::Note).is_some_and(|w| w.kind == Kind::Other && matches!(w.text, "=" | "&&" | "||" | "+" | "*" | "/" | "==" | "|>" | "=>" | "|"));
    }
    let out = out.trim_end().to_string() + "\n";
    // It is the same program, or it is not written.
    if toks(&out).ok() != Some(was) { return Err("this file can not be written in the one way without a change of what it says, which is a bug of `iiic fmt`".into()) }
    Ok(out)
}
fn strip(t: lex::Tok) -> lex::Tok {
    match t { lex::Tok::Str(p) => lex::Tok::Str(p.into_iter().map(|p| match p { lex::Part::Code(c) => lex::Part::Code(c.into_iter().map(|t| (strip(t.0), 0)).collect()), p => p }).collect()), t => t }
}
fn track(w: &[Word], open: &mut Vec<(usize, usize)>, level: usize, line: usize) {
    for w in w.iter().filter(|w| w.kind == Kind::Other) { match w.text { "{" | "(" | "[" => {
        // `f({` goes in one level, not two.
        let l = if open.last().is_some_and(|o| o.1 == line) { open.last().unwrap().0 } else { level };
        open.push((l, line)) } "}" | ")" | "]" => { open.pop(); } _ => {} } }
}
/// One line with the spaces between its words as they should be. In a text nothing moves.
fn spaced(l: &str, w: &[Word]) -> String {
    let mut out = String::with_capacity(l.len() + 8);
    let mut text = false; // in `"..${`, whose words stay as they are
    for (i, x) in w.iter().enumerate() {
        if i > 0 {
            let p = &w[i - 1];
            let end = p.from + p.text.len();
            let gap = x.from.saturating_sub(end);
            let wide = |t: &str| matches!(t, "=" | "==" | "!=" | "=>" | "|>" | "~>" | "?>" | "&&" | "||" | "+=" | "-=" | "*=" | "/=" | "%=" | "+" | "*" | "/" | "%");
            let n = if text || x.kind == Kind::Text && !x.text.starts_with(['"', '`', 'r']) { gap }
                else if x.kind == Kind::Note { gap.max(1) }
                else if i > 1 && w[i - 2].text == "fn" && p.kind == Kind::Other { 0 }
                else if p.text == "fn" { 1 }
                else if x.text == "," || x.text == ":" { 0 }
                else if p.text == "," || p.text == ":" && x.kind != Kind::Other { 1 }
                else if (wide(p.text) || wide(x.text)) && x.kind != Kind::Note { 1 }
                else if matches!(p.text, "(" | "[") || matches!(x.text, ")" | "]") { 0 }
                else { gap.min(1) };
            for _ in 0..n { out.push(' ') }
        }
        // In a text with code in it: from `"..${` to `}.."`.
        if x.kind == Kind::Text { text = x.text.ends_with("${") }
        out += x.text.trim_end_matches(['\r', ' ']).get(..).filter(|_| x.kind == Kind::Note).unwrap_or(x.text).split('\n').next().unwrap();
    }
    out
}
pub fn fmt(what: &[&Path], check: bool) -> Result<(), String> {
    let mut files = vec![];
    for p in what {
        if p.is_file() { files.push(p.to_path_buf()) } else { files.extend(std::fs::read_dir(p.join("src")).map_err(|e| format!("{}/src: {e}", p.display()))?.flatten().map(|f| f.path()).filter(|p| p.extension().is_some_and(|e| e == "iii"))) }
    }
    files.sort();
    let mut other = vec![];
    for f in files {
        let text = std::fs::read_to_string(&f).map_err(|e| format!("{}: {e}", f.display()))?;
        let new = format(&text).map_err(|m| format!("{}: {m}", f.display()))?;
        if new == text { continue }
        other.push(f.display().to_string());
        if !check { std::fs::write(&f, new).map_err(|e| format!("{}: {e}", f.display()))? }
    }
    if check && !other.is_empty() { return Err(format!("these are not written in the one way: {}\n  fix: `iiic fmt`", other.join(", "))) }
    if !check { for o in other { println!("{o}") } }
    Ok(())
}
/// The folder of a new worker, ready to run. Nothing that is there is written over.
pub fn new(dir: &Path, name: Option<&str>) -> Result<Vec<String>, String> {
    let name = name.or(dir.file_name().and_then(|n| n.to_str())).unwrap_or("worker");
    if name.is_empty() || !name.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-') { return Err(format!("`{name}` can not be the name of a worker\nfix: use small letters, digits and `-`")) }
    if dir.join("iii.worker.yaml").exists() { return Err(format!("there is a worker in {} already\nfix: take another folder", dir.display())) }
    let files = [
        ("iii.worker.yaml", format!("iii: v1\nname: {name}\nlanguage: iii\nedition: 1\ndeploy: binary\nbin: build/{name}\ndescription: Says hello.\nscripts:\n  build: iiic build .\n  start: ./build/{name}\n")),
        ("src/main.iii", "/// Greets somebody by name.\nexport fn hello(name: String): String = \"hello, ${name}\"\n\ntest \"it greets\" {\n  expect hello(\"Ada\") == \"hello, Ada\"\n}\n".into()),
        (".gitignore", "build/\n".into()),
    ];
    if let Some(f) = files.iter().find(|f| dir.join(f.0).exists()) { return Err(format!("{} is there already\nfix: take an empty folder", dir.join(f.0).display())) }
    std::fs::create_dir_all(dir.join("src")).map_err(|e| format!("{}: {e}", dir.display()))?;
    for (f, t) in &files { std::fs::write(dir.join(f), t).map_err(|e| format!("{f}: {e}"))? }
    Ok(files.iter().map(|f| f.0.to_string()).collect())
}
/// The language, in parts: what is written in `learn.md`, and what the values of each type can do.
pub fn learn(topic: Option<&str>) -> Result<String, String> {
    const TEXT: &str = include_str!("learn.md");
    let parts: Vec<(&str, &str)> = TEXT.split("\n# ").filter_map(|p| p.trim_start_matches("# ").split_once('\n')).collect();
    let kinds = ["String", "List", "Map", "Set", "Option", "Json", "Int", "Float", "Number", "Decimal", "Bytes", "Stream"];
    let Some(t) = topic else {
        return Ok(format!("{}\nEach of these has its methods: {}. `functions`: what stands alone.", parts.iter().map(|(n, t)| format!("{n}: {}\n", t.trim().lines().next().unwrap_or(""))).collect::<String>(), kinds.join(", ")));
    };
    if let Some(p) = parts.iter().find(|p| p.0 == t) { return Ok(p.1.trim().into()) }
    let on = if t == "functions" { "" } else { t };
    let all: String = crate::prelude::names(on).map(|e| format!("{}{}{}{}\n  {}\n", e.on, if on.is_empty() { "" } else { "." }, e.name, e.shape, e.doc)).collect();
    if all.is_empty() || on == "type" { return Err(format!("there is nothing about `{t}`\nfix: one of {}, {}, functions", parts.iter().map(|p| p.0).collect::<Vec<_>>().join(", "), kinds.join(", "))) }
    Ok(all)
}
