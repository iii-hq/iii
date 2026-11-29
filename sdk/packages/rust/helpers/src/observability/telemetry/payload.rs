//! Payload redaction + truncation for invocation event capture.

use std::borrow::Cow;
use std::io::{self, Write};

use serde::{
    Serialize, Serializer,
    ser::{SerializeMap, SerializeSeq},
};
use serde_json::Value;

#[must_use]
pub fn resolve_max_bytes_from_env() -> Option<usize> {
    let raw = std::env::var("III_TRACE_PAYLOAD_MAX_BYTES").ok()?;
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("unlimited") {
        return None;
    }
    match trimmed.parse::<usize>() {
        Ok(0) => None,
        Ok(n) => Some(n),
        Err(_) => None,
    }
}

pub const REDACTED_PLACEHOLDER: &str = "[REDACTED]";
const TRUNCATION_MARKER: &str = "...\"[TRUNCATED]\"";

fn is_sensitive_key(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    [
        "api_key",
        "apikey",
        "api-key",
        "password",
        "secret",
        "credential",
        "authorization",
        "auth_token",
        "access_token",
        "refresh_token",
        "bearer",
        "private_key",
        "client_secret",
    ]
    .iter()
    .any(|fragment| lower.contains(fragment))
        // `token` alone is too common a substring; require whole-key or suffix match.
        || lower == "token"
        || lower.ends_with("_token")
        || lower.ends_with("-token")
}

/// The engine's key rule (`engine/src/workers/observability/redaction.rs`),
/// which every SDK applies to URL parameter names: a name stripped to ASCII
/// letters and digits and lowercased is sensitive when it ends in `token` or
/// contains one of these. Object keys keep the rule of `is_sensitive_key`.
const URL_PARAM_FRAGMENTS: &[&str] = &[
    "password",
    "passwd",
    "secret",
    "credential",
    "authorization",
    "apikey",
    "privatekey",
    "bearer",
    "cookie",
    "signature",
    "accesstoken",
    "refreshtoken",
    "authtoken",
    "accesskey",
];

/// URL parameter names that carry a credential, lowercased and matched whole:
/// those of signed URLs (S3 and R2 SigV2/SigV4, GCS, Azure SAS, CloudFront,
/// the storage worker's local provider) and short password and auth names
/// (`pwd`, `pass`, Firebase's `auth`), which as fragments would also catch
/// `passage` or `author`. The engine and every SDK carry the same list.
const SENSITIVE_URL_PARAMS: &[&str] = &[
    "token",
    "sig",
    "signature",
    "policy",
    "key-pair-id",
    "awsaccesskeyid",
    "x-amz-signature",
    "x-amz-credential",
    "x-amz-security-token",
    "x-goog-signature",
    "x-goog-credential",
    "pwd",
    "pass",
    "auth",
];

/// Whether the value of the URL parameter `name` is a credential: its name,
/// percent-decoded (`to%6Ben` is `token`), is sensitive under the engine's
/// key rule or one of [`SENSITIVE_URL_PARAMS`]. Case is folded for ASCII
/// letters only, so the Kelvin sign (U+212A) never stands for a `k`.
fn is_sensitive_url_param(name: &str) -> bool {
    let name: Cow<'_, [u8]> = if name.contains('%') {
        Cow::Owned(percent_decoded(name.as_bytes()))
    } else {
        Cow::Borrowed(name.as_bytes())
    };
    let normalized: String = name
        .iter()
        .filter(|byte| byte.is_ascii_alphanumeric())
        .map(|byte| char::from(byte.to_ascii_lowercase()))
        .collect();
    normalized.ends_with("token")
        || URL_PARAM_FRAGMENTS
            .iter()
            .any(|fragment| normalized.contains(fragment))
        || SENSITIVE_URL_PARAMS
            .iter()
            .any(|param| name.eq_ignore_ascii_case(param.as_bytes()))
}

/// `text` with every `%XX` escape decoded to its byte; a `%` that does not
/// start one is kept as it is.
fn percent_decoded(text: &[u8]) -> Vec<u8> {
    let hex = |byte: u8| char::from(byte).to_digit(16);
    let mut out = Vec::with_capacity(text.len());
    let mut i = 0;
    while i < text.len() {
        let escape = match text.get(i + 1..i + 3) {
            Some(&[high, low]) if text[i] == b'%' => hex(high).zip(hex(low)),
            _ => None,
        };
        match escape {
            Some((high, low)) => {
                out.push((high * 16 + low) as u8);
                i += 3;
            }
            None => {
                out.push(text[i]);
                i += 1;
            }
        }
    }
    out
}

/// Where the URL in `bytes` starts and ends: past leading ASCII whitespace
/// and one `<`, and before trailing ASCII whitespace or, after a `<`, the
/// last `>`.
fn url_bounds(bytes: &[u8]) -> (usize, usize) {
    let mut start = bytes
        .iter()
        .position(|byte| !byte.is_ascii_whitespace())
        .unwrap_or(bytes.len());
    let mut end = bytes
        .iter()
        .rposition(|byte| !byte.is_ascii_whitespace())
        .map_or(start, |last| last + 1);
    if bytes.get(start) == Some(&b'<') {
        start += 1;
        if let Some(close) = bytes[start..end].iter().rposition(|&byte| byte == b'>') {
            end = start + close;
        }
    }
    (start, end)
}

/// How a string value reads as a URL ([`url_shape`]).
#[derive(Clone, Copy)]
enum UrlShape {
    /// A path (`/a/b?c`): it may have a query, but no authority.
    Path,
    /// `scheme://…` or `//…`: its authority starts at this offset.
    Authority(usize),
}

/// How `bytes` (a URL, without what [`url_bounds`] leaves out) reads as a
/// URL, or `None` when it is not one. A chain of schemes followed by `://`
/// (`https://`, `jdbc:postgresql://`) or `//` starts an authority; a single
/// `/` starts a path.
fn url_shape(bytes: &[u8]) -> Option<UrlShape> {
    match bytes.first()? {
        b'/' if bytes.get(1) == Some(&b'/') => Some(UrlShape::Authority(2)),
        b'/' => Some(UrlShape::Path),
        first if first.is_ascii_alphabetic() => {
            let mut scheme_start = 0;
            loop {
                let scheme_end = scheme_start
                    + 1
                    + bytes[scheme_start + 1..]
                        .iter()
                        .take_while(|byte| {
                            byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'-' | b'.')
                        })
                        .count();
                if bytes[scheme_end..].starts_with(b"://") {
                    return Some(UrlShape::Authority(scheme_end + 3));
                }
                if bytes.get(scheme_end) != Some(&b':')
                    || !bytes
                        .get(scheme_end + 1)
                        .is_some_and(u8::is_ascii_alphabetic)
                {
                    return None;
                }
                scheme_start = scheme_end + 1;
            }
        }
        _ => None,
    }
}

/// Calls `secret` with the range of the value of each `name=value` pair in
/// `url[start..end]`, split on `separators`, whose name is sensitive.
fn sensitive_params(
    url: &str,
    start: usize,
    end: usize,
    separators: &[char],
    secret: &mut impl FnMut(usize, usize),
) {
    let mut param_start = start;
    for param in url[start..end].split(separators) {
        // Nested rather than a let chain: the crate's MSRV is 1.85.
        if let Some((name, _)) = param.split_once('=') {
            if is_sensitive_url_param(name) {
                secret(param_start + name.len() + 1, param_start + param.len());
            }
        }
        param_start += param.len() + 1;
    }
}

/// Replaces the credentials in `text` with the placeholder when it is a URL.
/// Past leading ASCII whitespace and one `<` (kept, like trailing whitespace
/// and the closing `>`), a URL starts with a chain of schemes and `://` or
/// with `//` (both with an authority), or with a single `/` (a path, without
/// one). The password of its userinfo goes, or the whole userinfo when it has
/// no `:` (a token used as the user name); the authority runs to the first
/// `/`, `?` or `#`, the userinfo to the last `@` in it. So does the value of
/// every query or fragment parameter whose name is sensitive: the query runs
/// from the first `?` before the first `#` to that `#` in `&`-separated
/// pairs, and the fragment, after the first `#`, is read as `name=value`
/// pairs separated by `&`, `?` or `#` (`#access_token=…`, `#/reset?token=…`,
/// `#/callback#access_token=…`). Everything else is kept as it is; empty and
/// already redacted values are skipped.
fn redact_url(text: &str) -> Cow<'_, str> {
    let (url_start, url_end) = url_bounds(text.as_bytes());
    let url = &text[url_start..url_end];
    let bytes = url.as_bytes();
    let Some(shape) = url_shape(bytes) else {
        return Cow::Borrowed(text);
    };
    let mut secrets = Vec::new();
    let mut secret = |start: usize, end: usize| {
        let value = &url[start..end];
        if !value.is_empty() && value != REDACTED_PLACEHOLDER {
            secrets.push((url_start + start, url_start + end));
        }
    };
    if let UrlShape::Authority(start) = shape {
        let end = bytes[start..]
            .iter()
            .position(|byte| matches!(byte, b'/' | b'?' | b'#'))
            .map_or(bytes.len(), |offset| start + offset);
        if let Some(at) = bytes[start..end].iter().rposition(|&byte| byte == b'@') {
            match bytes[start..start + at]
                .iter()
                .position(|&byte| byte == b':')
            {
                Some(colon) => secret(start + colon + 1, start + at),
                None => secret(start, start + at),
            }
        }
    }
    let hash = url.find('#');
    let query_end = hash.unwrap_or(url.len());
    if let Some(question) = url[..query_end].find('?') {
        sensitive_params(url, question + 1, query_end, &['&'], &mut secret);
    }
    if let Some(hash) = hash {
        sensitive_params(url, hash + 1, url.len(), &['&', '?', '#'], &mut secret);
    }
    if secrets.is_empty() {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len());
    let mut copied = 0;
    for (start, end) in secrets {
        out.push_str(&text[copied..start]);
        out.push_str(REDACTED_PLACEHOLDER);
        copied = end;
    }
    out.push_str(&text[copied..]);
    Cow::Owned(out)
}

/// Recursively redact values of sensitive keys, and the credentials in string
/// values that are URLs: the password of the userinfo (the whole userinfo when
/// it has no password) and the values of query and fragment parameters with a
/// sensitive name, such as the signature of a presigned URL.
/// Returns a new `Value`.
#[must_use]
pub fn redact(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut out = serde_json::Map::with_capacity(map.len());
            for (k, v) in map {
                if is_sensitive_key(k) {
                    out.insert(k.clone(), Value::String(REDACTED_PLACEHOLDER.into()));
                } else {
                    out.insert(k.clone(), redact(v));
                }
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(items.iter().map(redact).collect()),
        Value::String(text) => Value::String(redact_url(text).into_owned()),
        _ => value.clone(),
    }
}

// Serialize the redacted view directly instead of building a second JSON tree.
struct Redacted<'a>(&'a Value);

impl Serialize for Redacted<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self.0 {
            Value::Object(map) => {
                let mut output = serializer.serialize_map(Some(map.len()))?;
                for (key, value) in map {
                    if is_sensitive_key(key) {
                        output.serialize_entry(key, REDACTED_PLACEHOLDER)?;
                    } else {
                        output.serialize_entry(key, &Redacted(value))?;
                    }
                }
                output.end()
            }
            Value::Array(items) => {
                let mut output = serializer.serialize_seq(Some(items.len()))?;
                for value in items {
                    output.serialize_element(&Redacted(value))?;
                }
                output.end()
            }
            Value::String(text) => serializer.serialize_str(&redact_url(text)),
            value => value.serialize(serializer),
        }
    }
}

struct CappedWriter {
    bytes: Vec<u8>,
    cap: usize,
    truncated: bool,
}

impl CappedWriter {
    fn new(cap: usize) -> Self {
        Self {
            bytes: Vec::with_capacity(cap.min(128)),
            cap,
            truncated: false,
        }
    }

    fn finish(mut self) -> (String, bool) {
        if self.truncated {
            let cut = self.cap.saturating_sub(TRUNCATION_MARKER.len());
            // A byte limit can split a UTF-8 character. Keep only its valid prefix.
            let cut = match std::str::from_utf8(&self.bytes[..cut]) {
                Ok(prefix) => prefix.len(),
                Err(error) => error.valid_up_to(),
            };
            self.bytes.truncate(cut);
            self.bytes.extend_from_slice(
                &TRUNCATION_MARKER.as_bytes()[..self.cap.min(TRUNCATION_MARKER.len())],
            );
        }
        (
            String::from_utf8(self.bytes).unwrap_or_else(|_| "null".into()),
            self.truncated,
        )
    }
}

impl Write for CappedWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let count = buf.len().min(self.cap - self.bytes.len());
        if count == 0 {
            self.truncated = true;
            return Err(io::ErrorKind::WriteZero.into());
        }
        let required = self.bytes.len() + count;
        if required > self.bytes.capacity() {
            let capacity = self
                .bytes
                .capacity()
                .saturating_mul(2)
                .max(required)
                .min(self.cap);
            self.bytes.reserve_exact(capacity - self.bytes.len());
        }
        self.bytes.extend_from_slice(&buf[..count]);
        Ok(count)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Redact then serialize to JSON, optionally capped at `max_bytes`.
#[must_use]
pub fn redact_and_truncate(value: &Value, max_bytes: Option<usize>) -> (String, bool) {
    let Some(cap) = max_bytes else {
        return (
            serde_json::to_string(&Redacted(value)).unwrap_or_else(|_| "null".into()),
            false,
        );
    };

    let mut writer = CappedWriter::new(cap);
    if serde_json::to_writer(&mut writer, &Redacted(value)).is_err() && !writer.truncated {
        // Preserve the serialization fallback, including the caller's byte limit.
        writer.bytes.clear();
        let _ = writer.write_all(b"null");
    }
    writer.finish()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn redacts_top_level_sensitive_keys() {
        let input = json!({
            "api_key": "sk-abc123",
            "model": "claude-3-5",
        });
        let out = redact(&input);
        assert_eq!(out["api_key"], json!("[REDACTED]"));
        assert_eq!(out["model"], json!("claude-3-5"));
    }

    #[test]
    fn redacts_nested_sensitive_keys() {
        let input = json!({
            "headers": {
                "Authorization": "Bearer xyz",
                "Content-Type": "application/json"
            },
            "config": { "secret": "hush" }
        });
        let out = redact(&input);
        assert_eq!(out["headers"]["Authorization"], json!("[REDACTED]"));
        assert_eq!(out["headers"]["Content-Type"], json!("application/json"));
        assert_eq!(out["config"]["secret"], json!("[REDACTED]"));
    }

    #[test]
    fn redacts_inside_arrays() {
        let input = json!({
            "accounts": [
                { "access_token": "a", "user": "alice" },
                { "access_token": "b", "user": "bob" }
            ]
        });
        let out = redact(&input);
        assert_eq!(out["accounts"][0]["access_token"], json!("[REDACTED]"));
        assert_eq!(out["accounts"][0]["user"], json!("alice"));
        assert_eq!(out["accounts"][1]["access_token"], json!("[REDACTED]"));
        assert_eq!(out["accounts"][1]["user"], json!("bob"));
    }

    #[test]
    fn sensitive_parent_key_redacts_entire_subtree() {
        let input = json!({
            "credentials": [
                { "username": "alice", "token": "a" },
            ]
        });
        let out = redact(&input);
        assert_eq!(out["credentials"], json!("[REDACTED]"));
    }

    #[test]
    fn case_insensitive_match() {
        let input = json!({
            "API_KEY": "x",
            "PassWord": "y",
            "client_SECRET": "z",
        });
        let out = redact(&input);
        assert_eq!(out["API_KEY"], json!("[REDACTED]"));
        assert_eq!(out["PassWord"], json!("[REDACTED]"));
        assert_eq!(out["client_SECRET"], json!("[REDACTED]"));
    }

    #[test]
    fn token_alone_matched_but_not_substring() {
        let input = json!({
            "token": "tok-1",
            "id_token": "tok-2",
            "notification": "ping",
            "function_id": "do_thing",
        });
        let out = redact(&input);
        assert_eq!(out["token"], json!("[REDACTED]"));
        assert_eq!(out["id_token"], json!("[REDACTED]"));
        assert_eq!(out["notification"], json!("ping"));
        assert_eq!(out["function_id"], json!("do_thing"));
    }

    #[test]
    fn redacts_url_credentials_in_string_values() {
        let input = json!({
            "status_code": 302,
            "headers": {
                "location": "https://acct.r2.cloudflarestorage.com/bucket/key?X-Amz-Algorithm=AWS4-HMAC-SHA256&X-Amz-Credential=AK%2F20261126&X-Amz-Signature=abc",
            },
            "body": { "upload": { "url": "http://localhost:49200/v1/objects/upload?token=eyJ.a.b" } },
            "next": "https://registry.example.com/workers?page=2&sort=name",
        });
        let expected = json!({
            "status_code": 302,
            "headers": {
                "location": "https://acct.r2.cloudflarestorage.com/bucket/key?X-Amz-Algorithm=AWS4-HMAC-SHA256&X-Amz-Credential=[REDACTED]&X-Amz-Signature=[REDACTED]",
            },
            "body": { "upload": { "url": "http://localhost:49200/v1/objects/upload?token=[REDACTED]" } },
            "next": "https://registry.example.com/workers?page=2&sort=name",
        });
        assert_eq!(redact(&input), expected);
        // The serializer used by redact_and_truncate applies the same rule.
        let (out, _) = redact_and_truncate(&input, None);
        assert_eq!(serde_json::from_str::<Value>(&out).unwrap(), expected);
        assert_eq!(redact(&expected), expected);
    }

    #[test]
    fn url_param_names() {
        for name in [
            "token",
            "TOKEN",
            "idToken",
            "PWD",
            "Pass",
            "auth",
            "access_key",
            "secret_access_key",
            "Key-Pair-Id",
            "to%6Ben",
            "Key%2dPair%2dId",
            "%70wd",
            "to%ken",
        ] {
            assert!(is_sensitive_url_param(name), "{name} must be redacted");
        }
        for name in [
            "max_tokens",
            "passage",
            "author",
            "authority",
            "pass_count",
            "key",
            "code",
            "jwt",
            "p%61ge",
            "sig%zz",
            "%",
            "%7",
            // Case is folded for ASCII only: the Kelvin sign is not a `k`.
            "\u{212a}ey-Pair-Id",
            "%E2%84%AAey-Pair-Id",
            "",
        ] {
            assert!(!is_sensitive_url_param(name), "{name} must stay visible");
        }
    }

    #[test]
    fn url_rule_reads_only_urls() {
        assert_eq!(
            redact_url("/v1/objects/download?token=abc"),
            "/v1/objects/download?token=[REDACTED]"
        );
        assert_eq!(
            redact_url("https://u:pw@h.example/"),
            "https://u:[REDACTED]@h.example/"
        );
        assert_eq!(
            redact_url("https://ghp_x@github.com/o/r.git"),
            "https://[REDACTED]@github.com/o/r.git"
        );
        for text in [
            "see https://h.example/?token=abc",
            "ana@example.com",
            "a?token=b",
            "https://h.example/?page=2",
            "mailto:ana@example.com",
            "urn:isbn:0451450523",
            "https://docs.example/guide#section-2",
            "https://app.example/#/settings",
            " ",
            "<",
            "",
        ] {
            assert!(matches!(redact_url(text), Cow::Borrowed(_)), "{text}");
        }
        let input =
            json!({ "https://h.example/?token=abc": 1, "token": "https://h.example/?sig=a" });
        assert_eq!(
            redact(&input),
            json!({ "https://h.example/?token=abc": 1, "token": "[REDACTED]" })
        );
    }

    #[test]
    fn no_truncation_when_under_limit() {
        let input = json!({ "model": "claude-3-5" });
        let (out, truncated) = redact_and_truncate(&input, Some(4096));
        assert!(!truncated);
        assert!(!out.ends_with(TRUNCATION_MARKER));
    }

    #[test]
    fn truncates_when_over_limit() {
        let big_string = "x".repeat(8192);
        let input = json!({ "blob": big_string });
        let (out, truncated) = redact_and_truncate(&input, Some(4096));
        assert!(truncated);
        assert!(out.ends_with(TRUNCATION_MARKER));
        assert!(out.len() <= 4096);
    }

    #[test]
    fn truncation_respects_max_bytes_below_marker_length() {
        // When max_bytes < TRUNCATION_MARKER.len(), the truncated marker
        // itself must be capped, otherwise the output exceeds the cap.
        let input = json!({ "blob": "x".repeat(100) });
        for max in 1..TRUNCATION_MARKER.len() {
            let (out, truncated) = redact_and_truncate(&input, Some(max));
            assert!(truncated);
            assert!(out.len() <= max, "max={max} got len={}: {out:?}", out.len());
        }
    }

    #[test]
    fn never_truncates_when_max_is_none() {
        let big_string = "x".repeat(1_000_000);
        let input = json!({ "blob": big_string });
        let (out, truncated) = redact_and_truncate(&input, None);
        assert!(!truncated);
        assert!(!out.ends_with(TRUNCATION_MARKER));
        assert!(out.len() > 1_000_000);
    }

    #[test]
    fn truncation_preserves_utf8_boundaries() {
        let s = "aéaéaéaé".repeat(2000);
        let input = json!({ "v": s });
        let (out, truncated) = redact_and_truncate(&input, Some(100));
        assert!(truncated);
        assert!(out.is_char_boundary(out.len()));
    }

    #[test]
    fn redaction_runs_before_truncation() {
        let input = json!({
            "api_key": "sk-must-not-leak",
            "blob": "x".repeat(8192),
        });
        let (out, _) = redact_and_truncate(&input, Some(4096));
        assert!(!out.contains("sk-must-not-leak"));
        assert!(out.contains("[REDACTED]"));
    }
}
