//! `iiic add`: what a worker of the running mesh says of itself, kept in `mesh/<worker>.json` of the one that calls
//! it. A build reads only that file, so it gives the same program with and without the engine.
use serde_json::{json, Value};
use std::path::Path;
use std::process::Command;

/// Asks the engine as `iii call` does, which knows where it is and who may ask.
pub fn call(function: &str, data: Value) -> Result<Value, String> {
    let iii = std::env::var("III_CLI").unwrap_or("iii".into());
    let o = Command::new(&iii).args(["call", function, "--no-follow", "--json", &data.to_string()]).output().map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound { format!("`iiic add` asks the engine with `{iii}`, and it is not here\n  fix: install iii, or say where it is in III_CLI") } else { format!("{iii}: {e}") }
    })?;
    if !o.status.success() { return Err(format!("the engine did not answer {function}: {}\n  fix: start it, or set III_URL to the one that runs", String::from_utf8_lossy(&o.stderr).trim())) }
    serde_json::from_slice(&o.stdout).map_err(|e| format!("{function}: {e}"))
}

pub fn add(dir: &Path, names: &[&str], check: bool) -> Result<(), String> {
    if !dir.join("iii.worker.yaml").exists() { return Err(format!("{} is not the folder of a worker: it has no iii.worker.yaml", dir.display())) }
    let at = dir.join("mesh");
    let mut names: Vec<String> = names.iter().map(|n| n.to_string()).collect();
    if names.is_empty() {
        names = std::fs::read_dir(&at).into_iter().flatten().flatten().filter_map(|f| f.file_name().to_str()?.strip_suffix(".json").map(Into::into)).collect();
        if names.is_empty() { return Err("there is nothing to refresh\n  fix: name a worker, as in `iiic add . state`".into()) }
        names.sort();
    }
    let all = call("engine::functions::list", json!({"include_internal": true}))?;
    let rows = all["functions"].as_array().cloned().unwrap_or_default();
    let id = |f: &Value| f["function_id"].as_str().unwrap_or_default().to_string();
    let mut stale = vec![];
    for n in &names {
        let mut ids: Vec<String> = rows.iter().map(id).filter(|i| i.split("::").next() == Some(n)).collect();
        ids.sort();
        ids.dedup();
        if ids.is_empty() {
            let mut have: Vec<String> = rows.iter().filter_map(|f| id(f).split_once("::").map(|p| p.0.to_string())).collect();
            have.sort();
            have.dedup();
            return Err(format!("no worker that runs now has functions `{n}::..`\n  there are: {}", have.join(", ")));
        }
        let mut functions = vec![];
        for some in ids.chunks(32) {
            let r = call("engine::functions::info", json!({"function_ids": some}))?;
            for f in r["functions"].as_array().into_iter().flatten() { functions.push(entry(f)) }
        }
        let (to, text) = file(dir, n, &functions);
        let was = std::fs::read_to_string(&to).unwrap_or_default();
        let known = functions.iter().filter(|f| f["effects"].is_array()).count();
        let what = format!("{} functions, {known} with known effects", functions.len());
        if was == text { println!("{n}: {what}, as before"); continue }
        if check { stale.push(n.clone()); continue }
        std::fs::create_dir_all(&at).and_then(|_| std::fs::write(&to, text)).map_err(|e| format!("{}: {e}", to.display()))?;
        println!("{n}: {what}, in {}", to.display());
    }
    if stale.is_empty() { Ok(()) } else { Err(format!("the mesh is not as `mesh/` says: {}\n  fix: `iiic add {}`, and then `iiic check`", stale.join(", "), dir.display())) }
}
fn file<T: serde::Serialize>(dir: &Path, worker: &str, functions: &[T]) -> (std::path::PathBuf, String) {
    (dir.join("mesh").join(format!("{worker}.json")), serde_json::to_string_pretty(&json!({"schema": "iii.fx/1", "worker": worker, "functions": functions})).unwrap() + "\n")
}
/// Writes it down when it is not there so.
pub fn keep(dir: &Path, worker: &str, functions: &[&Value]) -> Result<(), String> {
    let (to, text) = file(dir, worker, functions);
    if std::fs::read_to_string(&to).is_ok_and(|was| was == text) { return Ok(()) }
    std::fs::create_dir_all(dir.join("mesh")).and_then(|_| std::fs::write(&to, text)).map_err(|e| format!("{}: {e}", to.display()))
}
/// A function as the `interface.json` of its worker has it.
pub fn entry(f: &Value) -> Value {
    let e = &f["effects"];
    let mut o = json!({"id": f["function_id"], "description": f["description"], "request": f["request_schema"], "response": f["response_schema"],
        "earned_by": e["earned_by"], "grade": f["grade"], "laws": e["laws"], "effects": e["list"]});
    if !f["args_format"].is_null() { o["args"] = f["args_format"].clone() }
    o["observer_args"] = (!f["args_format"].is_null()).into();
    let codes: Vec<Value> = e["throws"].as_array().into_iter().flatten().map(|t| json!({"code": t["code"], "payload": t["payload"]})).collect();
    if !codes.is_empty() { o["error_codes"] = codes.into() }
    o.as_object_mut().unwrap().retain(|k, v| !v.is_null() || k == "effects");
    o
}
