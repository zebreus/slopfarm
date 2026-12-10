//! How many tokens a part of a request takes: the unit in which routing measures requests,
//! the starts of their prompts and what models take.

use slopfarm_types::Value;

/// What an image, audio or file part counts as, in tokens. Providers document 765 to 2,645
/// tokens for an image of 1920 by 1080 pixels; seen live on 2026-12-09, it took 968 at
/// DeepSeek V4.1 Flash and 2,042 at Nemotron 3.5 Super VL.
const MEDIA_TOKENS: u64 = 1_600;

/// About how many tokens a part of a request takes: one for four ASCII characters or for
/// any other character, and 1,600 for each image, audio or file part.
pub(crate) fn count(value: &Value) -> u64 {
    match value {
        Value::String(text) => {
            let ascii = text.bytes().filter(u8::is_ascii).count() as u64;
            ascii.div_ceil(4) + text.chars().filter(|c| !c.is_ascii()).count() as u64
        }
        Value::Array(items) => items.iter().map(count).sum(),
        Value::Object(fields) => fields
            .iter()
            .map(|(name, value)| match name.as_str() {
                "image_url" | "input_audio" | "file" => MEDIA_TOKENS,
                _ => count(value),
            })
            .sum(),
        _ => 0,
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn input_is_counted_in_tokens() {
        let request = json!({"model": "m", "messages": [
            {"role": "user", "content": [
                {"type": "text", "text": "a".repeat(4000)},
                {"type": "image_url", "image_url": {"url": format!("data:image/png;base64,{}", "A".repeat(100_000))}},
            ]},
            {"role": "user", "content": "äöü"},
        ]});
        // 1,000 for the text, 1,600 for the image, 3 for the umlauts, and a few for names.
        let tokens = count(&request);
        assert!((2603..2620).contains(&tokens), "{tokens}");
    }
}
