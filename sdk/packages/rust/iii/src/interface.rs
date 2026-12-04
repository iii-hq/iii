//! The `interface.json` of the worker (Earned Effects, prototype).
//!
//! The boundary test writes the file. It has what each function of the
//! worker does, the grade of the function, and the laws that its author
//! states. The SDK reads the file one time, and sends that list with the
//! registration of each function. The worker writes no code for this.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::OnceLock;

use serde_json::{Value, json};

/// The path of the file. Without this variable, the file is `interface.json`
/// in the folder of the program.
pub const INTERFACE_ENV: &str = "III_INTERFACE";

static FUNCTIONS: OnceLock<HashMap<String, Value>> = OnceLock::new();

fn path() -> Option<PathBuf> {
    match std::env::var_os(INTERFACE_ENV) {
        Some(path) if path.is_empty() => None,
        Some(path) => Some(PathBuf::from(path)),
        None => Some(
            std::env::current_exe()
                .ok()?
                .parent()?
                .join("interface.json"),
        ),
    }
}

/// The list of each function in the text of an `interface.json`:
/// `{function id: {"list", "grade", "laws"}}`.
///
/// The list has the effects of the code of the function. The file also has a
/// copy of what each called function does (`by`): the engine has that from
/// the called function, so the copy stays out. A function with no `effects`
/// is not known, and it gets no list.
fn read(text: &str) -> Result<HashMap<String, Value>, String> {
    let file: Value = serde_json::from_str(text).map_err(|error| error.to_string())?;
    let functions = file
        .get("functions")
        .and_then(Value::as_array)
        .ok_or("the file has no `functions` list")?;
    let mut out = HashMap::new();
    for function in functions {
        let (Some(id), Some(effects)) = (
            function.get("id").and_then(Value::as_str),
            function.get("effects").and_then(Value::as_array),
        ) else {
            continue;
        };
        let list: Vec<&Value> = effects
            .iter()
            .filter(|effect| effect.get("by").is_none())
            .collect();
        out.insert(
            id.to_string(),
            json!({
                "list": list,
                "grade": function.get("grade").cloned().unwrap_or(Value::Null),
                "laws": function.get("laws").cloned().unwrap_or(Value::Null),
            }),
        );
    }
    Ok(out)
}

fn load() -> HashMap<String, Value> {
    let Some(path) = path() else {
        return HashMap::new();
    };
    // No file: the worker registers its functions with no list, as before.
    let Ok(text) = std::fs::read_to_string(&path) else {
        return HashMap::new();
    };
    match read(&text) {
        Ok(functions) => {
            tracing::debug!(path = %path.display(), functions = functions.len(), "effects: read the interface of the worker");
            functions
        }
        Err(error) => {
            tracing::warn!(path = %path.display(), %error, "effects: the interface of the worker is not valid; its functions register with no list");
            HashMap::new()
        }
    }
}

/// What the file says about a function, as the engine reads it:
/// `{"list": [...], "grade": "confirmed", "laws": ["idempotent"]}`.
pub(crate) fn listed(function_id: &str) -> Option<Value> {
    FUNCTIONS.get_or_init(load).get(function_id).cloned()
}

#[cfg(test)]
mod tests {
    use super::*;

    const FILE: &str = r#"{
      "worker": "notes",
      "functions": [
        {
          "id": "notes::delete",
          "grade": "confirmed",
          "laws": [],
          "effects": [
            { "kind": "delete", "name": "notes:Notes", "place": { "memory": "notes" }, "grade": "ran" },
            { "kind": "call", "function": "audit::record", "grade": "seen" },
            { "kind": "write", "name": "audit:AuditLog", "by": "audit::record" }
          ]
        },
        { "id": "notes::save", "grade": "confirmed", "laws": ["idempotent"], "effects": [] },
        { "id": "state::get", "grade": "unknown", "laws": null, "effects": null }
      ]
    }"#;

    #[test]
    fn the_list_of_a_function_has_its_own_effects_its_grade_and_its_laws() {
        let functions = read(FILE).unwrap();
        assert_eq!(
            functions["notes::delete"],
            json!({
                "list": [
                    { "kind": "delete", "name": "notes:Notes", "place": { "memory": "notes" }, "grade": "ran" },
                    { "kind": "call", "function": "audit::record", "grade": "seen" },
                ],
                "grade": "confirmed",
                "laws": [],
            })
        );
        assert_eq!(
            functions["notes::save"],
            json!({ "list": [], "grade": "confirmed", "laws": ["idempotent"] })
        );
    }

    #[test]
    fn a_function_with_no_effects_in_the_file_gets_no_list() {
        assert!(!read(FILE).unwrap().contains_key("state::get"));
    }

    #[test]
    fn a_text_that_is_not_an_interface_is_an_error() {
        assert!(read("not json").is_err());
        assert!(read(r#"{"worker": "notes"}"#).is_err());
    }
}
