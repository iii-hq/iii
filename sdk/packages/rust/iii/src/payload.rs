//! Payloads that are read once, into what a handler takes, and written once.
//!
//! serde reads an enum that is tagged by a member (`type`) into a buffer of its
//! own and only then into the enum: a payload in [`Message`] was taken apart
//! into that buffer, built into a [`Value`], and taken apart again for the
//! handler's type. The two messages that carry payloads are read here as plain
//! structs, with the payload as the text it is, and a typed handler reads its
//! own type out of that text. Its result is written as text too.
//!
//! The tree is still built where something looks into it: a function's match
//! and deliver hooks, the filters of a local call, recorded payloads, a payload
//! with a stream in it, and what a caller gets from `call`.
//!
//! [`Message`]: crate::protocol::Message

use std::{borrow::Cow, io, sync::Arc};

use futures_util::future::BoxFuture;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{
    Value,
    ser::{CompactFormatter, Formatter},
    value::RawValue,
};
use uuid::Uuid;

use crate::{
    error::Error,
    iii::{handler_input, handler_output},
    protocol::{Activation, Caller, ErrorBody, FxReference, read_publication_id},
    types::RemoteFunctionHandlerWithMetadata,
};

/// A call's input or a result: a tree, or JSON text.
#[derive(Debug, Clone)]
pub enum Payload {
    Tree(Value),
    /// One JSON value, as serde_json read or wrote it.
    Text(String),
}

/// A registered handler. A tree is answered with a tree and a text with a
/// text, so what was read without a tree is answered without one.
pub type PayloadHandler =
    Arc<dyn Fn(Payload, Option<Value>) -> BoxFuture<'static, Result<Payload, Error>> + Send + Sync>;

/// `handler` for payloads: a text becomes the tree it takes, and its answer a
/// text again.
pub(crate) fn from_tree_handler(handler: RemoteFunctionHandlerWithMetadata) -> PayloadHandler {
    Arc::new(move |payload: Payload, metadata: Option<Value>| {
        let form = payload.form();
        match payload.into_value() {
            Ok(input) => {
                let output = handler(input, metadata);
                Box::pin(async move { output.await.and_then(|output| form.write(output)) })
            }
            Err(error) => Box::pin(async move { Err(error) }),
        }
    })
}

/// `handler` for trees alone.
pub(crate) fn into_tree_handler(handler: PayloadHandler) -> RemoteFunctionHandlerWithMetadata {
    Arc::new(move |input: Value, metadata: Option<Value>| {
        let output = handler(Payload::Tree(input), metadata);
        Box::pin(async move { output.await.and_then(Payload::into_value) })
    })
}

/// The form of a payload, which its answer has too.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Form {
    Tree,
    Text,
}

impl Payload {
    pub(crate) fn form(&self) -> Form {
        match self {
            Payload::Tree(_) => Form::Tree,
            Payload::Text(_) => Form::Text,
        }
    }

    /// The handler's input.
    ///
    /// An array goes through the tree, whose reader keeps it out of structs
    /// with named fields (see [`handler_input`]). So does text that can't be
    /// read as a `T`: the caller gets the same error as from a tree, and a
    /// member written twice counts once.
    pub(crate) fn read<T: DeserializeOwned + 'static>(self) -> Result<T, Error> {
        if let Payload::Text(text) = &self {
            if !text.trim_start().starts_with('[') {
                if let Ok(input) = serde_json::from_str(text) {
                    return Ok(input);
                }
            }
        }
        handler_input(self.into_value()?)
    }

    pub(crate) fn into_value(self) -> Result<Value, Error> {
        match self {
            Payload::Tree(value) => Ok(value),
            Payload::Text(text) => {
                serde_json::from_str(&text).map_err(|e| Error::Serde(e.to_string()))
            }
        }
    }

    /// The tree, built when there is none; `null` for text too deep for one.
    pub(crate) fn to_value(&self) -> Cow<'_, Value> {
        match self {
            Payload::Tree(value) => Cow::Borrowed(value),
            Payload::Text(text) => Cow::Owned(serde_json::from_str(text).unwrap_or_default()),
        }
    }

    pub(crate) fn is_null(&self) -> bool {
        match self {
            Payload::Tree(value) => value.is_null(),
            Payload::Text(text) => text == "null",
        }
    }

    /// Whether text may hold a stream, a ref or a placeholder
    /// (`{ channel_id, access_key, direction }`): `false` is certain. The
    /// member's name could also be written with escapes, as nobody does.
    pub(crate) fn may_hold_stream(&self) -> bool {
        match self {
            Payload::Tree(_) => true,
            Payload::Text(text) => text.contains("\"access_key\"") || text.contains("\\u00"),
        }
    }
}

impl Form {
    /// A handler's output as a payload of this form.
    pub(crate) fn write<R: Serialize + 'static>(self, output: R) -> Result<Payload, Error> {
        match self {
            Form::Tree => handler_output(output).map(Payload::Tree),
            Form::Text => to_text(&output).map(Payload::Text),
        }
    }
}

fn to_text<R: Serialize>(output: &R) -> Result<String, Error> {
    let mut text = Vec::with_capacity(128);
    output
        .serialize(&mut serde_json::Serializer::with_formatter(
            &mut text,
            AsTree::default(),
        ))
        .map_err(|e| Error::Serde(e.to_string()))?;
    String::from_utf8(text).map_err(|e| Error::Serde(e.to_string()))
}

/// The most levels of a result that the engine reads: serde_json reads 127,
/// and the message around the result is one.
const DEEPEST_RESULT: usize = 126;

/// Writes what a tree would hold: an `f32` as the `f64` it is, no integer
/// beyond 64 bits, and a member's name as the number it was made of. A result
/// that the engine could not read is an error here: the engine drops the
/// message, and the caller would wait for its timeout.
#[derive(Default)]
struct AsTree {
    depth: usize,
    in_name: bool,
}

impl AsTree {
    fn check(depth: usize) -> io::Result<()> {
        if depth > DEEPEST_RESULT {
            return Err(io::Error::other(format!(
                "the result is nested deeper than {DEEPEST_RESULT} levels"
            )));
        }
        Ok(())
    }

    fn open(&mut self) -> io::Result<()> {
        self.depth += 1;
        Self::check(self.depth)
    }

    /// An implementation of `Serialize` that says it has no members and then
    /// writes one is closed twice: that text would be no JSON.
    fn close(&mut self) -> io::Result<()> {
        self.depth = self
            .depth
            .checked_sub(1)
            .ok_or_else(|| io::Error::other("the result has more members than its length"))?;
        Ok(())
    }
}

/// How deep the arrays and objects of `value` go.
fn levels(value: &Value) -> usize {
    match value {
        Value::Array(items) => 1 + items.iter().map(levels).max().unwrap_or(0),
        Value::Object(members) => 1 + members.values().map(levels).max().unwrap_or(0),
        _ => 0,
    }
}

impl Formatter for AsTree {
    fn begin_array<W: ?Sized + io::Write>(&mut self, writer: &mut W) -> io::Result<()> {
        self.open()?;
        writer.write_all(b"[")
    }

    fn end_array<W: ?Sized + io::Write>(&mut self, writer: &mut W) -> io::Result<()> {
        self.close()?;
        writer.write_all(b"]")
    }

    fn begin_object<W: ?Sized + io::Write>(&mut self, writer: &mut W) -> io::Result<()> {
        self.open()?;
        writer.write_all(b"{")
    }

    fn end_object<W: ?Sized + io::Write>(&mut self, writer: &mut W) -> io::Result<()> {
        self.close()?;
        writer.write_all(b"}")
    }

    fn begin_object_key<W: ?Sized + io::Write>(
        &mut self,
        writer: &mut W,
        first: bool,
    ) -> io::Result<()> {
        self.in_name = true;
        CompactFormatter.begin_object_key(writer, first)
    }

    fn end_object_key<W: ?Sized + io::Write>(&mut self, writer: &mut W) -> io::Result<()> {
        self.in_name = false;
        CompactFormatter.end_object_key(writer)
    }

    fn write_f32<W: ?Sized + io::Write>(&mut self, writer: &mut W, value: f32) -> io::Result<()> {
        if self.in_name {
            return CompactFormatter.write_f32(writer, value);
        }
        self.write_f64(writer, f64::from(value))
    }

    fn write_i128<W: ?Sized + io::Write>(&mut self, writer: &mut W, value: i128) -> io::Result<()> {
        if self.in_name {
            return CompactFormatter.write_i128(writer, value);
        }
        match (u64::try_from(value), i64::try_from(value)) {
            (Ok(value), _) => self.write_u64(writer, value),
            (_, Ok(value)) => self.write_i64(writer, value),
            _ => Err(io::Error::other("number out of range")),
        }
    }

    fn write_u128<W: ?Sized + io::Write>(&mut self, writer: &mut W, value: u128) -> io::Result<()> {
        if self.in_name {
            return CompactFormatter.write_u128(writer, value);
        }
        match u64::try_from(value) {
            Ok(value) => self.write_u64(writer, value),
            Err(_) => Err(io::Error::other("number out of range")),
        }
    }

    /// A `RawValue`, which can hold what no tree does.
    fn write_raw_fragment<W: ?Sized + io::Write>(
        &mut self,
        writer: &mut W,
        fragment: &str,
    ) -> io::Result<()> {
        let value: Value = serde_json::from_str(fragment)?;
        Self::check(self.depth + levels(&value))?;
        writer.write_all(fragment.as_bytes())
    }
}

/// `invokefunction`, with its payload as text.
#[derive(Deserialize)]
pub(crate) struct Invocation<'a> {
    #[serde(default, deserialize_with = "read_publication_id")]
    pub publication_id: Option<Uuid>,
    pub fx_context: Option<FxReference>,
    pub invocation_id: Option<Uuid>,
    pub function_id: String,
    #[serde(borrow)]
    pub data: &'a RawValue,
    pub traceparent: Option<String>,
    pub baggage: Option<String>,
    pub metadata: Option<Value>,
    pub namespace: Option<String>,
    pub caller: Option<Box<Caller>>,
    pub observe_depth: Option<u32>,
    pub activation: Option<Activation>,
}

/// `invocationresult`, with its result as text.
#[derive(Deserialize)]
pub(crate) struct Outcome<'a> {
    pub invocation_id: Uuid,
    #[serde(borrow)]
    pub result: Option<&'a RawValue>,
    pub error: Option<ErrorBody>,
}

/// A message that carries a payload.
pub(crate) enum Carrier<'a> {
    Invocation(Invocation<'a>),
    Outcome(Outcome<'a>),
}

impl<'a> Carrier<'a> {
    /// `None` for any other message, and for one that isn't written as the
    /// engine writes it, the type first: it is read as a
    /// [`Message`](crate::protocol::Message).
    pub(crate) fn read(message: &'a str) -> Option<Self> {
        if message.starts_with(r#"{"type":"invokefunction""#) {
            serde_json::from_str(message).ok().map(Self::Invocation)
        } else if message.starts_with(r#"{"type":"invocationresult""#) {
            serde_json::from_str(message).ok().map(Self::Outcome)
        } else {
            None
        }
    }
}

#[derive(Serialize)]
#[serde(tag = "type", rename = "invocationresult")]
struct AnswerHead<'a> {
    invocation_id: Uuid,
    function_id: &'a str,
}

/// The members of an `invocationresult` after its result.
#[derive(Serialize)]
pub(crate) struct AnswerTail<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub traceparent: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub baggage: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub matched: Option<&'a [String]>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub delivered: bool,
}

/// The `invocationresult` of a `result` that is text already: what
/// `Message::InvocationResult` serializes to.
pub(crate) fn answer(
    invocation_id: Uuid,
    function_id: &str,
    result: &str,
    tail: &AnswerTail<'_>,
) -> Result<String, Error> {
    let head = serde_json::to_string(&AnswerHead {
        invocation_id,
        function_id,
    })?;
    let tail = serde_json::to_string(tail)?;
    let mut answer = String::with_capacity(head.len() + result.len() + tail.len() + 16);
    // Both are objects: the head without its end, the tail without its start.
    answer.push_str(&head[..head.len() - 1]);
    answer.push_str(",\"result\":");
    answer.push_str(result);
    if tail.len() > 2 {
        answer.push(',');
    }
    answer.push_str(&tail[1..]);
    Ok(answer)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use serde_json::json;

    use super::*;
    use crate::protocol::Message;

    #[derive(Debug, Serialize, Deserialize)]
    struct Row {
        name: String,
        count: Option<i64>,
        #[serde(default)]
        tags: Vec<String>,
    }

    /// What `text` reads as, which is the same as from a tree.
    fn read<T: DeserializeOwned + std::fmt::Debug + 'static>(text: &str) -> String {
        let from_text = Payload::Text(text.into()).read::<T>();
        let tree = Payload::Tree(serde_json::from_str(text).unwrap());
        assert_eq!(format!("{from_text:?}"), format!("{:?}", tree.read::<T>()));
        format!("{from_text:?}")
    }

    #[test]
    fn text_reads_as_its_tree_does() {
        assert!(read::<Row>(r#"{"name":"a","count":1,"other":[1]}"#).starts_with("Ok"));
        // The errors too.
        assert!(read::<Row>(r#"{"count":1}"#).contains("missing field `name`"));
        assert!(read::<Row>(r#"{"name":1}"#).contains("invalid type"));
        assert!(read::<Row>(r#""a""#).starts_with("Err"));
        assert!(read::<Row>("null").starts_with("Err"));
        // An array never becomes a struct with named fields.
        assert!(read::<Row>(r#"["a",1,[]]"#).contains("expected an object"));
        assert!(read::<Row>(r#" ["a",1,[]]"#).contains("expected an object"));
        assert!(read::<Vec<Row>>(r#"[{"name":"a"}]"#).starts_with("Ok"));
        assert!(read::<Value>(r#"["a",1,{"b":[]}]"#).starts_with("Ok"));
        // A member written twice counts once, and the last one wins.
        assert!(read::<Row>(r#"{"name":"a","name":"b"}"#).contains(r#"name: "b""#));
        assert!(read::<f32>("0.1").contains("0.1"));
        assert!(read::<BTreeMap<u32, f64>>(r#"{"7":1}"#).starts_with("Ok"));
        assert!(read::<Option<Row>>("null").contains("None"));
    }

    #[test]
    fn text_too_deep_for_a_tree_is_an_error_and_not_a_null() {
        let deep = format!(r#"{{"name":{}{}}}"#, "[".repeat(200), "]".repeat(200));
        let error = Payload::Text(deep.clone()).read::<Row>().unwrap_err();
        assert!(matches!(error, Error::Serde(_)), "{error:?}");
        assert!(Payload::Text(deep).into_value().is_err());
    }

    /// What a value is written as, which holds what its tree does.
    fn written<T: Serialize + Clone + 'static>(value: T) -> String {
        let tree = Form::Tree.write(value.clone()).unwrap();
        let Payload::Text(text) = Form::Text.write(value).unwrap() else {
            panic!("text is answered with text");
        };
        let read: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(read, tree.into_value().unwrap());
        text
    }

    #[test]
    fn a_result_is_written_with_the_numbers_of_its_tree() {
        assert_eq!(written(0.1_f32), "0.10000000149011612");
        assert_eq!(written(0.1_f64), "0.1");
        assert_eq!(written(f32::NAN), "null");
        assert_eq!(written(u128::from(u64::MAX)), u64::MAX.to_string());
        assert_eq!(written(i128::from(i64::MIN)), i64::MIN.to_string());
        for form in [Form::Tree, Form::Text] {
            for error in [
                form.write(u128::MAX).unwrap_err(),
                form.write(i128::MIN).unwrap_err(),
            ] {
                assert!(error.to_string().contains("out of range"), "{error}");
            }
            // Only text and numbers can name a member.
            let keys = BTreeMap::from([(vec![1], 1)]);
            assert!(form.write(keys).is_err());
        }
        assert_eq!(written(()), "null");
        assert_eq!(written(json!({ "b": 1, "a": [] })), r#"{"a":[],"b":1}"#);
    }

    #[test]
    fn a_number_that_names_a_member_is_written_as_in_a_tree() {
        assert_eq!(
            written(BTreeMap::from([(u128::MAX, 1)])),
            format!(r#"{{"{}":1}}"#, u128::MAX)
        );
        assert_eq!(
            written(BTreeMap::from([(i128::MIN, 1)])),
            format!(r#"{{"{}":1}}"#, i128::MIN)
        );
        #[derive(Clone)]
        struct ByF32(f32, f32);
        impl Serialize for ByF32 {
            fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                serializer.collect_map([(self.0, self.1)])
            }
        }
        // The name is the `f32`, the member's value the `f64` it is.
        assert_eq!(written(ByF32(0.1, 0.1)), r#"{"0.1":0.10000000149011612}"#);
        // A value under such a name is still held to 64 bits.
        for form in [Form::Tree, Form::Text] {
            let error = form.write(BTreeMap::from([(u128::MAX, u128::MAX)]));
            let error = error.unwrap_err().to_string();
            assert!(error.contains("out of range"), "{error}");
        }
    }

    fn nested(levels: usize) -> String {
        format!("{}{}", "[".repeat(levels), "]".repeat(levels))
    }

    /// The deepest result that is written is the deepest that an engine reads.
    #[test]
    fn a_result_too_deep_for_the_engine_is_an_error() {
        fn tree(levels: usize) -> Value {
            (1..levels).fold(json!([]), |inner, _| json!([inner]))
        }
        #[derive(Serialize)]
        struct Around {
            raw: Box<RawValue>,
        }
        let around = |levels| Around {
            raw: RawValue::from_string(nested(levels)).unwrap(),
        };
        let written = [
            Form::Text.write(tree(DEEPEST_RESULT)),
            Form::Text.write(around(DEEPEST_RESULT - 1)),
        ];
        for payload in written {
            let Payload::Text(text) = payload.unwrap() else {
                panic!("text is answered with text");
            };
            let tail = AnswerTail {
                traceparent: None,
                baggage: None,
                matched: None,
                delivered: false,
            };
            let message = answer(Uuid::nil(), "f", &text, &tail).unwrap();
            assert!(serde_json::from_str::<Message>(&message).is_ok());
            // So a look for streams in it, which reads its tree, can't fail.
            assert!(Payload::Text(text.clone()).into_value().is_ok());
            let deeper = message.replace(&text, &format!("[{text}]"));
            assert!(serde_json::from_str::<Message>(&deeper).is_err());
        }
        for error in [
            Form::Text.write(tree(DEEPEST_RESULT + 1)),
            Form::Text.write(around(DEEPEST_RESULT)),
        ] {
            let error = error.unwrap_err().to_string();
            assert!(error.contains("nested deeper than 126 levels"), "{error}");
        }
    }

    /// What no engine reads is an error here, not a result nobody gets.
    #[test]
    fn a_raw_result_that_is_no_tree_is_an_error() {
        for raw in ["1e999", r#""\ud800""#] {
            let raw = RawValue::from_string(raw.to_string()).unwrap();
            assert!(Form::Text.write(raw).is_err());
        }
        let raw = RawValue::from_string(r#"{"b": 1, "a": [2]}"#.to_string()).unwrap();
        assert_eq!(written(raw), r#"{"b": 1, "a": [2]}"#);
    }

    #[test]
    fn a_result_with_a_wrong_length_is_an_error_and_not_broken_text() {
        struct Wrong;
        impl Serialize for Wrong {
            fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                use serde::ser::SerializeStruct;
                let mut members = serializer.serialize_struct("Wrong", 0)?;
                members.serialize_field("a", &1)?;
                members.end()
            }
        }
        let error = Form::Text.write(Wrong).unwrap_err().to_string();
        assert!(error.contains("more members"), "{error}");
    }

    #[test]
    fn a_results_text_has_the_order_of_its_type() {
        #[derive(Clone, Serialize)]
        struct Output {
            z: i64,
            a: &'static str,
        }
        assert_eq!(written(Output { z: 1, a: "é\n" }), r#"{"z":1,"a":"é\n"}"#);
    }

    #[test]
    fn an_answer_of_text_is_what_the_message_serializes_to() {
        let id = Uuid::new_v4();
        for (matched, delivered) in [
            (None, false),
            (None, true),
            (Some(vec![]), false),
            (Some(vec!["a".to_string(), "b\"".to_string()]), false),
        ] {
            for traceparent in [None, Some("00-1-2-01".to_string())] {
                let result = json!({ "text": "a\"b", "rows": [1, null] });
                let text = answer(
                    id,
                    "db::\"query\"",
                    &result.to_string(),
                    &AnswerTail {
                        traceparent: traceparent.as_deref(),
                        baggage: traceparent.as_deref(),
                        matched: matched.as_deref(),
                        delivered,
                    },
                )
                .unwrap();
                let message = Message::InvocationResult {
                    invocation_id: id,
                    function_id: "db::\"query\"".into(),
                    result: Some(result),
                    error: None,
                    traceparent: traceparent.clone(),
                    baggage: traceparent,
                    matched: matched.clone(),
                    delivered,
                };
                assert_eq!(text, serde_json::to_string(&message).unwrap());
            }
        }
    }

    #[test]
    fn a_message_that_carries_a_payload_is_read_as_the_engine_writes_it() {
        let caller = Caller {
            worker_id: Some("w".into()),
            ..Caller::default()
        };
        let publication = Uuid::new_v4();
        let call = Message::InvokeFunction {
            publication_id: Some(publication),
            fx_context: Some(serde_json::from_value(json!(publication)).unwrap()),
            invocation_id: Some(Uuid::nil()),
            function_id: "f".into(),
            data: json!({ "n": [1, { "a": "\u{1}é" }] }),
            traceparent: Some("t".into()),
            baggage: Some("b".into()),
            action: None,
            metadata: Some(json!({ "m": 1 })),
            namespace: Some("tenant".into()),
            caller: Some(Box::new(caller.clone())),
            observe_depth: Some(2),
            activation: None,
        };
        let text = serde_json::to_string(&call).unwrap();
        let Some(Carrier::Invocation(read)) = Carrier::read(&text) else {
            panic!("a call");
        };
        assert_eq!(read.publication_id, Some(publication));
        let context = serde_json::to_value(read.fx_context.unwrap()).unwrap();
        assert_eq!(context, json!(publication));
        assert_eq!(read.namespace.as_deref(), Some("tenant"));
        assert_eq!(read.invocation_id, Some(Uuid::nil()));
        assert_eq!(read.function_id, "f");
        assert_eq!(read.data.get(), r#"{"n":[1,{"a":"\u0001é"}]}"#);
        assert_eq!(read.traceparent.as_deref(), Some("t"));
        assert_eq!(read.baggage.as_deref(), Some("b"));
        assert_eq!(read.metadata, Some(json!({ "m": 1 })));
        assert_eq!(read.caller.as_deref(), Some(&caller));
        assert_eq!(read.observe_depth, Some(2));
        assert!(read.activation.is_none());

        let result = r#"{"type":"invocationresult","invocation_id":"00000000-0000-0000-0000-000000000000","function_id":"f","result":"#;
        for (end, expected) in [("null}", None), (r#"{"a":1}}"#, Some(r#"{"a":1}"#))] {
            let text = format!("{result}{end}");
            let Some(Carrier::Outcome(read)) = Carrier::read(&text) else {
                panic!("a result");
            };
            assert_eq!(read.result.map(RawValue::get), expected);
            assert!(read.error.is_none());
        }

        // Read as a `Message`, which says what is wrong with it.
        for other in [
            r#"{"type":"ping"}"#,
            r#"{"function_id":"f","type":"invokefunction","data":1}"#,
            r#"{"type":"invokefunction","function_id":1,"data":1}"#,
        ] {
            assert!(Carrier::read(other).is_none(), "{other}");
        }
    }

    /// A call with a publication id that is not one must be refused, not taken
    /// for a call of an engine that sends none.
    #[test]
    fn a_publication_id_is_read_as_the_message_reads_it() {
        let id = Uuid::new_v4();
        for (written, expected) in [
            (None, None),
            (Some(json!(id)), Some(id)),
            (Some(Value::Null), Some(Uuid::nil())),
            (Some(json!("not an id")), Some(Uuid::nil())),
            (Some(json!(id.simple())), Some(Uuid::nil())),
            (Some(json!(1)), Some(Uuid::nil())),
        ] {
            let member = written.map_or(String::new(), |id| format!(r#""publication_id":{id},"#));
            let text =
                format!(r#"{{"type":"invokefunction",{member}"function_id":"f","data":null}}"#);
            let Some(Carrier::Invocation(read)) = Carrier::read(&text) else {
                panic!("a call: {text}");
            };
            assert_eq!(read.publication_id, expected, "{text}");
            let Message::InvokeFunction { publication_id, .. } =
                serde_json::from_str(&text).unwrap()
            else {
                panic!("a call: {text}");
            };
            assert_eq!(publication_id, expected, "{text}");
        }
    }

    #[test]
    fn a_stream_in_text_is_never_missed() {
        let stream = json!({ "channel_id": "c", "access_key": "k", "direction": "read" });
        for (text, may) in [
            (json!({ "file": stream }).to_string(), true),
            (r#"{"access_key" : "k"}"#.to_string(), true),
            (r#"{"\u0061ccess_key":"k"}"#.to_string(), true),
            (json!({ "id": "access_key_id" }).to_string(), false),
            (json!({ "rows": [1, "é"] }).to_string(), false),
        ] {
            assert_eq!(Payload::Text(text.clone()).may_hold_stream(), may, "{text}");
        }
    }
}
