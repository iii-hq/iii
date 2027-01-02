//! The other workers: each has an `interface.json` with the types, the errors and the effects of its functions.
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::Path;

#[derive(Default)]
pub struct Mesh {
    pub functions: BTreeMap<String, Remote>,
    names: Vec<String>,
    /// By worker: the types that it exports by themselves.
    pub types: BTreeMap<String, Value>,
    /// The folder of the worker itself.
    pub home: std::path::PathBuf,
}
pub struct Remote {
    pub request: Option<Value>,
    pub response: Option<Value>,
    pub codes: Vec<String>,
    /// What an observer of it can ask for.
    pub args: Option<Value>,
    /// Without `args` it takes none. An older file does not say.
    pub whole: bool,
    payloads: Vec<Value>,
    pub grade: String,
    pub doc: String,
    pub laws: Vec<String>,
    /// `None` where nobody knows.
    pub effects: Option<Vec<Value>>,
    /// Two calls at one moment with the same input have the same answer: no clock and nothing random is in it.
    pub alike: bool,
}
impl Remote {
    /// It changes nothing, and somebody stands behind that.
    pub fn only_reads(&self) -> bool {
        matches!(self.grade.as_str(), "declared" | "confirmed" | "enforced" | "proven")
            && self.effects.as_ref().is_some_and(|e| e.iter().all(|i| matches!(i["kind"].as_str(), Some("read" | "get" | "call"))))
    }
}
/// The grade of a function from what its compiler did: the rule of the engine (`iii-fx-policy`), for each language.
fn earned(f: &Value) -> &str {
    let order = ["unknown", "self-declared", "declared", "confirmed", "enforced", "proven"];
    let stated = f["grade"].as_str();
    if !f["effects"].is_array() { return "unknown" }
    let by = &f["earned_by"];
    // A file of an older iii has the grade only.
    if !by.is_object() { return stated.unwrap_or("unknown") }
    let n = |a: &str, b: &str| by[a][b].as_u64().unwrap_or(0);
    let whole = by["gaps"].as_array().is_some_and(|g| g.is_empty());
    let ran = n("cases", "all") > 0 && n("cases", "passed") >= n("cases", "all") && n("lines", "all") > 0 && n("lines", "ran") >= n("lines", "all");
    // A condition on a line that ran can still have skipped a call of other code.
    let ran = ran && by["calls"].is_object() && n("calls", "ran") >= n("calls", "all");
    let earned = match by["method"].as_str() {
        Some("compiled" | "proved") if whole => "confirmed",
        Some("tested") if whole && ran => "confirmed",
        Some("compiled" | "proved" | "tested" | "read") => "declared",
        _ => "self-declared",
    };
    let at = |g: &str| order.iter().position(|o| *o == g).unwrap_or(0);
    stated.filter(|s| at(s) < at(earned)).unwrap_or(earned)
}
impl Mesh {
    /// Every folder next to this worker's that has an `interface.json`, or, in a repository of `<worker>/iii`, the same folder
    /// of each other worker, and then what `iiic add` kept in `mesh/` of
    /// workers that have none.
    pub fn read(dir: &Path, of: &Path, own: &str) -> Result<Mesh, String> {
        let mut m = Mesh { home: of.to_path_buf(), ..Mesh::default() };
        let all = |d: &Path| std::fs::read_dir(d).into_iter().flatten().flatten().map(|d| d.path()).collect::<Vec<_>>();
        let beside = all(dir).into_iter().map(|d| d.join("interface.json"));
        let kept = all(&of.join("mesh")).into_iter().filter(|p| p.extension().is_some_and(|e| e == "json"));
        let whole = of.canonicalize().unwrap_or_default();
        let apart = whole.file_name().zip(dir.parent()).map_or(vec![], |(own, above)| all(above).into_iter().map(|d| d.join(own).join("interface.json")).collect());
        for p in beside.chain(apart).chain(kept) {
            let Ok(text) = std::fs::read_to_string(&p) else { continue };
            let v: Value = serde_json::from_str(&text).map_err(|e| format!("{}: {e}", p.display()))?;
            let Some(w) = v["worker"].as_str().filter(|w| *w != own && !m.names.iter().any(|n| n == w)) else { continue };
            m.names.push(w.into());
            if v["types"].is_object() { m.types.insert(w.into(), v["types"].clone()); }
            m.put(v["functions"].as_array().map_or(&[], |v| v));
        }
        m.names.sort();
        Ok(m)
    }
    /// What runs now, for the workers of which there is no file.
    pub fn live(&mut self, functions: &[Value]) {
        let of = |f: &Value| f["id"].as_str().and_then(|i| i.split("::").next()).unwrap_or_default().to_string();
        let new: Vec<Value> = functions.iter().filter(|f| !self.names.contains(&of(f))).cloned().collect();
        for f in &new { let w = of(f); if !self.names.contains(&w) { self.names.push(w) } }
        self.names.sort();
        self.put(&new);
    }
    fn put(&mut self, functions: &[Value]) {
            let m = self;
            for f in functions {
                let Some(id) = f["id"].as_str() else { continue };
                let codes = f["error_codes"].as_array().cloned().unwrap_or_default();
                let some = |k: &str| Some(f[k].clone()).filter(|v| !v.is_null());
                m.functions.insert(id.into(), Remote {
                    request: some("request"),
                    response: some("response"),
                    codes: codes.iter().filter_map(|c| c["code"].as_str().map(Into::into)).collect(),
                    args: some("args"),
                    whole: f["observer_args"].is_boolean(),
                    payloads: codes.iter().map(|c| c["payload"].clone()).collect(),
                    grade: earned(f).into(),
                    laws: f["laws"].as_array().into_iter().flatten().filter_map(|l| l.as_str().map(Into::into)).collect(),
                    effects: f["effects"].as_array().cloned(),
                    alike: f["earned_by"]["varies"] == false,
                    doc: f["description"].as_str().unwrap_or_default().into(),
                });
            }
    }
    pub fn workers(&self) -> impl Iterator<Item = &String> {
        self.names.iter()
    }
    pub fn codes(&self, worker: &str) -> Vec<(String, Value)> {
        let mut v: Vec<(String, Value)> = vec![];
        for (id, f) in &self.functions {
            if id.split("::").next() == Some(worker) {
                for (c, p) in f.codes.iter().zip(&f.payloads) {
                    if !v.iter().any(|x| x.0 == *c) {
                        v.push((c.clone(), p.clone()));
                    }
                }
            }
        }
        v
    }
}
