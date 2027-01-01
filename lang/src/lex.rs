//! Text to tokens. A newline is a token; the parser decides where one ends a statement.
use crate::Fault;

#[derive(Clone, Debug, PartialEq)]
pub enum Tok {
    Id(String),
    Int(i64),
    Float(f64),
    /// The parts of a text: literal, then source of an expression with its line, in turn.
    Str(Vec<Part>),
    Doc(String),
    P(&'static str),
    Nl,
    End,
}
#[derive(Clone, Debug, PartialEq)]
pub enum Part {
    Lit(String),
    Code(Vec<(Tok, u32)>),
}

/// The tokens as somebody would write them.
pub fn said(t: &[(Tok, u32)]) -> String {
    let mut out = String::new();
    for (i, (k, _)) in t.iter().enumerate() {
        let one = match k {
            Tok::Id(s) => s.clone(), Tok::Int(n) => n.to_string(), Tok::Float(x) => format!("{x:?}"), Tok::P(p) => p.to_string(),
            Tok::Str(p) => format!("\"{}\"", p.iter().map(|p| match p { Part::Lit(s) => s.clone(), Part::Code(c) => format!("${{{}}}", said(c)) }).collect::<String>()),
            _ => continue,
        };
        let close = |s: &str| matches!(s, "." | "(" | ")" | "[" | "]" | "," | "?" | "!" | "::");
        if i > 0 && !close(&one) && !out.ends_with(['.', '(', '[', '!', ':']) { out.push(' ') }
        out.push_str(&one);
    }
    out
}

const OPS: &[&str] = &[
    "|>", "~>", "?>", "=>", "<<", ">>", "<=", ">=", "==", "!=", "&&", "||", "::", "..", "+=", "-=", "*=", "/=", "%=", "(", ")", "{", "}", "[", "]", "<", ">", "+",
    "-", "*", "/", "%", "=", "!", "?", ".", ",", ":", "|", "&", "^",
];

pub fn lex(src: &str) -> Result<Vec<(Tok, u32)>, Fault> {
    let mut line = 1;
    lex_from(src, &mut line)
}

fn lex_from(src: &str, line: &mut u32) -> Result<Vec<(Tok, u32)>, Fault> {
    let b = src.as_bytes();
    let (mut i, mut out) = (0, vec![]);
    while i < b.len() {
        let c = b[i];
        match c {
            b'\n' => {
                out.push((Tok::Nl, *line));
                *line += 1;
                i += 1;
            }
            b' ' | b'\t' | b'\r' => i += 1,
            b';' => { out.push((Tok::Nl, *line)); i += 1 }
            b'/' if b[i..].starts_with(b"//") => {
                let end = src[i..].find('\n').map_or(b.len(), |n| i + n);
                if b[i..].starts_with(b"///") {
                    out.push((Tok::Doc(src[i + 3..end].trim().to_string()), *line));
                }
                i = end;
            }
            b'0' if b.get(i + 1) == Some(&b'x') => {
                let s = i + 2;
                i = s;
                while i < b.len() && (b[i].is_ascii_hexdigit() || b[i] == b'_') {
                    i += 1;
                }
                let n = u64::from_str_radix(&src[s..i].replace('_', ""), 16).map_err(|_| Fault::at(*line, "this number does not fit in 64 bits\nfix: write at most 16 hexadecimal digits"))?;
                out.push((Tok::Int(n as i64), *line));
            }
            b'0'..=b'9' => {
                let s = i;
                while i < b.len() && (b[i].is_ascii_digit() || b[i] == b'_') {
                    i += 1;
                }
                let mut float = false;
                if i + 1 < b.len() && b[i] == b'.' && b[i + 1].is_ascii_digit() {
                    float = true;
                    i += 1;
                    while i < b.len() && b[i].is_ascii_digit() {
                        i += 1;
                    }
                }
                if i < b.len() && (b[i] == b'e' || b[i] == b'E') {
                    float = true;
                    i += 1;
                    if i < b.len() && (b[i] == b'-' || b[i] == b'+') {
                        i += 1;
                    }
                    while i < b.len() && b[i].is_ascii_digit() {
                        i += 1;
                    }
                }
                let t = src[s..i].replace('_', "");
                out.push(if float {
                    (Tok::Float(t.parse().map_err(|_| Fault::at(*line, "bad number\nfix: write it as `1.5` or `1.5e3`"))?), *line)
                } else {
                    (Tok::Int(t.parse().map_err(|_| Fault::at(*line, "this integer does not fit in 64 bits\nfix: write it as a Float, `1.0e20`, or keep it in a String"))?), *line)
                });
            }
            b'"' | b'`' => {
                let (parts, end) = text(src, i, line)?;
                out.push((Tok::Str(parts), *line));
                i = end;
            }
            // A text as it stands, for patterns: no escapes and nothing filled in.
            b'r' if matches!(b.get(i + 1), Some(b'"' | b'`')) => {
                let (q, from) = (b[i + 1] as char, i + 2);
                let Some(n) = src[from..].find(q).filter(|n| q == '`' || !src[from..from + n].contains('\n')) else { return Err(Fault::at(*line, "this text does not end\nfix: close it with the quote that it starts with")) };
                out.push((Tok::Str(vec![Part::Lit(src[from..from + n].to_string())]), *line));
                *line += src[from..from + n].matches('\n').count() as u32;
                i = from + n + 1;
            }
            c if c.is_ascii_alphabetic() || c == b'_' => {
                let s = i;
                let path = matches!(out.last(), Some((Tok::P("::"), _)));
                // The mesh has names such as `state::on-changed`: after `::` a `-` is a part of the name.
                while i < b.len()
                    && (b[i].is_ascii_alphanumeric()
                        || b[i] == b'_'
                        || (path && b[i] == b'-' && i + 1 < b.len() && b[i + 1].is_ascii_alphabetic()))
                {
                    i += 1;
                }
                // So does a worker: `llm-router::chat(..)`, with no space anywhere.
                let mut j = i;
                while !path && b.get(j) == Some(&b'-') && b.get(j + 1).is_some_and(u8::is_ascii_lowercase) { j += 1; while b.get(j).is_some_and(|c| c.is_ascii_alphanumeric() || *c == b'_') { j += 1 } }
                if b[j..].starts_with(b"::") { i = j }
                out.push((Tok::Id(src[s..i].to_string()), *line));
            }
            // As others write it.
            b'.' if b[i..].starts_with(b"...") => { out.push((Tok::P(".."), *line)); i += 3 }
            _ => match OPS.iter().find(|o| src[i..].starts_with(**o)) {
                Some(o) => {
                    out.push((Tok::P(o), *line));
                    i += o.len();
                }
                None => {
                    let ch = src[i..].chars().next().unwrap();
                    return Err(Fault::at(*line, format!("`{ch}` has no meaning here\nfix: take it out, or put it in a text: `\"{ch}\"`")));
                }
            },
        }
    }
    out.push((Tok::End, *line));
    Ok(out)
}

fn text(src: &str, start: usize, line: &mut u32) -> Result<(Vec<Part>, usize), Fault> {
    let quote = src.as_bytes()[start] as char;
    let (mut parts, mut lit, mut i) = (vec![], String::new(), start + 1);
    loop {
        let Some(c) = src[i..].chars().next() else { return Err(Fault::at(*line, "this text does not end\nfix: close it with the quote that it starts with")) };
        if c == quote {
            i += 1;
            break;
        }
        if c == '\\' {
            let e = src[i + 1..].chars().next().unwrap_or(' ');
            if e == 'u' {
                let code = src[i + 2..].strip_prefix('{').and_then(|r| r.split_once('}')).map(|r| r.0);
                let Some((n, ch)) = code.and_then(|n| Some((n.len(), char::from_u32(u32::from_str_radix(n, 16).ok()?)?))) else { return Err(Fault::at(*line, "`\\u` needs the number of a character\nfix: write it in hex, `\\u{e9}`")) };
                lit.push(ch);
                i += n + 4;
                continue;
            }
            lit.push(match e {
                'n' => '\n',
                't' => '\t',
                'r' => '\r',
                '\\' | '"' | '`' | '$' => e,
                _ => return Err(Fault::at(*line, format!("`\\{e}` is not an escape\nfix: write `\\\\` for a backslash, or `r\"..\"` for a text without escapes; the escapes are \\n, \\t, \\r, \\\", \\`, \\$ and \\u{{e9}}"))),
            });
            i += 1 + e.len_utf8();
            continue;
        }
        if src[i..].starts_with("${") {
            let (mut depth, mut j) = (1, i + 2);
            while depth > 0 {
                match src.as_bytes().get(j) {
                    Some(b'{') => depth += 1,
                    Some(b'}') => depth -= 1,
                    // A text in it can hold a brace of its own.
                    Some(b'"' | b'`') => {
                        let raw = src.as_bytes()[j - 1] == b'r' && !(src.as_bytes()[j - 2].is_ascii_alphanumeric() || src.as_bytes()[j - 2] == b'_');
                        j = if raw { src[j + 1..].find('"').map_or(src.len(), |n| j + n + 2) } else { text(src, j, &mut line.clone())?.1 };
                        continue;
                    }
                    None => return Err(Fault::at(*line, "`${` without its `}`\nfix: close it: `${name}`, or write `\\$` for the sign itself")),
                    _ => {}
                }
                j += 1;
            }
            if !lit.is_empty() {
                parts.push(Part::Lit(std::mem::take(&mut lit)));
            }
            parts.push(Part::Code(lex_from(&src[i + 2..j - 1], line)?));
            i = j;
            continue;
        }
        if c == '\n' {
            if quote == '"' {
                return Err(Fault::at(*line, "this text does not end on its line\nfix: close it with `\"`, or write it between two ` to span lines"));
            }
            *line += 1;
        }
        lit.push(c);
        i += c.len_utf8();
    }
    if !lit.is_empty() || parts.is_empty() {
        parts.push(Part::Lit(lit));
    }
    Ok((parts, i))
}
