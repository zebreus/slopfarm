//! How many tokens a part of a request takes: the unit in which routing measures requests,
//! the starts of their prompts and what models take. A text takes as many as Claude Opus
//! 5's tokenizer counts (`slopfarm-tokenizer`), which counts more for most texts than the
//! tokenizers of other models, so that routing seldom takes a request for smaller than it is.

use std::collections::HashMap;
use std::hash::{DefaultHasher, Hasher};
use std::sync::{LazyLock, Mutex};

use slopfarm_types::{CompletionTokensDetails, PromptTokensDetails, Usage, Value};
use slopfarm_upstream::ENCRYPTED;

use crate::blobs::Blobs;
use crate::lock;

/// What an image, audio, video or file part counts as, in tokens, and an image of a
/// decision's assets. Providers document 765 to 2,645
/// tokens for an image of 1920 by 1080 pixels; seen live on 2026-12-09, it took 968 at
/// DeepSeek V4.1 Flash and 2,042 at Nemotron 3.5 Super VL.
const MEDIA_TOKENS: u64 = 1_600;
/// The shortest text whose count is kept: agents send the messages of a conversation again
/// with each turn, and a longer text takes long enough to count to be worth keeping.
const KEPT_BYTES: usize = 1_000;
/// How many counts are kept at most; then all are dropped.
const KEPT: usize = 100_000;

/// The counts of the long texts counted lately, by a hash of the text.
static COUNTS: LazyLock<Mutex<HashMap<u64, u64>>> = LazyLock::new(Mutex::default);

/// How many tokens a part of a request takes: as many as its texts, the names of its fields
/// among them, 1,600 for each image, audio, video or file part and each image of a
/// decision's assets, and for each blob of encrypted reasoning the reasoning tokens that it
/// holds.
pub(crate) fn count(value: &Value, blobs: &Blobs) -> u64 {
    match value {
        Value::String(text) => tokens(text),
        Value::Array(items) => items.iter().map(|item| count(item, blobs)).sum(),
        Value::Object(fields) => match fields.get("type").and_then(Value::as_str) {
            Some("image_url" | "input_audio" | "video_url" | "file" | "image") => MEDIA_TOKENS,
            Some(ENCRYPTED) => fields
                .get("data")
                .and_then(Value::as_str)
                .map_or(0, |data| blobs.tokens(data)),
            _ => (fields.iter())
                .map(|(name, value)| tokens(name) + count(value, blobs))
                .sum(),
        },
        _ => 0,
    }
}

/// How many tokens a text takes. A long one counted lately is not counted again.
fn tokens(text: &str) -> u64 {
    if text.len() < KEPT_BYTES {
        return slopfarm_tokenizer::count(text);
    }
    let hash = hash(text);
    if let Some(&tokens) = lock(&COUNTS).get(&hash) {
        return tokens;
    }
    let tokens = slopfarm_tokenizer::count(text);
    let mut counts = lock(&COUNTS);
    if counts.len() >= KEPT {
        counts.clear();
    }
    counts.insert(hash, tokens);
    tokens
}

/// A usage in the tokens that slopfarm counts: `input` for the request as the consumer
/// sent it, and the answer's `reasoning` and other `text` counted, with the `hidden`
/// reasoning tokens of its blobs. Cached tokens and cache writes keep their share of the
/// input; counts that slopfarm cannot tell, such as of audio, are left out. The cost stays.
pub(crate) fn in_own_tokens(usage: &mut Usage, input: u64, reasoning: &str, text: &str, hidden: u64) {
    let reasoning = tokens(reasoning) + hidden;
    let output = reasoning + tokens(text);
    let theirs = usage.prompt_tokens.max(1) as f64;
    let share = |part: u64| (part as f64 * input as f64 / theirs).round().min(input as f64) as u64;
    usage.prompt_tokens_details = (usage.prompt_tokens_details.take()).map(|details| PromptTokensDetails {
        cached_tokens: details.cached_tokens.map(share),
        cache_write_tokens: details.cache_write_tokens.map(share),
        ..PromptTokensDetails::default()
    });
    usage.completion_tokens_details = (usage.completion_tokens_details.take()).map(|details| CompletionTokensDetails {
        reasoning_tokens: details.reasoning_tokens.map(|_| reasoning),
        ..CompletionTokensDetails::default()
    });
    (usage.prompt_tokens, usage.completion_tokens, usage.total_tokens) = (input, output, input + output);
}

fn hash(text: &str) -> u64 {
    let mut hasher = DefaultHasher::new();
    hasher.write(text.as_bytes());
    hasher.finish()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn input_is_counted_in_tokens() {
        let image = format!("data:image/png;base64,{}", "A".repeat(100_000));
        let request = json!({"messages": [{"role": "user", "content": [
            {"type": "text", "text": "The quick brown fox jumps over the lazy dog."},
            {"type": "image_url", "image_url": {"url": image}},
        ]}]});
        // 18 for the sentence, 1,600 for the image part however large, and 8 for the
        // names and the other values.
        assert_eq!(count(&request, &Blobs::default()), 1_626);
    }

    /// A field of a tool's schema named like a part, such as `file`, is text.
    #[test]
    fn only_parts_count_as_media() {
        let schema = json!({"type": "object", "properties": {"file": {"type": "string"}}});
        assert_eq!(count(&schema, &Blobs::default()), 7);
    }

    #[test]
    fn the_images_of_a_decision_count_as_media() {
        // 1,600 for the image however large, and 4 for the names `assets` and `a1`.
        let image = json!({"type": "image", "format": "png", "data_base64": "A".repeat(100_000)});
        assert_eq!(count(&json!({"assets": {"a1": image}}), &Blobs::default()), 1_604);
    }

    #[test]
    fn a_long_text_is_counted_once() {
        let text = "Thanks, that works. ".repeat(100);
        assert_eq!(tokens(&text), 800);
        assert_eq!(lock(&COUNTS).get(&hash(&text)), Some(&800));
    }

    #[test]
    fn a_usage_counts_in_own_tokens_at_the_same_cost() {
        let mut usage: Usage = serde_json::from_value(json!({
            "prompt_tokens": 1000, "completion_tokens": 100, "total_tokens": 1100, "cost": 0.0011,
            "prompt_tokens_details": {"cached_tokens": 400, "cache_write_tokens": 100, "audio_tokens": 5},
            "completion_tokens_details": {"reasoning_tokens": 60, "audio_tokens": 5}}))
        .unwrap();
        let (reasoning, text) = (
            "Let me think about the fox.",
            "The quick brown fox jumps over the lazy dog.",
        );
        in_own_tokens(&mut usage, 500, reasoning, text, 40);
        // The reasoning counts with the 40 tokens of its blobs.
        let (reasoned, said) = (
            slopfarm_tokenizer::count(reasoning) + 40,
            slopfarm_tokenizer::count(text),
        );
        // The input as the consumer sent it, with the cached share of the provider's count.
        let output = reasoned + said;
        assert_eq!(
            serde_json::to_value(&usage).unwrap(),
            json!({"prompt_tokens": 500, "completion_tokens": output, "total_tokens": 500 + output, "cost": 0.0011,
                   "prompt_tokens_details": {"cached_tokens": 200, "cache_write_tokens": 50},
                   "completion_tokens_details": {"reasoning_tokens": reasoned}})
        );
    }
}
