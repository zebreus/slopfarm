//! Encrypted reasoning. Some models, such as Meta's Muse, answer their reasoning only as an
//! encrypted blob in `reasoning_details`, which consumers may send back with later turns.
//! Only the target that wrote a blob can read it, and bills it as input again; other
//! providers ignore it or refuse the request. slopfarm notes of each blob that it delivers
//! the target that wrote it and the reasoning tokens it holds, as the provider reported
//! them, and sends a blob back only to that target. It counts a blob as those tokens, so
//! that a conversation counts the same in every turn, wherever it goes. It keeps this in
//! memory, as routing must not wait for the journal, and in the journal for after a
//! restart.

use std::collections::HashMap;
use std::sync::Mutex;

use ring::digest::{SHA256, digest};
use slopfarm_types::{ChatRequest, Extra, Value};

use crate::journal::Store;
use crate::lock;

/// About how many characters of a blob hold one reasoning token, for blobs that slopfarm
/// did not deliver: seen in Muse's blobs in December 2026 (docs/providers.md).
const CHARS_PER_TOKEN: usize = 10;

/// A blob that slopfarm delivered: the target that wrote it, as `<provider>/<model>`, and
/// the reasoning tokens it holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Blob {
    pub(crate) target: String,
    pub(crate) tokens: u64,
}

/// The blobs that slopfarm delivered, by the SHA-256 hash of their data.
#[derive(Debug, Default)]
pub(crate) struct Blobs(Mutex<HashMap<Vec<u8>, Blob>>);

impl Blobs {
    /// The blobs that the journal keeps.
    pub(crate) async fn load(store: &Store) -> Self {
        let kept = store.blobs().await.unwrap_or_else(|error| {
            tracing::warn!(%error, "cannot read the blobs of encrypted reasoning");
            Vec::new()
        });
        Self(Mutex::new(kept.into_iter().collect()))
    }

    /// Notes a blob that slopfarm delivered, by the hash of its data.
    pub(crate) fn note(&self, hash: Vec<u8>, blob: Blob) {
        lock(&self.0).insert(hash, blob);
    }

    /// How many tokens a blob counts as: those it holds, else about as many as its size.
    pub(crate) fn tokens(&self, data: &str) -> u64 {
        lock(&self.0)
            .get(&hash(data))
            .map_or(estimate(data.len()), |blob| blob.tokens)
    }

    /// How many blobs each target wrote, of those that slopfarm knows.
    pub(crate) fn written(&self) -> HashMap<String, usize> {
        let mut written = HashMap::new();
        for blob in lock(&self.0).values() {
            *written.entry(blob.target.clone()).or_default() += 1;
        }
        written
    }

    /// Whether a request holds blobs that `target` cannot read: those that another target
    /// wrote, and those that slopfarm did not deliver.
    pub(crate) fn foreign(&self, chat: &ChatRequest, target: &str) -> bool {
        (chat.messages.iter())
            .flat_map(|message| details(&message.extra))
            .any(|detail| !self.readable(detail, target))
    }

    /// Takes the blobs that `target` cannot read out of a request.
    pub(crate) fn take_foreign(&self, chat: &mut ChatRequest, target: &str) {
        for message in &mut chat.messages {
            if let Some(Value::Array(details)) = message.extra.get_mut(DETAILS) {
                details.retain(|detail| self.readable(detail, target));
                if details.is_empty() {
                    message.extra.remove(DETAILS);
                }
            }
        }
    }

    /// Whether `target` can read a detail of reasoning: any but a blob it did not write.
    fn readable(&self, detail: &Value, target: &str) -> bool {
        detail["type"] != ENCRYPTED
            || (detail["data"].as_str())
                .is_some_and(|data| lock(&self.0).get(&hash(data)).is_some_and(|blob| blob.target == target))
    }
}

/// The data of the blobs in a message's or a delta's fields.
pub(crate) fn blobs(extra: &Extra) -> impl Iterator<Item = &str> {
    details(extra)
        .filter(|detail| detail["type"] == ENCRYPTED)
        .filter_map(|detail| detail["data"].as_str())
}

/// The SHA-256 hash of a blob's data.
pub(crate) fn hash(data: &str) -> Vec<u8> {
    digest(&SHA256, data.as_bytes()).as_ref().to_vec()
}

/// About how many reasoning tokens a blob of `size` characters holds.
pub(crate) fn estimate(size: usize) -> u64 {
    (size / CHARS_PER_TOKEN) as u64
}

const DETAILS: &str = "reasoning_details";
/// The type of a detail of reasoning that holds a blob.
pub(crate) const ENCRYPTED: &str = "reasoning.encrypted";

fn details(extra: &Extra) -> impl Iterator<Item = &Value> {
    extra.get(DETAILS).and_then(Value::as_array).into_iter().flatten()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn chat(details: Value) -> ChatRequest {
        serde_json::from_value(json!({"model": "m", "messages": [
            {"role": "user", "content": "Hi"},
            {"role": "assistant", "content": "Hello", "reasoning_details": details},
            {"role": "user", "content": "And?"},
        ]}))
        .unwrap()
    }

    #[test]
    fn a_target_gets_back_only_the_blobs_it_wrote() {
        let blobs = Blobs::default();
        blobs.note(
            hash("mine"),
            Blob {
                target: "go/muse".into(),
                tokens: 207,
            },
        );
        let summary = json!({"type": "reasoning.summary", "summary": "Thought."});
        let mine = json!({"type": "reasoning.encrypted", "data": "mine", "format": "openai-responses-v1"});
        let unknown = json!({"type": "reasoning.encrypted", "data": "unknown"});

        let mut request = chat(json!([summary, mine]));
        assert!(!blobs.foreign(&request, "go/muse"));
        assert!(
            blobs.foreign(&request, "openrouter/muse"),
            "another provider of the model"
        );
        blobs.take_foreign(&mut request, "openrouter/muse");
        assert_eq!(request.messages[1].extra[DETAILS], json!([summary]));

        let mut unknown = chat(json!([unknown]));
        assert!(
            blobs.foreign(&unknown, "go/muse"),
            "a blob that slopfarm did not deliver"
        );
        blobs.take_foreign(&mut unknown, "go/muse");
        assert_eq!(unknown.messages[1].extra.get(DETAILS), None);
        assert!(!blobs.foreign(&chat(json!([summary])), "go/muse"));
    }

    #[test]
    fn a_blob_counts_as_the_tokens_it_holds() {
        let blobs = Blobs::default();
        blobs.note(
            hash("mine"),
            Blob {
                target: "go/muse".into(),
                tokens: 207,
            },
        );
        assert_eq!(blobs.tokens("mine"), 207);
        assert_eq!(
            blobs.tokens(&"x".repeat(2_000)),
            200,
            "one that slopfarm did not deliver"
        );
        assert_eq!(blobs.written(), HashMap::from([("go/muse".to_owned(), 1)]));
    }
}
