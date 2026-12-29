// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! A plan-independent directory for an immutable, already syntax-checked JSON payload.
//! Only object properties are addressable. Keep offsets and names, never decoded
//! values, observer IDs, plans, or policy decisions. A replacement plan uses the
//! same directory but performs its own lookups, including at dequeue.

use super::{EVALUATOR_BYTES, Map, PayloadText, ProjectionBudget, ReferencePlan, Value, debit};
use std::mem::size_of;

#[cfg(test)]
mod tests;

const INDEX_BYTES: usize = 1024 * 1024;
const MAX_VALUES: usize = 1 << 20;
pub(super) const MAX_DEPTH: usize = 64;

#[derive(Clone, Copy)]
struct Span {
    start: u32,
    end: u32,
}

impl Span {
    // All offsets come from an input smaller than u32::MAX, or its smaller name pool.
    fn new(start: usize, end: usize) -> Self {
        Self {
            start: start as u32,
            end: end as u32,
        }
    }

    fn read(self, text: &str) -> &str {
        &text[self.start as usize..self.end as usize]
    }
}

const _: () = {
    assert!(INDEX_BYTES <= EVALUATOR_BYTES);
    assert!(EVALUATOR_BYTES < u32::MAX as usize);
};

struct Member {
    parent: u32,
    name: Span,
    value: Span,
}

pub(super) struct Index {
    members: Box<[Member]>,
    names: Box<str>,
    root: Span,
    value_compatible: bool,
}

impl PayloadText {
    // This reservation does not depend on whether a concurrent policy check has
    // initialized the index yet. Scalars and arrays have no addressable members.
    pub(super) fn index_allowance(&self) -> usize {
        match self.text.as_bytes().first() {
            Some(b'{' | b' ' | b'\t' | b'\r' | b'\n') => {
                self.text.len().saturating_mul(4).min(INDEX_BYTES)
            }
            _ => 0,
        }
    }

    pub(super) fn fx_shape(
        &self,
        budget: &mut ProjectionBudget,
        plan: &ReferencePlan,
        depth: usize,
        encoded: bool,
    ) -> Result<Value, ()> {
        if self.index.get().is_none() {
            // A short remaining activation budget must not poison this shared cell.
            budget.scan(&self.text)?;
        }
        let index = self
            .index
            .get_or_init(|| Index::build(&self.text, self.index_allowance()))
            .as_ref()
            .map_err(|_| ())?;
        if !encoded && !index.value_compatible {
            return Err(());
        }
        index.shape(&self.text, index.root, budget, plan, depth)
    }
}

impl Index {
    fn build(text: &str, allowance: usize) -> Result<Self, ()> {
        if text.len() > EVALUATOR_BYTES {
            return Err(());
        }
        let mut reader = Reader {
            text,
            at: 0,
            members: Vec::new(),
            names: String::new(),
            remaining: allowance,
            values: MAX_VALUES,
            value_compatible: true,
        };
        let root = reader.value(0, true)?;
        if reader.peek().is_some() {
            return Err(());
        }
        let names = reader.names.into_boxed_str();
        // Position breaks ties in wire order, including escaped spellings of the same key.
        reader.members.sort_unstable_by(|a, b| {
            a.parent
                .cmp(&b.parent)
                .then_with(|| a.name.read(&names).cmp(b.name.read(&names)))
                .then_with(|| a.value.start.cmp(&b.value.start))
        });
        Ok(Self {
            members: reader.members.into_boxed_slice(),
            names,
            root,
            value_compatible: reader.value_compatible,
        })
    }

    fn member(&self, parent: u32, name: &str) -> Option<Span> {
        let compare = |m: &Member| {
            m.parent
                .cmp(&parent)
                .then_with(|| m.name.read(&self.names).cmp(name))
        };
        let end = self.members.partition_point(|m| !compare(m).is_gt());
        let found = self.members.get(end.checked_sub(1)?)?;
        compare(found).is_eq().then_some(found.value)
    }

    fn shape(
        &self,
        text: &str,
        span: Span,
        budget: &mut ProjectionBudget,
        plan: &ReferencePlan,
        depth: usize,
    ) -> Result<Value, ()> {
        budget.node(depth)?;
        match (plan, text.as_bytes()[span.start as usize]) {
            (ReferencePlan::Reference, b'"') => {
                let leaf = span.read(text);
                debit(&mut budget.shape, leaf.len())?;
                serde_json::from_str::<String>(leaf)
                    .map(Value::String)
                    .map_err(|_| ())
            }
            (ReferencePlan::Object(_), b'{') => {
                let mut object = Map::new();
                for (key, child) in plan.properties() {
                    debit(&mut budget.shape, key.len())?;
                    if let Some(member) = self.member(span.start, key) {
                        object.insert(
                            key.into(),
                            self.shape(text, member, budget, child, depth + 1)?,
                        );
                    }
                }
                Ok(Value::Object(object))
            }
            _ => Ok(Value::Null), // present, but of the wrong type (also for optional properties)
        }
    }
}

fn is_decoder_tag(raw: &str) -> bool {
    const TAGS: [&str; 2] = [
        "$serde_json::private::RawValue",
        "$serde_json::private::Number",
    ];
    // A possible spelling is at most six bytes per ASCII character. Do not
    // decode arbitrary keys, particularly those in otherwise opaque arrays.
    if raw.len() > 6 * TAGS[0].len() + 2
        || !(raw.starts_with("\"$") || raw.starts_with("\"\\u0024"))
    {
        return false;
    }
    serde_json::from_str::<String>(raw).is_ok_and(|name| TAGS.contains(&name.as_str()))
}

struct Reader<'a> {
    text: &'a str,
    at: usize,
    members: Vec<Member>,
    names: String,
    remaining: usize,
    values: usize,
    value_compatible: bool,
}

impl Reader<'_> {
    fn peek(&mut self) -> Option<u8> {
        let bytes = self.text.as_bytes();
        while matches!(bytes.get(self.at), Some(b' ' | b'\t' | b'\r' | b'\n')) {
            self.at += 1;
        }
        bytes.get(self.at).copied()
    }

    fn eat(&mut self, byte: u8) -> bool {
        if self.peek() == Some(byte) {
            self.at += 1;
            true
        } else {
            false
        }
    }

    // RawJson or the engine's serializer already checked JSON syntax. Locate the
    // end without allocating string contents. Raw JSON permits unpaired surrogate
    // escapes; serde_json::Value does not. Remember that distinction for local delivery.
    fn string(&mut self) -> Result<Span, ()> {
        if !self.eat(b'"') {
            return Err(());
        }
        let start = self.at - 1;
        loop {
            self.at += self.text[self.at..].find(['"', '\\']).ok_or(())?;
            let quote = self.text.as_bytes()[self.at] == b'"';
            self.at += 1;
            if quote {
                return Ok(Span::new(start, self.at));
            }
            let escape = *self.text.as_bytes().get(self.at).ok_or(())?;
            self.at += 1;
            if escape == b'u' {
                let unit = self.hex_unit()?;
                match unit {
                    0xd800..=0xdbff => {
                        let pair = self.text[self.at..]
                            .strip_prefix("\\u")
                            .and_then(|s| s.get(..4))
                            .and_then(|s| u16::from_str_radix(s, 16).ok());
                        if matches!(pair, Some(0xdc00..=0xdfff)) {
                            self.at += 6;
                        } else {
                            self.value_compatible = false;
                        }
                    }
                    0xdc00..=0xdfff => self.value_compatible = false,
                    _ => (),
                }
            }
        }
    }

    fn hex_unit(&mut self) -> Result<u16, ()> {
        let digits = self.text.get(self.at..self.at + 4).ok_or(())?;
        self.at += 4;
        u16::from_str_radix(digits, 16).map_err(|_| ())
    }

    fn value(&mut self, depth: usize, addressable: bool) -> Result<Span, ()> {
        if depth > MAX_DEPTH {
            return Err(());
        }
        debit(&mut self.values, 1)?;
        let token = self.peek().ok_or(())?;
        let start = self.at;
        match token {
            b'{' | b'[' => {
                self.at += 1;
                let object = token == b'{';
                let close = if object { b'}' } else { b']' };
                if !self.eat(close) {
                    loop {
                        let name = if object {
                            let key = self.string()?;
                            // Value's deserializer can reinterpret serde_json's private map
                            // tags. Never authorize a local body using their wire shape.
                            if self.value_compatible && is_decoder_tag(key.read(self.text)) {
                                self.value_compatible = false;
                            }
                            if !self.eat(b':') {
                                return Err(());
                            }
                            if addressable {
                                Some(self.name(key)?)
                            } else {
                                None
                            }
                        } else {
                            None
                        };
                        let value = self.value(depth + 1, name.is_some())?;
                        if let Some(name) = name {
                            self.members.push(Member {
                                parent: start as u32,
                                name,
                                value,
                            });
                        }
                        if self.eat(close) {
                            break;
                        }
                        if !self.eat(b',') {
                            return Err(());
                        }
                    }
                }
            }
            b'"' => return self.string(),
            b'n' => self.literal("null")?,
            b'f' => self.literal("false")?,
            b't' => self.literal("true")?,
            b'-' | b'0'..=b'9' => {
                let rest = &self.text[self.at..];
                self.at += rest
                    .find([',', ']', '}', ' ', '\t', '\r', '\n'])
                    .unwrap_or(rest.len());
                // A number outside Value's range still travels unchanged to an encoded target.
                if self.value_compatible {
                    self.value_compatible =
                        serde_json::from_str::<serde_json::Number>(&self.text[start..self.at])
                            .is_ok();
                }
            }
            _ => return Err(()),
        }
        Ok(Span::new(start, self.at))
    }

    fn literal(&mut self, literal: &str) -> Result<(), ()> {
        if !self.text[self.at..].starts_with(literal) {
            return Err(());
        }
        self.at += literal.len();
        Ok(())
    }

    fn name(&mut self, key: Span) -> Result<Span, ()> {
        let raw = key.read(self.text);
        // Debit before decoding or growing either buffer. Box the finished
        // buffers so their retained capacities cannot exceed the queue reservation.
        debit(&mut self.remaining, size_of::<Member>() + raw.len() - 2)?;
        let start = self.names.len();
        if raw.contains('\\') {
            self.names
                .push_str(&serde_json::from_str::<String>(raw).map_err(|_| ())?);
        } else {
            self.names.push_str(&raw[1..raw.len() - 1]);
        }
        Ok(Span::new(start, self.names.len()))
    }
}
