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
//! the turns of a conversation, share the cache; but not where that start is less than
//! half of the prompts it began, as after an agent compacted a conversation, even where
//! the agent keeps the latest messages, as Claude Code does: such a request is routed
//! afresh. Where a target took a prompt only because others
//! refused it, its cache decides for three turns of the user, the refused one included,
//! then no longer, so that the conversation goes back where its start is cached, or gets a
//! pick. slopfarm keeps this in memory, as routing must not wait
//! for the journal, and reads it back from the journal at start.

use std::collections::HashMap;
use std::hash::{DefaultHasher, Hasher};
use std::sync::Mutex;
use std::time::{Duration, SystemTime};

use slopfarm_types::Value;

use crate::blobs::Blobs;
use crate::bodies::Place;
use crate::journal::Store;
use crate::lock;
use crate::recommend::{Route, key};
use crate::tokens;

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
/// The fewest tokens of a start that count as cached, as [`tokens::count`] counts them. Below
/// them, caches are never worth routing by.
const CACHEABLE: u64 = 1_250;
/// Where a refusal sent a conversation, which message of the user after the refused one
/// ends the grace, so that the cache there no longer decides: the third, so that the target
/// keeps three turns of an agent, the refused one included, each of which may take several
/// requests.
const GRACE: usize = 3;

/// A start of a prompt: a hash of the tools with the messages up to one, about how many
/// tokens they take, and whether that message is the user's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Start {
    hash: u64,
    tokens: u64,
    user: bool,
}

/// The starts of a request's prompt, the shortest first; none without messages.
pub(crate) fn starts(request: &Value, blobs: &Blobs) -> Vec<Start> {
    let Some(messages) = request["messages"].as_array() else {
        return Vec::new();
    };
    let mut hasher = DefaultHasher::new();
    hasher.write(request["tools"].to_string().as_bytes());
    let mut sum = tokens::count(&request["tools"], blobs);
    (messages.iter())
        .map(|message| {
            hasher.write(message.to_string().as_bytes());
            sum += tokens::count(message, blobs);
            Start {
                hash: hasher.finish(),
                tokens: sum,
                user: message["role"] == "user",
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
    /// How many tokens the longest prompt that had it took, while it stayed cached.
    longest: u64,
    /// Whether the target took the prompt that ends with it only because others refused
    /// it, and took none of its later turns by a pick since the grace ended.
    refused: bool,
}

impl Prefixes {
    /// What the targets likely have cached, with the cache `lives` that the configuration
    /// sets: from the requests that they took within the longest life, as the journal
    /// keeps them; nothing where it keeps no bodies.
    pub(crate) async fn load(store: &Store, blobs: &Blobs, lives: HashMap<String, Duration>, now: SystemTime) -> Self {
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
        for (request, at, target, refused) in taken {
            let sent = Place {
                request,
                attempt: 0,
                exchange: 0,
                answer: false,
            };
            let sent = store.body(sent).await.ok();
            if let Some(sent) = sent.and_then(|body| serde_json::from_slice::<Value>(&body).ok()) {
                prefixes.note(&target, &starts(&sent, blobs), refused, at);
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

    /// Notes that a target took a prompt with these starts: it answered, or began to,
    /// after others `refused` it or not.
    pub(crate) fn note(&self, target: &str, starts: &[Start], refused: bool, now: SystemTime) {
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
        // Past the grace, the target took it by a pick of its own.
        let since = since_refusal(starts, |start| cached.get(&start.hash));
        let picked = !refused && since.is_some_and(|since| since >= GRACE);
        for start in starts.iter().filter(|start| start.tokens >= CACHEABLE) {
            let entry = (cached.entry(start.hash)).or_insert(Cached {
                at: now,
                continued: false,
                longest: 0,
                refused: false,
            });
            entry.at = now;
            entry.continued |= start != last;
            entry.longest = entry.longest.max(last.tokens);
            entry.refused = match refused {
                true => entry.refused || start == last,
                false => entry.refused && !picked,
            };
        }
    }

    /// How many tokens of a prompt with these starts a target likely has cached for it,
    /// and the route that this makes: those of the longest start of it that it has, unless
    /// that start is less than half of the prompts it began, as after an agent compacted a
    /// conversation, or the grace after a refusal is over.
    pub(crate) fn cached(&self, target: &str, starts: &[Start], now: SystemTime) -> (u64, Route) {
        let targets = lock(&self.starts);
        let Some(cached) = targets.get(target) else {
            return (0, Route::Pick);
        };
        let life = self.life(target);
        let held = |start: &Start| cached.get(&start.hash).filter(|c| fresh(c, now, life));
        let since = since_refusal(starts, held);
        if since.is_some_and(|since| since >= GRACE) {
            return (0, Route::GraceOver);
        }
        match (starts.iter().rev()).find_map(|start| Some((start, held(start)?))) {
            None => (0, Route::Pick),
            Some((start, c)) if 2 * start.tokens < c.longest => (0, Route::Compacted),
            Some((start, _)) => (start.tokens, Route::Cache(since.map(|since| (GRACE - since) as u32))),
        }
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

/// How many messages of the user a prompt with these starts went on for from the latest
/// of them that a target `held` because others refused it, if it held one.
fn since_refusal<'a>(starts: &[Start], held: impl Fn(&Start) -> Option<&'a Cached>) -> Option<usize> {
    let refused = (starts.iter()).rposition(|start| held(start).is_some_and(|c| c.refused))?;
    Some(starts[refused + 1..].iter().filter(|start| start.user).count())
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
    fn prompts_that_start_the_same_share_their_starts() {
        let system = json!({"role": "system", "content": "Answer briefly. ".repeat(300)});
        let tools = json!([{"type": "function", "function": {"name": "read"}}]);
        let chat = |tools: &Value, messages: &[&str]| {
            let mut all = vec![system.clone()];
            all.extend(messages.iter().map(|m| json!({"role": "user", "content": m})));
            starts(
                &json!({"model": "m", "tools": tools, "messages": all, "temperature": 1}),
                &Blobs::default(),
            )
        };
        let first = chat(&tools, &["Hi"]);
        // The tools take 5 tokens, the system message 2,103 and the question 6 more.
        assert_eq!(first.iter().map(|s| s.tokens).collect::<Vec<_>>(), [2_108, 2_114]);
        let next = chat(&tools, &["Hi", "And then?"]);
        assert_eq!((next.len(), &next[..2]), (3, &first[..]));
        let other = chat(&tools, &["Hello"]);
        assert!(other[0] == first[0] && other[1] != first[1], "another question");
        assert_ne!(chat(&Value::Null, &["Hi"])[0], first[0], "other tools");
        assert!(starts(&json!({"model": "m", "prompt": "Hi"}), &Blobs::default()).is_empty());
    }

    #[test]
    fn a_start_counts_as_cached_while_the_cache_lasts() {
        let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
        let start = |hash, tokens| Start {
            hash,
            tokens,
            user: false,
        };
        let (short, system, question) = (start(1, 600), start(2, 1_500), start(3, 2_000));
        let prefixes = Prefixes::default();
        prefixes.note("go/kimi", &[short, system], false, t0);
        let (warm, cold) = ((1_500, Route::Cache(None)), (0, Route::Pick));
        assert_eq!(prefixes.cached("go/kimi", &[short, system, question], t0), warm);
        assert_eq!(prefixes.cached("go/kimi", &[short], t0), cold, "too short for a cache");
        assert_eq!(prefixes.cached("go/glm", &[short, system], t0), cold);
        assert_eq!(
            prefixes.cached("go/kimi", &[short, system], t0 + LIFE),
            cold,
            "the cache is cold"
        );

        // A later prompt goes on from it and keeps it, and another starts the same.
        prefixes.note("go/kimi", &[short, system, question], false, t0 + LIFE / 2);
        assert_eq!(prefixes.cached("go/kimi", &[short, system], t0 + LIFE), warm);
        assert_eq!(prefixes.prompts(t0 + LIFE)["go/kimi"], 1);
        prefixes.note("go/kimi", &[short, system, start(4, 1_800)], false, t0 + LIFE / 2);
        assert_eq!(prefixes.prompts(t0 + LIFE)["go/kimi"], 2);
        prefixes.note("go/glm", &[short, system], false, t0 + 2 * LIFE);
        assert_eq!(prefixes.prompts(t0 + 2 * LIFE).get("go/kimi"), None, "dropped");
    }

    #[test]
    fn a_start_of_less_than_half_of_the_prompts_it_began_counts_for_none() {
        let t0 = SystemTime::UNIX_EPOCH;
        let start = |hash, tokens| Start {
            hash,
            tokens,
            user: false,
        };
        let (system, long, longer) = (start(1, 10_000), start(2, 60_000), start(3, 61_000));
        let prefixes = Prefixes::default();
        prefixes.note("go/kimi", &[system, long], false, t0);
        prefixes.note("go/kimi", &[system, long, longer], false, t0);
        // The next turn, and another that goes on from the turn before.
        let warm = |tokens| (tokens, Route::Cache(None));
        assert_eq!(
            prefixes.cached("go/kimi", &[system, long, longer, start(4, 62_000)], t0),
            warm(61_000)
        );
        assert_eq!(
            prefixes.cached("go/kimi", &[system, long, start(5, 60_500)], t0),
            warm(60_000)
        );
        // A summary of the conversation in its place, also where its latest messages stay,
        // as Claude Code keeps them; and a new one with the same system prompt, which looks
        // the same.
        let compacted = (0, Route::Compacted);
        assert_eq!(prefixes.cached("go/kimi", &[system, start(6, 12_000)], t0), compacted);
        assert_eq!(prefixes.cached("go/kimi", &[system, start(7, 50_000)], t0), compacted);
        assert_eq!(prefixes.cached("go/kimi", &[system, start(8, 10_100)], t0), compacted);
        // Once the long prompts left the cache, the start counts again.
        let later = t0 + LIFE;
        prefixes.note("go/kimi", &[system, start(9, 12_000)], false, later);
        assert_eq!(
            prefixes.cached("go/kimi", &[system, start(10, 11_000)], later),
            warm(10_000)
        );
    }

    /// A conversation goes on by messages of 100 tokens, the user's or not.
    fn say(prompt: &mut Vec<Start>, users: &[bool]) {
        for user in users {
            let n = prompt.len() as u64;
            prompt.push(Start {
                hash: n,
                tokens: 10_000 + 100 * n,
                user: *user,
            });
        }
    }

    #[test]
    fn a_target_that_took_a_prompt_that_others_refused_has_it_for_three_turns() {
        let t0 = SystemTime::UNIX_EPOCH;
        let prefixes = Prefixes::default();
        let mut prompt = Vec::new();
        say(&mut prompt, &[false, true]);
        prefixes.note("muse", &prompt, false, t0);
        let asked = prompt.last().unwrap().tokens;
        // Muse refuses the next turn, so Ablitron takes it. Ablitron's cache decides for
        // three turns of the user, the steps of tools in them included; then Muse's does.
        say(&mut prompt, &[false, true]);
        let grace = |prompt: &mut Vec<Start>| {
            let mut left = 3;
            for user in [false, true, false, false, false, true, false] {
                let took = prompt.last().unwrap().tokens;
                say(prompt, &[user]);
                left -= u32::from(user);
                assert_eq!(
                    prefixes.cached("ablitron", prompt, t0),
                    (took, Route::Cache(Some(left)))
                );
                prefixes.note("ablitron", prompt, false, t0);
            }
            say(prompt, &[true]);
            assert_eq!(prefixes.cached("ablitron", prompt, t0), (0, Route::GraceOver));
            assert_eq!(prefixes.cached("muse", prompt, t0), (asked, Route::Cache(None)));
        };
        prefixes.note("ablitron", &prompt, true, t0);
        grace(&mut prompt);
        // Muse refuses again: the grace begins anew.
        prefixes.note("ablitron", &prompt, true, t0);
        grace(&mut prompt);
        // A pick sends the conversation to Ablitron: its cache decides again.
        prefixes.note("ablitron", &prompt, false, t0);
        let took = prompt.last().unwrap().tokens;
        say(&mut prompt, &[false, true, false, true, false, true]);
        assert_eq!(prefixes.cached("ablitron", &prompt, t0), (took, Route::Cache(None)));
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
        let starts = [Start {
            hash: 1,
            tokens: 1_300,
            user: false,
        }];
        prefixes.note("minimax/MiniMax-M3.1-Flash", &starts, false, t0);
        assert_eq!(
            prefixes.cached("minimax/MiniMax-M3.1-Flash", &starts, t0 + minutes(44)),
            (1_300, Route::Cache(None))
        );
        assert_eq!(
            prefixes.cached("minimax/MiniMax-M3.1-Flash", &starts, t0 + minutes(45)),
            (0, Route::Pick)
        );
    }
}
