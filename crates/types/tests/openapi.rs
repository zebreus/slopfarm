//! Samples generated from OpenAI's OpenAPI description (see `openapi/generate.py`) set
//! every property and use every alternative of the specification. Each must parse into
//! typed fields only, without unknown values or leftover fields, and serialize back
//! to the same JSON.

use std::fmt::Debug;

use serde::{Serialize, de::DeserializeOwned};
use serde_json::Value;
use slopfarm_types::*;

fn strip_nulls(value: Value) -> Value {
    match value {
        Value::Object(map) => Value::Object(
            map.into_iter()
                .filter(|(_, v)| !v.is_null())
                .map(|(k, v)| (k, strip_nulls(v)))
                .collect(),
        ),
        Value::Array(items) => Value::Array(items.into_iter().map(strip_nulls).collect()),
        other => other,
    }
}

fn check<T: Serialize + DeserializeOwned + Debug>(name: &str, samples: &str) {
    let samples: Vec<Value> = serde_json::from_str(samples).unwrap();
    assert!(!samples.is_empty());
    for (i, sample) in samples.into_iter().enumerate() {
        let parsed: T = serde_json::from_value(sample.clone()).unwrap_or_else(|e| panic!("{name} #{i}: {e}"));
        let debug = format!("{parsed:#?}");
        assert!(
            !debug.contains("Other("),
            "{name} #{i} has a value the types do not know:\n{debug}"
        );
        assert!(
            !debug.contains("extra: {\n"),
            "{name} #{i} has fields the types do not know:\n{debug}"
        );
        let back = serde_json::to_value(&parsed).unwrap();
        assert_eq!(strip_nulls(back), strip_nulls(sample), "{name} #{i} changed");
    }
}

#[test]
fn chat_requests() {
    check::<ChatRequest>("chat_request", include_str!("openapi/chat_request.json"));
}

#[test]
fn chat_responses() {
    check::<ChatCompletion>("chat_response", include_str!("openapi/chat_response.json"));
}

#[test]
fn chat_chunks() {
    check::<ChatCompletionChunk>("chat_chunk", include_str!("openapi/chat_chunk.json"));
}

#[test]
fn completion_requests() {
    check::<CompletionRequest>("completion_request", include_str!("openapi/completion_request.json"));
}

#[test]
fn completion_responses() {
    check::<Completion>("completion_response", include_str!("openapi/completion_response.json"));
}

#[test]
fn models() {
    check::<ModelList>("models", include_str!("openapi/models.json"));
}
