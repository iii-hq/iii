// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! A node with its source, and the small text rules of the reference scanner
//! (scan.py), which are Python's: `str.split()`, `str.strip()`, `int()`.

use std::ops::Range;

use tree_sitter::{Node, TreeCursor};

/// A node of a parsed file, with the bytes of that file.
#[derive(Clone, Copy)]
pub(crate) struct N<'a> {
    pub(crate) node: Node<'a>,
    code: &'a [u8],
}

impl<'a> N<'a> {
    pub(crate) fn new(node: Node<'a>, code: &'a [u8]) -> Self {
        Self { node, code }
    }

    fn wrap(self, node: Node<'a>) -> Self {
        Self::new(node, self.code)
    }

    pub(crate) fn kind(self) -> &'a str {
        self.node.kind()
    }

    pub(crate) fn is(self, kinds: &[&str]) -> bool {
        kinds.contains(&self.kind())
    }

    pub(crate) fn field(self, name: &str) -> Option<Self> {
        self.node.child_by_field_name(name).map(|n| self.wrap(n))
    }

    pub(crate) fn fields(self, name: &str) -> Vec<Self> {
        let mut cursor = self.node.walk();
        self.node
            .children_by_field_name(name, &mut cursor)
            .map(|n| self.wrap(n))
            .collect()
    }

    pub(crate) fn children(self) -> Vec<Self> {
        let mut cursor = self.node.walk();
        self.node
            .children(&mut cursor)
            .map(|n| self.wrap(n))
            .collect()
    }

    pub(crate) fn named(self) -> Vec<Self> {
        let mut cursor = self.node.walk();
        self.node
            .named_children(&mut cursor)
            .map(|n| self.wrap(n))
            .collect()
    }

    /// The named children, without the ones of a kind in `skip`. With
    /// `comment` in `skip`, also without the comments of Rust (`line_comment`,
    /// `block_comment`) and the HTML comments of JavaScript (`html_comment`):
    /// a comment between two arguments is not an argument.
    pub(crate) fn named_without(self, skip: &[&str]) -> Vec<Self> {
        let comments = skip.contains(&"comment");
        self.named()
            .into_iter()
            .filter(|c| {
                !c.is(skip)
                    && !(comments && c.is(&["line_comment", "block_comment", "html_comment"]))
            })
            .collect()
    }

    pub(crate) fn parent(self) -> Option<Self> {
        self.node.parent().map(|n| self.wrap(n))
    }

    /// The child that is `node`, or that holds it.
    pub(crate) fn child_around(self, node: Self) -> Option<Self> {
        let child = self.node.child_with_descendant(node.node);
        child.map(|n| self.wrap(n))
    }

    pub(crate) fn next_sibling(self) -> Option<Self> {
        self.node.next_sibling().map(|n| self.wrap(n))
    }

    pub(crate) fn prev_sibling(self) -> Option<Self> {
        self.node.prev_sibling().map(|n| self.wrap(n))
    }

    /// The token before the node is no attribute and no comment. The siblings
    /// of a node are slow to find: this reads only the text before it.
    pub(crate) fn surely_has_no_attribute(self) -> bool {
        let before = self.code[..self.start()].trim_ascii_end();
        if before.last().is_some_and(|last| !b"({[,;}".contains(last)) {
            return false;
        }
        // `// a comment,`: not sure on a long line.
        let near = &before[before.len().saturating_sub(200)..];
        let line = near.iter().rposition(|b| *b == b'\n');
        (line.is_some() || near.len() == before.len())
            && !near[line.unwrap_or(0)..].windows(2).any(|two| two == b"//")
    }

    /// The grammar does not read all of the node.
    pub(crate) fn has_error(self) -> bool {
        self.node.has_error()
    }

    /// The text of the node. An invalid UTF-8 byte becomes U+FFFD, as with
    /// Python's `decode(errors="replace")`.
    pub(crate) fn text(self) -> String {
        String::from_utf8_lossy(&self.code[self.node.byte_range()]).into_owned()
    }

    pub(crate) fn start(self) -> usize {
        self.node.start_byte()
    }

    pub(crate) fn end(self) -> usize {
        self.node.end_byte()
    }

    /// Only white space is before the node on its line.
    pub(crate) fn starts_its_line(self) -> bool {
        let before = self.code[..self.start()].iter().rev();
        let mut before = before.skip_while(|b| b.is_ascii_whitespace() && **b != b'\n');
        before.next().is_none_or(|b| *b == b'\n')
    }

    pub(crate) fn first_line(self) -> usize {
        self.node.start_position().row + 1
    }

    pub(crate) fn last_line(self) -> usize {
        self.node.end_position().row + 1
    }

    /// The first and the last line of the node: the number and the text of each one, and the columns
    /// that the node has there, from 1.
    pub(crate) fn edges(self) -> [(usize, &'a [u8], Range<usize>); 2] {
        let line_at = |at: tree_sitter::Point, byte: usize| {
            let text = &self.code[byte - at.column..];
            let end = text.iter().position(|b| *b == b'\n');
            (at.row + 1, &text[..end.unwrap_or(text.len())])
        };
        let (from, to) = (self.node.start_position(), self.node.end_position());
        let (first, its_first) = line_at(from, self.start());
        let (last, its_last) = line_at(to, self.end());
        let one_line = first == last;
        let end = if one_line { to.column } else { its_first.len() };
        let begin = if one_line { from.column } else { 0 };
        [
            (first, its_first, from.column + 1..end + 1),
            (last, its_last, begin + 1..to.column + 1),
        ]
    }

    pub(crate) fn same(self, other: Self) -> bool {
        self.node == other.node
    }

    /// The node and every node under it, in pre-order.
    pub(crate) fn walk(self) -> Walk<'a> {
        Walk {
            cursor: self.node.walk(),
            code: self.code,
            first: true,
            into: true,
        }
    }
}

/// The text of a node, or "" when there is no node.
pub(crate) fn text(node: Option<N>) -> String {
    node.map(N::text).unwrap_or_default()
}

pub(crate) struct Walk<'a> {
    cursor: TreeCursor<'a>,
    code: &'a [u8],
    first: bool,
    into: bool,
}

impl Walk<'_> {
    /// The walk does not go into the node that it gave last.
    pub(crate) fn pass(&mut self) {
        self.into = false;
    }
}

impl<'a> Iterator for Walk<'a> {
    type Item = N<'a>;

    fn next(&mut self) -> Option<N<'a>> {
        let into = std::mem::replace(&mut self.into, true);
        let first = std::mem::take(&mut self.first);
        if !first && !(into && self.cursor.goto_first_child()) {
            while !self.cursor.goto_next_sibling() {
                if !self.cursor.goto_parent() {
                    self.into = false;
                    return None;
                }
            }
        }
        Some(N::new(self.cursor.node(), self.code))
    }
}

pub(crate) fn within(node: N, ancestor: N) -> bool {
    ancestor.start() <= node.start() && node.end() <= ancestor.end()
}

/// The function of a call, without the parentheses, the `!` and the types around it:
/// `save` in `save!(x)`, `iii.call` in `(iii.call as Send)(x)`. The TypeScript grammar reads `await x.f<T>(1)` as
/// `(await x.f)<T>(1)`, and `!x.f<T>(1)` and `a + x.f<T>(1)` in the same way:
/// with type arguments, the function is the last operand.
pub(crate) fn called(call: N) -> Option<N> {
    let mut function = call.field("function")?;
    while call.field("type_arguments").is_some()
        && function.is(&["await_expression", "unary_expression", "binary_expression"])
    {
        function = function.named_without(&["comment"]).last().copied()?;
    }
    const TYPED: [&str; 4] = [
        "non_null_expression",
        "as_expression",
        "satisfies_expression",
        "type_assertion",
    ];
    loop {
        // Rust gives `(self.f)(x)` another meaning than `self.f(x)`.
        let parentheses = function.kind() == "parenthesized_expression";
        if !parentheses && !function.is(&TYPED) {
            return Some(function);
        }
        let inner = function.named_without(&["comment", "type_arguments"]);
        match inner.first() {
            Some(inner)
                if !parentheses
                    || inner.is(&TYPED)
                    || inner.is(&["member_expression", "subscript_expression", "attribute"]) =>
            {
                function = *inner;
            }
            _ => return Some(function),
        }
    }
}

/// The value of a string node, or None.
pub(crate) fn unquote(node: Option<N>) -> Option<String> {
    let node = node?;
    if !node.is(&[
        "string",
        "interpreted_string_literal",
        "raw_string_literal",
        "string_literal",
    ]) {
        return None;
    }
    let raw = node.text();
    // These kinds have no interpolation: `${x}` in '..' is text. A JavaScript template
    // is a `template_string`, and a Python f-string starts with `f`: neither is read.
    for quote in ["\"\"\"", "'''", "\"", "'", "`"] {
        // The quotes are ASCII: a count of bytes is a count of characters here.
        if raw.starts_with(quote) && raw.ends_with(quote) && raw.chars().count() >= 2 * quote.len()
        {
            return Some(raw[quote.len()..raw.len() - quote.len()].to_string());
        }
    }
    None
}

/// The object, dict or struct literal that a node is, through parentheses,
/// `as`, `satisfies`, `!` and `&`. Or None.
pub(crate) fn object_of(node: N) -> Option<N> {
    let mut node = node;
    loop {
        match node.kind() {
            "object" | "dictionary" | "composite_literal" | "struct_expression" => {
                return Some(node);
            }
            // TypeScript `<any>{ .. }` has its type first.
            "parenthesized_expression"
            | "as_expression"
            | "satisfies_expression"
            | "non_null_expression"
            | "type_assertion" => {
                node = *node.named_without(&["comment", "type_arguments"]).first()?;
            }
            // Go `&Source{..}`, Rust `&Source { .. }`
            "unary_expression" if node.field("operator").is_some_and(|o| o.text() == "&") => {
                node = node.field("operand")?;
            }
            "reference_expression" => node = node.field("value")?,
            _ => return None,
        }
    }
}

/// The value node of the first key in `names` among the own fields of an object,
/// a dict, a Go or a Rust struct literal: not a key of a value inside it, as the
/// `function_id` of `{ args: { function_id: .. } }`.
pub(crate) fn keyed<'a>(node: N<'a>, names: &[&str]) -> Option<N<'a>> {
    let object = object_of(node)?;
    let fields = match object.kind() {
        "composite_literal" | "struct_expression" => object.field("body")?.named(),
        _ => object.named(),
    };
    for item in fields {
        if item.is(&["pair", "keyed_element", "field_initializer"]) {
            let parts = item.named_without(&["comment"]);
            if parts.len() == 2 && names.contains(&strip_chars(&parts[0].text(), &['\'', '"'])) {
                let value = parts[1];
                if value.kind() == "literal_element"
                    && let Some(first) = value.named().first()
                {
                    return Some(*first);
                }
                return Some(value);
            }
        }
    }
    None
}

// ------------------------------------------------------------- Python's text rules

/// `str.isspace()` of Python: the Unicode spaces, and U+001C to U+001F.
pub(crate) fn py_space(c: char) -> bool {
    c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c)
}

/// `" ".join(text.split())`.
pub(crate) fn squeeze(text: &str) -> String {
    text.split(py_space)
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// `text.strip()`.
pub(crate) fn strip(text: &str) -> &str {
    text.trim_matches(py_space)
}

/// `text.strip(chars)`.
pub(crate) fn strip_chars<'t>(text: &'t str, chars: &[char]) -> &'t str {
    text.trim_matches(|c| chars.contains(&c))
}

/// `text.split(sep)[-1]`: the part after the last separator, found from the left.
pub(crate) fn last_part<'t>(text: &'t str, sep: &str) -> &'t str {
    text.split(sep).last().unwrap_or("")
}

/// `re.split(r"\.|::", text)[-1]`.
pub(crate) fn last_name(text: &str) -> &str {
    let mut last = 0;
    let bytes = text.as_bytes();
    let mut at = 0;
    while at < bytes.len() {
        if bytes[at] == b'.' {
            last = at + 1;
            at += 1;
        } else if bytes[at] == b':' && bytes.get(at + 1) == Some(&b':') {
            last = at + 2;
            at += 2;
        } else {
            at += 1;
        }
    }
    &text[last..]
}

/// `text[:1].isupper()`.
pub(crate) fn starts_upper(text: &str) -> bool {
    text.chars().next().is_some_and(char::is_uppercase)
}

/// `text[:1].islower()`.
pub(crate) fn starts_lower(text: &str) -> bool {
    text.chars().next().is_some_and(char::is_lowercase)
}

/// `int(text)` of Python, for base 10: spaces around, a sign, and digits with
/// single underscores between them. None where Python raises, and out of the
/// range of i64 and u64 (`-9223372036854775808` to `18446744073709551615`).
pub(crate) fn python_int(text: &str) -> Option<i128> {
    let text = strip(text);
    let (negative, digits) = match text.as_bytes().first() {
        Some(b'-') => (true, &text[1..]),
        Some(b'+') => (false, &text[1..]),
        _ => (false, text),
    };
    if digits.is_empty()
        || digits.starts_with('_')
        || digits.ends_with('_')
        || digits.contains("__")
    {
        return None;
    }
    let mut value: i128 = 0;
    for c in digits.chars().filter(|c| *c != '_') {
        let digit = i128::from(c.to_digit(10)?);
        value = value.checked_mul(10)?.checked_add(digit)?;
    }
    let value = if negative { -value } else { value };
    (i128::from(i64::MIN)..=i128::from(u64::MAX))
        .contains(&value)
        .then_some(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn python_text_rules() {
        assert_eq!(squeeze("  Write <\n Orders >\u{1f}"), "Write < Orders >");
        assert_eq!(last_part("a:::b", "::"), ":b");
        assert_eq!(last_name("crate::hosts.Pg"), "Pg");
        assert_eq!(last_name("a:::b"), ":b");
        assert_eq!(python_int("5_432"), Some(5432));
        assert_eq!(python_int("0755"), Some(755));
        assert_eq!(python_int("0x10"), None);
        assert_eq!(python_int("5432u16"), None);
        assert_eq!(python_int("1__0"), None);
        assert_eq!(
            python_int("18446744073709551615"),
            Some(i128::from(u64::MAX))
        );
        assert_eq!(python_int("18446744073709551616"), None);
        assert_eq!(
            python_int("-9223372036854775808"),
            Some(i128::from(i64::MIN))
        );
    }
}
