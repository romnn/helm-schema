//! Feeds text through every streaming stage struct, one character at a time.

use helm_schema_goyaml::stages::{Indent, Quote, SplitEvent, Splitter, StripNoValue, Trim};
use serde_json::{Value, json};

pub(crate) fn split_stream(text: &str) -> Vec<String> {
    let mut stage = Splitter::default();
    let mut chunks = Vec::new();
    let mut pending = String::new();
    let mut consume = |event| match event {
        SplitEvent::Text(text) => pending.push_str(&text),
        SplitEvent::End => chunks.push(std::mem::take(&mut pending)),
    };
    for character in text.chars() {
        for event in stage.push(character) {
            consume(event);
        }
    }
    for event in stage.finish() {
        consume(event);
    }

    chunks
}

pub(crate) fn stage_stream(text: &str, width: usize) -> Value {
    let mut indent = Indent::new(width, false);
    let mut nindent = Indent::new(width, true);
    let mut trim = Trim::default();
    let mut quote = Quote::default();
    let mut strip = StripNoValue::default();
    let mut indented = String::new();
    let mut nindented = String::new();
    let mut trimmed = String::new();
    let mut quoted = String::new();
    let mut stripped = String::new();
    for character in text.chars() {
        indented.push_str(&indent.push(character));
        nindented.push_str(&nindent.push(character));
        trimmed.push_str(&trim.push(character));
        quoted.push_str(&quote.push(character));
        stripped.push_str(&strip.push(character));
    }
    indented.push_str(&indent.finish());
    nindented.push_str(&nindent.finish());
    trimmed.push_str(&trim.finish());
    quoted.push_str(&quote.finish());
    stripped.push_str(&strip.finish());
    json!({"split":split_stream(text),"indent":indented,"nindent":nindented,"trim":trimmed,"quote":quoted,"strip":stripped})
}
