//! Who says that the compiler made a program: the user whose compiler it is. The ledger of a project is a folder that
//! anything of the user can write, so each line of it is signed with a token that only the user reads, and that no
//! contained worker sees. Compose reads it with `crates/iii-compose-base/src/operator.rs`, which says the same.

use serde_json::Value;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

fn hex(b: &[u8]) -> String { b.iter().map(|b| format!("{b:02x}")).collect() }

/// The token of the user, made at its first use. None: there is no home folder that can be written.
fn token() -> Option<String> {
    let text = |t: String| { let t = t.trim().to_string(); (!t.is_empty()).then_some(t) };
    if let Some(t) = std::env::var("III_OPERATOR_TOKEN").ok().and_then(text) { return Some(t); }
    let home = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).filter(|h| !h.is_empty())?;
    kept(&PathBuf::from(home).join(".iii"))
}
fn kept(dir: &Path) -> Option<String> {
    let file = dir.join("operator.token");
    let read = || std::fs::read_to_string(&file).ok().map(|t| t.trim().to_string()).filter(|t| !t.is_empty());
    if let Some(t) = read() { return Some(t); }
    std::fs::create_dir_all(dir).ok()?;
    let mut b = [0u8; 32];
    std::io::Read::read_exact(&mut std::fs::File::open("/dev/urandom").ok()?, &mut b).ok()?;
    let whole = dir.join(format!(".operator.token.{}", std::process::id()));
    let mut o = std::fs::OpenOptions::new();
    o.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
    // A link does not replace: of two that make it at once, the first stays.
    let made = o.open(&whole).and_then(|mut f| std::io::Write::write_all(&mut f, hex(&b).as_bytes())).and_then(|()| std::fs::hard_link(&whole, &file));
    let _ = std::fs::remove_file(&whole);
    made.ok().map(|()| hex(&b)).or_else(read)
}

/// HMAC-SHA256 over the parts, each with its length before it.
fn mac(token: &str, parts: &[&str]) -> String {
    let mut key = [0u8; 64];
    key[..32].copy_from_slice(&Sha256::digest(token.as_bytes()));
    let mut inner = Sha256::new();
    inner.update(key.map(|b| b ^ 0x36));
    for p in parts { inner.update((p.len() as u64).to_be_bytes()); inner.update(p.as_bytes()); }
    let mut outer = Sha256::new();
    outer.update(key.map(|b| b ^ 0x5c));
    outer.update(inner.finalize());
    hex(&outer.finalize())
}
fn of(line: &Value, program: &str, token: &str) -> String {
    let part = |k: &str| line[k].as_str().unwrap_or_default();
    mac(token, &["iii.proof/1", "iiic", part("worker"), part("interface"), part("key"), program])
}

/// Signs the line of the ledger that says what made `program`.
pub fn sign(line: &mut Value, program: &str) { if let Some(t) = token() { line["proof"] = of(line, program, &t).into(); } }

/// Whether the line says, signed, that `program` was made of the source `key`.
pub fn is_made(line: &Value, key: &str, program: &str) -> bool {
    line["key"] == key && token().is_none_or(|t| line["proof"] == of(line, program, &t).as_str())
}

#[cfg(test)]
mod tests {
    use super::*;
    /// The same as `sign` of `operator.rs` gives: what one signs the other reads.
    #[test]
    fn a_line_is_signed_as_compose_reads_it() {
        assert_eq!(mac("me", &["a", "bc"]), "858213aa5591b8b528dadcb1f9b926d3a5ba9da2344dd8e56a9f27500b2583eb");
        let mut line = serde_json::json!({"worker": "w", "interface": "i", "key": "k"});
        line["proof"] = of(&line, "p", "me").into();
        assert_ne!(line["proof"], of(&line, "q", "me").as_str());
        line["interface"] = "j".into();
        assert_ne!(line["proof"], of(&line, "p", "me").as_str());
    }
}
