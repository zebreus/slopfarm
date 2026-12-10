//! What the providers likely have in their prompt caches. A provider caches what a prompt
//! starts with, and a later prompt that starts the same reads that part from the cache,
//! at a lower price and sooner. slopfarm notes the starts of each prompt that a target
//! answers, whatever name the request used: the tools with the messages up to each one,
//! from 1,250 tokens on. A start counts as cached at that target for as long as
//! the model's cache keeps one after the last prompt that had it: what the configuration
//! says, else what was seen live, else 10 minutes. Neither what providers document nor
//! what they report about their caches counts, as both are often wrong. Other accounts of
//! a provider share the cache only for some models. The routing models send a request
//! where the longest start of it is cached, so that requests that start the same, such as
//! the turns of a conversation, share the cache. slopfarm keeps this in memory, as routing
//! must not wait for the journal, and reads it back from the journal at start.

use std::collections::HashMap;
use std::hash::{DefaultHasher, Hasher};
use std::sync::Mutex;
use std::time::{Duration, SystemTime};

use slopfarm_types::Value;

use crate::bodies::Place;
use crate::journal::Store;
use crate::lock;
use crate::recommend::key;

/// How long a cache keeps a start after the last prompt that had it, for a model that
/// neither the configuration nor [`SEEN`] names: a rough guess between the lives seen.
const LIFE: Duration = Duration::from_secs(10 * 60);
/// How many minutes the caches of some models kept a start after the last prompt that
/// had it, by the model's key, wherever it is served: the longest wait after which a
/// start sent once was still read from the cache, as after every shorter wait. Seen live
/// in December 2026, through OpenCode Go and for MiniMax's models with MiniMax's own API
/// (docs/providers.md).
const SEEN: [(&str, u64); 9] = [
    ("gemini-4-argon", 3),
    ("claude-haiku-5-5", 3),
    ("kimi-k3-1-pro", 10),
    ("minimax-m4", 21),
    ("glm-5-3", 22),
    ("muse-spark-1-3", 22),
    ("deepseek-v4-1-flash", 30),
    ("muse-ember-1-1", 30),
    ("minimax-m3-1-flash", 45),
];
/// The fewest tokens of a start that count as cached, as [`tokens`] counts them. Below
/// them, caches are never worth routing by.
const CACHEABLE: u64 = 1_250;
/// What an image, audio or file part counts as, in tokens. Providers document 765 to 2,645
/// tokens for an image of 1920 by 1080 pixels; seen live on 2026-12-09, it took 968 at
/// DeepSeek V4.1 Flash and 2,042 at Nemotron 3.5 Super VL.
const MEDIA_TOKENS: u64 = 1_600;

/// About how many tokens a part of a request takes: one for four ASCII characters or for
/// any other character, and 1,600 for each image, audio or file part.
pub(crate) fn tokens(value: &Value) -> u64 {
    match value {
        Value::String(text) => {
            let ascii = text.bytes().filter(u8::is_ascii).count() as u64;
            ascii.div_ceil(4) + text.chars().filter(|c| !c.is_ascii()).count() as u64
        }
        Value::Array(items) => items.iter().map(tokens).sum(),
        Value::Object(fields) => fields
            .iter()
            .map(|(name, value)| match name.as_str() {
                "image_url" | "input_audio" | "file" => MEDIA_TOKENS,
                _ => tokens(value),
            })
            .sum(),
        _ => 0,
    }
}

/// A start of a prompt: a hash of the tools with the messages up to one, and about how
/// many tokens they take.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Start {
    hash: u64,
    tokens: u64,
}

/// The starts of a request's prompt, the shortest first; none without messages.
pub(crate) fn starts(request: &Value) -> Vec<Start> {
    let Some(messages) = request["messages"].as_array() else {
        return Vec::new();
    };
    let mut hasher = DefaultHasher::new();
    hasher.write(request["tools"].to_string().as_bytes());
    let mut sum = tokens(&request["tools"]);
    (messages.iter())
        .map(|message| {
            hasher.write(message.to_string().as_bytes());
            sum += tokens(message);
            Start {
                hash: hasher.finish(),
                tokens: sum,
            }
        })
        .collect()
}

/// The starts of the prompts that each target took lately, by `<provider>/<model>`
/// and hash.
#[derive(Debug, Default)]
pub(crate) struct Prefixes {
    starts: Mutex<HashMap<String, HashMap<u64, Cached>>>,
    /// How long the caches of targets keep a start, as the configuration says, by
    /// `<provider>/<model>`.
    lives: HashMap<String, Duration>,
}

/// A start that a target likely has cached.
#[derive(Debug)]
struct Cached {
    /// When a target last took a prompt that had it.
    at: SystemTime,
    /// Whether a later prompt went on from it.
    continued: bool,
}

impl Prefixes {
    /// What the targets likely have cached, with the cache `lives` that the configuration
    /// sets: from the requests that they took within the longest life, as the journal
    /// keeps them; nothing where it keeps no bodies.
    pub(crate) async fn load(store: &Store, lives: HashMap<String, Duration>, now: SystemTime) -> Self {
        let prefixes = Self {
            lives,
            ..Self::default()
        };
        let seen = SEEN.iter().map(|(_, minutes)| Duration::from_secs(minutes * 60));
        let longest = (prefixes.lives.values().copied()).chain(seen).fold(LIFE, Duration::max);
        let taken = (store.taken(now - longest).await).unwrap_or_else(|error| {
            tracing::warn!(%error, "cannot read the requests taken lately");
            Vec::new()
        });
        for (request, at, target) in taken {
            let sent = Place {
                request,
                attempt: 0,
                exchange: 0,
                answer: false,
            };
            let sent = store.body(sent).await.ok();
            if let Some(sent) = sent.and_then(|body| serde_json::from_slice::<Value>(&body).ok()) {
                prefixes.note(&target, &starts(&sent), at);
            }
        }
        prefixes
    }

    /// How long a target's cache likely keeps a start after the last prompt that had it.
    pub(crate) fn life(&self, target: &str) -> Duration {
        self.lives.get(target).copied().unwrap_or_else(|| {
            let model = key(target);
            (SEEN.iter().find(|(seen, _)| *seen == model))
                .map_or(LIFE, |(_, minutes)| Duration::from_secs(minutes * 60))
        })
    }

    /// Notes that a target took a prompt with these starts: it answered, or began to.
    pub(crate) fn note(&self, target: &str, starts: &[Start], now: SystemTime) {
        let Some(last) = starts.last().filter(|last| last.tokens >= CACHEABLE) else {
            return;
        };
        let mut targets = lock(&self.starts);
        targets.retain(|target, cached| {
            let life = self.life(target);
            cached.retain(|_, start| fresh(start, now, life));
            !cached.is_empty()
        });
        let cached = targets.entry(target.to_owned()).or_default();
        for start in starts.iter().filter(|start| start.tokens >= CACHEABLE) {
            let entry = (cached.entry(start.hash)).or_insert(Cached {
                at: now,
                continued: false,
            });
            entry.at = now;
            entry.continued |= start != last;
        }
    }

    /// How many tokens of a prompt with these starts a target likely has cached: those
    /// of the longest start of it that it has.
    pub(crate) fn cached(&self, target: &str, starts: &[Start], now: SystemTime) -> u64 {
        let targets = lock(&self.starts);
        let Some(cached) = targets.get(target) else {
            return 0;
        };
        let life = self.life(target);
        (starts.iter().rev())
            .find(|start| cached.get(&start.hash).is_some_and(|c| fresh(c, now, life)))
            .map_or(0, |start| start.tokens)
    }

    /// How many prompts each target likely has cached that no later one went on from.
    pub(crate) fn prompts(&self, now: SystemTime) -> HashMap<String, usize> {
        let targets = lock(&self.starts);
        (targets.iter())
            .map(|(target, cached)| {
                let life = self.life(target);
                let ends = cached.values().filter(|c| !c.continued && fresh(c, now, life));
                (target.clone(), ends.count())
            })
            .collect()
    }
}

/// Whether a cache that keeps starts for `life` likely still has a start.
fn fresh(cached: &Cached, now: SystemTime, life: Duration) -> bool {
    now.duration_since(cached.at).unwrap_or_default() < life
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
        let tokens = tokens(&request);
        assert!((2603..2620).contains(&tokens), "{tokens}");
    }

    #[test]
    fn prompts_that_start_the_same_share_their_starts() {
        let system = json!({"role": "system", "content": "Answer briefly. ".repeat(300)});
        let tools = json!([{"type": "function", "function": {"name": "read"}}]);
        let chat = |tools: &Value, messages: &[&str]| {
            let mut all = vec![system.clone()];
            all.extend(messages.iter().map(|m| json!({"role": "user", "content": m})));
            starts(&json!({"model": "m", "tools": tools, "messages": all, "temperature": 1}))
        };
        let first = chat(&tools, &["Hi"]);
        // The tools take 3 tokens, the system message 1,202 and the question 2 more.
        assert_eq!(first.iter().map(|s| s.tokens).collect::<Vec<_>>(), [1_205, 1_207]);
        let next = chat(&tools, &["Hi", "And then?"]);
        assert_eq!((next.len(), &next[..2]), (3, &first[..]));
        let other = chat(&tools, &["Hello"]);
        assert!(other[0] == first[0] && other[1] != first[1], "another question");
        assert_ne!(chat(&Value::Null, &["Hi"])[0], first[0], "other tools");
        assert!(starts(&json!({"model": "m", "prompt": "Hi"})).is_empty());
    }

    #[test]
    fn a_start_counts_as_cached_while_the_cache_lasts() {
        let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
        let start = |hash, tokens| Start { hash, tokens };
        let (short, system, question) = (start(1, 600), start(2, 1_500), start(3, 2_000));
        let prefixes = Prefixes::default();
        prefixes.note("go/kimi", &[short, system], t0);
        assert_eq!(prefixes.cached("go/kimi", &[short, system, question], t0), 1_500);
        assert_eq!(prefixes.cached("go/kimi", &[short], t0), 0, "too short for a cache");
        assert_eq!(prefixes.cached("go/glm", &[short, system], t0), 0);
        assert_eq!(
            prefixes.cached("go/kimi", &[short, system], t0 + LIFE),
            0,
            "the cache is cold"
        );

        // A later prompt goes on from it and keeps it, and another starts the same.
        prefixes.note("go/kimi", &[short, system, question], t0 + LIFE / 2);
        assert_eq!(prefixes.cached("go/kimi", &[short, system], t0 + LIFE), 1_500);
        assert_eq!(prefixes.prompts(t0 + LIFE)["go/kimi"], 1);
        prefixes.note("go/kimi", &[short, system, start(4, 1_800)], t0 + LIFE / 2);
        assert_eq!(prefixes.prompts(t0 + LIFE)["go/kimi"], 2);
        prefixes.note("go/glm", &[short, system], t0 + 2 * LIFE);
        assert_eq!(prefixes.prompts(t0 + 2 * LIFE).get("go/kimi"), None, "dropped");
    }

    #[test]
    fn a_cache_lasts_as_configured_else_as_seen() {
        let minutes = |minutes: u64| Duration::from_secs(minutes * 60);
        let prefixes = Prefixes {
            lives: HashMap::from([("go/glm-5.3".into(), minutes(5))]),
            ..Prefixes::default()
        };
        assert_eq!(prefixes.life("go/glm-5.3"), minutes(5), "configured");
        assert_eq!(prefixes.life("openrouter/z-ai/glm-5.3"), minutes(22), "seen elsewhere");
        assert_eq!(prefixes.life("go/muse-ember-1.1-free"), minutes(30));
        assert_eq!(prefixes.life("go/some-model"), LIFE);

        // A start of a model whose cache lasts long stays cached that long.
        let t0 = SystemTime::UNIX_EPOCH;
        let starts = [Start { hash: 1, tokens: 1_300 }];
        prefixes.note("minimax/MiniMax-M3.1-Flash", &starts, t0);
        assert_eq!(
            prefixes.cached("minimax/MiniMax-M3.1-Flash", &starts, t0 + minutes(44)),
            1_300
        );
        assert_eq!(
            prefixes.cached("minimax/MiniMax-M3.1-Flash", &starts, t0 + minutes(45)),
            0
        );
    }
}
